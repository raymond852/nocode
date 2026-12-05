//! 会话总线：会话在服务端运行，不依附任何连接。
//!
//! - turn 在独立任务里跑，连接断开不影响它；连接只是某些会话的订阅者。
//! - 每个在飞 turn 缓冲一份事件日志，`session.subscribe` 用「已落盘转录 + 事件回放」
//!   让新连接追上进度，刷新页面就是重新订阅。
//! - 事件先记日志再广播，且在同一把状态锁内完成；订阅在同一把锁内取快照并登记，
//!   所以一条事件要么在快照里、要么推给了订阅者，不重不漏。
//! - 慢连接不拖累 turn：每条连接一个无界队列加转发任务，积压超限就踢掉，
//!   客户端重连后靠回放恢复。
//! - 每个会话一条输入队列和一个 [`TurnPump`]：turn、手动压缩和目标命令都经泵串行执行，
//!   不同会话互不阻塞。运行中的提交按投递方式进队列或抢占，见 [`SessionInputQueue`]。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, OnceLock, RwLock, Weak};

use nocode_protocol::{
    Envelope, ErrorCode, QueueState, ReplayEvent, Response, RpcError, RpcId, SessionStatusEntry,
    TurnAttachment,
};
use nocode_providers::ProviderRegistry;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, watch, Mutex};

use super::automation::AutomationTurn;
use super::gate::{session_gate, PendingAsk, SessionGate};
use super::notify::{event_notification, to_params, usage_wire, with_session_id, TurnMeta};
use super::transcript::read_transcript;
use crate::agent::{TurnOutput, UserInput};
use crate::automation::service::AutomationService;
use crate::checkpoints::FileRewindPreview;
use crate::goals::{parse_goal_command, GoalCommand};
use crate::input_queue::{
    CommandPriority, InputKind, ModelPin, PumpTarget, SessionInputLedger, SessionInputQueue,
    TurnCommand, TurnEnd, TurnPump, TurnRunner,
};
use crate::rewind::{EditOutcome, EditRequest};
use crate::runtime::{build_agent_with, AgentExtras, AgentOptions, BuiltAgent, McpConnections};
use crate::session::{TitleListener, TASK_TYPE_SELECTION_SIDE_CHAT};
use crate::{AgentEvent, AgentHandle, CollabMode, CompactOutcome, Session};

/// 单连接积压上限（条）。超限说明对端已经跟不上，踢掉后靠回放恢复。
const MAX_CLIENT_QUEUE: usize = 20_000;
/// 内存里保留的空闲会话数。
const MAX_IDLE_LIVE_SESSIONS: usize = 32;
/// 单轮事件日志条数上限。
const MAX_LOG_EVENTS: usize = 50_000;
/// 日志里单个工具输出的上限：回放只为显示，完整输出在 turn 结束后落盘可读。
const LOG_OUTPUT_CAP: usize = 32 * 1024;
/// `tool.started.input` 的上限：更大的入参（整文件写入）不随事件下发。
const MAX_TOOL_INPUT_BYTES: usize = 256 * 1024;
/// 订阅读转录时撞上 turn 起止的重试次数。
const SUBSCRIBE_RETRIES: usize = 3;
/// 重启任务时等在跑的一轮停下的最长时间（每 100 ms 看一次）。
const RESTART_WAIT_STEPS: usize = 100;

pub(super) const STATUS_IDLE: &str = "idle";
pub(super) const STATUS_RUNNING: &str = "running";
pub(super) const STATUS_WAITING: &str = "waiting";

pub(super) const OUTCOME_COMPLETED: &str = "completed";
pub(super) const OUTCOME_FAILED: &str = "failed";
pub(super) const OUTCOME_INTERRUPTED: &str = "interrupted";

pub(super) const HUB_CLOSED: &str = "session hub is shutting down";

/// 总线的进程内事件：服务端（未读标记）与桌面壳（系统通知、退出确认）订阅。
#[derive(Debug, Clone)]
pub enum HubEvent {
    Status {
        session_id: String,
        status: &'static str,
        workspace: Option<String>,
        outcome: Option<String>,
    },
    /// 需要用户处理：`kind` 为 permission / question / plan。
    Ask {
        session_id: String,
        /// 每次询问独立：桌面通知按它去重，同一任务连续询问不会被吞掉。
        request_id: String,
        kind: &'static str,
        title: String,
    },
    TurnFinished {
        session_id: String,
        outcome: &'static str,
        error: Option<String>,
        /// 正在看这个会话的连接数。
        viewers: usize,
    },
    /// core 写了标题（首句兜底、模型生成）。用户改名存在服务端的 sidecar 里，
    /// 由服务端判断要不要转成 `session.title_updated`。
    TitleChanged {
        session_id: String,
        title: String,
        previous_title: Option<String>,
        source: &'static str,
    },
}

pub struct HubOptions {
    pub agent: AgentOptions,
    /// 运行时工作区白名单（服务端可热增删），连同 `agent.cwd` / `agent.workspaces` 一起放行。
    pub workspaces: Arc<RwLock<Vec<String>>>,
    /// 浏览器操作管理器：None 时浏览器工具不可用（还要看 `[browser] enabled`）。
    pub browser: Option<Arc<nocode_tools::browser::BrowserManager>>,
}

/// 一次回复路由：这条命令结束时回给发起连接（若还在）。
pub(super) struct Reply {
    pub client_id: u64,
    pub id: RpcId,
}

/// 提交方在等的命令。`edit` 表示这是一次编辑重发，命令文本不再用。
pub(super) struct TurnRequest {
    /// 发起连接；定时任务派发的一轮没有。
    pub reply: Option<Reply>,
    pub edit: Option<EditRequest>,
    pub automation: Option<AutomationTurn>,
}

impl From<Reply> for TurnRequest {
    fn from(reply: Reply) -> Self {
        Self {
            reply: Some(reply),
            edit: None,
            automation: None,
        }
    }
}

/// 给提交方的答复。
pub(super) type TurnReply = Option<(Reply, Result<Value, RpcError>)>;

/// 会话的 turn 执行方。持弱引用：泵归 [`LiveSession`]，[`LiveSession`] 归总线。
pub(super) struct HubRunner {
    hub: Weak<Hub>,
    session_id: String,
}

#[async_trait::async_trait]
impl TurnRunner for HubRunner {
    type Context = Arc<LiveSession>;
    type Prepared = BuiltAgent;
    type Request = TurnRequest;
    type Reply = TurnReply;

    async fn prepare(
        &self,
        live: &Arc<LiveSession>,
        command: &TurnCommand<TurnRequest>,
    ) -> Result<BuiltAgent, String> {
        let hub = self.hub.upgrade().ok_or(HUB_CLOSED)?;
        hub.ensure_agent(live, command.model.as_ref())
            .await
            .map_err(|error| {
                format!(
                    "workspace agent unavailable: {}: {error}",
                    live.workspace.display()
                )
            })
    }

    async fn run(
        &self,
        live: &Arc<LiveSession>,
        agent: BuiltAgent,
        command: TurnCommand<TurnRequest>,
    ) -> (TurnEnd, TurnReply) {
        let Some(hub) = self.hub.upgrade() else {
            return (TurnEnd::Failed, None);
        };
        hub.run_command(live, agent, command).await
    }

    async fn reply(&self, reply: TurnReply) {
        if let (Some(hub), Some((to, result))) = (self.hub.upgrade(), reply) {
            hub.respond(to.client_id, to.id, result);
        }
    }

    async fn rejected(&self, command: TurnCommand<TurnRequest>, error: String) {
        let Some(hub) = self.hub.upgrade() else {
            return;
        };
        let live = hub.live_if_loaded(&self.session_id);
        if let (Some(live), InputKind::Compact) = (&live, command.kind) {
            live.compacting.store(false, Ordering::SeqCst);
        }
        let (reply, automation) = match command.request {
            Some(TurnRequest {
                reply, automation, ..
            }) => (reply, automation),
            None => (None, None),
        };
        if let Some(automation) = automation {
            automation.finish(OUTCOME_FAILED, Some(error.clone()));
        }
        match (reply, live) {
            (Some(reply), _) => {
                hub.respond(reply.client_id, reply.id, Err(RpcError::internal(error)))
            }
            // 队列提升和定时任务没人在等，只能用通知告诉客户端
            (None, Some(live)) => hub.publish(
                &live,
                nocode_protocol::NOTIF_WARNING,
                to_params(&nocode_protocol::Warning { message: error }),
            ),
            (None, None) => {}
        }
    }
}

