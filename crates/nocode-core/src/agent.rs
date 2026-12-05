//! Agent 运行时：turn 循环。
//!
//! 一个 turn = 「提醒 → 压缩判定 → 模型流式回复 →（若请求工具）权限检查 →
//! 执行工具 → 结果回填 → 下一轮模型调用」的循环，直到模型给出最终答复或被打断。
//! 对应原 `core/src/runtime/methods/{turn,turn-loop,turn-model-step,compact-active}.ts`。
//! 单次模型请求见 [`crate::model_step`]，工具批次见 [`crate::tool_batch`]。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use nocode_providers::{
    message_source, CompiledOptionMaps, CompletionRequest, ContentBlock, FailureKind,
    FailureReason, ImageData, Message, ModelClient, ProviderError, RetryPolicy, Role, StopReason,
    SystemBlock, Usage,
};
use nocode_tools::ToolContext;
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;

use crate::automation::tools::create_limit_fallback;
use crate::checkpoints::FileCapture;
use crate::compact::{self, CompactPolicy, SummaryMessageOptions};
use crate::context::announcements::{self, Announcer, ContextConfig};
use crate::context_usage::ContextUsageSnapshot;
use crate::event::AgentEvent;
use crate::input_queue::SessionInputQueue;
use crate::model_anomaly::{AnomalyState, ModelAnomalyGuardConfig};
use crate::model_step::{
    self, ModelReply, PendingCall, ProviderToolRound, StepOutcome, STREAM_IDLE_TIMEOUT_MS,
};
use crate::permission::PermissionGate;
use crate::prompt::{self, PromptOptions};
use crate::request_messages::{self, ProjectionOptions};
use crate::session::{CompactionParts, Session};
use crate::usage_store::{self, TokenCounts, TurnUsageRecord, UsageStore};
use crate::{
    attachments, goals, media, post_compact, reminders, strict_tool_names, tool_batch,
    tool_definitions, turn_tool_definitions,
};

mod goal_turns;

const MAX_OUTPUT_TOKEN_CONTINUATIONS: u32 = 3;
const MAX_EMPTY_COMPLETION_RETRIES: u32 = 1;
const STREAM_RECOVERY_MAX_RETRIES: u32 = 10;
const RAPID_REFILL_TOOL_TURN_THRESHOLD: u32 = 3;
const MAX_CONSECUTIVE_RAPID_REFILLS: u32 = 3;
/// 步骤输出上限计算时给窗口留的余量。
const STEP_OUTPUT_SAFETY_TOKENS: i64 = 1_000;
const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 32_000;
/// 工具并发缺省值（`toolConcurrency.maxConcurrency` 未配置时）。
pub(crate) const DEFAULT_MAX_TOOL_CONCURRENCY: usize = 10;
const INTERRUPT_MARKER: &str = "[Request interrupted by user]";
const INTERRUPT_TOOL_MARKER: &str = "[Request interrupted by user for tool use]";
const OUTPUT_TOKEN_CONTINUE_PROMPT: &str = "Output token limit hit. Resume directly — no apology, no recap of what you were doing. Pick up mid-thought if that is where the cut happened. Break remaining work into smaller pieces.";
const OUTPUT_TOKEN_LIMIT_ERROR: &str = "The model's response exceeded the output token maximum.";
const EMPTY_COMPLETION_ERROR: &str =
    "Model returned no text, no tool calls, and no usage before completing the turn.";
const CONTENT_FILTERED_ERROR: &str =
    "Model output was blocked by the provider's content safety filter.";
const CONTEXT_FINISH_ERROR: &str = "Model request exceeded the provider context window.";
/// 自动压缩一次操作最多试几次（原版 `AUTO_COMPACT_MAX_ATTEMPTS`）；手动和反应式只试一次。
const AUTO_COMPACT_MAX_ATTEMPTS: u32 = 3;
const COMPACT_TOOL_USE_DENIAL_MESSAGE: &str = "Tool use is not allowed during compaction";
const EMPTY_SUMMARY_ERROR: &str = "Model returned an empty compaction summary.";

pub const COMPACT_DONE_MESSAGE: &str = "Compacted";
pub const COMPACT_SKIPPED_MESSAGE: &str = "Context is up to date; no compression needed";

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub model: String,
    /// 单次请求输出上限的基线；实际值再按剩余窗口收窄。
    pub max_tokens: u32,
    /// 压缩阈值与上下文窗口。
    pub compact: CompactPolicy,
    /// 附加系统提示词段（agent 类型列表等）。
    pub system_extras: Vec<String>,
    /// 工作区根（系统提示词的 AGENTS.md / git 快照 / 能力清单以此为基准）；
    /// None 时回退到 tool_ctx.workspace()。
    pub workspace: Option<PathBuf>,
    pub reasoning_level: Option<String>,
    pub option_maps: Option<Arc<CompiledOptionMaps>>,
    /// 流空闲超时基线，0 表示不限。
    pub stream_idle_timeout_ms: u64,
    /// 同一批工具调用的最大并行数（`toolConcurrency.maxConcurrency`）。
    pub max_tool_concurrency: usize,
    /// 流恢复与空回复重试的退避。
    pub retry: RetryPolicy,
    /// 子 agent：不发「长时间未回复用户」提醒。
    pub subagent: bool,
    /// 用户配置的 `modelAnomalyGuard`。
    pub model_anomaly_guard: ModelAnomalyGuardConfig,
    /// 上下文公告配置；None（裸 handle）时不发公告，system 只有固定段。
    pub context: Option<Arc<ContextConfig>>,
    /// 模型支持 mid-conversation system：提醒投影成 system 消息。
    pub mid_conversation_system: bool,
    /// 协议会合并相邻 user 内容（anthropic-messages）：提醒并入 tool result。
    pub fold_reminders: bool,
    /// 模型支持的输入格式；缺失时不做媒体能力降级。
    pub input_format: Option<nocode_providers::catalog::InputFormat>,
    /// 辅助调用（标题等）的模型选项。
    pub auxiliary: crate::auxiliary::AuxiliaryOptions,
    /// 后台标题生成；None 时只写首条输入标题。
    pub title_generation: Option<crate::session_title::TitleGeneration>,
    /// 本机用量记录；`None` 时不记录。
    pub usage: Option<Arc<UsageStore>>,
    /// 成功的 turn 之后做记忆抽取（还需要 `context.memory_root`）。
    pub memory_extraction: bool,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            max_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            compact: CompactPolicy::default(),
            system_extras: Vec::new(),
            workspace: None,
            reasoning_level: None,
            option_maps: None,
            stream_idle_timeout_ms: STREAM_IDLE_TIMEOUT_MS,
            max_tool_concurrency: DEFAULT_MAX_TOOL_CONCURRENCY,
            retry: RetryPolicy::from_env(),
            subagent: false,
            model_anomaly_guard: ModelAnomalyGuardConfig::default(),
            context: None,
            mid_conversation_system: false,
            fold_reminders: false,
            input_format: None,
            auxiliary: crate::auxiliary::AuxiliaryOptions::default(),
            title_generation: None,
            usage: None,
            memory_extraction: false,
        }
    }
}

/// 一轮用户输入。
#[derive(Debug, Clone, Default)]
pub struct UserInput {
    pub text: String,
    pub images: Vec<ImageData>,
    /// 这一轮由哪个定时任务派发。工具判定「执行轮」只认它。
    pub automation_id: Option<String>,
}

impl UserInput {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Default::default()
        }
    }

    pub fn with_automation_id(mut self, automation_id: impl Into<String>) -> Self {
        self.automation_id = Some(automation_id.into());
        self
    }

    fn into_message(self) -> Message {
        let mut content = vec![ContentBlock::Text { text: self.text }];
        content.extend(self.images.into_iter().map(|image| ContentBlock::Image {
            media_type: image.media_type,
            data: image.data,
            name: None,
        }));
        let mut message = Message::new(Role::User, content);
        // 随用户消息落盘：本轮是否为执行轮只认它，重开会话后也能看出这条由哪个任务发出
        if let Some(id) = self.automation_id {
            message.meta.data = Some(serde_json::json!({ AUTOMATION_ID_KEY: id }));
        }
        message
    }
}

/// 用户消息 `meta.data` 里记录派发它的定时任务。
const AUTOMATION_ID_KEY: &str = "automationId";

/// 本轮输入里记录的定时任务 id。
fn automation_id_of(input: &[Message]) -> Option<String> {
    input.iter().find_map(|message| {
        let data = message.meta.data.as_ref()?;
        data.get(AUTOMATION_ID_KEY)?.as_str().map(str::to_string)
    })
}

/// 本轮用户亲手输入的文字（不含附件提醒），用于按语言选择兜底回复。
fn input_text_of(input: &[Message]) -> String {
    input
        .iter()
        .filter(|message| message.role == Role::User && message.meta.source.is_none())
        .map(Message::text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 一轮 turn 的收尾信息（stop_reason + 累计 usage，供协议层透传）。
#[derive(Debug, Clone)]
pub struct TurnOutput {
    pub stop_reason: String,
    /// 各次模型调用用量之和；provider 从未返回（如被中断）时为 None。
    pub usage: Option<Usage>,
    /// 没来得及送达的引导输入，由前端决定放回输入框还是开新一轮。
    pub pending_guides: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactTrigger {
    Manual,
    Auto,
    Reactive,
}

impl CompactTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
            Self::Reactive => "reactive",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactOutcome {
    Compacted {
        tokens_before: u64,
        tokens_after: u64,
    },
    Skipped,
    Interrupted,
    Failed(String),
}

impl CompactOutcome {
    /// 手动压缩给用户看的结果。
    pub fn message(&self) -> String {
        match self {
            Self::Compacted { .. } => COMPACT_DONE_MESSAGE.to_string(),
            Self::Skipped => COMPACT_SKIPPED_MESSAGE.to_string(),
            Self::Interrupted => INTERRUPT_MARKER.to_string(),
            Self::Failed(message) => message.clone(),
        }
    }
}

struct ActiveTurn {
    cancel: CancellationToken,
    /// 这一轮的输入队列：会话挂了队列就共用，否则是只活这一轮的私有队列。
    #[cfg(test)]
    queue: Arc<SessionInputQueue>,
}

type ActiveTurns = Arc<StdMutex<HashMap<String, ActiveTurn>>>;

fn lock_turns(turns: &ActiveTurns) -> std::sync::MutexGuard<'_, HashMap<String, ActiveTurn>> {
    turns.lock().unwrap_or_else(|p| p.into_inner())
}

/// 在飞 turn 的登记；任何退出路径都要注销，否则这个会话再也提交不了。
pub(crate) struct TurnGuard {
    turns: ActiveTurns,
    session_id: String,
    queue: Arc<SessionInputQueue>,
}

impl TurnGuard {
    /// 取走还没送达的引导输入。
    fn take_guides(&self) -> Vec<String> {
        self.queue.take_detached_guides()
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        lock_turns(&self.turns).remove(&self.session_id);
    }
}

/// 这一轮用的输入队列。
async fn turn_queue(session: &Arc<Mutex<Session>>, session_id: &str) -> Arc<SessionInputQueue> {
    let attached = session.lock().await.runtime.input_queue.clone();
    attached.unwrap_or_else(|| Arc::new(SessionInputQueue::detached(session_id)))
}

/// 让 turn 失败的错误：事件与返回值共用。
#[derive(Debug)]
struct TurnFailure {
    message: String,
    code: String,
    retryable: bool,
    /// 模型请求失败的分类细节；别的失败没有。
    reason: Option<&'static str>,
    status_code: Option<u16>,
    retry_after_ms: Option<u64>,
}

impl TurnFailure {
    fn new(message: impl Into<String>, code: &str, retryable: bool) -> Self {
        Self {
            message: message.into(),
            code: code.to_string(),
            retryable,
            reason: None,
            status_code: None,
            retry_after_ms: None,
        }
    }

    fn from_provider(error: &ProviderError) -> Self {
        let details = error.details();
        Self {
            reason: Some(details.reason.as_str()),
            status_code: details.status_code,
            retry_after_ms: details.retry_after_ms,
            ..Self::new(
                error.to_string(),
                details.code,
                details.kind == FailureKind::Transient,
            )
        }
    }

    /// 模型以超窗结束（没有报错）。
    fn context_finish() -> Self {
        Self {
            reason: Some(FailureReason::ContextExceeded.as_str()),
            ..Self::new(CONTEXT_FINISH_ERROR, "context_exceeded", false)
        }
    }
}

/// 一轮内不变的上下文。
struct TurnCx<'a> {
    session: &'a Arc<Mutex<Session>>,
    session_id: &'a str,
    tx: &'a mpsc::Sender<AgentEvent>,
    cancel: &'a CancellationToken,
    tool_ctx: ToolContext,
    /// 只读上下文（如 `#会话id` 引用），只进本轮 system，不写入会话。
    turn_context: Option<&'a str>,
    /// 手动压缩不是 turn，为 None。
    queue: Arc<SessionInputQueue>,
}

#[derive(Debug, Clone, Copy)]
struct CompactTracking {
    rapid_refills: u32,
    tool_turns: u32,
}

/// 一轮内随循环变化的状态。
struct LoopState {
    steps: u32,
    /// 本次请求带新输入，要收集提醒。流恢复等重发同一份输入时不收集。
    new_input: bool,
    /// 上一步撞了输出上限，本次请求附带续写提示（不进历史）。
    continuing: bool,
    continuations: u32,
    recoveries: u32,
    empty_retries: u32,
    reactive_compacted: bool,
    strip_thinking: bool,
    compact_tracking: Option<CompactTracking>,
    /// 续写时分段到达的最终答复。
    final_text: String,
    usage: Option<Usage>,
    /// 本轮累计工具调用数（异常守卫与用量记录）。
    tool_calls: u32,
    tool_errors: u64,
    anomaly: AnomalyState,
    /// 用户这一轮的原文（上限收口文案按它选语言）。
    input_text: String,
    /// 定时任务创建上限已命中：工具关闭，这一轮只剩一次文本回复。
    create_limit_reached: bool,
}

impl Default for LoopState {
    fn default() -> Self {
        Self {
            steps: 0,
            new_input: true,
            continuing: false,
            continuations: 0,
            recoveries: 0,
            empty_retries: 0,
            reactive_compacted: false,
            strip_thinking: false,
            compact_tracking: None,
            final_text: String::new(),
            usage: None,
            tool_calls: 0,
            tool_errors: 0,
            anomaly: AnomalyState::default(),
            input_text: String::new(),
            create_limit_reached: false,
        }
    }
}

impl LoopState {
    fn add_usage(&mut self, usage: &Usage) {
        self.usage
            .get_or_insert_with(Usage::default)
            .accumulate(usage);
    }

    fn count_tool_results(&mut self, results: &[ContentBlock]) {
        for result in results {
            if let ContentBlock::ToolResult { is_error, .. } = result {
                self.tool_calls += 1;
                self.tool_errors += u64::from(*is_error);
            }
        }
    }
}

fn stop_reason_name(stop: Option<StopReason>) -> &'static str {
    match stop {
        None | Some(StopReason::EndTurn) => "end_turn",
        Some(StopReason::ToolUse) => "tool_use",
        Some(StopReason::MaxTokens) => "max_tokens",
        Some(StopReason::ContentFilter) => "content_filter",
        Some(StopReason::ContextWindowExceeded) => "context_window_exceeded",
    }
}

/// 本步的输出上限：不超过模型基线，也不超过窗口剩余；窗口已满时交给 provider 报错。
fn step_max_tokens(baseline: u32, context_window: u64, estimated: u64) -> u32 {
    let remaining = context_window as i64 - estimated as i64 - STEP_OUTPUT_SAFETY_TOKENS;
    if remaining <= 0 {
        return baseline;
    }
    baseline.min(remaining.min(i64::from(u32::MAX)) as u32)
}

pub struct AgentHandle {
    client: Arc<dyn ModelClient>,
    tools: Vec<Arc<dyn nocode_tools::Tool>>,
    tool_ctx: Arc<ToolContext>,
    gate: Arc<dyn PermissionGate>,
    config: AgentConfig,
    /// 在飞 turn，按会话 id。一个 handle 可同时服务多个会话。
    turns: ActiveTurns,
}

impl AgentHandle {
    pub fn new(
        client: Arc<dyn ModelClient>,
        tools: Vec<Arc<dyn nocode_tools::Tool>>,
        tool_ctx: Arc<ToolContext>,
        gate: Arc<dyn PermissionGate>,
        config: AgentConfig,
    ) -> Self {
        Self {
            client,
            tools,
            tool_ctx,
            gate,
            config,
            turns: Arc::default(),
        }
    }

    /// 打断这个 handle 上所有在飞的 turn。
    pub fn interrupt(&self) {
        for turn in lock_turns(&self.turns).values() {
            turn.cancel.cancel();
        }
    }

    /// 打断指定会话的在飞 turn。
    pub fn interrupt_session(&self, session_id: &str) {
        if let Some(turn) = lock_turns(&self.turns).get(session_id) {
            turn.cancel.cancel();
        }
    }

    pub fn has_active_turn(&self, session_id: &str) -> bool {
        lock_turns(&self.turns).contains_key(session_id)
    }

    /// 给在飞 turn 排一条引导输入：下一个工具批次或文本回复之后送达，同一轮继续。
    /// 没有在飞 turn 时返回 false，调用方应作为新一轮提交。
    #[cfg(test)]
    pub fn enqueue_guide(&self, session_id: &str, text: impl Into<String>) -> bool {
        let Some(queue) = lock_turns(&self.turns)
            .get(session_id)
            .map(|turn| turn.queue.clone())
        else {
            return false;
        };
        queue
            .enqueue(&text.into(), crate::input_queue::InputDelivery::Guide, None)
            .is_ok()
    }