/// 订阅快照里要从会话文件之外取的部分。
struct SessionView {
    context_tokens: u64,
    context_window: Option<u64>,
    breakdown: Vec<nocode_protocol::ContextUsageBreakdownItem>,
    goal: Option<Value>,
    goal_verifications: Vec<nocode_protocol::GoalVerification>,
    parent_session_id: Option<String>,
    task_type: Option<String>,
}

/// 在飞 turn（或手动压缩）。
struct RunState {
    /// 开始时的转录文件长度：此前的内容算「已落盘」，此后经事件回放。
    base_offset: u64,
    log: Vec<ReplayEvent>,
    handle: Arc<AgentHandle>,
    /// 本轮 Agent 工具的调用 id，用来把 tool.finished 映射成 subagent.finished。
    subagent_calls: HashSet<String>,
    /// 最后一次 turn.failed，收尾时随结局落盘。
    failure: Option<nocode_protocol::TurnFailed>,
}

impl RunState {
    fn record(&mut self, method: &str, mut params: Value) {
        if method == nocode_protocol::NOTIF_TURN_FAILED {
            self.failure = serde_json::from_value(params.clone()).ok();
        }
        if method == nocode_protocol::NOTIF_MESSAGE_DELTA
            || method == nocode_protocol::NOTIF_REASONING_DELTA
        {
            if let Some(last) = self.log.last_mut().filter(|e| e.method == method) {
                let more = params["text"].as_str().unwrap_or_default();
                if let Some(text) = last.params.get_mut("text") {
                    *text = json!(format!("{}{more}", text.as_str().unwrap_or_default()));
                }
                return;
            }
        }
        if method == nocode_protocol::NOTIF_USAGE_UPDATED {
            if let Some(last) = self.log.last_mut().filter(|e| e.method == method) {
                last.params = params;
                return;
            }
        }
        // 进度只留每个调用最新的一条，免得长跑的命令把日志挤满
        if method == nocode_protocol::NOTIF_TOOL_PROGRESS {
            let call = params["call_id"].clone();
            if let Some(last) = self
                .log
                .iter_mut()
                .rev()
                .find(|e| e.method == method && e.params["call_id"] == call)
            {
                last.params = params;
                return;
            }
        }
        if method == nocode_protocol::NOTIF_TOOL_FINISHED {
            let call = params["call_id"].clone();
            self.log.retain(|e| {
                e.method != nocode_protocol::NOTIF_TOOL_PROGRESS || e.params["call_id"] != call
            });
            if let Some(output) = params.get_mut("output") {
                if let Some(text) = output.as_str().filter(|t| t.len() > LOG_OUTPUT_CAP) {
                    *output = json!(format!("{}…", clip(text, LOG_OUTPUT_CAP)));
                }
            }
        }
        if self.log.len() >= MAX_LOG_EVENTS {
            self.log.drain(..MAX_LOG_EVENTS / 10);
        }
        self.log.push(ReplayEvent {
            method: method.to_string(),
            params,
        });
    }
}

/// 截断到不超过 `max_bytes` 的字符边界。
fn clip(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// 空串当作「未指定」。
pub(super) fn non_empty(value: &str) -> Option<&str> {
    Some(value).filter(|v| !v.is_empty())
}

pub(super) struct LiveState {
    provider: String,
    model: String,
    effort: Option<String>,
    /// turn 开始 / 结束时自增：订阅靠它判断读到的转录是否还对得上。
    epoch: u64,
    status: &'static str,
    run: Option<RunState>,
}

impl LiveState {
    /// 算「已落盘」的转录长度：在飞 turn 之后的内容经事件回放。
    fn transcript_upto(&self, transcript: &Path) -> u64 {
        self.run
            .as_ref()
            .map_or_else(|| file_len(transcript), |run| run.base_offset)
    }
}

struct CachedAgent {
    key: (String, String, Option<String>),
    agent: BuiltAgent,
}

/// 内存中的一个会话。
pub(super) struct LiveSession {
    pub id: String,
    pub workspace: PathBuf,
    /// 划词辅助对话：不进任务索引，没有桌面通知、未读和侧栏状态。
    pub side_chat: bool,
    transcript: PathBuf,
    pub session: Arc<Mutex<Session>>,
    pub gate: Arc<SessionGate>,
    pub queue: Arc<SessionInputQueue>,
    pub pump: Arc<TurnPump<HubRunner>>,
    /// 手动压缩在跑或正要开始。队列里的压缩看 [`SessionInputQueue::has_compact`]。
    pub compacting: AtomicBool,
    /// 后台任务登记簿：这个会话的各个 agent 共用，换模型也不丢。
    pub tasks: nocode_tools::TaskRegistry,
    /// 已经排了一条通知命令还没开跑。
    pub notification_scheduled: AtomicBool,
    agent: Mutex<Option<CachedAgent>>,
    state: StdMutex<LiveState>,
}

impl LiveSession {
    pub(super) fn lock_state(&self) -> MutexGuard<'_, LiveState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 有命令在跑或正要开始。运行槽只在泵服务期间占用，所以看泵就够了。
    pub(super) fn busy(&self) -> bool {
        self.pump.active_session().is_some()
    }

    /// 在跑的是一轮对话（不是手动压缩）：它的用户输入已经落盘，回复还在路上。
    pub(super) fn turn_running(&self) -> bool {
        self.lock_state().run.as_ref().is_some_and(|run| {
            run.log
                .iter()
                .any(|event| event.method == nocode_protocol::NOTIF_TURN_STARTED)
        })
    }

    pub(super) fn target(self: &Arc<Self>) -> PumpTarget<Arc<LiveSession>> {
        PumpTarget {
            queue: self.queue.clone(),
            context: self.clone(),
        }
    }

    pub(super) fn model(&self) -> (String, String) {
        let st = self.lock_state();
        (st.provider.clone(), st.model.clone())
    }

    pub(super) fn effort(&self) -> Option<String> {
        self.lock_state().effort.clone()
    }

    pub(super) fn set_model(&self, provider: String, model: String) {
        let mut st = self.lock_state();
        if st.provider != provider || st.model != model {
            // 新模型的强度档位不同：回到模型默认（最高档）
            st.effort = None;
        }
        st.provider = provider;
        st.model = model;
    }

    pub(super) fn set_effort(&self, effort: Option<String>) {
        self.lock_state().effort = effort;
    }

    /// 在飞 turn 里 Agent 工具等已提交的完整入参。
    async fn tool_input(&self, call_id: &str) -> Option<Value> {
        let session = self.session.lock().await;
        session.messages.iter().rev().find_map(|message| {
            message.content.iter().find_map(|block| match block {
                nocode_providers::ContentBlock::ToolUse { id, input, .. } if id == call_id => {
                    Some(input.clone())
                }
                _ => None,
            })
        })
    }

    /// 卸载前收尾：停掉这个会话的后台抽取。
    async fn release(&self) {
        if let Some(cached) = self.agent.lock().await.as_ref() {
            cached
                .agent
                .handle
                .shutdown_memory_extractions(&self.session)
                .await;
        }
    }
}

struct ClientEntry {
    tx: mpsc::UnboundedSender<Envelope>,
    queued: Arc<AtomicUsize>,
    sessions: HashSet<String>,
    index: bool,
}

impl ClientEntry {
    fn push(&self, env: Envelope) -> bool {
        if self.queued.fetch_add(1, Ordering::SeqCst) >= MAX_CLIENT_QUEUE {
            return false;
        }
        self.tx.send(env).is_ok()
    }
}

pub(super) struct Hub {
    pub opts: AgentOptions,
    pub default_cwd: PathBuf,
    extra_workspaces: Vec<PathBuf>,
    live_workspaces: Arc<RwLock<Vec<String>>>,
    mcp: Mutex<Option<Arc<McpConnections>>>,
    ledger: Option<Arc<SessionInputLedger>>,
    sessions: StdMutex<HashMap<String, Arc<LiveSession>>>,
    clients: StdMutex<HashMap<u64, ClientEntry>>,
    next_client: AtomicU64,
    asks: StdMutex<HashMap<String, PendingAsk>>,
    events: broadcast::Sender<HubEvent>,
    running: watch::Sender<usize>,
    /// 定时任务服务：设置后新建的 agent 带 Cron 工具。
    automation: OnceLock<AutomationService>,
    /// 浏览器操作管理器：工具经 ToolContext 用，browser.pause/resume 直达。
    browser: Option<Arc<nocode_tools::browser::BrowserManager>>,
}

fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// 校验 workspace 是否在允许列表（按 canonicalize 后比较）。
fn canonical_dir(path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    if p.is_dir() {
        p.canonicalize().unwrap_or(p)
    } else {
        p
    }
}

/// 会话 id 只允许文件名字符，防路径穿越。
pub(super) fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// 把 agent 构建错误翻译成用户可执行的提示（缺 API Key 是最常见的情形）。
pub(super) fn agent_build_error(e: anyhow::Error) -> String {
    let msg = e.to_string();
    if msg.contains("missing api key") || msg.contains("MissingApiKey") {
        "no model provider configured — add an API key in Settings → Models".to_string()
    } else {
        msg
    }
}

impl Hub {
    pub(super) fn new(options: HubOptions) -> anyhow::Result<Arc<Self>> {
        let opts = options.agent;
        let default_cwd = if let Some(dir) = &opts.cwd {
            let p = PathBuf::from(dir);
            if !p.is_dir() {
                anyhow::bail!("--cwd is not a directory: {dir}");
            }
            p.canonicalize().unwrap_or(p)
        } else {
            std::env::current_dir()?
        };
        let mut extra_workspaces = Vec::new();
        for extra in &opts.workspaces {
            if extra.trim().is_empty() {
                continue;
            }
            let p = PathBuf::from(extra);
            if !p.is_dir() {
                tracing::warn!("workspace ignored (not a directory): {extra}");
                continue;
            }
            extra_workspaces.push(p.canonicalize().unwrap_or(p));
        }
        let (events, _) = broadcast::channel(256);
        let (running, _) = watch::channel(0usize);
        let hub = Arc::new(Self {
            opts,
            default_cwd,
            extra_workspaces,
            live_workspaces: options.workspaces,
            mcp: Mutex::new(None),
            ledger: SessionInputLedger::at_default_path().map(Arc::new),
            sessions: StdMutex::default(),
            clients: StdMutex::default(),
            next_client: AtomicU64::new(1),
            asks: StdMutex::default(),
            events,
            running,
            automation: OnceLock::new(),
            browser: options.browser,
        });
        if let Some(manager) = hub.browser.clone() {
            Self::forward_browser_events(&hub, manager);
        }
        Ok(hub)
    }

    /// 把浏览器事件转发给发起它的会话（`browser.state` 通知）。
    /// 无会话归属的事件（扩展连接级别）只留给设置页轮询 status。
    fn forward_browser_events(hub: &Arc<Hub>, manager: Arc<nocode_tools::browser::BrowserManager>) {
        let hub = Arc::downgrade(hub);
        let mut events = manager.subscribe_events();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => {
                        let Some(hub) = hub.upgrade() else { break };
                        hub.publish_browser_state(event);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    fn publish_browser_state(&self, event: nocode_tools::browser::BrowserEvent) {
        let Some(session_id) = event.session_id.clone().filter(|id| valid_session_id(id)) else {
            return;
        };
        let Some(live) = self.live_if_loaded(&session_id) else {
            return;
        };
        let params = to_params(&nocode_protocol::BrowserState {
            state: event.state.to_string(),
            session_id: event.session_id,
            url: event.url,
            title: event.title,
        });
        self.publish(
            &live,
            nocode_protocol::NOTIF_BROWSER_STATE,
            with_session_id(params, &session_id),
        );
    }

    /// `browser.pause` / `browser.resume`：直接拨动管理器状态机。
    pub(super) fn browser_control(&self, resume: bool) -> Value {
        if let Some(manager) = &self.browser {
            if resume {
                manager.resume();
            } else {
                manager.pause();
            }
            return json!({"ok": true});
        }
        json!({"ok": false, "error": "browser is not enabled"})
    }

    /// 只能设置一次；之后新建的 agent 带 Cron 工具。
    pub(super) fn set_automation(&self, service: AutomationService) {
        if self.automation.set(service).is_err() {
            tracing::warn!("automation service already set");
        }
    }

    pub(super) fn subscribe_events(&self) -> broadcast::Receiver<HubEvent> {
        self.events.subscribe()
    }

    pub(super) fn emit(&self, event: HubEvent) {
        let session_id = match &event {
            HubEvent::Status { session_id, .. }
            | HubEvent::Ask { session_id, .. }
            | HubEvent::TurnFinished { session_id, .. }
            | HubEvent::TitleChanged { session_id, .. } => session_id,
        };
        // 这些事件都是给任务索引的（通知、未读、侧栏标题），辅助对话不在索引里
        if self
            .live_if_loaded(session_id)
            .is_some_and(|live| live.side_chat)
        {
            return;
        }
        let _ = self.events.send(event);
    }

    pub(super) fn lock_asks(&self) -> MutexGuard<'_, HashMap<String, PendingAsk>> {
        lock(&self.asks)
    }

    pub(super) fn resolve_workspace(&self, requested: &str) -> Option<PathBuf> {
        let canonical = canonical_dir(requested);
        if canonical == self.default_cwd || self.extra_workspaces.contains(&canonical) {
            return Some(canonical);
        }
        let live = self
            .live_workspaces
            .read()
            .unwrap_or_else(|e| e.into_inner());
        live.iter()
            .any(|w| canonical_dir(w) == canonical)
            .then_some(canonical)
    }

    /// 连接默认的 (provider, model)：解析失败（未配置）时为空。
    pub(super) fn default_model(&self) -> (String, String) {
        ProviderRegistry::load()
            .resolve(self.opts.provider.as_deref(), self.opts.model.as_deref())
            .map(|r| (r.name, r.model))
            .unwrap_or_default()
    }

    pub(super) async fn mcp(&self) -> Arc<McpConnections> {
        let mut slot = self.mcp.lock().await;
        if let Some(conns) = slot.as_ref() {
            return conns.clone();
        }
        let registry = ProviderRegistry::load();
        let conns = Arc::new(McpConnections::connect(registry.mcp_config()).await);
        *slot = Some(conns.clone());
        conns
    }

    /// MCP 配置变更后调用：下一次构建 agent 时重连，缓存的 agent 随之作废。
    pub(super) async fn invalidate_agents(&self) {
        *self.mcp.lock().await = None;
        let sessions: Vec<Arc<LiveSession>> = lock(&self.sessions).values().cloned().collect();
        for live in sessions {
            if !live.busy() {
                *live.agent.lock().await = None;
            }
        }
    }

    // ---------- 会话 ----------

    fn insert_live(
        self: &Arc<Self>,
        mut session: Session,
        workspace: PathBuf,
        mode: CollabMode,
        model: (String, String),
        effort: Option<String>,
    ) -> Arc<LiveSession> {
        let id = session.id.clone();
        let side_chat = session.task_type.as_deref() == Some(TASK_TYPE_SELECTION_SIDE_CHAT);
        let transcript = session.transcript_path().to_path_buf();
        let queue = Arc::new(SessionInputQueue::new(id.clone(), self.ledger.clone()));
        session.runtime.input_queue = Some(queue.clone());
        let hub = Arc::downgrade(self);
        session.runtime.title_listener = Some(TitleListener(Arc::new(move |change| {
            if let Some(hub) = hub.upgrade() {
                hub.emit(HubEvent::TitleChanged {
                    session_id: change.session_id,
                    title: change.title,
                    previous_title: change.previous,
                    source: change.source.as_str(),
                });
            }
        })));
        tokio::spawn(forward_queue_updates(
            Arc::downgrade(self),
            queue.subscribe(),
        ));
        let runner = HubRunner {
            hub: Arc::downgrade(self),
            session_id: id.clone(),
        };
        let live = Arc::new(LiveSession {
            // gate 由 LiveSession 持有：只留弱引用，不成环
            gate: Arc::new(session_gate(Arc::downgrade(self), &id, mode)),
            id: id.clone(),
            workspace,
            side_chat,
            transcript,
            session: Arc::new(Mutex::new(session)),
            queue,
            pump: TurnPump::new(Arc::new(runner)),
            compacting: AtomicBool::new(false),
            tasks: nocode_tools::TaskRegistry::default(),
            notification_scheduled: AtomicBool::new(false),
            agent: Mutex::new(None),
            state: StdMutex::new(LiveState {
                provider: model.0,
                model: model.1,
                effort,
                epoch: 0,
                status: STATUS_IDLE,
                run: None,
            }),
        });
        let mut sessions = lock(&self.sessions);
        let live = sessions.entry(id).or_insert(live).clone();
        drop(sessions);
        tokio::spawn(super::tasks::watch_tasks(
            Arc::downgrade(self),
            Arc::downgrade(&live),
            live.tasks.subscribe(),
        ));
        live
    }

    pub(super) fn live_if_loaded(&self, id: &str) -> Option<Arc<LiveSession>> {
        lock(&self.sessions).get(id).cloned()
    }

    /// 新建并加载会话。
    pub(super) fn create_session(
        self: &Arc<Self>,
        workspace: PathBuf,
        mode: CollabMode,
        provider_name: String,
        model: String,
        effort: Option<String>,
    ) -> Arc<LiveSession> {
        let mut session = Session::create(
            Some(workspace.to_string_lossy().to_string()),
            provider_name.clone(),
            model.clone(),
        );
        session.set_mode(mode.as_str());
        self.insert_live(session, workspace, mode, (provider_name, model), effort)
    }

    /// 取内存中的会话，没有就从磁盘加载。
    pub(super) fn load_session(
        self: &Arc<Self>,
        id: &str,
        mode: CollabMode,
    ) -> Result<Arc<LiveSession>, RpcError> {
        if let Some(live) = self.live_if_loaded(id) {
            return Ok(live);
        }
        if !valid_session_id(id) {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "invalid session id",
            ));
        }
        let session =
            Session::load(id).map_err(|e| RpcError::new(ErrorCode::SessionNotFound, e))?;
        // 重启不保留队列：上次没投递的输入留痕收口，不静默消失
        if let Some(ledger) = &self.ledger {
            if let Err(error) = ledger.discard_admitted_on_resume(id) {
                tracing::warn!("session input resume sweep failed: {error}");
            }
        }
        // 工作区已被移出白名单时退回默认工作区，历史仍可查看
        let workspace = session
            .workspace
            .as_deref()
            .and_then(|w| self.resolve_workspace(w))
            .unwrap_or_else(|| self.default_cwd.clone());
        // 恢复时沿用会话创建时的模型；已不可用就用默认
        let registry = ProviderRegistry::load();
        let model = match (&session.provider, &session.model) {
            (Some(p), Some(m)) if registry.resolve(Some(p), Some(m)).is_ok() => {
                (p.clone(), m.clone())
            }
            _ => self.default_model(),
        };
        // 会话自己的权限模式优先
        let mode = session
            .mode
            .as_deref()
            .and_then(|m| m.parse().ok())
            .unwrap_or(mode);
        let live = self.insert_live(session, workspace, mode, model, None);
        Ok(live)
    }

    /// 取这一轮用的 agent。`pin` 是输入准入时固定的模型，排队期间切模型不影响它。
    pub(super) async fn ensure_agent(
        &self,
        live: &Arc<LiveSession>,
        pin: Option<&ModelPin>,
    ) -> Result<BuiltAgent, String> {
        let (provider, model) = match pin {
            Some(pin) => (pin.provider.clone(), pin.model.clone()),
            None => live.model(),
        };
        let effort = live.effort();
        let key = (provider.clone(), model.clone(), effort.clone());
        let mut slot = live.agent.lock().await;
        if let Some(cached) = slot.as_ref().filter(|c| c.key == key) {
            return Ok(cached.agent.clone());
        }
        let mut opts = self.opts.clone();
        opts.cwd = Some(live.workspace.to_string_lossy().to_string());
        if !provider.is_empty() {
            opts.provider = Some(provider);
        }
        if !model.is_empty() {
            opts.model = Some(model);
        }
        let mcp = self.mcp().await;
        let gate: Arc<dyn crate::PermissionGate> = live.gate.clone();
        let extras = AgentExtras {
            reasoning_level: effort,
            automation: self.automation.get().cloned(),
            tasks: Some(live.tasks.clone()),
            browser: self.browser.clone(),
        };
        let agent = build_agent_with(&opts, gate, &live.workspace, Some(&mcp), &extras)
            .await
            .map_err(agent_build_error)?;
        // 换模型不丢 bash 的 cd
        if let Some(previous) = slot.as_ref() {
            agent
                .handle
                .tool_context()
                .set_cwd(previous.agent.handle.tool_context().cwd());
        }
        *slot = Some(CachedAgent {
            key,
            agent: agent.clone(),
        });
        Ok(agent)
    }

    // ---------- 连接 ----------

    pub(super) fn add_client(&self) -> (u64, mpsc::UnboundedReceiver<Envelope>, Arc<AtomicUsize>) {
        let id = self.next_client.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::unbounded_channel();
        let queued = Arc::new(AtomicUsize::new(0));
        lock(&self.clients).insert(
            id,
            ClientEntry {
                tx,
                queued: queued.clone(),
                sessions: HashSet::new(),
                index: false,
            },
        );
        (id, rx, queued)
    }

    pub(super) fn remove_client(&self, id: u64) {
        lock(&self.clients).remove(&id);
    }

    /// 给一条连接发一个信封；连接已断时丢弃。
    pub(super) fn send_to(&self, client_id: u64, env: Envelope) {
        let mut clients = lock(&self.clients);
        let alive = clients.get(&client_id).is_some_and(|c| c.push(env));
        if !alive {
            clients.remove(&client_id);
        }
    }

    pub(super) fn respond(&self, client_id: u64, id: RpcId, result: Result<Value, RpcError>) {
        let env = Envelope::Response(match result {
            Ok(value) => Response::ok(id, value),
            Err(error) => Response::err(id, error),
        });
        self.send_to(client_id, env);
    }

    fn broadcast(&self, session_id: &str, env: Envelope, include_watchers: bool) {
        let mut clients = lock(&self.clients);
        let mut dead = Vec::new();
        for (id, client) in clients.iter() {
            let wanted = client.sessions.contains(session_id) || (include_watchers && client.index);
            if wanted && !client.push(env.clone()) {
                dead.push(*id);
            }
        }
        for id in dead {
            tracing::warn!("client {id} fell behind; dropping connection");
            clients.remove(&id);
        }
    }

    /// 告诉看着这个会话的连接和侧栏：标题变了。
    pub(super) fn notify_title(
        &self,
        session_id: &str,
        update: &nocode_protocol::SessionTitleUpdated,
    ) {
        let params = with_session_id(to_params(update), session_id);
        let env = Envelope::notification(nocode_protocol::NOTIF_SESSION_TITLE_UPDATED, params);
        self.broadcast(session_id, env, true);
    }

    /// 发布一条会话通知：在飞 turn 期间同时进事件日志。
    pub(super) fn publish(&self, live: &LiveSession, method: &str, params: Value) {
        let params = with_session_id(params, &live.id);
        let env = Envelope::notification(method, params.clone());
        let mut state = live.lock_state();
        if let Some(run) = state.run.as_mut() {
            run.record(method, params);
        }
        self.broadcast(&live.id, env, false);
    }

    pub(super) fn set_subscribed(&self, client_id: u64, session_id: &str, subscribed: bool) {
        if let Some(client) = lock(&self.clients).get_mut(&client_id) {
            if subscribed {
                client.sessions.insert(session_id.to_string());
            } else {
                client.sessions.remove(session_id);
            }
        }
    }

    fn viewers(&self, session_id: &str) -> usize {
        lock(&self.clients)
            .values()
            .filter(|c| c.sessions.contains(session_id))
            .count()
    }

    /// 订阅并回一份快照。转录读取在锁外，读完校验 epoch，其间若有 turn 起止就重读；
    /// 连续撞车时持锁读一次，保证快照与回放对得上。
    pub(super) async fn subscribe(&self, client_id: u64, live: &Arc<LiveSession>, id: RpcId) {
        let view = self.session_view(live).await;
        for _ in 0..SUBSCRIBE_RETRIES {
            let (epoch, upto) = {
                let state = live.lock_state();
                (state.epoch, state.transcript_upto(&live.transcript))
            };
            let path = live.transcript.clone();
            let messages = tokio::task::spawn_blocking(move || read_transcript(&path, Some(upto)))
                .await
                .unwrap_or_default();
            let state = live.lock_state();
            if state.epoch == epoch {
                self.reply_subscribed(client_id, live, id, &state, messages, view);
                return;
            }
        }
        let state = live.lock_state();
        let messages = read_transcript(
            &live.transcript,
            Some(state.transcript_upto(&live.transcript)),
        );
        self.reply_subscribed(client_id, live, id, &state, messages, view);
    }

    async fn session_view(&self, live: &LiveSession) -> SessionView {
        let (context_tokens, breakdown, goal, goal_verifications, parent_session_id, task_type) = {
            let session = live.session.lock().await;
            // 只给当前目标的：换过目标后旧记录的迭代号对不上
            let goal_verifications = session
                .goal
                .as_ref()
                .map(|goal| {
                    session
                        .goal_verifications
                        .iter()
                        .filter(|entry| entry.target_id == goal.target_id)
                        .cloned()
                        .map(super::notify::goal_verification_wire)
                        .collect()
                })
                .unwrap_or_default();
            let goal = session
                .goal
                .as_ref()
                .and_then(|goal| serde_json::to_value(goal).ok());
            let context_tokens = crate::compact::context_tokens(&session.messages);
            let breakdown = session
                .context_breakdown
                .as_ref()
                .filter(|(tokens, _)| *tokens == context_tokens)
                .map(|(_, breakdown)| breakdown.clone())
                .unwrap_or_default();
            (
                context_tokens,
                breakdown,
                goal,
                goal_verifications,
                session.parent_id.clone(),
                session.task_type.clone(),
            )
        };
        let (provider, model) = live.model();
        let context_window = ProviderRegistry::load()
            .resolve(non_empty(&provider), non_empty(&model))
            .ok()
            .map(|r| r.model_config.context_window());
        SessionView {
            context_tokens,
            context_window,
            breakdown,
            goal,
            goal_verifications,
            parent_session_id,
            task_type,
        }
    }

    /// 响应必须先于之后的事件进入连接队列，所以全程持有状态锁。
    fn reply_subscribed(
        &self,
        client_id: u64,
        live: &LiveSession,
        id: RpcId,
        state: &LiveState,
        messages: Vec<Value>,
        view: SessionView,
    ) {
        let result = nocode_protocol::SessionSubscribeResult {
            session_id: live.id.clone(),
            workspace: Some(live.workspace.to_string_lossy().to_string()),
            status: state.status.to_string(),
            mode: live.gate.mode().as_str().to_string(),
            provider: state.provider.clone(),
            model: state.model.clone(),
            effort: state.effort.clone(),
            messages,
            events: state
                .run
                .as_ref()
                .map(|r| r.log.clone())
                .unwrap_or_default(),
            queue: live.queue.snapshot(),
            goal: view.goal,
            goal_verifications: view.goal_verifications,
            context_tokens: Some(view.context_tokens),
            context_window: view.context_window,
            breakdown: view.breakdown,
            tasks: live
                .tasks
                .list_for(&live.id)
                .iter()
                .map(super::tasks::wire)
                .collect(),
            parent_session_id: view.parent_session_id,
            task_type: view.task_type,
        };
        self.set_subscribed(client_id, &live.id, true);
        self.respond(client_id, id, Ok(to_params(&result)));
    }

    pub(super) fn watch_index(&self, client_id: u64) -> Vec<SessionStatusEntry> {
        if let Some(client) = lock(&self.clients).get_mut(&client_id) {
            client.index = true;
        }
        let sessions: Vec<Arc<LiveSession>> = lock(&self.sessions).values().cloned().collect();
        sessions
            .iter()
            .filter(|live| !live.side_chat)
            .filter_map(|live| {
                let state = live.lock_state();
                (state.status != STATUS_IDLE).then(|| SessionStatusEntry {
                    session_id: live.id.clone(),
                    status: state.status.to_string(),
                    workspace: Some(live.workspace.to_string_lossy().to_string()),
                    outcome: None,
                })
            })
            .collect()
    }

    /// 重算状态，变化时通知订阅方与索引观察者。
    pub(super) fn refresh_status(&self, live: &Arc<LiveSession>, outcome: Option<&str>) {
        let status = {
            let mut state = live.lock_state();
            let status = if state.run.is_none() {
                STATUS_IDLE
            } else if self.has_ask(&live.id) {
                STATUS_WAITING
            } else {
                STATUS_RUNNING
            };
            if status == state.status {
                return;
            }
            state.status = status;
            status
        };
        let workspace = Some(live.workspace.to_string_lossy().to_string());
        let params = to_params(&SessionStatusEntry {
            session_id: live.id.clone(),
            status: status.to_string(),
            workspace: workspace.clone(),
            outcome: outcome.map(str::to_string),
        });
        self.broadcast(
            &live.id,
            Envelope::notification(nocode_protocol::NOTIF_SESSION_STATUS, params),
            !live.side_chat,
        );
        self.emit(HubEvent::Status {
            session_id: live.id.clone(),
            status,
            workspace,
            outcome: outcome.map(str::to_string),
        });
    }

    fn publish_queue(&self, queue: &QueueState) {
        let params = with_session_id(to_params(queue), &queue.session_id);
        self.broadcast(
            &queue.session_id,
            Envelope::notification(nocode_protocol::NOTIF_QUEUE_UPDATED, params),
            false,
        );
    }

    /// 切换会话的权限模式：闸门、会话文件和所有订阅方一起变。
    pub(super) async fn switch_mode(&self, live: &Arc<LiveSession>, mode: CollabMode) {
        live.gate.set_mode(mode);
        live.session.lock().await.set_mode(mode.as_str());
        self.publish(
            live,
            nocode_protocol::NOTIF_MODE_CHANGED,
            to_params(&nocode_protocol::ModeChanged {
                mode: mode.as_str().to_string(),
            }),
        );
    }

    // ---------- turn ----------

    fn begin_run(&self, live: &LiveSession, handle: Arc<AgentHandle>) {
        let base_offset = file_len(&live.transcript);
        {
            let mut state = live.lock_state();
            state.run = Some(RunState {
                base_offset,
                log: Vec::new(),
                handle,
                subagent_calls: HashSet::new(),
                failure: None,
            });
            state.epoch += 1;
        }
        self.running.send_modify(|n| *n += 1);
    }

    /// 手动压缩与 turn 共用运行槽。运行中或队列非空时排到队尾，不越过已有输入；
    /// 已有压缩在跑或在排时拒绝。模型在这里固定，排队期间切模型不影响它。
    pub(super) fn start_compact(
        &self,
        live: &Arc<LiveSession>,
        instructions: Option<String>,
        reply: Reply,
    ) -> Result<(), RpcError> {
        if live.queue.has_compact() || live.compacting.swap(true, Ordering::SeqCst) {
            return Err(RpcError::new(
                ErrorCode::AgentBusy,
                "compact is already running or queued",
            ));
        }
        let text = compact_text(instructions.as_deref());
        let (provider, model) = live.model();
        let pin = ModelPin { provider, model };
        if live.busy() || !live.queue.is_empty() {
            let queued = live.queue.enqueue_compact(&text, Some(pin));
            live.compacting.store(false, Ordering::SeqCst);
            queued.map_err(|reason| RpcError::new(ErrorCode::InvalidRequest, reason.as_str()))?;
            live.pump.wake(live.target());
            let result = nocode_protocol::SessionCompactResult {
                status: "queued".to_string(),
                message: String::new(),
                tokens_before: 0,
                tokens_after: 0,
            };
            self.respond(reply.client_id, reply.id, Ok(to_params(&result)));
            return Ok(());
        }
        let command = TurnCommand {
            text,
            kind: InputKind::Compact,
            attachments: Vec::new(),
            model: Some(pin),
            request: Some(reply.into()),
            promotion: None,
        };
        live.pump
            .submit(live.target(), command, CommandPriority::Next);
        Ok(())
    }

    /// 泵取到一条命令：占运行槽，跑完，收尾。
    async fn run_command(
        self: &Arc<Self>,
        live: &Arc<LiveSession>,
        agent: BuiltAgent,
        command: TurnCommand<TurnRequest>,
    ) -> (TurnEnd, TurnReply) {
        let TurnCommand {
            text,
            kind,
            attachments,
            request,
            promotion,
            ..
        } = command;
        let (reply, edit, automation) = match request {
            Some(TurnRequest {
                reply,
                edit,
                automation,
            }) => (reply, edit, automation),
            None => (None, None, None),
        };
        // 通知已在跑的一轮里送达时，这条命令什么都不做
        let notifications = match kind {
            InputKind::TaskNotification => self.take_task_notifications(live),
            _ => Vec::new(),
        };
        if kind == InputKind::TaskNotification && notifications.is_empty() {
            return (TurnEnd::Completed, None);
        }
        self.begin_run(live, agent.handle.clone());
        let (end, reply, outcome, error) = match (edit, kind) {
            (Some(edit), _) => {
                self.run_turn(live, agent, TurnInput::Edit(edit), reply)
                    .await
            }
            (None, InputKind::Compact) => {
                live.compacting.store(true, Ordering::SeqCst);
                let end = self
                    .run_compact(live, agent, compact_instructions(&text), reply)
                    .await;
                live.compacting.store(false, Ordering::SeqCst);
                end
            }
            (None, InputKind::Prompt) => {
                let promoted = promotion.map(|promotion| promotion.input_id);
                let automation_id = automation.as_ref().map(|turn| turn.automation_id.clone());
                let input = TurnInput::Prompt {
                    text,
                    attachments,
                    promoted,
                    automation_id,
                };
                self.run_turn(live, agent, input, reply).await
            }
            (None, InputKind::TaskNotification) => {
                self.run_turn(live, agent, TurnInput::Notifications(notifications), reply)
                    .await
            }
        };
        Self::record_outcome(live, outcome).await;
        self.finish_run(live, outcome, error.clone());
        // 会话回到空闲之后再报告，调度器据此释放认领
        if let Some(automation) = automation {
            automation.finish(outcome, error);
        }
        (end, reply)
    }

    fn turn_meta(live: &LiveSession, agent: &BuiltAgent) -> TurnMeta {
        TurnMeta {
            mode: live.gate.mode().as_str().to_string(),
            provider: agent.provider_name.clone(),
            model: agent.model.clone(),
        }
    }

    async fn run_compact(
        &self,
        live: &Arc<LiveSession>,
        agent: BuiltAgent,
        instructions: Option<&str>,
        reply: Option<Reply>,
    ) -> CommandEnd {
        self.refresh_status(live, None);
        let meta = Self::turn_meta(live, &agent);
        let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
        let handle = agent.handle.clone();
        let session = live.session.clone();
        let instructions = instructions.map(str::to_string);
        let task =
            tokio::spawn(async move { handle.compact(session, instructions.as_deref(), tx).await });
        let mut turn_id = String::new();
        let mut failed = None;
        let mut finished = (0, 0);
        while let Some(ev) = rx.recv().await {
            if let AgentEvent::CompactionFinished {
                tokens_before,
                tokens_after,
                ..
            } = &ev
            {
                finished = (*tokens_before, *tokens_after);
            }
            self.publish_event(live, ev, &meta, &mut turn_id, &mut failed)
                .await;
        }
        let joined = task
            .await
            .unwrap_or_else(|e| Err(format!("compact task panicked: {e}")));
        match joined {
            Ok(outcome) => {
                let (status, end, run_outcome) = match &outcome {
                    CompactOutcome::Compacted { .. } => {
                        ("completed", TurnEnd::Completed, OUTCOME_COMPLETED)
                    }
                    CompactOutcome::Skipped => ("skipped", TurnEnd::Completed, OUTCOME_COMPLETED),
                    CompactOutcome::Interrupted => {
                        ("interrupted", TurnEnd::Cancelled, OUTCOME_INTERRUPTED)
                    }
                    CompactOutcome::Failed(_) => ("failed", TurnEnd::Failed, OUTCOME_FAILED),
                };
                let result = to_params(&nocode_protocol::SessionCompactResult {
                    status: status.to_string(),
                    message: outcome.message(),
                    tokens_before: finished.0,
                    tokens_after: finished.1,
                });
                (
                    end,
                    reply.map(|reply| (reply, Ok(result))),
                    run_outcome,
                    None,
                )
            }
            Err(error) => (
                TurnEnd::Failed,
                reply.map(|reply| (reply, Err(RpcError::internal(error.clone())))),
                OUTCOME_FAILED,
                Some(error),
            ),
        }
    }

    fn publish_user_message(
        &self,
        live: &LiveSession,
        text: String,
        attachments: Vec<TurnAttachment>,
        automation_id: Option<String>,
    ) {
        self.publish(
            live,
            nocode_protocol::NOTIF_USER_MESSAGE,
            to_params(&nocode_protocol::UserMessage {
                text,
                attachments,
                automation_id,
            }),
        );
    }

    /// 回放从截断后的转录末尾重新算：重新订阅的客户端看不到旧内容。
    /// `transcript_len` 缺省时取现在的长度。
    fn restart_replay(&self, live: &LiveSession, transcript_len: Option<u64>) {
        let base_offset = transcript_len.unwrap_or_else(|| file_len(&live.transcript));
        let mut state = live.lock_state();
        if let Some(run) = state.run.as_mut() {
            run.base_offset = base_offset;
            run.log.clear();
        }
        state.epoch += 1;
    }

    /// 通知订阅方活动分支变了。跑 turn 之外的回退（`/rewind`）也走这里。
    /// 不进回放日志：重新订阅拿到的已经是截断后的转录。
    pub(super) fn publish_rewound(&self, live: &LiveSession, transcript_len: Option<u64>) {
        self.restart_replay(live, transcript_len);
        let params = with_session_id(json!({}), &live.id);
        let env = Envelope::notification(nocode_protocol::NOTIF_CONVERSATION_REWOUND, params);
        self.broadcast(&live.id, env, false);
    }

    /// 跑一条输入：转发事件，发 turn.completed。目标命令带起的续跑有多轮。
    async fn run_turn(
        &self,
        live: &Arc<LiveSession>,
        agent: BuiltAgent,
        input: TurnInput,
        reply: Option<Reply>,
    ) -> CommandEnd {
        // 编辑要等回退完成才显示新输入，否则重新订阅时它会被截断掉
        let mut edited = None;
        match &input {
            // 暂停、恢复目标只改状态，和原版一样不显示成一条输入：转录里也没有它们
            TurnInput::Prompt { text, .. } if is_goal_pause_or_resume(text) => {}
            TurnInput::Prompt {
                text,
                attachments,
                automation_id,
                ..
            } => {
                self.publish_user_message(
                    live,
                    text.clone(),
                    attachments.clone(),
                    automation_id.clone(),
                );
            }
            TurnInput::Edit(edit) => {
                edited = Some((
                    edit.new_text.clone(),
                    edit.attachments.clone().unwrap_or_default(),
                ));
            }
            // 通知只给模型看
            TurnInput::Notifications(_) => {}
        }
        self.refresh_status(live, None);
        let meta = Self::turn_meta(live, &agent);
        // 失败时据此判断这一轮的输入有没有落盘
        let head_before = live.session.lock().await.head().map(str::to_string);

        let (tx, mut rx) = mpsc::channel::<AgentEvent>(256);
        let handle = agent.handle.clone();
        let session = live.session.clone();
        let task = tokio::spawn(async move {
            match input {
                TurnInput::Prompt {
                    text,
                    attachments,
                    promoted,
                    automation_id,
                } => {
                    let origin = InputOrigin {
                        promoted,
                        automation_id,
                    };
                    submit_input(&handle, &session, &text, attachments, origin, &tx).await
                }
                TurnInput::Edit(edit) => submit_edit(&handle, session, edit, tx).await,
                TurnInput::Notifications(texts) => handle
                    .submit_task_notifications(session, texts, tx)
                    .await
                    .map(Submitted::Turn),
            }
        });

        let mut turn_id = String::new();
        let mut failed: Option<String> = None;
        let mut completed: Option<nocode_protocol::TurnCompleted> = None;
        while let Some(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::TurnFailed { .. }) {
                let user_message_id = self.failed_prompt(live, head_before.as_deref()).await;
                if let Some((method, mut params)) =
                    event_notification(ev, &meta, &mut turn_id, &mut failed)
                {
                    if let Some(id) = user_message_id {
                        params["user_message_id"] = json!(id);
                    }
                    self.publish(live, method, params);
                }
                continue;
            }
            match &ev {
                // turn.completed 在提交返回后统一带 usage 下发
                AgentEvent::TurnCompleted {
                    turn_id,
                    stop_reason,
                } => {
                    completed = Some(nocode_protocol::TurnCompleted {
                        turn_id: turn_id.clone(),
                        stop_reason: stop_reason.clone(),
                        usage: None,
                        user_message_id: None,
                        assistant_message_id: None,
                    });
                    continue;
                }
                // 目标续跑：一次提交有多轮，新一轮开始时先收掉上一轮
                AgentEvent::TurnStarted { .. } => {
                    if let Some(previous) = completed.take() {
                        self.publish(
                            live,
                            nocode_protocol::NOTIF_TURN_COMPLETED,
                            to_params(&previous),
                        );
                    }
                }
                AgentEvent::ConversationRewound { transcript_len, .. } => {
                    // agent 已经在提交新输入，按截断那一刻的长度算回放起点
                    self.publish_rewound(live, Some(*transcript_len));
                    if let Some((text, attachments)) = edited.take() {
                        self.publish_user_message(live, text, attachments, None);
                    }
                    continue;
                }
                _ => {}
            }
            self.publish_event(live, ev, &meta, &mut turn_id, &mut failed)
                .await;
        }

        let submitted = task
            .await
            .unwrap_or_else(|e| Err(format!("submit task panicked: {e}")));
        let error = match (submitted, failed) {
            (Err(error), already) => {
                if already.is_none() {
                    let user_message_id = self.failed_prompt(live, head_before.as_deref()).await;
                    self.publish(
                        live,
                        nocode_protocol::NOTIF_TURN_FAILED,
                        to_params(&nocode_protocol::TurnFailed {
                            turn_id: turn_id.clone(),
                            error: error.clone(),
                            code: Some("internal".into()),
                            retryable: false,
                            user_message_id,
                            reason: None,
                            status_code: None,
                            retry_after_ms: None,
                        }),
                    );
                }
                error
            }
            (Ok(_), Some(error)) => error,
            (Ok(Submitted::Turn(output)), None) => {
                return self.finish_prompt(live, turn_id, output, reply).await;
            }
            // 文件不能安全回退：对话和文件都没动，由用户决定只重置对话还是取消
            (
                Ok(Submitted::Blocked {
                    reason_code,
                    preview,
                }),
                None,
            ) => {
                let result =
                    json!({ "status": "blocked", "reason_code": reason_code, "preview": preview });
                return (
                    TurnEnd::Completed,
                    reply.map(|reply| (reply, Ok(result))),
                    OUTCOME_COMPLETED,
                    None,
                );
            }
            (Ok(Submitted::Local(text)), None) => {
                if !text.is_empty() {
                    self.publish(
                        live,
                        nocode_protocol::NOTIF_COMMAND_OUTPUT,
                        to_params(&nocode_protocol::CommandOutput { text }),
                    );
                }
                let result = submit_result(String::new(), "command".to_string());
                let reply = reply.map(|reply| (reply, Ok(result)));
                return (TurnEnd::Completed, reply, OUTCOME_COMPLETED, None);
            }
        };
        let reply = reply.map(|reply| (reply, Err(RpcError::internal(error.clone()))));
        (TurnEnd::Failed, reply, OUTCOME_FAILED, Some(error))
    }

    /// 失败这一轮已经落盘的用户输入。
    async fn failed_prompt(&self, live: &LiveSession, head_before: Option<&str>) -> Option<String> {
        crate::rewind::prompt_after(&*live.session.lock().await, head_before)
    }

    async fn finish_prompt(
        &self,
        live: &Arc<LiveSession>,
        turn_id: String,
        output: TurnOutput,
        reply: Option<Reply>,
    ) -> CommandEnd {
        let (user_message_id, assistant_message_id) =
            crate::rewind::latest_message_ids(&*live.session.lock().await);
        self.publish(
            live,
            nocode_protocol::NOTIF_TURN_COMPLETED,
            to_params(&nocode_protocol::TurnCompleted {
                turn_id: turn_id.clone(),
                stop_reason: output.stop_reason.clone(),
                usage: output.usage.as_ref().map(usage_wire),
                user_message_id,
                assistant_message_id,
            }),
        );
        let (end, outcome) = if output.stop_reason == "interrupted" {
            (TurnEnd::Cancelled, OUTCOME_INTERRUPTED)
        } else {
            (TurnEnd::Completed, OUTCOME_COMPLETED)
        };
        let result = submit_result(turn_id, output.stop_reason);
        (end, reply.map(|reply| (reply, Ok(result))), outcome, None)
    }

    /// 发布一个 agent 事件，并补上事件本身带不下的信息（完整入参、待办、子 agent）。
    async fn publish_event(
        &self,
        live: &Arc<LiveSession>,
        ev: AgentEvent,
        meta: &TurnMeta,
        turn_id: &mut String,
        failed: &mut Option<String>,
    ) {
        let started = match &ev {
            AgentEvent::ToolStarted { call_id, name, .. } => Some((call_id.clone(), name.clone())),
            _ => None,
        };
        let finished = match &ev {
            AgentEvent::ToolFinished {
                call_id,
                ok,
                output,
                ..
            } => Some((call_id.clone(), *ok, output.clone())),
            _ => None,
        };
        let Some((method, mut params)) = event_notification(ev, meta, turn_id, failed) else {
            return;
        };
        let mut todos = None;
        let mut subagent = None;
        if let Some((call_id, name)) = started {
            if let Some(input) = live.tool_input(&call_id).await {
                if is_todo_tool(&name) {
                    todos = input.get("todos").cloned();
                }
                if is_agent_tool(&name) {
                    subagent = Some(nocode_protocol::SubagentStarted {
                        call_id: call_id.clone(),
                        subagent_type: input["subagent_type"]
                            .as_str()
                            .unwrap_or(crate::subagent::GENERAL_PURPOSE)
                            .to_string(),
                        description: input["description"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                        prompt: input["prompt"].as_str().map(str::to_string),
                    });
                    if let Some(run) = live.lock_state().run.as_mut() {
                        run.subagent_calls.insert(call_id.clone());
                    }
                }
                if input.to_string().len() <= MAX_TOOL_INPUT_BYTES {
                    params["input"] = input;
                }
            }
        }
        self.publish(live, method, params);
        if let Some(todos) = todos {
            self.publish(
                live,
                nocode_protocol::NOTIF_TODOS_UPDATED,
                to_params(&nocode_protocol::TodosUpdated { todos }),
            );
        }
        if let Some(started) = subagent {
            self.publish(
                live,
                nocode_protocol::NOTIF_SUBAGENT_STARTED,
                to_params(&started),
            );
        }
        if let Some((call_id, ok, output)) = finished {
            let is_subagent = live
                .lock_state()
                .run
                .as_mut()
                .is_some_and(|run| run.subagent_calls.remove(&call_id));
            // 后台启动的回执不是结束：结束由任务登记簿补发
            if is_subagent && !(ok && crate::subagent::is_async_launch(&output)) {
                self.publish(
                    live,
                    nocode_protocol::NOTIF_SUBAGENT_FINISHED,
                    to_params(&nocode_protocol::SubagentFinished {
                        call_id,
                        ok,
                        output,
                    }),
                );
            }
        }
    }

    /// 结局先落盘再广播状态：列表据此显示出错点，刷新后错误行还在。
    /// 失败却没发过 turn.failed（提交被拒）的只记结局，回放里不多出错误行。
    async fn record_outcome(live: &LiveSession, outcome: &str) {
        let failure = live
            .lock_state()
            .run
            .as_mut()
            .and_then(|run| run.failure.take());
        let (recorded, error) = match outcome {
            OUTCOME_FAILED => ("error", failure),
            other => (other, None),
        };
        live.session.lock().await.record_outcome(recorded, error);
    }

    /// 收尾一条命令：结束运行槽，通知观察者。下一条由泵决定。
    fn finish_run(&self, live: &Arc<LiveSession>, outcome: &'static str, error: Option<String>) {
        {
            let mut state = live.lock_state();
            state.run = None;
            state.epoch += 1;
        }
        self.running.send_modify(|n| *n = n.saturating_sub(1));
        self.refresh_status(live, Some(outcome));
        self.emit(HubEvent::TurnFinished {
            session_id: live.id.clone(),
            outcome,
            error,
            viewers: self.viewers(&live.id),
        });
        self.evict_idle();
    }

    /// 内存里只留有限个空闲且无人订阅的会话。
    fn evict_idle(&self) {
        let sessions: Vec<Arc<LiveSession>> = lock(&self.sessions).values().cloned().collect();
        if sessions.len() <= MAX_IDLE_LIVE_SESSIONS {
            return;
        }
        let subscribed: HashSet<String> = lock(&self.clients)
            .values()
            .flat_map(|c| c.sessions.iter().cloned())
            .collect();
        let mut excess = sessions.len() - MAX_IDLE_LIVE_SESSIONS;
        let mut map = lock(&self.sessions);
        for live in sessions {
            if excess == 0 {
                break;
            }
            let idle =
                !live.busy() && live.queue.is_empty() && !live.tasks.has_active(Some(&live.id));
            if idle && !subscribed.contains(&live.id) {
                map.remove(&live.id);
                excess -= 1;
                tokio::spawn(async move { live.release().await });
            }
        }
    }

    pub(super) fn interrupt(&self, live: &LiveSession) {
        let handle = live.lock_state().run.as_ref().map(|r| r.handle.clone());
        if let Some(handle) = handle {
            handle.interrupt_session(&live.id);
        }
    }

    /// 打断并卸载会话（删除前调用，避免 turn 收尾时把文件写回来）。
    pub(super) async fn forget_session(&self, id: &str) {
        let Some(live) = self.live_if_loaded(id) else {
            return;
        };
        live.pump.close();
        live.tasks.stop_all(Some(&live.id));
        self.interrupt(&live);
        for _ in 0..30 {
            if !live.busy() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        live.release().await;
        lock(&self.sessions).remove(id);
        for client in lock(&self.clients).values_mut() {
            client.sessions.remove(id);
        }
    }

    /// 重启任务（原版 `session/lifecycle/restart`）：不再接新输入，停掉后台任务，打断在跑的一轮
    /// （目标随之暂停、等着的提问作废），等它真停下再卸载，然后从历史加载一份新的。
    /// 排着队没跑的输入照冷恢复的规矩作废，不重放；思考强度沿用。订阅着的连接收到
    /// `session.restarted` 后重新订阅。停不下来时报错，旧运行时留着不接新输入，再重启一次接着等。
    pub(super) async fn restart_session(
        self: &Arc<Self>,
        live: Arc<LiveSession>,
        mode: CollabMode,
    ) -> Result<(), RpcError> {
        live.pump.close();
        live.tasks.stop_all(Some(&live.id));
        self.interrupt(&live);
        for _ in 0..RESTART_WAIT_STEPS {
            if !live.busy() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        if live.busy() {
            return Err(RpcError::internal("the running turn did not stop"));
        }
        live.release().await;
        {
            let mut sessions = lock(&self.sessions);
            // 同时点了两次：另一次已经换上新的了
            if !sessions
                .get(&live.id)
                .is_some_and(|current| Arc::ptr_eq(current, &live))
            {
                return Ok(());
            }
            sessions.remove(&live.id);
        }
        let fresh = self.load_session(&live.id, mode)?;
        fresh.set_effort(live.effort());
        let params = with_session_id(json!({}), &live.id);
        let env = Envelope::notification(nocode_protocol::NOTIF_SESSION_RESTARTED, params);
        self.broadcast(&live.id, env, false);
        Ok(())
    }

    pub(super) fn statuses(&self) -> Vec<(String, String)> {
        let sessions: Vec<Arc<LiveSession>> = lock(&self.sessions).values().cloned().collect();
        sessions
            .iter()
            .map(|live| (live.id.clone(), live.lock_state().status.to_string()))
            .collect()
    }
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn is_todo_tool(name: &str) -> bool {
    matches!(name, "TodoWrite" | "todo")
}

fn is_agent_tool(name: &str) -> bool {
    matches!(name, "Agent" | "agent")
}

/// 一条命令的收场：泵要的结局、给提交方的答复，以及发给观察者的结果。
type CommandEnd = (TurnEnd, TurnReply, &'static str, Option<String>);

/// 一条命令要跑的输入。
enum TurnInput {
    Prompt {
        text: String,
        attachments: Vec<TurnAttachment>,
        /// 从队列提升时的队列项 id。
        promoted: Option<String>,
        /// 定时任务派发时的任务 id。
        automation_id: Option<String>,
    },
    Edit(EditRequest),
    /// 后台任务的完成通知与子 agent 回信，整批开一轮。
    Notifications(Vec<nocode_tools::TaskNotification>),
}

/// 一条输入从哪来。
struct InputOrigin {
    promoted: Option<String>,
    automation_id: Option<String>,
}

/// 提交的产出。
enum Submitted {
    Turn(TurnOutput),
    /// 没带起 turn 的本地命令，内容是给用户看的文本。
    Local(String),
    /// 编辑重发时工作区不能安全回退，什么都没动。
    Blocked {
        reason_code: &'static str,
        preview: FileRewindPreview,
    },
}

fn compact_text(instructions: Option<&str>) -> String {
    match instructions {
        Some(instructions) => format!("/compact {instructions}"),
        None => "/compact".to_string(),
    }
}

fn compact_instructions(text: &str) -> Option<&str> {
    text.strip_prefix("/compact")
        .map(str::trim)
        .filter(|rest| !rest.is_empty())
}

fn submit_result(turn_id: String, stop_reason: String) -> Value {
    to_params(&nocode_protocol::TurnSubmitResult {
        turn_id,
        stop_reason,
        delivery: None,
        queue_item_id: None,
        queue_length: None,
    })
}

fn is_goal_pause_or_resume(text: &str) -> bool {
    matches!(
        parse_goal_command(text),
        Some(GoalCommand::Pause | GoalCommand::Resume)
    )
}

/// 把一条输入交给 agent。`/goal`、`/target` 从队列提升时也走这里，不进模型历史。
async fn submit_input(
    handle: &AgentHandle,
    session: &Arc<Mutex<Session>>,
    text: &str,
    attachments: Vec<TurnAttachment>,
    origin: InputOrigin,
    tx: &mpsc::Sender<AgentEvent>,
) -> Result<Submitted, String> {
    if parse_goal_command(text).is_some() {
        let outcome = handle.run_goal_command(session, text, tx).await?;
        return Ok(match outcome {
            Some(crate::goals::GoalOutcome {
                output: Some(output),
                ..
            }) => Submitted::Turn(output),
            Some(outcome) => Submitted::Local(outcome.response),
            None => Submitted::Local(String::new()),
        });
    }
    let output = match origin {
        InputOrigin {
            promoted: Some(input_id),
            ..
        } => {
            handle
                .submit_promoted(
                    session.clone(),
                    text,
                    attachments,
                    None,
                    &input_id,
                    tx.clone(),
                )
                .await
        }
        // 任务 id 随用户消息落盘：工具据此判定执行轮，重开会话也能看出来源
        InputOrigin {
            automation_id: Some(id),
            ..
        } => {
            let input = UserInput::text(text).with_automation_id(id);
            handle
                .submit_input(session.clone(), input, None, tx.clone())
                .await
        }
        InputOrigin { .. } => {
            handle
                .submit_with_attachments(session.clone(), text, attachments, None, tx.clone())
                .await
        }
    };
    output.map(Submitted::Turn)
}

async fn submit_edit(
    handle: &AgentHandle,
    session: Arc<Mutex<Session>>,
    edit: EditRequest,
    tx: mpsc::Sender<AgentEvent>,
) -> Result<Submitted, String> {
    Ok(match handle.edit_user_query(session, edit, tx).await? {
        EditOutcome::Completed(output) => Submitted::Turn(output),
        EditOutcome::Blocked {
            reason_code,
            preview,
        } => Submitted::Blocked {
            reason_code,
            preview,
        },
    })
}

/// 转发到队列被丢弃为止。连续变化会合并，客户端按 revision 取最新。
async fn forward_queue_updates(hub: Weak<Hub>, mut updates: watch::Receiver<QueueState>) {
    while updates.changed().await.is_ok() {
        let state = updates.borrow_and_update().clone();
        let Some(hub) = hub.upgrade() else {
            return;
        };
        hub.publish_queue(&state);
    }
}