    pub fn tool_context(&self) -> Arc<ToolContext> {
        self.tool_ctx.clone()
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    pub(crate) fn model_client(&self) -> Arc<dyn ModelClient> {
        self.client.clone()
    }

    pub(crate) fn tool_set(&self) -> &[Arc<dyn nocode_tools::Tool>] {
        &self.tools
    }

    /// 提交一轮用户输入。事件经 `tx` 下发；返回即 turn 结束。
    pub async fn submit(
        &self,
        session: Arc<Mutex<Session>>,
        text: &str,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<(), String> {
        self.submit_with_usage(session, text, tx).await.map(|_| ())
    }

    /// 同 [`Self::submit`]，但把 stop_reason 与累计 usage 一并带回（协议层透传用）。
    pub async fn submit_with_usage(
        &self,
        session: Arc<Mutex<Session>>,
        text: &str,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<TurnOutput, String> {
        self.submit_inner(
            session,
            vec![UserInput::text(text).into_message()],
            None,
            None,
            None,
            tx,
        )
        .await
    }

    /// 同 [`Self::submit_with_usage`]，但为本轮附加只读上下文（如 `#会话id` 引用的
    /// 历史对话摘要）。上下文仅进入模型系统提示，不写入会话记录。
    pub async fn submit_with_usage_and_context(
        &self,
        session: Arc<Mutex<Session>>,
        text: &str,
        context: Option<String>,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<TurnOutput, String> {
        self.submit_inner(
            session,
            vec![UserInput::text(text).into_message()],
            context,
            None,
            None,
            tx,
        )
        .await
    }

    /// 完整入口：可带图片与只读上下文。
    pub async fn submit_input(
        &self,
        session: Arc<Mutex<Session>>,
        input: UserInput,
        context: Option<String>,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<TurnOutput, String> {
        self.submit_inner(session, vec![input.into_message()], context, None, None, tx)
            .await
    }

    /// 带附件的入口：附件解析成内容块或隐藏提醒后再开始本轮。
    pub async fn submit_with_attachments(
        &self,
        session: Arc<Mutex<Session>>,
        text: &str,
        attachments: Vec<nocode_protocol::TurnAttachment>,
        context: Option<String>,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<TurnOutput, String> {
        let session_id = session.lock().await.id.clone();
        let messages = self
            .attachment_messages(&session_id, text, attachments)
            .await?;
        self.submit_inner(session, messages, context, None, None, tx)
            .await
    }

    /// 队列提升的一轮：用户消息写入历史后，账本上这条输入转 promoted。
    pub async fn submit_promoted(
        &self,
        session: Arc<Mutex<Session>>,
        text: &str,
        attachments: Vec<nocode_protocol::TurnAttachment>,
        context: Option<String>,
        session_input_id: &str,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<TurnOutput, String> {
        let session_id = session.lock().await.id.clone();
        let messages = self
            .attachment_messages(&session_id, text, attachments)
            .await?;
        self.submit_inner(session, messages, context, None, Some(session_input_id), tx)
            .await
    }

    /// 用户输入的消息：正文、附件，以及页面上 widget 的当前状态（开轮时取快照）。
    async fn attachment_messages(
        &self,
        session_id: &str,
        text: &str,
        attachments: Vec<nocode_protocol::TurnAttachment>,
    ) -> Result<Vec<Message>, String> {
        let text = text.to_string();
        let cwd = self.tool_ctx.cwd();
        let gen_ui = self.gen_ui_state_source(session_id);
        tokio::task::spawn_blocking(move || {
            let mut messages = attachments::build_user_messages(&text, &attachments, &cwd);
            if let Some((data_dir, session_id)) = gen_ui {
                messages.extend(crate::gen_ui::state_reminder(&data_dir, &session_id));
            }
            messages
        })
        .await
        .map_err(|e| format!("attachment task failed: {e}"))
    }

    /// 交互视图状态从哪读：只有顶层会话、配了数据根时才带。
    pub(crate) fn gen_ui_state_source(&self, session_id: &str) -> Option<(PathBuf, String)> {
        if self.tool_ctx.subagent_scope {
            return None;
        }
        let data_dir = self.config.context.as_ref()?.gen_ui_data_dir.clone()?;
        Some((data_dir, session_id.to_string()))
    }

    /// 子 agent 用：父轮被打断时本轮随之取消。
    pub async fn submit_child(
        &self,
        session: Arc<Mutex<Session>>,
        text: &str,
        parent_cancel: &CancellationToken,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<TurnOutput, String> {
        let messages = vec![UserInput::text(text).into_message()];
        let cancel = Some(parent_cancel.child_token());
        self.submit_inner(session, messages, None, cancel, None, tx)
            .await
    }

    /// 后台任务通知与子 agent 回信开的一轮：相邻通知并成一条，回信各一条；
    /// 首个请求不收集输入附件。
    pub async fn submit_task_notifications(
        &self,
        session: Arc<Mutex<Session>>,
        notifications: Vec<nocode_tools::TaskNotification>,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<TurnOutput, String> {
        let messages = crate::incoming::notification_turn_messages(&notifications);
        self.submit_inner(session, messages, None, None, None, tx)
            .await
    }

    /// 手动压缩，独立于 turn；打断方式相同。
    pub async fn compact(
        &self,
        session: Arc<Mutex<Session>>,
        instructions: Option<&str>,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<CompactOutcome, String> {
        let session_id = session.lock().await.id.clone();
        let cancel = CancellationToken::new();
        let queue = turn_queue(&session, &session_id).await;
        let Some(guard) = self.begin_turn(&session_id, cancel.clone(), queue.clone()) else {
            return Err(busy_error(&session_id));
        };
        let cx = TurnCx {
            session: &session,
            session_id: &session_id,
            tx: &tx,
            cancel: &cancel,
            tool_ctx: self
                .tool_ctx
                .for_turn(cancel.clone(), Some(session_id.clone())),
            turn_context: None,
            queue,
        };
        let outcome = self
            .run_compaction(&cx, CompactTrigger::Manual, instructions, None)
            .await;
        drop(guard);
        Ok(outcome)
    }

    pub(crate) fn begin_turn(
        &self,
        session_id: &str,
        cancel: CancellationToken,
        queue: Arc<SessionInputQueue>,
    ) -> Option<TurnGuard> {
        let mut turns = lock_turns(&self.turns);
        if turns.contains_key(session_id) {
            return None;
        }
        turns.insert(
            session_id.to_string(),
            ActiveTurn {
                cancel,
                #[cfg(test)]
                queue: queue.clone(),
            },
        );
        Some(TurnGuard {
            turns: self.turns.clone(),
            session_id: session_id.to_string(),
            queue,
        })
    }

    pub(crate) async fn submit_inner(
        &self,
        session: Arc<Mutex<Session>>,
        input: Vec<Message>,
        turn_context: Option<String>,
        cancel: Option<CancellationToken>,
        session_input_id: Option<&str>,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<TurnOutput, String> {
        let session_id = session.lock().await.id.clone();
        let cancel = cancel.unwrap_or_default();
        let queue = turn_queue(&session, &session_id).await;
        let Some(guard) = self.begin_turn(&session_id, cancel.clone(), queue) else {
            let error = busy_error(&session_id);
            let _ = tx
                .send(AgentEvent::TurnFailed {
                    turn_id: uuid::Uuid::new_v4().to_string(),
                    error: error.clone(),
                    code: "agent_busy".into(),
                    retryable: true,
                    reason: None,
                    status_code: None,
                    retry_after_ms: None,
                })
                .await;
            return Err(error);
        };
        let output = self
            .run_turn(
                &session,
                input,
                turn_context.as_deref(),
                session_input_id,
                &cancel,
                &guard,
                &tx,
            )
            .await?;
        self.continue_goal_after_turn(&session, output, &cancel, &guard, &tx)
            .await
    }

    /// 和 turn 互斥但不跑模型的操作（回退、目标命令）用：占住这个会话的 turn 位。
    pub(crate) async fn begin_exclusive(
        &self,
        session: &Arc<Mutex<Session>>,
        cancel: CancellationToken,
    ) -> Option<TurnGuard> {
        let session_id = session.lock().await.id.clone();
        let queue = turn_queue(session, &session_id).await;
        self.begin_turn(&session_id, cancel, queue)
    }

    /// 一轮：写入输入、跑循环、收尾。调用方持有这个会话的 [`TurnGuard`]。
    #[allow(clippy::too_many_arguments)]
    async fn run_turn(
        &self,
        session: &Arc<Mutex<Session>>,
        input: Vec<Message>,
        turn_context: Option<&str>,
        session_input_id: Option<&str>,
        cancel: &CancellationToken,
        guard: &TurnGuard,
        tx: &mpsc::Sender<AgentEvent>,
    ) -> Result<TurnOutput, String> {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let session_id = session.lock().await.id.clone();
        let queue = guard.queue.clone();
        queue.begin_turn(&turn_id, cancel.clone());
        let _ = tx
            .send(AgentEvent::TurnStarted {
                turn_id: turn_id.clone(),
            })
            .await;
        {
            let mut locked = session.lock().await;
            goals::restore_goal_state(&mut locked);
            goals::flush_goal_state_change(&mut locked);
        }
        let goal_run = self.start_goal_run(session, &turn_id, tx).await;

        let cx = TurnCx {
            session,
            session_id: &session_id,
            tx,
            cancel,
            tool_ctx: self
                .tool_ctx
                .for_turn(cancel.clone(), Some(session_id.clone()))
                .with_automation_id(automation_id_of(&input)),
            turn_context,
            queue,
        };
        // 通知开的一轮不是用户输入：首个请求不收集输入附件
        let notification_turn = input.iter().any(|message| {
            message
                .meta
                .source
                .as_deref()
                .is_some_and(crate::incoming::is_new_turn_source)
        });
        let mut state = LoopState {
            input_text: input_text_of(&input),
            new_input: !notification_turn,
            ..Default::default()
        };
        let started = (
            chrono::Utc::now().timestamp_millis(),
            std::time::Instant::now(),
        );
        self.commit_user_input(&cx, input, session_input_id).await;
        let result = self.run_loop(&cx, &mut state).await;
        let pending_guides = guard.take_guides();
        self.finish_goal_run(session, goal_run, &result, state.usage.as_ref(), tx)
            .await;
        self.record_turn_usage(&session_id, &turn_id, started, &state, &result);
        // 读取记录随轮落盘：重启或换模型之后，Edit/Write 仍认得读过的文件
        let tool_ctx = cx.tool_ctx.clone();
        let _ = tokio::task::spawn_blocking(move || tool_ctx.save_read_state()).await;
        match result {
            Ok(stop_reason) => {
                let _ = tx
                    .send(AgentEvent::TurnCompleted {
                        turn_id,
                        stop_reason: stop_reason.clone(),
                    })
                    .await;
                if stop_reason != "interrupted" {
                    self.schedule_memory_extraction(session).await;
                }
                Ok(TurnOutput {
                    stop_reason,
                    usage: state.usage,
                    pending_guides,
                })
            }
            Err(failure) => {
                let _ = tx
                    .send(AgentEvent::TurnFailed {
                        turn_id,
                        error: failure.message.clone(),
                        code: failure.code,
                        retryable: failure.retryable,
                        reason: failure.reason.map(str::to_string),
                        status_code: failure.status_code,
                        retry_after_ms: failure.retry_after_ms,
                    })
                    .await;
                Err(failure.message)
            }
        }
    }

    async fn run_loop(
        &self,
        cx: &TurnCx<'_>,
        state: &mut LoopState,
    ) -> Result<String, TurnFailure> {
        loop {
            if cx.cancel.is_cancelled() {
                self.push_marker(cx, INTERRUPT_MARKER).await;
                return Ok("interrupted".into());
            }
            if state.new_input {
                state.new_input = false;
                // 通知只在带新输入的请求前取出：工具批次之后、引导之后，与输入附件同一时机
                if state.steps > 0 {
                    self.drain_task_notifications(cx, state).await;
                }
                self.collect_reminders(cx, state.steps).await;
            }
            self.auto_compact(cx, state).await?;
            if cx.cancel.is_cancelled() {
                continue;
            }
            if let Some(announcer) = self.announcer(cx) {
                announcements::append_request_announcements(cx.session, &announcer).await;
            }

            let request = self.build_request(cx, state).await?;
            let idle = model_step::stream_idle_timeout(
                self.config.stream_idle_timeout_ms,
                state.recoveries,
            );
            let source = if self.config.subagent {
                "subagent"
            } else {
                "main_turn"
            };
            let meter = self.config.usage_meter(cx.session_id, source);
            let outcome =
                model_step::run(&self.client, request, cx.cancel, cx.tx, idle, true, meter).await;
            state.steps += 1;

            let reply = match outcome {
                StepOutcome::Completed(reply) => reply,
                StepOutcome::Interrupted(partial) => {
                    let (rounds, blocks) = partial.into_committable();
                    self.commit_reply(cx, rounds, blocks, None).await;
                    self.push_marker(cx, INTERRUPT_MARKER).await;
                    return Ok("interrupted".into());
                }
                StepOutcome::Failed {
                    error, mid_stream, ..
                } => {
                    // 收口请求失败也要把结论告诉用户：有的 provider 不接受历史带工具调用却不带 tools
                    if state.create_limit_reached {
                        tracing::warn!("create limit reply failed: {error}");
                        return Ok(self.finish_create_limit_turn(cx, state, None).await);
                    }
                    // 流恢复时未提交的输出作废：工具只在流完整结束后才执行，无需善后
                    self.recover(cx, state, &error, mid_stream).await?;
                    continue;
                }
            };
            if state.create_limit_reached {
                return Ok(self.finish_create_limit_turn(cx, state, Some(reply)).await);
            }

            let stop = reply.stop;
            if reply.is_empty() {
                if stop == Some(StopReason::ContentFilter) {
                    return Err(TurnFailure::new(
                        CONTENT_FILTERED_ERROR,
                        "content_filtered",
                        false,
                    ));
                }
                if state.empty_retries < MAX_EMPTY_COMPLETION_RETRIES {
                    state.empty_retries += 1;
                    self.backoff(cx, state.empty_retries).await;
                    continue;
                }
                return Err(TurnFailure::new(
                    EMPTY_COMPLETION_ERROR,
                    "empty_completion",
                    true,
                ));
            }
            if let Some(usage) = &reply.usage {
                state.add_usage(usage);
            }
            if stop == Some(StopReason::ContextWindowExceeded) {
                self.reactive_compact(cx, state, TurnFailure::context_finish())
                    .await?;
                continue;
            }
            state.empty_retries = 0;
            state.recoveries = 0;

            if reply.calls.is_empty() {
                if let Some(result) = self.finish_text_step(cx, state, reply).await? {
                    return Ok(result);
                }
                continue;
            }
            if let Some(stop_reason) = self.run_tool_step(cx, state, reply).await {
                return Ok(stop_reason);
            }
        }
    }

    /// 没有工具调用的一步。`Some` 表示本轮结束，`None` 表示继续下一次请求。
    async fn finish_text_step(
        &self,
        cx: &TurnCx<'_>,
        state: &mut LoopState,
        reply: ModelReply,
    ) -> Result<Option<String>, TurnFailure> {
        let stop = reply.stop;
        state.final_text.push_str(&reply.text());
        let (usage, anchor) = (reply.usage, reply.context_anchor());
        self.commit_reply(cx, reply.provider_rounds, reply.blocks, anchor)
            .await;
        self.report_usage(cx, usage).await;

        if stop == Some(StopReason::MaxTokens) {
            if state.continuations >= MAX_OUTPUT_TOKEN_CONTINUATIONS {
                return Err(TurnFailure::new(
                    OUTPUT_TOKEN_LIMIT_ERROR,
                    "output_token_limit",
                    false,
                ));
            }
            state.continuations += 1;
            state.continuing = true;
            return Ok(None);
        }
        state.continuing = false;
        state.continuations = 0;
        if self.drain_guides(cx, state).await {
            state.final_text.clear();
            state.new_input = true;
            state.reactive_compacted = false;
            return Ok(None);
        }
        let text = std::mem::take(&mut state.final_text);
        let _ = cx.tx.send(AgentEvent::MessageCompleted { text }).await;
        Ok(Some(stop_reason_name(stop).to_string()))
    }

    /// 定时任务创建上限命中后的收口：这次回复就是本轮终点。不续写，也不跑引导，否则关了
    /// 工具的一轮又被拉长成恢复循环。回复为空、幻觉出工具调用或请求失败时用本地文案。
    async fn finish_create_limit_turn(
        &self,
        cx: &TurnCx<'_>,
        state: &mut LoopState,
        reply: Option<ModelReply>,
    ) -> String {
        let usage = reply.as_ref().and_then(|reply| reply.usage);
        if let Some(usage) = &usage {
            state.add_usage(usage);
        }
        let usable =
            reply.filter(|reply| reply.calls.is_empty() && !reply.text().trim().is_empty());
        let (text, blocks) = match usable {
            Some(reply) => (reply.text(), reply.blocks),
            None => {
                let text = create_limit_fallback(&state.input_text).to_string();
                let _ = cx.tx.send(AgentEvent::TextDelta(text.clone())).await;
                (text.clone(), vec![ContentBlock::Text { text }])
            }
        };
        self.commit_reply(cx, Vec::new(), blocks, usage).await;
        self.report_usage(cx, usage).await;
        let _ = cx.tx.send(AgentEvent::MessageCompleted { text }).await;
        stop_reason_name(None).to_string()
    }

    /// 有工具调用的一步。返回 `Some` 表示被打断，本轮结束。
    async fn run_tool_step(
        &self,
        cx: &TurnCx<'_>,
        state: &mut LoopState,
        reply: ModelReply,
    ) -> Option<String> {
        state.continuing = false;
        state.continuations = 0;
        state.final_text.clear();
        let (usage, anchor) = (reply.usage, reply.context_anchor());
        self.commit_reply(cx, reply.provider_rounds, reply.blocks, anchor)
            .await;
        self.report_usage(cx, usage).await;

        let calls = reply.calls;
        let files = FileCapture::before(&calls, &cx.tool_ctx.cwd());
        let meter = self
            .config
            .usage
            .clone()
            .map(|store| usage_store::meter_tool_events(store, cx.session_id, cx.tx.clone()));
        let batch = tool_batch::run_batch(
            &self.tools,
            &self.gate,
            &cx.tool_ctx,
            meter.as_ref().map_or(cx.tx, |(tx, _)| tx),
            cx.cancel,
            self.config.max_tool_concurrency,
            calls.clone(),
        )
        .await;
        if let Some((tx, task)) = meter {
            drop(tx);
            let _ = task.await;
        }
        state.count_tool_results(&batch.results);
        {
            let results = if cx.queue.is_preempting() {
                tool_batch::preempted_tool_results(batch.results)
            } else {
                batch.results
            };
            let mut session = cx.session.lock().await;
            files.commit(&session, &results);
            let mut message = Message::tool_results(results);
            if !batch.file_diffs.is_empty() {
                message = message.with_data(crate::file_diff::message_data(batch.file_diffs));
            }
            session.push(message);
        }
        if batch.interrupted {
            self.push_marker(cx, INTERRUPT_TOOL_MARKER).await;
            return Some("interrupted".into());
        }
        if batch.stop_turn {
            state.create_limit_reached = true;
            return None;
        }
        self.warn_anomalies(cx, state, &calls).await;
        if let Some(tracking) = &mut state.compact_tracking {
            tracking.tool_turns += 1;
        }
        state.reactive_compacted = false;
        state.new_input = true;
        self.drain_guides(cx, state).await;
        None
    }

    /// 异常提醒排在这批工具结果之后、引导之前。
    async fn warn_anomalies(&self, cx: &TurnCx<'_>, state: &mut LoopState, calls: &[PendingCall]) {
        // 子 agent 不继承用户配置的守卫参数，按默认值运行
        let guard = if self.config.subagent {
            ModelAnomalyGuardConfig::default()
        } else {
            self.config.model_anomaly_guard
        };
        let warnings = state.anomaly.check(&guard, state.tool_calls, calls);
        if warnings.is_empty() {
            return;
        }
        let mut session = cx.session.lock().await;
        for body in &warnings {
            session.push(reminders::reminder_message(
                reminders::SOURCE_MODEL_ANOMALY,
                body,
            ));
        }
    }

    /// 处理一次失败的模型请求：`Ok` 表示可以重发。
    async fn recover(
        &self,
        cx: &TurnCx<'_>,
        state: &mut LoopState,
        error: &ProviderError,
        mid_stream: bool,
    ) -> Result<(), TurnFailure> {
        match error.kind() {
            FailureKind::ContextExceeded => {
                self.reactive_compact(cx, state, TurnFailure::from_provider(error))
                    .await
            }
            // 连接阶段的瞬时失败 provider 已经退避重试过，这里不再放大
            FailureKind::Transient
                if mid_stream && state.recoveries < STREAM_RECOVERY_MAX_RETRIES =>
            {
                state.recoveries += 1;
                let _ = cx
                    .tx
                    .send(AgentEvent::StreamRecovery {
                        attempt: state.recoveries,
                        max_retries: STREAM_RECOVERY_MAX_RETRIES,
                        error: error.to_string(),
                    })
                    .await;
                self.backoff(cx, state.recoveries).await;
                Ok(())
            }
            FailureKind::Fatal
                if !state.strip_thinking && error.is_thinking_signature_rejection() =>
            {
                state.strip_thinking = true;
                Ok(())
            }
            _ => Err(TurnFailure::from_provider(error)),
        }
    }

    /// 上下文超限：每个模型步骤只压缩一次，再超限就是真的放不下了。压缩不成就以 `failure` 结束。
    async fn reactive_compact(
        &self,
        cx: &TurnCx<'_>,
        state: &mut LoopState,
        failure: TurnFailure,
    ) -> Result<(), TurnFailure> {
        if state.reactive_compacted {
            return Err(failure);
        }
        state.reactive_compacted = true;
        match self
            .run_compaction(cx, CompactTrigger::Reactive, None, Some(&failure.message))
            .await
        {
            CompactOutcome::Compacted { .. } | CompactOutcome::Interrupted => Ok(()),
            CompactOutcome::Skipped | CompactOutcome::Failed(_) => Err(failure),
        }
    }

    async fn backoff(&self, cx: &TurnCx<'_>, attempt: u32) {
        let delay =
            self.config
                .retry
                .delay_ms(attempt, None, nocode_providers::retry::jitter_random());
        tokio::select! {
            biased;
            _ = cx.cancel.cancelled() => {}
            _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
        }
    }

    /// 停止的轮次给模型留中断标记；被 startNow 抢占是为了交付下一条输入，不留。
    async fn push_marker(&self, cx: &TurnCx<'_>, text: &str) {
        if cx.queue.is_preempting() {
            return;
        }
        cx.session
            .lock()
            .await
            .push(Message::user_text(text).with_source(message_source::INTERRUPT));
    }

    /// 写入本轮输入。账本上有这条时写入后转 promoted：JSONL 与 SQLite 做不到同事务，
    /// 先写历史，崩溃时最多留一条 admitted，不会丢消息。
    async fn commit_user_input(
        &self,
        cx: &TurnCx<'_>,
        input: Vec<Message>,
        input_id: Option<&str>,
    ) {
        let prompt_id = {
            let mut locked = cx.session.lock().await;
            let title_seed = crate::session_title::first_turn_text(&locked, &input);
            if let Some(reminder) = crate::session_refs::referenced_session_reminder(&input) {
                locked.push(reminder);
            }
            let mut prompt_id = None;
            for message in input {
                let is_prompt = crate::rewind::is_rewindable_prompt(&message);
                locked.push(message);
                if is_prompt {
                    prompt_id = locked.head().map(str::to_string);
                }
            }
            if let Some(seed) = title_seed {
                self.start_session_title(cx.session, &mut locked, seed);
            }
            prompt_id
        };
        if let (Some(input_id), Some(message_id)) = (input_id, prompt_id) {
            cx.queue.mark_promoted(input_id, &message_id);
        }
    }

    /// 写入一次回复：服务端已执行完的工具轮在前，最后是 assistant 消息（纯空白文本不进历史：
    /// 发回去 API 会拒绝）。带工具轮时这次回复的每条 assistant 共用一个 `reply_id`，压缩时算一组。
    async fn commit_reply(
        &self,
        cx: &TurnCx<'_>,
        rounds: Vec<ProviderToolRound>,
        blocks: Vec<ContentBlock>,
        usage: Option<Usage>,
    ) {
        let blocks: Vec<ContentBlock> = blocks
            .into_iter()
            .filter(|b| !matches!(b, ContentBlock::Text { text } if text.trim().is_empty()))
            .collect();
        let reply_id = (!rounds.is_empty()).then(|| uuid::Uuid::new_v4().to_string());
        let mut session = cx.session.lock().await;
        for round in rounds {
            let [mut assistant, results] = round.into_messages();
            assistant.meta.model = Some(self.config.model.clone());
            assistant.meta.reply_id = reply_id.clone();
            session.push(assistant);
            session.push(results);
        }
        if blocks.is_empty() {
            return;
        }
        let mut message = Message::new(Role::Assistant, blocks);
        message.meta.model = Some(self.config.model.clone());
        message.meta.usage = usage;
        message.meta.reply_id = reply_id;
        session.push(message);
    }

    async fn report_usage(&self, cx: &TurnCx<'_>, usage: Option<Usage>) {
        let Some(usage) = usage else {
            return;
        };
        let (context_tokens, breakdown) = {
            let mut session = cx.session.lock().await;
            let context_tokens = compact::context_tokens(&session.messages);
            let breakdown = if self.config.subagent {
                Vec::new()
            } else {
                let breakdown = self.context_usage_of(&session).breakdown();
                session.record_context_usage(context_tokens, breakdown.clone());
                breakdown
            };
            (context_tokens, breakdown)
        };
        let _ = cx
            .tx
            .send(AgentEvent::UsageUpdated {
                usage,
                context_tokens,
                context_window: self.config.compact.context_window,
                breakdown,
            })
            .await;
    }

    fn context_usage_of(&self, session: &Session) -> ContextUsageSnapshot {
        let system = session
            .runtime
            .system_blocks
            .as_ref()
            .map_or(&[][..], |(_, blocks)| blocks);
        let tools = tool_definitions(&self.tools);
        crate::context_usage::build_context_usage(
            &self.config.model,
            system,
            &tools,
            &session.messages,
        )
    }

    /// 当前会话的上下文占用。首次请求之前 system 还没冻结，这部分不计入。
    pub async fn context_usage(&self, session: &Arc<Mutex<Session>>) -> ContextUsageSnapshot {
        self.context_usage_of(&*session.lock().await)
    }

    fn record_turn_usage(
        &self,
        session_id: &str,
        turn_id: &str,
        started: (i64, std::time::Instant),
        state: &LoopState,
        result: &Result<String, TurnFailure>,
    ) {
        let Some(store) = &self.config.usage else {
            return;
        };
        let (status, failure) = match result {
            Ok(stop_reason) if stop_reason == "interrupted" => ("cancelled", None),
            Ok(_) => ("completed", None),
            Err(failure) => ("error", Some(failure)),
        };
        store.record_turn(TurnUsageRecord {
            session_id: session_id.to_string(),
            turn_id: turn_id.to_string(),
            status: status.to_string(),
            started_at: started.0,
            duration_ms: started.1.elapsed().as_millis() as u64,
            model_request_count: u64::from(state.steps),
            tool_call_count: u64::from(state.tool_calls),
            tool_error_count: state.tool_errors,
            tokens: state
                .usage
                .as_ref()
                .map(TokenCounts::from)
                .unwrap_or_default(),
            retryable: failure.is_some_and(|f| f.retryable),
            error_code: failure.map(|f| f.code.to_string()),
        });
    }

    /// 公告上下文；没有配置时不发公告。
    fn announcer<'a>(&'a self, cx: &TurnCx<'_>) -> Option<Announcer<'a>> {
        let config = self.config.context.as_deref()?;
        Some(Announcer {
            config,
            model: &self.config.model,
            workspace: self.workspace(),
            cwd: cx.tool_ctx.cwd(),
            tool_names: self.tools.iter().map(|t| t.name().to_string()).collect(),
            subagent: self.config.subagent,
            tool_state: Some(cx.tool_ctx.session()),
        })
    }

    fn workspace(&self) -> &std::path::Path {
        self.config
            .workspace
            .as_deref()
            .unwrap_or(self.tool_ctx.workspace())
    }

    /// 输入附件，顺序固定：公告 → 计划与待办提醒 → output style。
    async fn collect_reminders(&self, cx: &TurnCx<'_>, steps: u32) {
        let options = reminders::CollectOptions {
            plan_active: self.gate.plan_active(),
            todo_tool: self
                .tools
                .iter()
                .any(|t| reminders::is_todo_write(t.name())),
            silent_turns: !self.config.subagent && steps > 0,
        };
        let announcer = self.announcer(cx);
        let mut session = cx.session.lock().await;
        let session = &mut *session;
        if let Some(announcer) = &announcer {
            for message in announcer.input_announcements(session) {
                session.push(message);
            }
        }
        for message in reminders::collect(&session.messages, &options) {
            session.push(message);
        }
        if let Some(message) = announcer.and_then(|announcer| announcer.output_style_reminder()) {
            session.push(message);
        }
    }

    /// 运行中送达的后台任务通知与子 agent 回信：每条单独写进历史，排在输入附件之前。
    async fn drain_task_notifications(&self, cx: &TurnCx<'_>, state: &mut LoopState) {
        let notifications = cx.tool_ctx.tasks.drain_notifications(Some(cx.session_id));
        if notifications.is_empty() {
            return;
        }
        state.anomaly.reset_streak();
        let mut session = cx.session.lock().await;
        for notification in &notifications {
            session.push(crate::incoming::mid_turn_message(notification));
        }
    }

    /// 子 agent 收到的父 agent 消息（SendMessage）：和引导同一时机写进历史。
    async fn drain_coordinator_messages(&self, cx: &TurnCx<'_>, state: &mut LoopState) -> bool {
        if !self.config.subagent {
            return false;
        }
        let messages = cx.tool_ctx.tasks.take_agent_messages(cx.session_id);
        if messages.is_empty() {
            return false;
        }
        state.anomaly.reset_streak();
        let mut session = cx.session.lock().await;
        for message in messages {
            session.push(
                Message::user_text(message).with_source(crate::incoming::SOURCE_COORDINATOR_STEER),
            );
        }
        true
    }

    /// 把排队的引导写进历史：FIFO，普通队列项留在原位，逐条写入后才算送达。
    /// 子 agent 先收父 agent 的消息。
    async fn drain_guides(&self, cx: &TurnCx<'_>, state: &mut LoopState) -> bool {
        let coordinator = self.drain_coordinator_messages(cx, state).await;
        let guides = cx.queue.take_inline_guides();
        if guides.is_empty() {
            return coordinator;
        }
        state.anomaly.reset_streak();
        for guide in &guides {
            let message = Message::user_text(guide.text.clone()).with_source(message_source::GUIDE);
            self.commit_user_input(cx, vec![message], Some(&guide.id))
                .await;
            let _ = cx
                .tx
                .send(AgentEvent::GuideDelivered {
                    text: guide.text.clone(),
                })
                .await;
        }
        true
    }

    /// 首次请求时冻结 system：每次重建会破坏缓存前缀，还要跑 git 子进程。
    async fn system_blocks(&self, cx: &TurnCx<'_>) -> Vec<SystemBlock> {
        let frozen = cx
            .session
            .lock()
            .await
            .runtime
            .system_blocks
            .as_ref()
            .filter(|(model, _)| *model == self.config.model)
            .map(|(_, blocks)| blocks.clone());
        let mut blocks = match frozen {
            Some(blocks) => blocks,
            None => {
                let mut session = cx.session.lock().await;
                let blocks = self.render_system_blocks(cx, &mut session);
                session.runtime.system_blocks = Some((self.config.model.clone(), blocks.clone()));
                blocks
            }
        };
        if let Some(context) = cx.turn_context {
            blocks.push(SystemBlock {
                text: format!("\n\n{context}"),
                cache: false,
            });
        }
        blocks
    }

    fn render_system_blocks(&self, cx: &TurnCx<'_>, session: &mut Session) -> Vec<SystemBlock> {
        if self.config.subagent {
            return prompt::build_subagent_system_blocks(&self.config.system_extras.join("\n\n"));
        }
        let context = self.config.context.as_deref();
        if let Some(announcer) = self.announcer(cx) {
            announcer.ensure_state(session);
        }
        let names: Vec<String> = self.tools.iter().map(|t| t.name().to_string()).collect();
        prompt::build_system_blocks(&PromptOptions {
            mid_conversation_system: self.config.mid_conversation_system,
            memory_root: context.and_then(|c| c.memory_root.as_deref()),
            tool_names: &names,
            has_skills: session
                .runtime
                .context
                .as_ref()
                .is_some_and(|c| c.has_skills),
            output_style: context.is_some_and(|c| c.active_output_style().is_some()),
            custom_system_prompt: context.and_then(|c| c.custom_system_prompt.as_deref()),
            extras: &self.config.system_extras,
        })
    }

    fn projection(&self, strip_all_thinking: bool) -> ProjectionOptions<'_> {
        ProjectionOptions {
            model: &self.config.model,
            strip_all_thinking,
            mid_conversation_system: self.config.mid_conversation_system,
            fold_reminders: self.config.fold_reminders,
        }
    }

    async fn build_request(
        &self,
        cx: &TurnCx<'_>,
        state: &LoopState,
    ) -> Result<CompletionRequest, TurnFailure> {
        let system_blocks = self.system_blocks(cx).await;
        let (mut messages, estimated) = {
            let session = cx.session.lock().await;
            (
                request_messages::project(
                    &session.messages,
                    &self.projection(state.strip_thinking),
                ),
                compact::context_tokens(&session.messages),
            )
        };
        if state.continuing {
            messages.push(Message::user_text(OUTPUT_TOKEN_CONTINUE_PROMPT));
        }
        media::project_for_model(&mut messages, self.config.input_format.as_ref()).map_err(
            |_| {
                TurnFailure::new(
                    media::MEDIA_BUDGET_CURRENT_ATTACHMENT_TOO_LARGE_ERROR,
                    media::MEDIA_BUDGET_CURRENT_ATTACHMENT_TOO_LARGE_ERROR_CODE,
                    false,
                )
            },
        )?;
        // 缓存标记落在最后一条非 system 消息上
        let cache_breakpoints = messages
            .iter()
            .rposition(|message| message.role != Role::System)
            .into_iter()
            .collect();
        Ok(CompletionRequest {
            model: self.config.model.clone(),
            system_blocks,
            messages,
            // 定时任务数量到上限后这一轮只能用文字收尾
            tools: if state.create_limit_reached {
                Vec::new()
            } else {
                turn_tool_definitions(&self.tools, &cx.tool_ctx)
            },
            strict_tools: strict_tool_names(&self.tools),
            max_tokens: step_max_tokens(
                self.config.max_tokens,
                self.config.compact.context_window,
                estimated,
            ),
            // 会话稳定归因（OpenCode Go 的 x-opencode-session）
            session_id: Some(cx.session_id.to_string()),
            cache_breakpoints,
            option_maps: self.config.option_maps.clone(),
            reasoning_level: self.config.reasoning_level.clone(),
            ..Default::default()
        })
    }

    /// 每次请求前判定。压缩失败不结束 turn，由熔断计数兜底。
    async fn auto_compact(
        &self,
        cx: &TurnCx<'_>,
        state: &mut LoopState,
    ) -> Result<(), TurnFailure> {
        let needed = {
            let session = cx.session.lock().await;
            compact::should_auto_compact(
                &session.messages,
                &self.config.compact,
                session.runtime.compact_failures,
                Some(compact::context_tokens(&session.messages)),
            )
        };
        if !needed {
            return Ok(());
        }
        let rapid_refills = match state.compact_tracking {
            Some(tracking) if tracking.tool_turns < RAPID_REFILL_TOOL_TURN_THRESHOLD => {
                tracking.rapid_refills + 1
            }
            _ => 0,
        };
        if rapid_refills >= MAX_CONSECUTIVE_RAPID_REFILLS {
            return Err(TurnFailure::new(
                format!(
                    "Autocompact stopped because the context refilled within fewer than {RAPID_REFILL_TOOL_TURN_THRESHOLD} tool turns after compaction {MAX_CONSECUTIVE_RAPID_REFILLS} times in a row. A file or tool output may be too large. Read it in smaller chunks, or start a new session."
                ),
                "compact_rapid_refill_breaker",
                false,
            ));
        }
        match self
            .run_compaction(cx, CompactTrigger::Auto, None, None)
            .await
        {
            CompactOutcome::Compacted { .. } => {
                state.compact_tracking = Some(CompactTracking {
                    rapid_refills,
                    tool_turns: 0,
                });
            }
            CompactOutcome::Failed(message) => {
                cx.session.lock().await.runtime.compact_failures += 1;
                let _ = cx
                    .tx
                    .send(AgentEvent::Warning {
                        message: format!("Automatic compaction failed: {message}"),
                    })
                    .await;
            }
            CompactOutcome::Skipped | CompactOutcome::Interrupted => {}
        }
        Ok(())
    }

    /// 一次压缩操作：请求失败时会话不变，成功时一条边界记录原子提交。自动压缩失败了整体重来，
    /// 最多 [`AUTO_COMPACT_MAX_ATTEMPTS`] 次，界面上是同一个标记（原版 `compactActiveConversation`）。
    /// `cause` 是反应式压缩时主请求的报错，用来一开始就留够最近的组。
    async fn run_compaction(
        &self,
        cx: &TurnCx<'_>,
        trigger: CompactTrigger,
        instructions: Option<&str>,
        cause: Option<&str>,
    ) -> CompactOutcome {
        let id = uuid::Uuid::new_v4().to_string();
        let max_attempts = if trigger == CompactTrigger::Auto {
            AUTO_COMPACT_MAX_ATTEMPTS
        } else {
            1
        };
        // 只试一次的不报次数，和原版一样
        let counted = |attempt: u32| (max_attempts > 1).then_some((attempt, max_attempts));
        let (messages, tokens_before, transcript) = {
            let session = cx.session.lock().await;
            (
                session.messages.clone(),
                compact::context_tokens(&session.messages),
                session.transcript_path().display().to_string(),
            )
        };
        let initial = compact::select_initial(&messages, trigger != CompactTrigger::Manual, cause);
        compaction_started(cx, &id, trigger, counted(1), None).await;
        let mut attempt = 1;
        let outcome = if !compact::has_enough_messages(&initial.for_summary) {
            CompactOutcome::Skipped
        } else {
            loop {
                let selection = initial.clone();
                match self
                    .summarize_attempt(cx, trigger, instructions, &messages, selection)
                    .await
                {
                    SummaryAttempt::Done { summary, selection } => {
                        break self
                            .commit_compaction(
                                cx,
                                trigger,
                                &messages,
                                &summary,
                                selection,
                                tokens_before,
                                &transcript,
                            )
                            .await;
                    }
                    SummaryAttempt::Interrupted => break CompactOutcome::Interrupted,
                    // 每次都从初始选择重来，不等待（原版同样）
                    SummaryAttempt::Failed {
                        message,
                        retryable: true,
                    } if attempt < max_attempts => {
                        tracing::warn!(attempt, max_attempts, %message, "auto compaction failed; retrying");
                        attempt += 1;
                        compaction_started(cx, &id, trigger, counted(attempt), Some(message)).await;
                    }
                    SummaryAttempt::Failed { message, .. } => {
                        break CompactOutcome::Failed(message)
                    }
                }
            }
        };
        let (status, error, tokens_after) = match &outcome {
            CompactOutcome::Compacted { tokens_after, .. } => ("completed", None, *tokens_after),
            CompactOutcome::Skipped => ("skipped", None, tokens_before),
            CompactOutcome::Interrupted => ("interrupted", None, tokens_before),
            CompactOutcome::Failed(message) => ("failed", Some(message.clone()), tokens_before),
        };
        let counted = counted(attempt);
        let _ = cx
            .tx
            .send(AgentEvent::CompactionFinished {
                id,
                trigger: trigger.as_str().to_string(),
                status: status.to_string(),
                tokens_before,
                tokens_after,
                error,
                attempt: counted.map(|(attempt, _)| attempt),
                max_attempts: counted.map(|(_, max)| max),
            })
            .await;
        outcome
    }

    /// 一次摘要尝试，从 `selection` 开始。超限时自动和反应式把更多最近的组移进保留尾，手动截掉
    /// 最旧的组；媒体超限先去掉媒体再试；流失败每个请求最多改走一次非流式。
    async fn summarize_attempt(
        &self,
        cx: &TurnCx<'_>,
        trigger: CompactTrigger,
        instructions: Option<&str>,
        messages: &[Message],
        mut selection: compact::CompactSelection,
    ) -> SummaryAttempt {
        let preserve_recent = trigger != CompactTrigger::Manual;
        let prompt = compact::build_compact_prompt(instructions);
        let system_blocks = self.system_blocks(cx).await;
        let idle = model_step::stream_idle_timeout(self.config.stream_idle_timeout_ms, 0);
        let mut shortened = 0;
        let mut strip_media = false;
        let mut non_stream = false;
        loop {
            let Some(request) = self.summary_request(
                cx,
                &selection.for_summary,
                &prompt,
                &system_blocks,
                strip_media,
            ) else {
                return SummaryAttempt::Failed {
                    message: media::MEDIA_BUDGET_CURRENT_ATTACHMENT_TOO_LARGE_ERROR.into(),
                    retryable: false,
                };
            };
            let meter = self.config.usage_meter(cx.session_id, "compact");
            let outcome = if non_stream {
                model_step::run_generate(&self.client, request, cx.cancel, cx.tx, idle, meter).await
            } else {
                model_step::run(&self.client, request, cx.cancel, cx.tx, idle, false, meter).await
            };
            let too_long = match outcome {
                // 流没有结束事件就断了：摘要可能被截断，不能当完整结果用
                StepOutcome::Completed(reply) if reply.stop.is_none() && !non_stream => {
                    non_stream = true;
                    continue;
                }
                StepOutcome::Completed(reply) => {
                    if !reply.calls.is_empty() {
                        return SummaryAttempt::Failed {
                            message: COMPACT_TOOL_USE_DENIAL_MESSAGE.into(),
                            retryable: false,
                        };
                    }
                    let text = reply.text();
                    // 以超窗结束，或以 length 结束却什么也没写：都是输入太长
                    // （原版 `createCompactContextExceededFinishError`）
                    let overflowed = reply.stop == Some(StopReason::ContextWindowExceeded)
                        || (reply.stop == Some(StopReason::MaxTokens) && text.trim().is_empty());
                    if !overflowed {
                        let summary = compact::format_compact_summary(&text);
                        if summary.is_empty() {
                            return SummaryAttempt::Failed {
                                message: EMPTY_SUMMARY_ERROR.into(),
                                retryable: true,
                            };
                        }
                        return SummaryAttempt::Done { summary, selection };
                    }
                    CONTEXT_FINISH_ERROR.to_string()
                }
                StepOutcome::Interrupted(_) => return SummaryAttempt::Interrupted,
                StepOutcome::Failed { error, .. } => {
                    if media::is_media_too_large_error(&error) && !strip_media {
                        strip_media = true;
                        continue;
                    }
                    if !non_stream && compact::stream_failure_allows_fallback(&error) {
                        tracing::warn!(
                            "compact summary stream failed; falling back to non-streaming: {error}"
                        );
                        non_stream = true;
                        continue;
                    }
                    if error.kind() != FailureKind::ContextExceeded {
                        return SummaryAttempt::Failed {
                            message: error.to_string(),
                            retryable: true,
                        };
                    }
                    error.to_string()
                }
            };
            if let Some(next) = compact::reselect_after_prompt_too_long(
                messages,
                preserve_recent,
                &too_long,
                selection.groups_preserved,
            ) {
                selection = next;
            } else if let Some(truncated) = (!preserve_recent)
                .then(|| {
                    compact::truncate_after_prompt_too_long(
                        &selection.for_summary,
                        &too_long,
                        shortened,
                    )
                })
                .flatten()
            {
                selection.for_summary = truncated;
            } else {
                // 已经缩到头了，再重来一遍也一样
                return SummaryAttempt::Failed {
                    message: compact::PROMPT_TOO_LONG_USER_MESSAGE.into(),
                    retryable: false,
                };
            }
            shortened += 1;
            non_stream = false;
        }
    }

    /// 摘要请求：和主循环同一份 system、工具与严格工具，才能命中缓存前缀。摘要本身不写缓存：
    /// 标记前移到最后一条非 system 消息的前一条（原版 `skipCacheWrite`）。媒体超出预算时没有请求。
    fn summary_request(
        &self,
        cx: &TurnCx<'_>,
        for_summary: &[Message],
        prompt: &str,
        system_blocks: &[SystemBlock],
        strip_media: bool,
    ) -> Option<CompletionRequest> {
        let mut messages = request_messages::project(for_summary, &self.projection(false));
        messages.push(Message::user_text(prompt));
        media::project_for_model(&mut messages, self.config.input_format.as_ref()).ok()?;
        if strip_media {
            media::replace_media_for_compact_retry(&mut messages);
        }
        let cache_breakpoints = messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message.role != Role::System)
            .map(|(index, _)| index)
            .rev()
            .nth(1)
            .into_iter()
            .collect();
        Some(CompletionRequest {
            model: self.config.model.clone(),
            system_blocks: system_blocks.to_vec(),
            messages,
            tools: turn_tool_definitions(&self.tools, &cx.tool_ctx),
            strict_tools: strict_tool_names(&self.tools),
            max_tokens: self
                .config
                .max_tokens
                .min(compact::MAX_OUTPUT_TOKENS_FOR_SUMMARY),
            session_id: Some(cx.session_id.to_string()),
            cache_breakpoints,
            option_maps: self.config.option_maps.clone(),
            reasoning_level: self.config.reasoning_level.clone(),
            ..Default::default()
        })
    }

    /// 把摘要写进会话：总结掉的部分换成一条摘要，保留尾原样接在后面，再补回文件与公告。
    #[allow(clippy::too_many_arguments)]
    async fn commit_compaction(
        &self,
        cx: &TurnCx<'_>,
        trigger: CompactTrigger,
        messages: &[Message],
        summary: &str,
        selection: compact::CompactSelection,
        tokens_before: u64,
        transcript: &str,
    ) -> CompactOutcome {
        let automatic = trigger != CompactTrigger::Manual;
        let preserved = selection.preserved;
        let body = compact::build_summary_message(
            summary,
            &SummaryMessageOptions {
                transcript_path: Some(transcript),
                suppress_followup: automatic,
                preserved_messages_kept: !preserved.is_empty(),
            },
        );
        let announcer = self.announcer(cx);
        let cwd = cx.tool_ctx.cwd();
        let post = post_compact::build(&post_compact::PostCompactInput {
            session: cx.session,
            announcer: announcer.as_ref(),
            gate: self.gate.as_ref(),
            pre_compact: messages,
            preserved: &preserved,
            workspace: self.workspace(),
            cwd: &cwd,
        })
        .await;
        if cx.cancel.is_cancelled() {
            return CompactOutcome::Interrupted;
        }
        // 摘要掉的读取结果模型看不到了：读取记录只留补回了全文的文件，
        // 否则再读这些文件只会拿到 "file unchanged" 的占位
        let tool_ctx = cx.tool_ctx.clone();
        let read_files = post.read_files;
        let _ = tokio::task::spawn_blocking(move || tool_ctx.replace_read_state(read_files)).await;
        let mut session = cx.session.lock().await;
        session.apply_compaction(
            trigger.as_str(),
            CompactionParts {
                leading: post.leading,
                summary: Message::user_text(body).with_source(message_source::COMPACT_SUMMARY),
                preserved,
                attachments: post.attachments,
            },
            tokens_before,
        );
        session.runtime.system_blocks = None;
        session.runtime.compact_failures = 0;
        CompactOutcome::Compacted {
            tokens_before,
            tokens_after: compact::context_tokens(&session.messages),
        }
    }
}

/// 一次摘要尝试的结果。
enum SummaryAttempt {
    Done {
        summary: String,
        selection: compact::CompactSelection,
    },
    Interrupted,
    /// `retryable`：自动压缩可以整体重来（模型报错、空摘要）；超限缩到头、媒体超出预算、
    /// 摘要里调了工具重来也一样。
    Failed {
        message: String,
        retryable: bool,
    },
}

/// 压缩开始；`retry_reason` 有值时是同一次操作的重试。只试一次的操作不带次数。
async fn compaction_started(
    cx: &TurnCx<'_>,
    id: &str,
    trigger: CompactTrigger,
    counted: Option<(u32, u32)>,
    retry_reason: Option<String>,
) {
    let _ = cx
        .tx
        .send(AgentEvent::CompactionStarted {
            id: id.to_string(),
            trigger: trigger.as_str().to_string(),
            attempt: counted.map(|(attempt, _)| attempt),
            max_attempts: counted.map(|(_, max)| max),
            status: retry_reason.is_some().then(|| "retrying".to_string()),
            reason: retry_reason,
        })
        .await;
}

pub(crate) fn busy_error(session_id: &str) -> String {
    format!("a turn is already running for session {session_id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::{AlwaysAllowGate, PermissionDecision};
    use crate::reminders::SOURCE_SILENT_TURN;
    use async_trait::async_trait;
    use futures::Stream;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::pin::Pin;

    mod goal_turns;

    /// 一次脚本化的模型请求。
    enum Script {
        Events(Vec<StreamEvent>),
        Items(Vec<Result<StreamEvent, ProviderError>>),
        OpenError(ProviderError),
        /// 发完事件后挂起，模拟卡住的连接。
        Hang(Vec<StreamEvent>),
    }

    use nocode_providers::StreamEvent;

    #[derive(Default)]
    struct ScriptedClient {
        script: Mutex<VecDeque<Script>>,
        requests: Mutex<Vec<CompletionRequest>>,
        generates: std::sync::atomic::AtomicUsize,
    }

    impl ScriptedClient {
        fn new(script: Vec<Script>) -> Arc<Self> {
            Arc::new(Self {
                script: Mutex::new(script.into()),
                requests: Mutex::default(),
                generates: Default::default(),
            })
        }

        fn generate_calls(&self) -> usize {
            self.generates.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ModelClient for ScriptedClient {
        async fn generate(
            &self,
            req: &CompletionRequest,
        ) -> Result<
            Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>,
            ProviderError,
        > {
            self.generates
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.stream(req).await
        }

        async fn stream(
            &self,
            req: &CompletionRequest,
        ) -> Result<
            Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>,
            ProviderError,
        > {
            let mut recorded = req.clone();
            recorded.retry_status = None;
            self.requests.lock().await.push(recorded);
            let script = self
                .script
                .lock()
                .await
                .pop_front()
                .expect("script exhausted");
            match script {
                Script::Events(events) => {
                    Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
                }
                Script::Items(items) => Ok(Box::pin(futures::stream::iter(items))),
                Script::OpenError(error) => Err(error),
                Script::Hang(events) => {
                    use futures::StreamExt;
                    Ok(Box::pin(
                        futures::stream::iter(events.into_iter().map(Ok))
                            .chain(futures::stream::pending()),
                    ))
                }
            }
        }
    }

    fn stop(reason: StopReason) -> StreamEvent {
        StreamEvent::MessageStop {
            stop_reason: reason,
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
                ..Usage::default()
            },
        }
    }

    fn text_reply(text: &str) -> Script {
        Script::Events(vec![
            StreamEvent::TextDelta(text.into()),
            stop(StopReason::EndTurn),
        ])
    }

    fn tool_reply(id: &str, name: &str, input: &str) -> Script {
        Script::Events(vec![
            StreamEvent::ToolUseStart {
                id: id.into(),
                name: name.into(),
            },
            StreamEvent::ToolInputDelta {
                id: id.into(),
                json: input.into(),
            },
            stop(StopReason::ToolUse),
        ])
    }

    struct EchoTool;
    #[async_trait]
    impl nocode_tools::Tool for EchoTool {
        fn name(&self) -> &'static str {
            "echo"
        }
        fn description(&self) -> &'static str {
            "echo"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({"type": "object"})
        }
        fn permission(&self) -> nocode_tools::PermissionKind {
            nocode_tools::PermissionKind::ReadOnly
        }
        async fn execute(
            &self,
            input: &serde_json::Value,
            _ctx: &ToolContext,
        ) -> nocode_tools::ToolOutcome {
            nocode_tools::ToolOutcome::ok(format!("echo: {input}"))
        }
    }

    /// 写类工具（plan 模式拒绝文案测试用）。
    struct WriteToolStub;
    #[async_trait]
    impl nocode_tools::Tool for WriteToolStub {
        fn name(&self) -> &'static str {
            "write"
        }
        fn description(&self) -> &'static str {
            "write"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            })
        }
        fn permission(&self) -> nocode_tools::PermissionKind {
            nocode_tools::PermissionKind::Write
        }
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &ToolContext,
        ) -> nocode_tools::ToolOutcome {
            nocode_tools::ToolOutcome::ok("written")
        }
    }

    /// 一直跑到被取消的工具。
    struct HangTool;
    #[async_trait]
    impl nocode_tools::Tool for HangTool {
        fn name(&self) -> &'static str {
            "hang"
        }
        fn description(&self) -> &'static str {
            "hang"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({"type": "object"})
        }
        fn permission(&self) -> nocode_tools::PermissionKind {
            nocode_tools::PermissionKind::Execute
        }
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &ToolContext,
        ) -> nocode_tools::ToolOutcome {
            std::future::pending::<()>().await;
            nocode_tools::ToolOutcome::ok("never")
        }
    }

    fn has_thinking(block: &ContentBlock) -> bool {
        matches!(block, ContentBlock::Thinking { .. })
    }

    fn temp_session() -> Arc<Mutex<Session>> {
        let dir =
            std::env::temp_dir().join(format!("nocode-test-{}", uuid::Uuid::new_v4().simple()));
        let s = Session::create_in(dir, None, "test".into(), "test-model".into());
        Arc::new(Mutex::new(s))
    }

    fn config() -> AgentConfig {
        AgentConfig {
            model: "test-model".into(),
            retry: RetryPolicy {
                base_delay_ms: 0,
                jitter: false,
                ..RetryPolicy::default()
            },
            ..AgentConfig::default()
        }
    }

    fn agent(
        client: Arc<ScriptedClient>,
        tools: Vec<Arc<dyn nocode_tools::Tool>>,
    ) -> Arc<AgentHandle> {
        agent_with(client, tools, Arc::new(AlwaysAllowGate), config())
    }

    fn agent_with(
        client: Arc<ScriptedClient>,
        tools: Vec<Arc<dyn nocode_tools::Tool>>,
        gate: Arc<dyn PermissionGate>,
        config: AgentConfig,
    ) -> Arc<AgentHandle> {
        Arc::new(AgentHandle::new(
            client,
            tools,
            Arc::new(ToolContext::new(std::env::temp_dir())),
            gate,
            config,
        ))
    }

    /// 跑完一轮，收集全部事件。
    async fn run(
        agent: &AgentHandle,
        session: &Arc<Mutex<Session>>,
        text: &str,
    ) -> (Result<TurnOutput, String>, Vec<AgentEvent>) {
        let (tx, mut rx) = mpsc::channel(1024);
        let collector = tokio::spawn(async move {
            let mut events = Vec::new();
            while let Some(ev) = rx.recv().await {
                events.push(ev);
            }
            events
        });
        let result = agent.submit_with_usage(session.clone(), text, tx).await;
        (result, collector.await.unwrap())
    }

    fn failed_code(events: &[AgentEvent]) -> Option<(String, String)> {
        events.iter().find_map(|ev| match ev {
            AgentEvent::TurnFailed { error, code, .. } => Some((error.clone(), code.clone())),
            _ => None,
        })
    }

    #[tokio::test]
    async fn plain_text_turn() {
        let client = ScriptedClient::new(vec![Script::Events(vec![
            StreamEvent::TextDelta("hel".into()),
            StreamEvent::TextDelta("lo".into()),
            stop(StopReason::EndTurn),
        ])]);
        let agent = agent(client, vec![]);
        let session = temp_session();
        let (result, events) = run(&agent, &session, "hi").await;
        result.unwrap();
        let deltas: String = events
            .iter()
            .filter_map(|ev| match ev {
                AgentEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, "hello");
        let s = session.lock().await;
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.messages[1].text(), "hello");
        assert_eq!(s.messages[1].meta.model.as_deref(), Some("test-model"));
        assert!(s.messages[1].meta.usage.is_some());
    }

    #[tokio::test]
    async fn tool_loop_turn() {
        let client = ScriptedClient::new(vec![
            tool_reply("t1", "echo", r#"{"msg":"hi"}"#),
            text_reply("done"),
        ]);
        let agent = agent(client, vec![Arc::new(EchoTool)]);
        let session = temp_session();
        let (result, events) = run(&agent, &session, "run echo").await;
        result.unwrap();

        let mut got_tool_started = false;
        let mut got_tool_output = String::new();
        for ev in events {
            match ev {
                AgentEvent::ToolStarted { name, .. } => {
                    assert_eq!(name, "echo");
                    got_tool_started = true;
                }
                AgentEvent::ToolFinished { output, ok, .. } => {
                    got_tool_output = output;
                    assert!(ok);
                }
                _ => {}
            }
        }
        assert!(got_tool_started);
        assert!(got_tool_output.contains(r#"{"msg":"hi"}"#));

        // 会话应有：user / assistant(tool_use) / user(tool_result) / assistant(final)
        let s = session.lock().await;
        assert_eq!(s.messages.len(), 4);
        assert!(matches!(
            s.messages[2].content[0],
            ContentBlock::ToolResult { .. }
        ));
        assert_eq!(s.messages[3].text(), "done");
    }

    #[tokio::test]
    async fn denied_tool_feeds_error_back() {
        struct DenyGate;
        #[async_trait]
        impl PermissionGate for DenyGate {
            async fn check(
                &self,
                _: &str,
                _: nocode_tools::PermissionKind,
                _: &str,
                _: &serde_json::Value,
            ) -> PermissionDecision {
                PermissionDecision::Deny
            }
        }
        let client = ScriptedClient::new(vec![
            tool_reply("t1", "echo", "{}"),
            text_reply("ok, denied"),
        ]);
        let agent = agent_with(
            client,
            vec![Arc::new(EchoTool)],
            Arc::new(DenyGate),
            config(),
        );
        let session = temp_session();
        run(&agent, &session, "x").await.0.unwrap();
        let s = session.lock().await;
        match &s.messages[2].content[0] {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                assert!(is_error);
                assert!(content.contains("permission denied"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn plan_mode_denies_write_with_notice() {
        use crate::permission::{CollabMode, ModeGate};
        let client = ScriptedClient::new(vec![
            tool_reply("t1", "write", r#"{"path":"a.txt"}"#),
            text_reply("understood"),
        ]);
        let agent = agent_with(
            client,
            vec![Arc::new(WriteToolStub)],
            Arc::new(ModeGate::with_mode(AlwaysAllowGate, CollabMode::Plan)),
            config(),
        );
        let session = temp_session();
        run(&agent, &session, "x").await.0.unwrap();
        let s = session.lock().await;
        let result = s
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .find_map(|b| match b {
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => Some((content, *is_error)),
                _ => None,
            })
            .unwrap();
        assert!(result.1);
        assert!(result.0.contains("plan 模式为只读"), "{}", result.0);
    }

    #[tokio::test]
    async fn plan_reminder_enters_history_with_its_source() {
        use crate::permission::{CollabMode, ModeGate};
        let client = ScriptedClient::new(vec![text_reply("plan")]);
        let agent = agent_with(
            client.clone(),
            vec![],
            Arc::new(ModeGate::with_mode(AlwaysAllowGate, CollabMode::Plan)),
            config(),
        );
        let session = temp_session();
        run(&agent, &session, "x").await.0.unwrap();
        let s = session.lock().await;
        assert_eq!(
            s.messages[1].meta.source.as_deref(),
            Some(reminders::SOURCE_RUNTIME_MODE)
        );
        let requests = client.requests.lock().await;
        // 提醒冒泡到用户输入之前
        assert!(requests[0].messages[0]
            .text()
            .starts_with("<system-reminder>\nPlan mode is active."));
    }

    #[tokio::test]
    async fn usage_accumulates_across_rounds() {
        let client = ScriptedClient::new(vec![
            // 第一轮（工具调用）：input 10 / output 4
            Script::Events(vec![
                StreamEvent::ToolUseStart {
                    id: "t1".into(),
                    name: "echo".into(),
                },
                StreamEvent::ToolInputDelta {
                    id: "t1".into(),
                    json: r#"{"msg":"hi"}"#.into(),
                },
                StreamEvent::MessageStop {
                    stop_reason: StopReason::ToolUse,
                    usage: Usage {
                        input_tokens: 10,
                        output_tokens: 4,
                        cache_read_input_tokens: Some(5),
                        cache_creation_input_tokens: None,
                        reasoning_tokens: None,
                    },
                },
            ]),
            // 第二轮（最终答复）：input 20 / output 6
            Script::Events(vec![
                StreamEvent::TextDelta("done".into()),
                StreamEvent::MessageStop {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage {
                        input_tokens: 20,
                        output_tokens: 6,
                        cache_read_input_tokens: Some(5),
                        cache_creation_input_tokens: Some(2),
                        reasoning_tokens: None,
                    },
                },
            ]),
        ]);
        let agent = agent(client, vec![Arc::new(EchoTool)]);
        let session = temp_session();
        let (result, events) = run(&agent, &session, "run echo").await;
        let out = result.unwrap();
        assert_eq!(out.stop_reason, "end_turn");
        let usage = out.usage.expect("usage should be present");
        assert_eq!(usage.input_tokens, 30);
        assert_eq!(usage.output_tokens, 10);
        assert_eq!(usage.cache_read_input_tokens, Some(10));
        assert_eq!(usage.cache_creation_input_tokens, Some(2));
        let updates = events
            .iter()
            .filter(|ev| matches!(ev, AgentEvent::UsageUpdated { .. }))
            .count();
        assert_eq!(updates, 2);
    }

    #[tokio::test]
    async fn usage_tables_record_turns_tools_and_requests() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(UsageStore::new(dir.path().to_path_buf()));
        let client = ScriptedClient::new(vec![
            tool_reply("t1", "echo", r#"{"msg":"hi"}"#),
            text_reply("done"),
        ]);
        let config = AgentConfig {
            usage: Some(store.clone()),
            ..config()
        };
        let agent = agent_with(
            client,
            vec![Arc::new(EchoTool)],
            Arc::new(AlwaysAllowGate),
            config,
        );
        let session = temp_session();
        let (result, _) = run(&agent, &session, "run echo").await;
        result.unwrap();

        let (models, turns, tools) = store.recorded();
        assert_eq!(models.len(), 2);
        assert_eq!(turns.len(), 1);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool_name, "echo");
    }

    #[tokio::test]
    async fn usage_updates_carry_the_context_breakdown() {
        let session = temp_session();
        let client = ScriptedClient::new(vec![text_reply("done")]);
        let agent = agent(client, Vec::new());
        let (result, events) = run(&agent, &session, "hello").await;
        result.unwrap();
        let usage = events.iter().find_map(|event| match event {
            AgentEvent::UsageUpdated {
                breakdown,
                context_tokens,
                ..
            } => Some((breakdown.clone(), *context_tokens)),
            _ => None,
        });
        let (breakdown, context_tokens) = usage.expect("usage event");
        assert!(breakdown
            .iter()
            .any(|item| item.source == "messages" && item.chars > 0));
        // 订阅快照靠这份恢复来源占比，按当时的占用对齐
        assert_eq!(
            session.lock().await.context_breakdown,
            Some((context_tokens, breakdown))
        );
        let snapshot = agent.context_usage(&session).await;
        assert_eq!(
            snapshot.messages.iter().map(|role| role.count).sum::<u64>(),
            2
        );

        let client = ScriptedClient::new(vec![text_reply("done")]);
        let config = AgentConfig {
            subagent: true,
            ..config()
        };
        let agent = agent_with(client, Vec::new(), Arc::new(AlwaysAllowGate), config);
        let (result, events) = run(&agent, &temp_session(), "hello").await;
        result.unwrap();
        assert!(events.iter().all(|event| !matches!(
            event,
            AgentEvent::UsageUpdated { breakdown, .. } if !breakdown.is_empty()
        )));
    }

    #[tokio::test]
    async fn usage_none_when_provider_never_reports() {
        // MessageStop 从未出现（异常流）→ usage 为 None
        let client = ScriptedClient::new(vec![Script::Events(vec![
            StreamEvent::MessageStart,
            StreamEvent::TextDelta("hi".into()),
        ])]);
        let agent = agent(client, vec![]);
        let session = temp_session();
        let out = run(&agent, &session, "hi").await.0.unwrap();
        assert_eq!(out.stop_reason, "end_turn");
        assert!(out.usage.is_none());
    }

    #[tokio::test]
    async fn thinking_is_persisted_and_only_replayed_to_its_model() {
        let client = ScriptedClient::new(vec![
            Script::Events(vec![
                StreamEvent::ThinkingDelta("hmm".into()),
                StreamEvent::ThinkingSignature("sig".into()),
                StreamEvent::TextDelta("one".into()),
                stop(StopReason::EndTurn),
            ]),
            text_reply("two"),
            text_reply("three"),
        ]);
        let session = temp_session();
        let first = agent(client.clone(), vec![]);
        run(&first, &session, "a").await.0.unwrap();
        {
            let s = session.lock().await;
            assert_eq!(
                s.messages[1].content[0],
                ContentBlock::Thinking {
                    thinking: "hmm".into(),
                    signature: Some("sig".into())
                }
            );
        }
        run(&first, &session, "b").await.0.unwrap();
        let other = agent_with(
            client.clone(),
            vec![],
            Arc::new(AlwaysAllowGate),
            AgentConfig {
                model: "other-model".into(),
                ..config()
            },
        );
        run(&other, &session, "c").await.0.unwrap();

        let requests = client.requests.lock().await;
        assert!(requests[1].messages[1].content.iter().any(has_thinking));
        assert!(!requests[2].messages[1].content.iter().any(has_thinking));
    }

    #[tokio::test]
    async fn signature_rejection_strips_thinking_and_retries_once() {
        let rejected = || ProviderError::Http {
            status: 400,
            body: "messages.1: Invalid `signature` in `thinking` block".into(),
        };
        let client = ScriptedClient::new(vec![
            Script::Events(vec![
                StreamEvent::ThinkingDelta("hmm".into()),
                StreamEvent::ThinkingSignature("sig".into()),
                StreamEvent::TextDelta("one".into()),
                stop(StopReason::EndTurn),
            ]),
            Script::OpenError(rejected()),
            text_reply("two"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        run(&agent, &session, "a").await.0.unwrap();
        run(&agent, &session, "b").await.0.unwrap();
        let requests = client.requests.lock().await;
        assert!(requests[1].messages[1].content.iter().any(has_thinking));
        assert!(!requests[2].messages[1].content.iter().any(has_thinking));
    }

    #[tokio::test]
    async fn interrupt_during_stream_keeps_partial_text() {
        let client = ScriptedClient::new(vec![Script::Hang(vec![StreamEvent::TextDelta(
            "partial".into(),
        )])]);
        let agent = agent(client, vec![]);
        let session = temp_session();
        let (tx, mut rx) = mpsc::channel(64);
        let task = {
            let agent = agent.clone();
            let session = session.clone();
            tokio::spawn(async move { agent.submit_with_usage(session, "x", tx).await })
        };
        while let Some(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::TextDelta(_)) {
                agent.interrupt();
            }
        }
        let out = task.await.unwrap().unwrap();
        assert_eq!(out.stop_reason, "interrupted");
        let s = session.lock().await;
        assert_eq!(s.messages[1].text(), "partial");
        assert_eq!(s.messages[2].text(), INTERRUPT_MARKER);
        assert_eq!(
            s.messages[2].meta.source.as_deref(),
            Some(message_source::INTERRUPT)
        );
    }

    #[tokio::test]
    async fn interrupt_during_tool_closes_every_call() {
        let client = ScriptedClient::new(vec![Script::Events(vec![
            StreamEvent::ToolUseStart {
                id: "a".into(),
                name: "hang".into(),
            },
            StreamEvent::ToolUseStart {
                id: "b".into(),
                name: "hang".into(),
            },
            stop(StopReason::ToolUse),
        ])]);
        let agent = agent(client, vec![Arc::new(HangTool)]);
        let session = temp_session();
        let (tx, mut rx) = mpsc::channel(64);
        let task = {
            let agent = agent.clone();
            let session = session.clone();
            tokio::spawn(async move { agent.submit_with_usage(session, "x", tx).await })
        };
        while let Some(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::ToolStarted { .. }) {
                agent.interrupt();
            }
        }
        let out = task.await.unwrap().unwrap();
        assert_eq!(out.stop_reason, "interrupted");
        let s = session.lock().await;
        let results: Vec<&ContentBlock> = s.messages[2].content.iter().collect();
        assert_eq!(results.len(), 2);
        for block in results {
            assert!(
                matches!(block, ContentBlock::ToolResult { content, is_error: true, .. }
                if content == tool_batch::USER_STOPPED_TOOL_RESULT_CONTENT)
            );
        }
        assert_eq!(s.messages[3].text(), INTERRUPT_TOOL_MARKER);
    }

    #[tokio::test]
    async fn interrupted_session_can_submit_again() {
        let client = ScriptedClient::new(vec![
            Script::Hang(vec![StreamEvent::TextDelta("x".into())]),
            text_reply("back"),
        ]);
        let agent = agent(client, vec![]);
        let session = temp_session();
        let (tx, mut rx) = mpsc::channel(64);
        let task = {
            let agent = agent.clone();
            let session = session.clone();
            tokio::spawn(async move { agent.submit_with_usage(session, "x", tx).await })
        };
        while let Some(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::TextDelta(_)) {
                agent.interrupt();
            }
        }
        task.await.unwrap().unwrap();
        let out = run(&agent, &session, "again").await.0.unwrap();
        assert_eq!(out.stop_reason, "end_turn");
    }

    #[tokio::test]
    async fn invalid_tool_json_goes_back_to_the_model() {
        let client = ScriptedClient::new(vec![
            tool_reply("t1", "write", r#"{"path":"#),
            text_reply("fixed"),
        ]);
        let agent = agent(client.clone(), vec![Arc::new(WriteToolStub)]);
        let session = temp_session();
        run(&agent, &session, "x").await.0.unwrap();
        let s = session.lock().await;
        // 历史里的 tool_use 入参被归一成对象，否则下一次请求会被拒绝
        assert!(matches!(&s.messages[1].content[0],
            ContentBlock::ToolUse { input, .. } if *input == json!({})));
        assert!(matches!(&s.messages[2].content[0],
            ContentBlock::ToolResult { content, is_error: true, .. }
                if content.contains("The required parameter `path` is missing")));
        assert_eq!(s.messages[3].text(), "fixed");
    }

    #[tokio::test]
    async fn max_tokens_continues_with_an_ephemeral_prompt() {
        let client = ScriptedClient::new(vec![
            Script::Events(vec![
                StreamEvent::TextDelta("part one ".into()),
                stop(StopReason::MaxTokens),
            ]),
            text_reply("part two"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        let (result, events) = run(&agent, &session, "write a lot").await;
        assert_eq!(result.unwrap().stop_reason, "end_turn");
        let last = events.iter().find_map(|ev| match ev {
            AgentEvent::MessageCompleted { text } => Some(text.clone()),
            _ => None,
        });
        assert_eq!(last.as_deref(), Some("part one part two"));

        let requests = client.requests.lock().await;
        assert_eq!(
            requests[1].messages.last().unwrap().text(),
            OUTPUT_TOKEN_CONTINUE_PROMPT
        );
        let s = session.lock().await;
        assert!(!s
            .messages
            .iter()
            .any(|m| m.text() == OUTPUT_TOKEN_CONTINUE_PROMPT));
    }

    #[tokio::test]
    async fn output_limit_fails_after_three_continuations() {
        let cut = || {
            Script::Events(vec![
                StreamEvent::TextDelta("x".into()),
                stop(StopReason::MaxTokens),
            ])
        };
        let client = ScriptedClient::new(vec![cut(), cut(), cut(), cut()]);
        let agent = agent(client, vec![]);
        let session = temp_session();
        let (result, events) = run(&agent, &session, "x").await;
        assert_eq!(result.unwrap_err(), OUTPUT_TOKEN_LIMIT_ERROR);
        assert_eq!(failed_code(&events).unwrap().1, "output_token_limit");
    }

    #[tokio::test]
    async fn empty_completion_retries_once_then_fails() {
        let client = ScriptedClient::new(vec![Script::Events(vec![]), text_reply("recovered")]);
        let agent = agent(client, vec![]);
        let session = temp_session();
        assert_eq!(
            run(&agent, &session, "x").await.0.unwrap().stop_reason,
            "end_turn"
        );

        let client = ScriptedClient::new(vec![Script::Events(vec![]), Script::Events(vec![])]);
        let agent = self::agent(client, vec![]);
        let session = temp_session();
        let (result, events) = run(&agent, &session, "x").await;
        assert_eq!(result.unwrap_err(), EMPTY_COMPLETION_ERROR);
        assert_eq!(failed_code(&events).unwrap().1, "empty_completion");
    }

    #[tokio::test]
    async fn content_filtered_empty_reply_is_an_error() {
        let client = ScriptedClient::new(vec![Script::Events(vec![StreamEvent::MessageStop {
            stop_reason: StopReason::ContentFilter,
            usage: Usage::default(),
        }])]);
        let agent = agent(client, vec![]);
        let session = temp_session();
        assert_eq!(
            run(&agent, &session, "x").await.0.unwrap_err(),
            CONTENT_FILTERED_ERROR
        );
    }

    #[tokio::test]
    async fn mid_stream_failure_recovers_without_committing_the_partial() {
        let client = ScriptedClient::new(vec![
            Script::Items(vec![
                Ok(StreamEvent::TextDelta("dead ".into())),
                Err(ProviderError::Stream("connection reset".into())),
            ]),
            text_reply("alive"),
        ]);
        let agent = agent(client, vec![]);
        let session = temp_session();
        let (result, events) = run(&agent, &session, "x").await;
        result.unwrap();
        assert!(events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::StreamRecovery { attempt: 1, .. })));
        let s = session.lock().await;
        assert_eq!(s.messages.len(), 2);
        assert_eq!(s.messages[1].text(), "alive");
    }

    #[tokio::test]
    async fn truncated_tool_stream_is_recovered_not_executed() {
        let client = ScriptedClient::new(vec![
            Script::Events(vec![
                StreamEvent::ToolUseStart {
                    id: "t".into(),
                    name: "echo".into(),
                },
                StreamEvent::ToolInputDelta {
                    id: "t".into(),
                    json: r#"{"a":"#.into(),
                },
            ]),
            text_reply("ok"),
        ]);
        let agent = agent(client, vec![Arc::new(EchoTool)]);
        let session = temp_session();
        let (result, events) = run(&agent, &session, "x").await;
        result.unwrap();
        assert!(!events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::ToolStarted { .. })));
    }

    #[tokio::test]
    async fn stalled_stream_times_out_and_recovers() {
        let client = ScriptedClient::new(vec![
            Script::Hang(vec![StreamEvent::TextDelta("x".into())]),
            text_reply("ok"),
        ]);
        let agent = agent_with(
            client,
            vec![],
            Arc::new(AlwaysAllowGate),
            AgentConfig {
                stream_idle_timeout_ms: 20,
                ..config()
            },
        );
        let session = temp_session();
        let (result, events) = run(&agent, &session, "x").await;
        result.unwrap();
        assert!(events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::StreamRecovery { error, .. }
            if error.contains("stalled"))));
    }

    #[tokio::test]
    async fn connect_failure_is_not_retried_again() {
        let client = ScriptedClient::new(vec![Script::OpenError(ProviderError::Http {
            status: 503,
            body: "overloaded".into(),
        })]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        let (result, events) = run(&agent, &session, "x").await;
        assert!(result.is_err());
        let (_, code) = failed_code(&events).unwrap();
        assert_eq!(code, "server_error");
        assert_eq!(client.requests.lock().await.len(), 1);
        // 用户输入已落盘：失败后可以直接重发
        assert_eq!(session.lock().await.messages.len(), 1);
    }

    fn two_rounds() -> Vec<Message> {
        vec![
            Message::user_text("q1"),
            Message::assistant_text("a1"),
            Message::user_text("q2"),
            Message::assistant_text("a2"),
        ]
    }

    async fn seed(session: &Arc<Mutex<Session>>, messages: Vec<Message>) {
        let mut s = session.lock().await;
        for message in messages {
            s.push(message);
        }
    }

    #[tokio::test]
    async fn context_error_triggers_one_reactive_compaction() {
        let client = ScriptedClient::new(vec![
            Script::OpenError(ProviderError::Http {
                status: 400,
                body: "prompt is too long: 250000 tokens > 200000 maximum".into(),
            }),
            text_reply("<summary>earlier work</summary>"),
            text_reply("answer"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed(&session, two_rounds()).await;
        let (result, events) = run(&agent, &session, "q3").await;
        result.unwrap();
        assert!(events.iter().any(
            |ev| matches!(ev, AgentEvent::CompactionFinished { status, trigger, .. }
            if status == "completed" && trigger == "reactive")
        ));
        // 摘要不是给用户看的
        assert!(!events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::TextDelta(t) if t.contains("summary"))));
        let s = session.lock().await;
        assert_eq!(
            s.messages[0].meta.source.as_deref(),
            Some(message_source::COMPACT_SUMMARY)
        );
        assert!(s.messages[0].text().contains("Summary:\nearlier work"));
        // 自动压缩保留最后一轮，模型接着回答新问题
        assert_eq!(s.messages[1].text(), "a2");
        assert_eq!(s.messages[2].text(), "q3");
        assert_eq!(s.messages[3].text(), "answer");
        let requests = client.requests.lock().await;
        // 摘要不写缓存：标记落在提示词前一条（原版 skipCacheWrite），严格工具和主请求一样
        let summary_request = &requests[1];
        assert_eq!(
            summary_request.cache_breakpoints,
            vec![summary_request.messages.len() - 2]
        );
        assert_eq!(summary_request.strict_tools, requests[0].strict_tools);
        assert_eq!(
            summary_request.max_tokens,
            compact::MAX_OUTPUT_TOKENS_FOR_SUMMARY
        );
    }

    #[tokio::test]
    async fn second_context_error_in_a_step_surfaces() {
        let too_long = || ProviderError::Http {
            status: 400,
            body: "context_length_exceeded".into(),
        };
        let client = ScriptedClient::new(vec![
            Script::OpenError(too_long()),
            text_reply("<summary>s</summary>"),
            Script::OpenError(too_long()),
        ]);
        let agent = agent(client, vec![]);
        let session = temp_session();
        seed(&session, two_rounds()).await;
        let (result, events) = run(&agent, &session, "q3").await;
        assert!(result.is_err());
        assert_eq!(failed_code(&events).unwrap().1, "context_exceeded");
    }

    #[tokio::test]
    async fn context_window_finish_compacts_instead_of_succeeding() {
        let client = ScriptedClient::new(vec![
            Script::Events(vec![
                StreamEvent::TextDelta("cut off".into()),
                stop(StopReason::ContextWindowExceeded),
            ]),
            text_reply("<summary>s</summary>"),
            text_reply("answer"),
        ]);
        let agent = agent(client, vec![]);
        let session = temp_session();
        seed(&session, two_rounds()).await;
        run(&agent, &session, "q3").await.0.unwrap();
        let s = session.lock().await;
        assert!(!s.messages.iter().any(|m| m.text() == "cut off"));
        assert_eq!(s.messages.last().unwrap().text(), "answer");
    }

    fn over_threshold_usage() -> Usage {
        Usage {
            input_tokens: 170_000,
            output_tokens: 1,
            ..Usage::default()
        }
    }

    async fn seed_full_context(session: &Arc<Mutex<Session>>) {
        let mut messages = two_rounds();
        messages[3].meta.usage = Some(over_threshold_usage());
        seed(session, messages).await;
    }

    #[tokio::test]
    async fn auto_compaction_runs_before_the_request() {
        let client = ScriptedClient::new(vec![
            text_reply("<analysis>x</analysis><summary>s</summary>"),
            text_reply("answer"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed_full_context(&session).await;
        let (result, events) = run(&agent, &session, "q3").await;
        result.unwrap();
        assert!(events.iter().any(
            |ev| matches!(ev, AgentEvent::CompactionStarted { trigger, .. } if trigger == "auto")
        ));
        let requests = client.requests.lock().await;
        assert!(requests[0]
            .messages
            .last()
            .unwrap()
            .text()
            .contains("CRITICAL: Respond with TEXT ONLY."));
        assert!(requests[1].messages[0].text().contains("Resume directly"));
        // 压缩后 system 重建一次，缓存段标记不变
        assert!(requests[1].system_blocks[1].cache);
    }

    fn busy() -> Script {
        Script::OpenError(ProviderError::Http {
            status: 503,
            body: "busy".into(),
        })
    }

    /// 自动压缩的一次操作：三次都失败。
    fn failing_compaction() -> Vec<Script> {
        vec![busy(), busy(), busy()]
    }

    /// 同一次压缩操作的开始事件：（第几次, 最多几次, 状态）。
    fn compaction_starts(events: &[AgentEvent]) -> Vec<(Option<u32>, Option<u32>, Option<String>)> {
        let ids: Vec<&String> = events
            .iter()
            .filter_map(|ev| match ev {
                AgentEvent::CompactionStarted { id, .. } => Some(id),
                _ => None,
            })
            .collect();
        assert!(ids.windows(2).all(|pair| pair[0] == pair[1]), "{ids:?}");
        events
            .iter()
            .filter_map(|ev| match ev {
                AgentEvent::CompactionStarted {
                    attempt,
                    max_attempts,
                    status,
                    ..
                } => Some((*attempt, *max_attempts, status.clone())),
                _ => None,
            })
            .collect()
    }

    fn compaction_finished(events: &[AgentEvent]) -> Vec<(String, Option<u32>)> {
        events
            .iter()
            .filter_map(|ev| match ev {
                AgentEvent::CompactionFinished {
                    status, attempt, ..
                } => Some((status.clone(), *attempt)),
                _ => None,
            })
            .collect()
    }

    fn compact_request_count(requests: &[CompletionRequest]) -> usize {
        requests
            .iter()
            .filter(|request| {
                request
                    .messages
                    .last()
                    .is_some_and(|m| m.text().contains("CRITICAL: Respond with TEXT ONLY."))
            })
            .count()
    }

    #[tokio::test]
    async fn failed_auto_compaction_does_not_end_the_turn() {
        let mut script = failing_compaction();
        script.push(text_reply("answer"));
        let client = ScriptedClient::new(script);
        let agent = agent(client, vec![]);
        let session = temp_session();
        seed_full_context(&session).await;
        let (result, events) = run(&agent, &session, "q3").await;
        result.unwrap();
        assert!(events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Warning { .. })));
        // 同一个标记试了三次，最后只有一个失败
        let retrying = Some("retrying".to_string());
        assert_eq!(
            compaction_starts(&events),
            vec![
                (Some(1), Some(3), None),
                (Some(2), Some(3), retrying.clone()),
                (Some(3), Some(3), retrying),
            ]
        );
        assert_eq!(
            compaction_finished(&events),
            vec![("failed".to_string(), Some(3))]
        );
        // 熔断计数每次操作只加一
        assert_eq!(session.lock().await.runtime.compact_failures, 1);
    }

    /// 原版 runtime-compact.test.ts「retries auto compact up to three attempts」。
    #[tokio::test]
    async fn auto_compaction_retries_until_an_attempt_succeeds() {
        let client = ScriptedClient::new(vec![
            busy(),
            busy(),
            text_reply("<summary>third time</summary>"),
            text_reply("answer"),
        ]);
        let agent = agent(client, vec![]);
        let session = temp_session();
        seed_full_context(&session).await;
        let (result, events) = run(&agent, &session, "q3").await;
        result.unwrap();
        assert_eq!(compaction_starts(&events).len(), 3);
        let reasons: Vec<&str> = events
            .iter()
            .filter_map(|ev| match ev {
                AgentEvent::CompactionStarted {
                    reason: Some(reason),
                    ..
                } => Some(reason.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            reasons.iter().all(|reason| reason.contains("503")),
            "{reasons:?}"
        );
        assert_eq!(
            compaction_finished(&events),
            vec![("completed".to_string(), Some(3))]
        );
        let s = session.lock().await;
        assert!(s.messages[0].text().contains("third time"));
        assert_eq!(s.runtime.compact_failures, 0);
    }

    /// 原版 runtime-compact.test.ts「stops retrying auto compact after consecutive failures reach the
    /// circuit breaker」：每次操作失败只记一次，满三次后不再自动压缩。
    #[tokio::test]
    async fn the_circuit_breaker_counts_operations_not_attempts() {
        let full_reply = |text: &str| {
            Script::Events(vec![
                StreamEvent::TextDelta(text.into()),
                StreamEvent::MessageStop {
                    stop_reason: StopReason::EndTurn,
                    usage: over_threshold_usage(),
                },
            ])
        };
        let mut script = Vec::new();
        for turn in 0..3 {
            script.extend(failing_compaction());
            script.push(full_reply(&format!("answer {turn}")));
        }
        script.push(full_reply("answer 3"));
        let client = ScriptedClient::new(script);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed_full_context(&session).await;
        for turn in 0..4 {
            run(&agent, &session, &format!("q{turn}")).await.0.unwrap();
        }
        assert_eq!(session.lock().await.runtime.compact_failures, 3);
        let requests = client.requests.lock().await;
        assert_eq!(compact_request_count(&requests), 9);
        assert_eq!(requests.len(), 13);
    }

    /// 摘要里调了工具：重来也一样，不重试。
    #[tokio::test]
    async fn a_summary_that_calls_tools_is_not_retried() {
        let client =
            ScriptedClient::new(vec![tool_reply("t1", "echo", "{}"), text_reply("answer")]);
        let agent = agent(client.clone(), vec![Arc::new(EchoTool)]);
        let session = temp_session();
        seed_full_context(&session).await;
        let (result, events) = run(&agent, &session, "q3").await;
        result.unwrap();
        assert!(events.iter().any(|ev| matches!(
            ev,
            AgentEvent::Warning { message } if message.contains(COMPACT_TOOL_USE_DENIAL_MESSAGE)
        )));
        assert_eq!(compaction_starts(&events).len(), 1);
        assert_eq!(client.requests.lock().await.len(), 2);
        assert_eq!(session.lock().await.runtime.compact_failures, 1);
    }

    /// 四轮历史加一条待回答的输入，最后一条 assistant 带着超阈值的用量。
    async fn seed_three_turns(session: &Arc<Mutex<Session>>, latest: &str) {
        let mut messages = vec![
            Message::user_text("oldest setup"),
            Message::assistant_text("reply 1"),
            Message::user_text("middle setup"),
            Message::assistant_text("reply 2"),
            Message::user_text(latest),
            Message::assistant_text("reply 3"),
        ];
        messages[5].meta.usage = Some(over_threshold_usage());
        seed(session, messages).await;
    }

    fn request_text(request: &CompletionRequest) -> String {
        request
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 原版 runtime-compact.test.ts「moves newer compact rounds into preserved context when auto
    /// compact prompt is too long」。
    #[tokio::test]
    async fn auto_prompt_too_long_moves_newer_groups_into_the_tail() {
        let client = ScriptedClient::new(vec![
            Script::OpenError(ProviderError::Http {
                status: 400,
                body: "prompt is too long: 160 tokens > 120 maximum".into(),
            }),
            text_reply("<summary>earlier setup</summary>"),
            text_reply("answer"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed_three_turns(&session, "latest setup").await;
        let (result, events) = run(&agent, &session, "pending request").await;
        result.unwrap();
        // 一次操作里的缩短，不是外层重试
        assert_eq!(compaction_starts(&events).len(), 1);
        let requests = client.requests.lock().await;
        assert_eq!(compact_request_count(&requests), 2);
        let retry = request_text(&requests[1]);
        assert!(retry.contains("oldest setup") && retry.contains("middle setup"));
        assert!(!retry.contains("latest setup"));
        let after = request_text(&requests[2]);
        assert!(after.contains("earlier setup"));
        assert!(after.contains("latest setup") && after.contains("pending request"));
        assert!(!after.contains("middle setup") && !after.contains("oldest setup"));
    }

    /// 原版「treats auto compact empty length finishes as prompt-too-long retries」。
    #[tokio::test]
    async fn an_empty_length_finish_counts_as_prompt_too_long() {
        let client = ScriptedClient::new(vec![
            Script::Events(vec![stop(StopReason::MaxTokens)]),
            text_reply("<summary>earlier setup</summary>"),
            text_reply("answer"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed_three_turns(&session, "latest setup").await;
        let (result, events) = run(&agent, &session, "pending request").await;
        result.unwrap();
        assert_eq!(
            compaction_finished(&events),
            vec![("completed".to_string(), Some(1))]
        );
        let requests = client.requests.lock().await;
        assert_eq!(compact_request_count(&requests), 2);
        assert!(!request_text(&requests[1]).contains("latest setup"));
    }

    /// 原版「does not multiply compact prompt-too-long retries through the auto compact retry loop」。
    #[tokio::test]
    async fn prompt_too_long_is_not_retried_by_the_outer_loop() {
        let too_long = || {
            Script::OpenError(ProviderError::Http {
                status: 400,
                body: "prompt is too long".into(),
            })
        };
        let client = ScriptedClient::new(vec![too_long(), too_long(), text_reply("answer")]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed_three_turns(&session, "latest setup").await;
        let (result, events) = run(&agent, &session, "pending request").await;
        result.unwrap();
        assert_eq!(compaction_starts(&events).len(), 1);
        assert!(events.iter().any(|ev| matches!(
            ev,
            AgentEvent::CompactionFinished { error: Some(error), .. }
                if error == compact::PROMPT_TOO_LONG_USER_MESSAGE
        )));
        let requests = client.requests.lock().await;
        assert_eq!(compact_request_count(&requests), 2);
        assert_eq!(session.lock().await.runtime.compact_failures, 1);
    }

    /// 原版「uses the original reactive prompt-too-long gap before the first compact request」。
    #[tokio::test]
    async fn reactive_compaction_keeps_enough_recent_groups_for_the_gap() {
        let fourth = format!("fourth setup {}", "gap filler ".repeat(80));
        let client = ScriptedClient::new(vec![
            Script::OpenError(ProviderError::Http {
                status: 400,
                body: "prompt is too long: 220 tokens > 120 maximum".into(),
            }),
            text_reply("<summary>older turns only</summary>"),
            text_reply("answer"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed(
            &session,
            vec![
                Message::user_text("first setup"),
                Message::assistant_text("reply 1"),
                Message::user_text("second setup"),
                Message::assistant_text("reply 2"),
                Message::user_text("third setup"),
                Message::assistant_text("reply 3"),
                Message::user_text(&fourth),
                Message::assistant_text("reply 4"),
            ],
        )
        .await;
        run(&agent, &session, "trigger overflow").await.0.unwrap();
        let requests = client.requests.lock().await;
        assert_eq!(compact_request_count(&requests), 1);
        let summary = request_text(&requests[1]);
        assert!(summary.contains("third setup"));
        assert!(!summary.contains("fourth setup") && !summary.contains("trigger overflow"));
        let after = request_text(&requests[2]);
        assert!(after.contains("older turns only") && after.contains("fourth setup"));
        assert!(after.contains("reply 4") && after.contains("trigger overflow"));
        assert!(!after.contains("third setup"));
    }

    /// 原版「does not preserve extra reactive groups when the initial gap is covered by the latest tail」。
    #[tokio::test]
    async fn a_gap_covered_by_the_tail_keeps_the_base_selection() {
        let huge = format!("trigger overflow {}", "tail filler ".repeat(200));
        let client = ScriptedClient::new(vec![
            Script::OpenError(ProviderError::Http {
                status: 400,
                body: "prompt is too long: 220 tokens > 120 maximum".into(),
            }),
            text_reply("<summary>prior rounds</summary>"),
            text_reply("answer"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed(
            &session,
            vec![
                Message::user_text("first setup"),
                Message::assistant_text("reply 1"),
                Message::user_text("second setup"),
                Message::assistant_text("reply 2"),
                Message::user_text("third setup"),
                Message::assistant_text("reply 3"),
            ],
        )
        .await;
        run(&agent, &session, &huge).await.0.unwrap();
        let requests = client.requests.lock().await;
        let summary = request_text(&requests[1]);
        assert!(summary.contains("third setup"));
        assert!(!summary.contains("trigger overflow"));
        let after = request_text(&requests[2]);
        assert!(after.contains("prior rounds") && after.contains("trigger overflow"));
        assert!(!after.contains("third setup"));
    }

    #[tokio::test]
    async fn a_broken_summary_stream_falls_back_to_non_streaming() {
        let client = ScriptedClient::new(vec![
            Script::Items(vec![
                Ok(StreamEvent::TextDelta("half a sum".into())),
                Err(ProviderError::Stream("connection reset".into())),
            ]),
            text_reply("<summary>s</summary>"),
            text_reply("answer"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed_full_context(&session).await;
        let (result, events) = run(&agent, &session, "q3").await;
        result.unwrap();
        assert_eq!(client.generate_calls(), 1);
        assert!(!events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Warning { .. })));
        assert_eq!(session.lock().await.runtime.compact_failures, 0);
        let compacted = session
            .lock()
            .await
            .messages
            .iter()
            .any(|m| m.text().contains("<summary>") || m.text().contains("Summary:"));
        assert!(compacted);
    }

    #[tokio::test]
    async fn a_summary_stream_without_a_stop_event_is_not_trusted() {
        let client = ScriptedClient::new(vec![
            Script::Events(vec![StreamEvent::TextDelta("<summary>trunc".into())]),
            text_reply("<summary>complete</summary>"),
            text_reply("answer"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed_full_context(&session).await;
        run(&agent, &session, "q3").await.0.unwrap();
        assert_eq!(client.generate_calls(), 1);
        let requests = client.requests.lock().await;
        assert!(requests[2].messages[0].text().contains("complete"));
    }

    #[tokio::test]
    async fn explicit_http_rejections_do_not_fall_back() {
        let denied = || {
            Script::OpenError(ProviderError::Http {
                status: 401,
                body: "denied".into(),
            })
        };
        // 自动压缩照原版把鉴权失败也重试三次，但每次都不改走非流式
        let client = ScriptedClient::new(vec![denied(), denied(), denied(), text_reply("answer")]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed_full_context(&session).await;
        run(&agent, &session, "q3").await.0.unwrap();
        assert_eq!(client.generate_calls(), 0);
        assert_eq!(session.lock().await.runtime.compact_failures, 1);
    }

    #[tokio::test]
    async fn a_missing_streaming_endpoint_falls_back() {
        let client = ScriptedClient::new(vec![
            Script::OpenError(ProviderError::Http {
                status: 404,
                body: "no stream".into(),
            }),
            text_reply("<summary>s</summary>"),
            text_reply("answer"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed_full_context(&session).await;
        run(&agent, &session, "q3").await.0.unwrap();
        assert_eq!(client.generate_calls(), 1);
    }

    #[tokio::test]
    async fn the_fallback_runs_at_most_once() {
        let mut script = Vec::new();
        for _ in 0..3 {
            script.push(Script::Items(vec![Err(ProviderError::Stream(
                "reset".into(),
            ))]));
            script.push(Script::Items(vec![Err(ProviderError::Stream(
                "reset again".into(),
            ))]));
        }
        script.push(text_reply("answer"));
        let client = ScriptedClient::new(script);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        seed_full_context(&session).await;
        run(&agent, &session, "q3").await.0.unwrap();
        // 每次尝试的请求最多改走一次非流式
        assert_eq!(client.generate_calls(), 3);
        assert_eq!(session.lock().await.runtime.compact_failures, 1);
    }

    fn server_tool_reply(final_text: &str) -> Script {
        Script::Events(vec![
            StreamEvent::TextDelta("let me look".into()),
            StreamEvent::ProviderToolCall {
                id: "srv".into(),
                name: "analyze_image".into(),
                input: json!({ "url": "a.png" }),
            },
            StreamEvent::ProviderToolResult {
                id: "srv".into(),
                output: "a cat".into(),
                is_error: false,
            },
            StreamEvent::TextDelta(final_text.into()),
            stop(StopReason::EndTurn),
        ])
    }

    #[tokio::test]
    async fn server_tool_rounds_are_committed_as_tool_exchanges() {
        let client =
            ScriptedClient::new(vec![server_tool_reply("it is a cat"), text_reply("again")]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        let (result, events) = run(&agent, &session, "what is this").await;
        result.unwrap();
        assert!(events.iter().any(
            |ev| matches!(ev, AgentEvent::ToolStarted { name, .. } if name == "analyze_image")
        ));
        assert!(events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::ToolFinished { ok: true, .. })));
        assert!(events.iter().any(
            |ev| matches!(ev, AgentEvent::MessageCompleted { text } if text == "it is a cat")
        ));
        {
            let s = session.lock().await;
            let roles: Vec<Role> = s.messages.iter().map(|m| m.role).collect();
            assert_eq!(
                roles[roles.len() - 3..],
                [Role::Assistant, Role::User, Role::Assistant]
            );
            let rounds = &s.messages[s.messages.len() - 3..];
            assert_eq!(rounds[0].meta.model.as_deref(), Some("test-model"));
            assert!(
                matches!(&rounds[0].content[1], ContentBlock::ToolUse { name, .. } if name == "analyze_image")
            );
            assert!(
                matches!(&rounds[1].content[0], ContentBlock::ToolResult { content, .. } if content == "a cat")
            );
            // 多轮用量之和不能当上下文基准
            assert!(rounds[2].meta.usage.is_none());
            // 拆开的几条 assistant 是同一次回复，压缩时算一组
            assert!(rounds[0].meta.reply_id.is_some());
            assert_eq!(rounds[0].meta.reply_id, rounds[2].meta.reply_id);
        }
        // 冷恢复与实时看到的是同一份历史
        let reloaded = {
            let s = session.lock().await;
            Session::load_from(s.transcript_path().parent().unwrap().to_path_buf(), &s.id).unwrap()
        };
        assert_eq!(reloaded.messages.len(), session.lock().await.messages.len());
        run(&agent, &session, "more").await.0.unwrap();
        let requests = client.requests.lock().await;
        let replay = &requests[1].messages;
        assert!(replay.iter().any(|m| matches!(
            m.content.first(),
            Some(ContentBlock::ToolResult { tool_use_id, .. }) if tool_use_id == "srv"
        )));
    }

    #[tokio::test]
    async fn a_reply_with_only_server_rounds_is_not_an_empty_completion() {
        let client = ScriptedClient::new(vec![Script::Events(vec![
            StreamEvent::ProviderToolCall {
                id: "srv".into(),
                name: "webReader".into(),
                input: json!({}),
            },
            stop(StopReason::EndTurn),
        ])]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        let (result, _) = run(&agent, &session, "read").await;
        result.unwrap();
        let s = session.lock().await;
        assert!(matches!(
            s.messages.last().unwrap().content.first(),
            Some(ContentBlock::ToolResult { is_error: true, .. })
        ));
        assert_eq!(client.requests.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn manual_compaction_reports_its_outcome() {
        let client = ScriptedClient::new(vec![text_reply("<summary>s</summary>")]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();

        let (tx, mut rx) = mpsc::channel(64);
        let skipped = agent.compact(session.clone(), None, tx).await.unwrap();
        assert_eq!(skipped, CompactOutcome::Skipped);
        assert_eq!(skipped.message(), COMPACT_SKIPPED_MESSAGE);
        while rx.try_recv().is_ok() {}

        seed(&session, two_rounds()).await;
        let (tx, _rx) = mpsc::channel(64);
        let done = agent
            .compact(session.clone(), Some("keep tests"), tx)
            .await
            .unwrap();
        assert!(matches!(done, CompactOutcome::Compacted { .. }));
        assert_eq!(done.message(), COMPACT_DONE_MESSAGE);
        let s = session.lock().await;
        // 手动压缩不保留尾部
        assert_eq!(s.messages.len(), 1);
        assert!(!s.messages[0].text().contains("Resume directly"));
        let requests = client.requests.lock().await;
        assert!(requests[0]
            .messages
            .last()
            .unwrap()
            .text()
            .contains("Additional Instructions:\nkeep tests"));
    }

    #[tokio::test]
    async fn manual_prompt_too_long_truncates_the_oldest_groups() {
        let client = ScriptedClient::new(vec![
            Script::OpenError(ProviderError::Http {
                status: 400,
                body: "prompt is too long".into(),
            }),
            text_reply("<summary>s</summary>"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        let mut history = two_rounds();
        history.extend(two_rounds());
        seed(&session, history).await;
        let (tx, _rx) = mpsc::channel(64);
        let done = agent.compact(session.clone(), None, tx).await.unwrap();
        assert!(matches!(done, CompactOutcome::Compacted { .. }));
        let requests = client.requests.lock().await;
        assert_eq!(
            requests[1].messages[0].text(),
            compact::PROMPT_TOO_LONG_RETRY_MARKER
        );
    }

    #[tokio::test]
    async fn guide_arrives_after_the_tool_batch_in_the_same_turn() {
        let client = ScriptedClient::new(vec![tool_reply("t1", "echo", "{}"), text_reply("done")]);
        let agent = agent(client.clone(), vec![Arc::new(EchoTool)]);
        let session = temp_session();
        let session_id = session.lock().await.id.clone();
        // 容量 1：收到 TurnStarted 后循环最多再塞一个事件，引导一定赶在送达判定之前
        let (tx, mut rx) = mpsc::channel(1);
        let task = {
            let agent = agent.clone();
            let session = session.clone();
            tokio::spawn(async move { agent.submit_with_usage(session, "go", tx).await })
        };
        let mut delivered = None;
        while let Some(ev) = rx.recv().await {
            match ev {
                AgentEvent::TurnStarted { .. } => {
                    assert!(agent.enqueue_guide(&session_id, "use the other file"));
                }
                AgentEvent::GuideDelivered { text } => delivered = Some(text),
                _ => {}
            }
        }
        assert_eq!(task.await.unwrap().unwrap().stop_reason, "end_turn");
        assert_eq!(delivered.as_deref(), Some("use the other file"));
        let requests = client.requests.lock().await;
        let last = requests[1].messages.last().unwrap();
        assert!(
            last.text().contains(
                "The user sent a new message while you were working:\nuse the other file\n"
            ),
            "{}",
            last.text()
        );
        assert_eq!(last.meta.source.as_deref(), Some(message_source::GUIDE));
        // 历史里仍是用户的原话，包装只发生在请求投影
        let guide = session.lock().await;
        let guide = guide
            .messages
            .iter()
            .find(|m| m.meta.source.as_deref() == Some(message_source::GUIDE))
            .unwrap();
        assert_eq!(guide.text(), "use the other file");
        assert!(!agent.enqueue_guide(&session_id, "too late"));
    }

    #[tokio::test]
    async fn guide_after_a_text_reply_continues_the_turn() {
        let client = ScriptedClient::new(vec![
            text_reply("first answer"),
            text_reply("second answer"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        let session_id = session.lock().await.id.clone();
        let (tx, mut rx) = mpsc::channel(1);
        let task = {
            let agent = agent.clone();
            let session = session.clone();
            tokio::spawn(async move { agent.submit_with_usage(session, "go", tx).await })
        };
        let mut completed = Vec::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                AgentEvent::TurnStarted { .. } => {
                    assert!(agent.enqueue_guide(&session_id, "and one more thing"));
                }
                AgentEvent::MessageCompleted { text } => completed.push(text),
                _ => {}
            }
        }
        task.await.unwrap().unwrap();
        // 引导之后是新的一段回复：完成事件只带这一段，前一段已经单独显示过
        assert_eq!(completed, vec!["second answer".to_string()]);
        assert_eq!(client.requests.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn system_prompt_is_frozen_and_cache_marked() {
        let client = ScriptedClient::new(vec![tool_reply("t1", "echo", "{}"), text_reply("done")]);
        let agent = agent(client.clone(), vec![Arc::new(EchoTool)]);
        let session = temp_session();
        let (tx, _rx) = mpsc::channel(256);
        agent
            .submit_with_usage_and_context(session.clone(), "go", Some("# Referenced".into()), tx)
            .await
            .unwrap();
        let requests = client.requests.lock().await;
        assert_eq!(requests[0].system_blocks, requests[1].system_blocks);
        assert!(!requests[0].system_blocks[0].cache);
        assert!(requests[0].system_blocks[1].cache);
        assert_eq!(requests[0].system_blocks[3].text, "\n\n# Referenced");
        assert!(!requests[0].system_blocks[3].cache);
        assert_eq!(
            requests[1].cache_breakpoints,
            vec![requests[1].messages.len() - 1]
        );
    }

    #[tokio::test]
    async fn session_reference_adds_a_reminder_without_expanding_it() {
        let client = ScriptedClient::new(vec![text_reply("done")]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        let (tx, _rx) = mpsc::channel(256);
        agent
            .submit_with_usage_and_context(session.clone(), "看 #sess_old", None, tx)
            .await
            .unwrap();
        let locked = session.lock().await;
        let at = locked
            .messages
            .iter()
            .position(|m| m.meta.source.as_deref() == Some(reminders::SOURCE_REFERENCED_SESSION))
            .expect("reminder recorded");
        assert_eq!(
            locked.messages[at + 1].text(),
            "看 #sess_old",
            "提醒在用户输入之前"
        );
        let request = format!("{:?}", client.requests.lock().await[0]);
        assert!(
            request.contains("call ReadSessionContext with the exact sessionId"),
            "{request}"
        );
    }

    #[test]
    fn step_cap_follows_remaining_window() {
        assert_eq!(step_max_tokens(32_000, 200_000, 10_000), 32_000);
        assert_eq!(step_max_tokens(32_000, 200_000, 190_000), 9_000);
        assert_eq!(step_max_tokens(32_000, 200_000, 199_500), 32_000);
    }

    #[tokio::test]
    async fn silent_reminder_is_written_after_quiet_tool_rounds() {
        let mut script: Vec<Script> = (0..6)
            .map(|i| tool_reply(&format!("t{i}"), "echo", "{}"))
            .collect();
        script.push(text_reply("done"));
        let client = ScriptedClient::new(script);
        let agent = agent(client, vec![Arc::new(EchoTool)]);
        let session = temp_session();
        run(&agent, &session, "go").await.0.unwrap();
        let s = session.lock().await;
        assert!(s
            .messages
            .iter()
            .any(|m| m.meta.source.as_deref() == Some(SOURCE_SILENT_TURN)));
    }

    #[tokio::test]
    async fn concurrent_submit_on_one_session_is_refused() {
        let client =
            ScriptedClient::new(vec![Script::Hang(vec![StreamEvent::TextDelta("x".into())])]);
        let agent = agent(client, vec![]);
        let session = temp_session();
        let (tx, mut rx) = mpsc::channel(64);
        let task = {
            let agent = agent.clone();
            let session = session.clone();
            tokio::spawn(async move { agent.submit_with_usage(session, "x", tx).await })
        };
        while let Some(ev) = rx.recv().await {
            if matches!(ev, AgentEvent::TextDelta(_)) {
                let (result, events) = run(&agent, &session, "second").await;
                assert!(result.unwrap_err().contains("already running"));
                assert_eq!(failed_code(&events).unwrap().1, "agent_busy");
                agent.interrupt();
            }
        }
        task.await.unwrap().unwrap();
    }

    struct ReadStub;

    #[async_trait]
    impl nocode_tools::Tool for ReadStub {
        fn name(&self) -> &'static str {
            "Read"
        }
        fn description(&self) -> &'static str {
            "read"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({ "type": "object" })
        }
        fn permission(&self) -> nocode_tools::PermissionKind {
            nocode_tools::PermissionKind::ReadOnly
        }
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &ToolContext,
        ) -> nocode_tools::ToolOutcome {
            nocode_tools::ToolOutcome::ok("contents")
        }
    }

    fn context_config(root: &std::path::Path) -> AgentConfig {
        AgentConfig {
            workspace: Some(root.to_path_buf()),
            context: Some(Arc::new(ContextConfig {
                provider: "zai".into(),
                memory_root: Some(root.join("memory")),
                ..Default::default()
            })),
            ..config()
        }
    }

    fn context_agent(client: Arc<ScriptedClient>, root: &std::path::Path) -> Arc<AgentHandle> {
        Arc::new(AgentHandle::new(
            client,
            vec![],
            Arc::new(ToolContext::new(root)),
            Arc::new(AlwaysAllowGate),
            context_config(root),
        ))
    }

    fn sources(messages: &[Message]) -> Vec<&str> {
        messages
            .iter()
            .filter_map(|m| m.meta.source.as_deref())
            .collect()
    }

    #[tokio::test]
    async fn context_announcements_enter_history_in_order() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("AGENTS.md"), "follow the house rules").unwrap();
        let client = ScriptedClient::new(vec![text_reply("one"), text_reply("two")]);
        let agent = context_agent(client.clone(), root.path());
        let session = temp_session();
        run(&agent, &session, "first").await.0.unwrap();
        run(&agent, &session, "second").await.0.unwrap();

        let s = session.lock().await;
        // 第二轮环境、模型、指令、日期都不重复
        assert_eq!(
            sources(&s.messages),
            vec![
                reminders::SOURCE_ENVIRONMENT,
                reminders::SOURCE_MODEL,
                reminders::SOURCE_CONTEXT_PREFIX,
                reminders::SOURCE_DATE,
            ]
        );
        drop(s);
        let requests = client.requests.lock().await;
        let first = &requests[0].messages;
        assert_eq!(first.len(), 5);
        assert!(first[0].text().contains("# Environment\n"));
        assert!(first[1]
            .text()
            .contains("You are powered by the model named zai/test-model."));
        assert!(first[2].text().contains("follow the house rules"));
        assert!(first[3].text().contains("Today's date is"));
        // 提醒冒泡到输入之前，模型最后读到的是真实输入
        assert_eq!(first[4].text(), "first");
        assert_eq!(requests[1].messages.last().unwrap().text(), "second");
        // 指令不进 system
        assert!(requests[0]
            .system_blocks
            .iter()
            .all(|b| !b.text.contains("house rules")));
        assert!(requests[0].system_blocks[2].text.contains("# Memory"));
    }

    #[tokio::test]
    async fn resumed_session_keeps_the_request_prefix_byte_identical() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("AGENTS.md"), "house rules").unwrap();
        let dir = root.path().join("sessions");
        let session = Session::create_in(dir.clone(), None, "zai".into(), "test-model".into());
        let id = session.id.clone();
        let session = Arc::new(Mutex::new(session));

        let client = ScriptedClient::new(vec![text_reply("one"), text_reply("two")]);
        run(
            &context_agent(client.clone(), root.path()),
            &session,
            "first",
        )
        .await
        .0
        .unwrap();

        let resumed = Arc::new(Mutex::new(Session::load_from(dir, &id).unwrap()));
        run(
            &context_agent(client.clone(), root.path()),
            &resumed,
            "second",
        )
        .await
        .0
        .unwrap();

        let requests = client.requests.lock().await;
        let body = |m: &Message| serde_json::to_string(&m.content).unwrap();
        for (index, message) in requests[0].messages.iter().enumerate() {
            assert_eq!(
                body(message),
                body(&requests[1].messages[index]),
                "index {index}"
            );
        }
        assert_eq!(requests[0].system_blocks, requests[1].system_blocks);
    }

    #[tokio::test]
    async fn restored_instructions_are_refreshed_in_place_on_resume() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("AGENTS.md"), "old rules").unwrap();
        let dir = root.path().join("sessions");
        let session = Session::create_in(dir.clone(), None, "zai".into(), "test-model".into());
        let id = session.id.clone();
        let session = Arc::new(Mutex::new(session));
        let client = ScriptedClient::new(vec![text_reply("one"), text_reply("two")]);
        run(
            &context_agent(client.clone(), root.path()),
            &session,
            "first",
        )
        .await
        .0
        .unwrap();

        std::fs::write(root.path().join("AGENTS.md"), "new rules").unwrap();
        let resumed = Arc::new(Mutex::new(Session::load_from(dir, &id).unwrap()));
        run(
            &context_agent(client.clone(), root.path()),
            &resumed,
            "second",
        )
        .await
        .0
        .unwrap();

        let requests = client.requests.lock().await;
        let prefix: Vec<&Message> = requests[1]
            .messages
            .iter()
            .filter(|m| m.meta.source.as_deref() == Some(reminders::SOURCE_CONTEXT_PREFIX))
            .collect();
        assert_eq!(prefix.len(), 1);
        assert!(prefix[0].text().contains("new rules"));
    }

    #[tokio::test]
    async fn compaction_restores_files_and_restates_announcements() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("notes.txt");
        std::fs::write(&file, "remember me").unwrap();
        let read_call = |id: &str| {
            tool_reply(
                id,
                "Read",
                &json!({ "file_path": file.display().to_string() }).to_string(),
            )
        };
        let client = ScriptedClient::new(vec![
            read_call("t1"),
            text_reply("read it"),
            text_reply("<summary>short</summary>"),
        ]);
        let tools = Arc::new(ToolContext::new(root.path()));
        let agent = Arc::new(AgentHandle::new(
            client.clone(),
            vec![Arc::new(ReadStub)],
            tools.clone(),
            Arc::new(AlwaysAllowGate),
            context_config(root.path()),
        ));
        let session = temp_session();
        run(&agent, &session, "go").await.0.unwrap();
        // 摘要掉的文件也留着读取记录：压缩之后要清掉，补回了全文的文件要记上
        let gone = root.path().join("gone.txt");
        std::fs::write(&gone, "summarized away").unwrap();
        let session_tools = tools.for_turn(
            CancellationToken::new(),
            Some(session.lock().await.id.clone()),
        );
        let revision =
            nocode_tools::text_io::Revision::from_metadata(&std::fs::metadata(&gone).unwrap());
        session_tools.session().read_files.lock().unwrap().set(
            nocode_tools::read_state::ReadFileEntry::after_write(
                "Write",
                &gone,
                "summarized away".into(),
                &revision,
            ),
        );
        let (tx, _rx) = mpsc::channel(32);
        agent.compact(session.clone(), None, tx).await.unwrap();
        {
            let state = session_tools.session();
            let read_files = state.read_files.lock().unwrap();
            assert!(read_files.get(&gone).is_none());
            assert!(read_files
                .get(&file)
                .is_some_and(|entry| entry.is_strict_full_read()));
        }

        let s = session.lock().await;
        // 手动压缩没有保留段：摘要之前不放公告，附件紧跟摘要
        assert_eq!(
            s.messages[0].meta.source.as_deref(),
            Some(message_source::COMPACT_SUMMARY)
        );
        assert_eq!(
            sources(&s.messages[1..]),
            vec![
                reminders::SOURCE_FILE_RESTORE,
                reminders::SOURCE_ENVIRONMENT,
                reminders::SOURCE_MODEL,
            ]
        );
        assert!(s.messages[1].text().contains("1\tremember me"));
        assert!(s.messages[2].text().contains("# Environment\n"));

        let loaded =
            Session::load_from(s.transcript_path().parent().unwrap().to_path_buf(), &s.id).unwrap();
        assert_eq!(loaded.messages.len(), s.messages.len());
        assert_eq!(loaded.runtime.resumed_messages, s.messages.len());
    }

    #[tokio::test]
    async fn the_memory_index_in_the_prefix_counts_as_read() {
        let root = tempfile::tempdir().unwrap();
        let index = root.path().join("memory").join("MEMORY.md");
        std::fs::create_dir_all(index.parent().unwrap()).unwrap();
        std::fs::write(&index, "- [A](a.md) — hook\n").unwrap();
        let input = json!({
            "file_path": index.display().to_string(),
            "old_string": "hook",
            "new_string": "hooked",
        });
        let client = ScriptedClient::new(vec![
            tool_reply("t1", "Edit", &input.to_string()),
            text_reply("done"),
            text_reply("<summary>short</summary>"),
        ]);
        let tools = Arc::new(ToolContext::new(root.path()));
        let agent = Arc::new(AgentHandle::new(
            client.clone(),
            vec![Arc::new(nocode_tools::edit::EditTool)],
            tools.clone(),
            Arc::new(AlwaysAllowGate),
            context_config(root.path()),
        ));
        let session = temp_session();
        run(&agent, &session, "go").await.0.unwrap();
        // 没先 Read 也能改：前缀里就是它的全文
        assert_eq!(
            std::fs::read_to_string(&index).unwrap(),
            "- [A](a.md) — hooked\n"
        );

        // 压缩后前缀照样重发，记录跟着留下
        let (tx, _rx) = mpsc::channel(32);
        agent.compact(session.clone(), None, tx).await.unwrap();
        let session_tools = tools.for_turn(
            CancellationToken::new(),
            Some(session.lock().await.id.clone()),
        );
        let state = session_tools.session();
        let read_files = state.read_files.lock().unwrap();
        assert_eq!(
            read_files
                .get(&index)
                .and_then(|entry| entry.tool.as_deref()),
            Some(nocode_tools::read_state::CONTEXT_SOURCE)
        );
    }

    #[tokio::test]
    async fn attachments_enter_history_and_unsupported_media_degrades() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "attached text").unwrap();
        std::fs::write(root.path().join("a.png"), b"png").unwrap();
        let client = ScriptedClient::new(vec![text_reply("ok")]);
        let agent = Arc::new(AgentHandle::new(
            client.clone(),
            vec![],
            Arc::new(ToolContext::new(root.path())),
            Arc::new(AlwaysAllowGate),
            AgentConfig {
                input_format: Some(nocode_providers::catalog::InputFormat {
                    supports_text: true,
                    ..Default::default()
                }),
                ..config()
            },
        ));
        let session = temp_session();
        let (tx, _rx) = mpsc::channel(32);
        let attachment = |kind: &str, path: &str| nocode_protocol::TurnAttachment {
            kind: kind.into(),
            path: Some(path.into()),
            ..Default::default()
        };
        agent
            .submit_with_attachments(
                session.clone(),
                "look",
                vec![attachment("file", "a.txt"), attachment("image", "a.png")],
                None,
                tx,
            )
            .await
            .unwrap();

        let s = session.lock().await;
        // 历史保留原始媒体，降级只发生在请求投影
        assert!(matches!(
            s.messages[0].content[1],
            ContentBlock::Image { .. }
        ));
        assert_eq!(
            s.messages[1].meta.source.as_deref(),
            Some(reminders::SOURCE_PROMPT_ATTACHMENT)
        );
        let requests = client.requests.lock().await;
        assert!(requests[0].messages[0].text().contains("1\tattached text"));
        let last = requests[0].messages.last().unwrap();
        assert!(
            last.text().contains("does not support image input"),
            "{}",
            last.text()
        );
    }

    #[tokio::test]
    async fn current_attachment_over_the_media_budget_fails_the_turn() {
        let client = ScriptedClient::new(vec![text_reply("never")]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        let (tx, mut rx) = mpsc::channel(32);
        let input = UserInput {
            text: "big".into(),
            images: vec![nocode_providers::ImageData {
                media_type: "image/png".into(),
                data: "a".repeat(media::DEFAULT_MODEL_REQUEST_MEDIA_BUDGET_BYTES + 1),
            }],
            ..Default::default()
        };
        let result = agent.submit_input(session, input, None, tx).await;
        assert_eq!(
            result.unwrap_err(),
            media::MEDIA_BUDGET_CURRENT_ATTACHMENT_TOO_LARGE_ERROR
        );
        assert!(client.requests.lock().await.is_empty());
        let mut code = None;
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::TurnFailed { code: failed, .. } = event {
                code = Some(failed);
            }
        }
        assert_eq!(
            code.as_deref(),
            Some(media::MEDIA_BUDGET_CURRENT_ATTACHMENT_TOO_LARGE_ERROR_CODE)
        );
    }

    #[tokio::test]
    async fn compaction_retries_once_without_media_when_the_provider_rejects_it() {
        let client = ScriptedClient::new(vec![
            text_reply("seen"),
            Script::OpenError(ProviderError::Http {
                status: 413,
                body: "request image too large".into(),
            }),
            text_reply("<summary>short</summary>"),
        ]);
        let agent = agent(client.clone(), vec![]);
        let session = temp_session();
        let input = UserInput {
            text: "with picture".into(),
            images: vec![nocode_providers::ImageData {
                media_type: "image/png".into(),
                data: "QQ==".into(),
            }],
            ..Default::default()
        };
        let (tx, _rx) = mpsc::channel(32);
        agent
            .submit_input(session.clone(), input, None, tx)
            .await
            .unwrap();
        let (tx, _rx) = mpsc::channel(32);
        let outcome = agent.compact(session.clone(), None, tx).await.unwrap();
        assert!(
            matches!(outcome, CompactOutcome::Compacted { .. }),
            "{outcome:?}"
        );
        let requests = client.requests.lock().await;
        assert!(requests[1].messages[0]
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Image { .. })));
        assert_eq!(
            requests[2].messages[0].content[1],
            ContentBlock::Text {
                text: "[image]".into()
            }
        );
    }

    #[tokio::test]
    async fn subagent_gets_its_own_system_prompt_without_git_or_memory() {
        let root = tempfile::tempdir().unwrap();
        let client = ScriptedClient::new(vec![text_reply("report")]);
        let agent = Arc::new(AgentHandle::new(
            client.clone(),
            vec![],
            Arc::new(ToolContext::new(root.path())),
            Arc::new(AlwaysAllowGate),
            AgentConfig {
                subagent: true,
                system_extras: vec!["Find the bug.".into()],
                ..context_config(root.path())
            },
        ));
        let session = temp_session();
        run(&agent, &session, "go").await.0.unwrap();
        let requests = client.requests.lock().await;
        assert_eq!(requests[0].system_blocks.len(), 2);
        assert!(requests[0].system_blocks[1]
            .text
            .starts_with("\nFind the bug.\n\nMessages from the agent"));
        let s = session.lock().await;
        assert!(!sources(&s.messages).contains(&reminders::SOURCE_SESSION_CONTEXT));
    }

    mod anomaly_turns;
    mod automation_turns;
    mod queue_turns;
    mod task_notification_turns;
}
