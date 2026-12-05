//! 会话：消息历史 + JSONL 持久化。
//!
//! 文件布局：`$NOCODE_DATA_DIR|~/.nocode /sessions/<session_id>.jsonl`
//! 每行一条 [`SessionRecord`]，只追加不改写。
//!
//! 消息和压缩边界都是带 id 的节点，靠 `parent` 串成树，分支头指向活动分支末端。
//! 回退只追加一条 [`SessionRecord::Rewind`] 移动分支头，旧分支留在文件里；
//! 恢复 = 回放全部记录后从分支头沿 `parent` 走出活动分支（[`Transcript`]）。
//! 没有 id 或 `parent` 的旧记录按文件顺序线性相连，旧会话照常加载。

use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nocode_providers::{ContentBlock, Message, Role};
use serde::{Deserialize, Serialize};

use crate::checkpoints::Checkpoint;
use crate::goals::{GoalVerificationEntry, SessionGoal, MAX_RETAINED_GOAL_VERIFICATIONS};

/// 恢复时补给悬空 tool_use 的结果文本（进程在工具执行中退出）。
pub const INTERRUPTED_TOOL_RESULT: &str = "[Tool execution was interrupted before resume]";

/// 普通 fork 的会话类型。
pub const TASK_TYPE_FORK: &str = "fork";

/// 划词辅助对话：继承父会话的上下文，不进任务列表。
pub const TASK_TYPE_SELECTION_SIDE_CHAT: &str = "selection_side_chat";

/// 标题来源。`custom` 是用户显式重命名，自动标题永不覆盖。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    #[default]
    Default,
    FirstInput,
    Generated,
    Custom,
}

impl TitleSource {
    /// 线上和文件里的写法。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::FirstInput => "first_input",
            Self::Generated => "generated",
            Self::Custom => "custom",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionRecord {
    Meta {
        session_id: String,
        created_at: String,
        workspace: Option<String>,
        #[serde(default)]
        provider: Option<String>,
        #[serde(default)]
        model: Option<String>,
        /// fork 的父会话。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// `fork`；普通会话缺省。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_type: Option<String>,
        /// fork 在父会话里的落点消息。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fork_target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title_source: Option<TitleSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },
    Message {
        message: Message,
    },
    /// 压缩边界：回放到这里时用摘要、保留尾部与补回附件替换此前全部历史。
    /// 一行写入即原子提交，之前的原始记录留作完整转录，回退时还能回到边界之前。
    Compaction {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<String>,
        trigger: String,
        timestamp: String,
        summary: Message,
        #[serde(default)]
        preserved: Vec<Message>,
        #[serde(default)]
        tokens_before: u64,
        /// 摘要之前的请求前公告。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        leading: Vec<Message>,
        /// 保留尾部之后的补回附件。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<Message>,
    },
    /// 分支头移动：`head` 之后的节点不再属于活动分支，但仍留在文件里。
    Rewind {
        rewind_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<String>,
        target: String,
        generation: u64,
        timestamp: String,
    },
    Title {
        title: String,
        source: TitleSource,
        timestamp: String,
    },
    /// 显式切换模型。
    Model {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        timestamp: String,
    },
    /// 显式切换权限模式。
    Mode {
        mode: String,
        timestamp: String,
    },
    /// 一次文件变更的快照索引；内容在产物目录，文件丢失时回退报不可用。
    Checkpoint {
        checkpoint: Checkpoint,
        timestamp: String,
    },
    /// 文件级回退已生效的检查点。只留作记录，回放不读。
    FileRewind {
        rewind_id: String,
        checkpoint_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_message: Option<String>,
        timestamp: String,
    },
    /// 会话目标的最新状态，`None` 是清除。目标不属于某条分支，回放取最后一条，回退不动它。
    Goal {
        #[serde(default)]
        goal: Option<SessionGoal>,
        timestamp: String,
    },
    /// 一次目标完成校验的结果。
    GoalVerification {
        verification: GoalVerificationEntry,
        timestamp: String,
    },
    /// 一次主回合请求的上下文来源分解，连同当时的上下文占用。不属于某条分支，回放取最后一条。
    ContextUsage {
        context_tokens: u64,
        breakdown: Vec<nocode_protocol::ContextUsageBreakdownItem>,
        timestamp: String,
    },
    /// 一条命令（一轮输入、手动压缩）的结局：`completed`、`error`、`interrupted`，
    /// 先落盘再广播状态（原版 `persistDurableSessionEvent`）。列表取最后一条显示出错点；
    /// 带 `error` 的回放时还原成错误行，挂在写入时的分支头后面，那一段被回退掉就不显示。
    Outcome {
        outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<nocode_protocol::TurnFailed>,
        timestamp: String,
    },
    /// 新版本写入的未知记录，旧版本读取时跳过。
    #[serde(other)]
    Unknown,
}

/// 会话元数据（侧栏/过滤用）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SessionMeta {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_source: Option<TitleSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_type: Option<String>,
    /// 最后一条 [`SessionRecord::Outcome`]：`completed`、`error`、`interrupted`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<String>,
}

/// 回放用的失败记录，见 [`SessionRecord::Outcome`]。
#[derive(Debug, Clone)]
pub struct RecordedFailure {
    pub error: nocode_protocol::TurnFailed,
    pub timestamp: String,
}

/// 一次标题变化。
#[derive(Debug, Clone)]
pub struct TitleChange {
    pub session_id: String,
    pub title: String,
    pub previous: Option<String>,
    pub source: TitleSource,
}

/// 标题变了时的回调，由会话总线挂上，好让侧栏不等刷新就换标题。
#[derive(Clone)]
pub struct TitleListener(pub Arc<dyn Fn(TitleChange) + Send + Sync>);

impl std::fmt::Debug for TitleListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TitleListener")
    }
}

/// 不落盘的会话运行状态。
#[derive(Debug, Clone, Default)]
pub struct SessionRuntime {
    /// 首轮冻结的系统提示词：(模型, 分段)。按模型失效，避免每次请求破坏缓存前缀。
    pub system_blocks: Option<(String, Vec<nocode_providers::SystemBlock>)>,
    /// 连续自动压缩失败次数（熔断）。
    pub compact_failures: u32,
    /// 运行中输入的队列；由驱动 turn 的一方挂上，换 agent 也跟着会话走。
    pub input_queue: Option<std::sync::Arc<crate::input_queue::SessionInputQueue>>,
    /// 会话首次请求时读取的上下文来源。
    pub context: Option<crate::context::announcements::ContextState>,
    /// 恢复时从磁盘读到的消息条数；压缩补回按读取时间给这部分排序。
    pub resumed_messages: usize,
    /// 活动分支上最近一条用户输入，文件检查点挂在它名下。
    pub last_prompt_id: Option<String>,
    /// 本会话的记忆抽取调度器，首次调度时创建。
    pub memory_extraction: Option<Arc<crate::memory_extraction::ProjectMemoryExtractionScheduler>>,
    /// turn 进行中发生的目标状态变化说明，见 [`crate::goals::push_goal_state_change`]。
    pub pending_goal_reminder: Option<String>,
    /// 这个内存会话已经收口过恢复时的目标状态，见 [`crate::goals::restore_goal_state`]。
    pub goal_restored: bool,
    /// 见 [`TitleListener`]。
    pub title_listener: Option<TitleListener>,
}

/// 压缩后的历史：公告 → 摘要 → 保留尾部 → 补回附件。
#[derive(Debug, Clone)]
pub struct CompactionParts {
    pub leading: Vec<Message>,
    pub summary: Message,
    pub preserved: Vec<Message>,
    pub attachments: Vec<Message>,
}

/// 压缩边界节点。
#[derive(Debug, Clone)]
pub struct CompactionNode {
    pub trigger: String,
    pub timestamp: String,
    pub tokens_before: u64,
    pub parts: CompactionParts,
}

/// 树节点的内容。
#[derive(Debug, Clone)]
pub enum NodeBody {
    Message(Box<Message>),
    Compaction(Box<CompactionNode>),
}

/// 树节点：一条消息或一个压缩边界。
#[derive(Debug, Clone)]
pub struct Node {
    pub id: String,
    pub parent: Option<String>,
    pub body: NodeBody,
}

/// 活动分支上的一条消息。压缩节点展开成公告、摘要、补回附件；保留尾部已经以原消息
/// 出现在边界之前，不重复。
#[derive(Debug, Clone)]
pub struct BranchEntry {
    pub id: String,
    pub message: Message,
    /// 所属节点在 [`Transcript::active_nodes`] 里的下标。
    pub node: usize,
    /// 回退到这条之前时的新分支头。
    pub head_before: Option<String>,
    /// 这条是压缩边界（摘要）时的边界 id。
    pub boundary: Option<String>,
}

/// 回退判定的时间线条目：消息或检查点，或一个压缩边界。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindItem {
    pub id: String,
    pub boundary: Option<String>,
}

/// 文件里读到的会话级字段。
#[derive(Debug, Clone, Default)]
struct TranscriptMeta {
    workspace: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    mode: Option<String>,
    title: Option<String>,
    title_source: TitleSource,
    parent_id: Option<String>,
    task_type: Option<String>,
    fork_target: Option<String>,
}

/// 回放结果：完整节点表 + 分支头 + 检查点索引。
#[derive(Debug, Default)]
pub struct Transcript {
    nodes: Vec<Node>,
    index: HashMap<String, usize>,
    head: Option<String>,
    generation: u64,
    checkpoints: Vec<Checkpoint>,
    /// 按写入顺序的检查点与压缩边界，判断检查点是否被压缩覆盖。
    timeline: Vec<RewindItem>,
    /// 最近一次会话回退：(切回的分支头, 目标消息)。
    last_rewind: Option<(Option<String>, String)>,
    meta: TranscriptMeta,
    goal: Option<SessionGoal>,
    goal_verifications: Vec<GoalVerificationEntry>,
    context_breakdown: Option<(u64, Vec<nocode_protocol::ContextUsageBreakdownItem>)>,
    /// 失败的结局，按写入时的分支头；同一个分支头只留最后一次。
    failures: Vec<(Option<String>, RecordedFailure)>,
}

impl Transcript {
    fn read(file: &Path, id: &str) -> Result<Self, String> {
        let text =
            std::fs::read_to_string(file).map_err(|e| format!("cannot read session {id}: {e}"))?;
        Ok(Self::parse(&text, id))
    }

    /// 读到字节上界为止。上界可能切在半行上，那一行按坏记录跳过。
    pub fn read_upto(file: &Path, upto: Option<u64>) -> Result<Self, String> {
        let id = file.file_stem().unwrap_or_default().to_string_lossy();
        let bytes = std::fs::read(file).map_err(|e| format!("cannot read session {id}: {e}"))?;
        let end = upto.map_or(bytes.len(), |bound| (bound as usize).min(bytes.len()));
        Ok(Self::parse(&String::from_utf8_lossy(&bytes[..end]), &id))
    }

    fn parse(text: &str, id: &str) -> Self {
        let mut transcript = Self::default();
        for (index, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            // 写入中途崩溃会留下半行；一行坏记录不能让整个会话打不开
            match serde_json::from_str::<SessionRecord>(line) {
                Ok(record) => transcript.apply(index + 1, record),
                Err(e) => {
                    tracing::warn!("session {id}: skip bad record at line {}: {e}", index + 1)
                }
            }
        }
        transcript
    }

    fn apply(&mut self, line: usize, record: SessionRecord) {
        match record {
            SessionRecord::Meta {
                workspace,
                provider,
                model,
                parent_id,
                task_type,
                fork_target,
                title,
                title_source,
                mode,
                ..
            } => {
                self.meta = TranscriptMeta {
                    workspace,
                    provider,
                    model,
                    mode,
                    title,
                    title_source: title_source.unwrap_or_default(),
                    parent_id,
                    task_type,
                    fork_target,
                };
            }
            SessionRecord::Message { mut message } => {
                if message.role == Role::Assistant && message.meta.model.is_some() {
                    self.meta.model.clone_from(&message.meta.model);
                }
                let id = message
                    .meta
                    .id
                    .clone()
                    .unwrap_or_else(|| format!("legacy-{line}"));
                let parent = self.resolve_parent(message.meta.parent.take());
                message.meta.id = Some(id.clone());
                message.meta.parent.clone_from(&parent);
                self.attach(id, parent, NodeBody::Message(Box::new(message)));
            }
            SessionRecord::Compaction {
                id,
                parent,
                trigger,
                timestamp,
                summary,
                preserved,
                tokens_before,
                leading,
                attachments,
            } => {
                let id = id.unwrap_or_else(|| format!("legacy-compact-{line}"));
                let parent = self.resolve_parent(parent);
                self.timeline.push(RewindItem {
                    id: format!("compact_boundary:{id}"),
                    boundary: Some(id.clone()),
                });
                let parts = CompactionParts {
                    leading,
                    summary,
                    preserved,
                    attachments,
                };
                let node = CompactionNode {
                    trigger,
                    timestamp,
                    tokens_before,
                    parts,
                };
                self.attach(id, parent, NodeBody::Compaction(Box::new(node)));
            }
            SessionRecord::Rewind {
                head,
                target,
                generation,
                ..
            } => {
                // 分支头指向丢失的节点时保持原分支，别把会话清空
                match head {
                    Some(id) if !self.index.contains_key(&id) => {
                        tracing::warn!("session rewind head {id} is missing at line {line}");
                        return;
                    }
                    head => {
                        self.last_rewind = Some((head.clone(), target));
                        self.head = head;
                    }
                }
                self.generation = generation;
            }
            SessionRecord::Title { title, source, .. } => {
                self.meta.title = Some(title);
                self.meta.title_source = source;
            }
            SessionRecord::Model {
                provider, model, ..
            } => {
                if provider.is_some() {
                    self.meta.provider = provider;
                }
                if model.is_some() {
                    self.meta.model = model;
                }
            }
            SessionRecord::Mode { mode, .. } => self.meta.mode = Some(mode),
            SessionRecord::Checkpoint { checkpoint, .. } => {
                self.timeline.push(RewindItem {
                    id: checkpoint.target().to_string(),
                    boundary: None,
                });
                self.checkpoints.push(checkpoint);
            }
            SessionRecord::FileRewind { .. } => {}
            SessionRecord::Goal { goal, .. } => self.goal = goal,
            SessionRecord::GoalVerification { verification, .. } => {
                self.goal_verifications.push(verification);
            }
            SessionRecord::ContextUsage {
                context_tokens,
                breakdown,
                ..
            } => self.context_breakdown = Some((context_tokens, breakdown)),
            SessionRecord::Outcome {
                head,
                error: Some(error),
                timestamp,
                ..
            } => {
                self.failures.retain(|(at, _)| *at != head);
                self.failures
                    .push((head, RecordedFailure { error, timestamp }));
            }
            SessionRecord::Outcome { .. } => {}
            SessionRecord::Unknown => {}
        }
    }

    /// 分支头停在 `head`（`None` 是还没有任何节点）时失败的那一轮。
    pub fn failure_at(&self, head: Option<&str>) -> Option<&RecordedFailure> {
        self.failures
            .iter()
            .find(|(at, _)| at.as_deref() == head)
            .map(|(_, failure)| failure)
    }

    /// 没写 `parent` 的旧记录、父节点那一行写失败的记录都接在文件顺序的前一个节点上，
    /// 否则活动分支会从断点截断。
    fn resolve_parent(&self, parent: Option<String>) -> Option<String> {
        parent
            .filter(|id| self.index.contains_key(id))
            .or_else(|| self.head.clone())
    }

    fn attach(&mut self, id: String, parent: Option<String>, body: NodeBody) {
        self.index.insert(id.clone(), self.nodes.len());
        self.head = Some(id.clone());
        self.nodes.push(Node { id, parent, body });
    }

    /// 活动分支的节点，根在前。包含被压缩覆盖的节点。
    pub fn active_nodes(&self) -> Vec<&Node> {
        self.chain_from(self.head.as_deref())
    }

    fn chain_from(&self, head: Option<&str>) -> Vec<&Node> {
        let mut chain = Vec::new();
        let mut cursor = head;
        while let Some(id) = cursor {
            let Some(&at) = self.index.get(id) else {
                break;
            };
            let node = &self.nodes[at];
            chain.push(node);
            // 损坏的 parent 成环时停下
            if chain.len() > self.nodes.len() {
                break;
            }
            cursor = node.parent.as_deref();
        }
        chain.reverse();
        chain
    }

    /// 首条用户输入是否被编辑过：最近一次回退切掉了全部用户输入，或目标就是 `message_id`。
    pub fn first_query_edited(&self, message_id: Option<&str>) -> bool {
        let Some((head, target)) = &self.last_rewind else {
            return false;
        };
        if message_id == Some(target.as_str()) {
            return true;
        }
        !self
            .chain_from(head.as_deref())
            .iter()
            .any(|node| match &node.body {
                NodeBody::Message(message) => crate::rewind::is_rewindable_prompt(message),
                NodeBody::Compaction(_) => true,
            })
    }

    /// 活动分支展开成消息列表，压缩边界之前的原始消息也在内。
    pub fn branch(&self) -> Vec<BranchEntry> {
        let mut entries = Vec::new();
        for (node, item) in self.active_nodes().into_iter().enumerate() {
            let entry = |message: &Message, boundary: Option<String>| BranchEntry {
                id: message.meta.id.clone().unwrap_or_default(),
                message: message.clone(),
                node,
                head_before: item.parent.clone(),
                boundary,
            };
            match &item.body {
                NodeBody::Message(message) => entries.push(entry(message, None)),
                NodeBody::Compaction(compaction) => {
                    let parts = &compaction.parts;
                    entries.extend(parts.leading.iter().map(|m| entry(m, None)));
                    entries.push(entry(&parts.summary, Some(item.id.clone())));
                    entries.extend(parts.attachments.iter().map(|m| entry(m, None)));
                }
            }
        }
        entries
    }

    /// 从最后一个压缩边界开始的 provider 历史。
    pub fn provider_history(&self) -> Vec<Message> {
        let mut messages = Vec::new();
        for node in self.active_nodes() {
            match &node.body {
                NodeBody::Message(message) => messages.push(message.as_ref().clone()),
                NodeBody::Compaction(compaction) => {
                    let parts = &compaction.parts;
                    messages.clear();
                    messages.extend(parts.leading.iter().cloned());
                    messages.push(parts.summary.clone());
                    messages.extend(parts.preserved.iter().cloned());
                    messages.extend(parts.attachments.iter().cloned());
                }
            }
        }
        messages
    }

    /// 全部检查点，含已被回退丢弃的分支上的，按创建顺序。
    pub fn checkpoints(&self) -> &[Checkpoint] {
        &self.checkpoints
    }

    /// 检查点与压缩边界的时间线。
    pub fn timeline(&self) -> &[RewindItem] {
        &self.timeline
    }

    /// 会话目标。
    pub fn goal(&self) -> Option<&SessionGoal> {
        self.goal.as_ref()
    }

    /// 目标校验记录，旧的在前。
    pub fn goal_verifications(&self) -> &[GoalVerificationEntry] {
        &self.goal_verifications
    }

    /// 活动分支上最近一条用户输入。
    fn last_prompt_id(&self) -> Option<String> {
        self.active_nodes()
            .iter()
            .rev()
            .find_map(|node| match &node.body {
                NodeBody::Message(message) if crate::rewind::is_turn_prompt(message) => {
                    Some(node.id.clone())
                }
                _ => None,
            })
    }
}

#[derive(Debug, Clone)]
pub struct Session {
    pub id: String,
    pub workspace: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// 权限模式（[`crate::CollabMode`] 的字符串形式）。
    pub mode: Option<String>,
    pub title: Option<String>,
    pub title_source: TitleSource,
    /// fork 的父会话。
    pub parent_id: Option<String>,
    /// `fork`、`selection_side_chat`；普通会话为 None。
    pub task_type: Option<String>,
    /// fork 在父会话里的落点消息。
    pub fork_target: Option<String>,
    pub messages: Vec<Message>,
    /// 会话目标。
    pub goal: Option<SessionGoal>,
    /// 最近的目标校验记录，旧的在前。
    pub goal_verifications: Vec<GoalVerificationEntry>,
    /// 最近一次主回合请求的上下文来源分解，连同当时的上下文占用。订阅快照按占用对齐：
    /// 之后压缩、撤销或打断改过历史就对不上，不拿旧比例充数。
    pub context_breakdown: Option<(u64, Vec<nocode_protocol::ContextUsageBreakdownItem>)>,
    pub runtime: SessionRuntime,
    /// 活动分支末端节点。
    head: Option<String>,
    branch_generation: u64,
    file: PathBuf,
}

impl Session {
    fn blank(id: String, file: PathBuf) -> Self {
        Self {
            id,
            workspace: None,
            provider: None,
            model: None,
            mode: None,
            title: None,
            title_source: TitleSource::Default,
            parent_id: None,
            task_type: None,
            fork_target: None,
            messages: Vec::new(),
            goal: None,
            goal_verifications: Vec::new(),
            context_breakdown: None,
            runtime: SessionRuntime::default(),
            head: None,
            branch_generation: 0,
            file,
        }
    }

    /// 新会话（同时落盘 meta）。
    pub fn create(workspace: Option<String>, provider: String, model: String) -> Self {
        Self::create_in(sessions_dir(), workspace, provider, model)
    }

    /// 指定目录创建（测试与多实例用）。
    pub fn create_in(
        dir: PathBuf,
        workspace: Option<String>,
        provider: String,
        model: String,
    ) -> Self {
        let id = new_session_id();
        let file = dir.join(format!("{id}.jsonl"));
        let mut session = Self::blank(id, file);
        session.workspace = workspace;
        session.provider = Some(provider.clone());
        session.model = Some(model.clone());
        session.append_record(&SessionRecord::Meta {
            session_id: session.id.clone(),
            created_at: chrono::Local::now().to_rfc3339(),
            workspace: session.workspace.clone(),
            provider: Some(provider),
            model: Some(model),
            parent_id: None,
            task_type: None,
            fork_target: None,
            title: None,
            title_source: None,
            mode: None,
        });
        session
    }

    /// 从 JSONL 恢复。
    pub fn load(id: &str) -> Result<Self, String> {
        Self::load_from(sessions_dir(), id)
    }

    /// 从指定目录恢复。
    pub fn load_from(dir: PathBuf, id: &str) -> Result<Self, String> {
        let file = dir.join(format!("{id}.jsonl"));
        let transcript = Transcript::read(&file, id)?;
        let mut session = Self::blank(id.to_string(), file);
        let meta = transcript.meta.clone();
        session.workspace = meta.workspace;
        session.provider = meta.provider;
        session.model = meta.model;
        session.mode = meta.mode;
        session.title = meta.title;
        session.title_source = meta.title_source;
        session.parent_id = meta.parent_id;
        session.task_type = meta.task_type;
        session.fork_target = meta.fork_target;
        session.goal = transcript.goal.clone();
        session.goal_verifications =
            retained_verifications(&transcript.goal_verifications).to_vec();
        session.context_breakdown = transcript.context_breakdown.clone();
        session.adopt_branch(&transcript);
        session.close_dangling_tool_calls();
        session.runtime.resumed_messages = session.messages.len();
        Ok(session)
    }

    /// 重新读取文件里的完整转录。
    pub fn read_transcript(&self) -> Result<Transcript, String> {
        Transcript::read(&self.file, &self.id)
    }

    fn adopt_branch(&mut self, transcript: &Transcript) {
        self.messages = transcript.provider_history();
        self.head.clone_from(&transcript.head);
        self.branch_generation = transcript.generation;
        self.runtime.last_prompt_id = transcript.last_prompt_id();
    }

    /// 活动分支末端节点。
    pub fn head(&self) -> Option<&str> {
        self.head.as_deref()
    }

    /// 已提交的回退次数。
    #[cfg(test)]
    pub fn branch_generation(&self) -> u64 {
        self.branch_generation
    }

    /// 提交一次分支移动并重建派生状态：压缩与用量都不能带回旧分支。
    /// 记录写不进去时什么都不改。
    pub(crate) fn commit_rewind(
        &mut self,
        rewind_id: &str,
        target: &str,
        head: Option<String>,
    ) -> Result<u64, String> {
        let generation = self.branch_generation + 1;
        self.try_append(&SessionRecord::Rewind {
            rewind_id: rewind_id.to_string(),
            head,
            target: target.to_string(),
            generation,
            timestamp: chrono::Local::now().to_rfc3339(),
        })
        .map_err(|e| format!("cannot persist rewind of session {}: {e}", self.id))?;
        let transcript = self.read_transcript()?;
        self.adopt_branch(&transcript);
        self.close_dangling_tool_calls();
        self.runtime.compact_failures = 0;
        self.runtime.resumed_messages = self.runtime.resumed_messages.min(self.messages.len());
        // 回退不重新加载上下文：保留会话开始时读到的内容，只把已恢复的公告对齐
        if let Some(state) = self.runtime.context.take() {
            state.refresh_restored(&mut self.messages);
            self.runtime.context = Some(state);
        }
        Ok(generation)
    }

    /// 记录显式切换的模型，恢复时用它。
    pub fn set_model(&mut self, provider: Option<String>, model: Option<String>) {
        if provider.is_none() && model.is_none() {
            return;
        }
        if (provider.is_none() || provider == self.provider)
            && (model.is_none() || model == self.model)
        {
            return;
        }
        self.append_record(&SessionRecord::Model {
            provider: provider.clone(),
            model: model.clone(),
            timestamp: chrono::Local::now().to_rfc3339(),
        });
        if provider.is_some() {
            self.provider = provider;
        }
        if model.is_some() {
            self.model = model;
        }
    }

    /// 记录权限模式，恢复时用它。
    pub fn set_mode(&mut self, mode: &str) {
        if self.mode.as_deref() == Some(mode) {
            return;
        }
        self.append_record(&SessionRecord::Mode {
            mode: mode.to_string(),
            timestamp: chrono::Local::now().to_rfc3339(),
        });
        self.mode = Some(mode.to_string());
    }

    /// 记一条命令的结局，见 [`SessionRecord::Outcome`]。
    pub fn record_outcome(&self, outcome: &str, error: Option<nocode_protocol::TurnFailed>) {
        self.append_record(&SessionRecord::Outcome {
            outcome: outcome.to_string(),
            head: self.head.clone(),
            error,
            timestamp: chrono::Local::now().to_rfc3339(),
        });
    }

    /// 见 [`Transcript::first_query_edited`]。
    pub fn first_query_edited(&self, message_id: Option<&str>) -> bool {
        // 没回退过的会话不用读文件
        self.branch_generation > 0
            && self
                .read_transcript()
                .is_ok_and(|transcript| transcript.first_query_edited(message_id))
    }

    /// 写标题记录与列表用的副本，再告诉挂着的监听方。
    pub fn set_title(&mut self, title: &str, source: TitleSource) {
        self.append_record(&SessionRecord::Title {
            title: title.to_string(),
            source,
            timestamp: chrono::Local::now().to_rfc3339(),
        });
        let unchanged = self.title.as_deref() == Some(title) && self.title_source == source;
        let previous = self.title.replace(title.to_string());
        self.title_source = source;
        self.write_title_copy();
        if let Some(listener) = self.runtime.title_listener.as_ref().filter(|_| !unchanged) {
            (listener.0)(TitleChange {
                session_id: self.id.clone(),
                title: title.to_string(),
                previous,
                source,
            });
        }
    }

    /// 列表只读每个文件的首行，标题另存一份，省得扫描全部转录。写失败时列表缺标题，
    /// 转录里的记录仍是准的。
    fn write_title_copy(&self) {
        let body = serde_json::json!({ "title": self.title, "title_source": self.title_source });
        let path = title_copy_path(&self.file);
        if let Err(e) = write_atomic(&path, body.to_string().as_bytes()) {
            tracing::warn!("session {}: cannot write title copy: {e}", self.id);
        }
    }

    /// 写入目标的新状态；`None` 清除。
    pub fn store_goal(&mut self, goal: Option<SessionGoal>) {
        self.append_record(&SessionRecord::Goal {
            goal: goal.clone(),
            timestamp: chrono::Local::now().to_rfc3339(),
        });
        self.goal = goal;
    }

    /// 就地修改目标，`update` 返回 true 时写入。没有目标时返回 false。
    pub fn update_goal(&mut self, update: impl FnOnce(&mut SessionGoal) -> bool) -> bool {
        let Some(mut goal) = self.goal.clone() else {
            return false;
        };
        let changed = update(&mut goal);
        if changed {
            self.store_goal(Some(goal));
        }
        changed
    }

    /// 追加一条目标校验记录。
    pub fn record_goal_verification(&mut self, verification: GoalVerificationEntry) {
        self.append_record(&SessionRecord::GoalVerification {
            verification: verification.clone(),
            timestamp: chrono::Local::now().to_rfc3339(),
        });
        self.goal_verifications.push(verification);
        let keep = retained_verifications(&self.goal_verifications).len();
        self.goal_verifications
            .drain(..self.goal_verifications.len() - keep);
    }

    /// 写入一次主回合请求的上下文来源分解，重启后订阅快照照样给出来源占比。
    pub fn record_context_usage(
        &mut self,
        context_tokens: u64,
        breakdown: Vec<nocode_protocol::ContextUsageBreakdownItem>,
    ) {
        self.append_record(&SessionRecord::ContextUsage {
            context_tokens,
            breakdown: breakdown.clone(),
            timestamp: chrono::Local::now().to_rfc3339(),
        });
        self.context_breakdown = Some((context_tokens, breakdown));
    }

    /// 上次退出时还没有结果的 tool_use 补一条占位结果，否则下一次请求会被 API 拒绝。
    fn close_dangling_tool_calls(&mut self) {
        let mut answered = std::collections::HashSet::new();
        for message in &self.messages {
            for block in &message.content {
                if let ContentBlock::ToolResult { tool_use_id, .. } = block {
                    answered.insert(tool_use_id.clone());
                }
            }
        }
        let missing: Vec<ContentBlock> = self
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, .. } if !answered.contains(id) => {
                    Some(ContentBlock::ToolResult {
                        tool_use_id: id.clone(),
                        content: INTERRUPTED_TOOL_RESULT.to_string(),
                        is_error: true,
                        images: vec![],
                    })
                }
                _ => None,
            })
            .collect();
        if !missing.is_empty() {
            self.push(Message::tool_results(missing));
        }
    }

    /// 列出会话元数据（新→旧）。逐文件读首行 meta，workspace 过滤交给调用方。
    pub fn list_meta() -> Vec<SessionMeta> {
        Self::list_meta_in(&sessions_dir())
    }

    /// 单个会话的列表元数据（含标题副本）；id 不合法或文件不存在时返回 None。
    pub fn read_meta(id: &str) -> Option<SessionMeta> {
        let valid = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !valid {
            return None;
        }
        let path = sessions_dir().join(format!("{id}.jsonl"));
        path.is_file()
            .then(|| read_list_meta(&path, id.to_string()))
    }

    /// 会话记录的权限模式：文件里最后一条 [`SessionRecord::Mode`]。
    /// 按工作区取「最近一个会话的权限」时用它，不必读整个转录。
    pub fn read_mode(id: &str) -> Option<String> {
        Self::read_mode_in(&sessions_dir(), id)
    }

    pub(crate) fn read_mode_in(dir: &Path, id: &str) -> Option<String> {
        let valid = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !valid {
            return None;
        }
        let path = dir.join(format!("{id}.jsonl"));
        let file = std::fs::File::open(path).ok()?;
        let mut mode = None;
        for line in std::io::BufReader::new(file).lines() {
            let Ok(line) = line else { break };
            // 只认模式记录：先按字符串筛，免得把每条消息都 JSON 解析一遍。
            if !line.contains("\"type\":\"mode\"") {
                continue;
            }
            if let Ok(SessionRecord::Mode { mode: m, .. }) =
                serde_json::from_str::<SessionRecord>(&line)
            {
                mode = Some(m);
            }
        }
        mode
    }

    pub(crate) fn list_meta_in(dir: &Path) -> Vec<SessionMeta> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut metas: Vec<(std::time::SystemTime, SessionMeta)> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
            .filter_map(|e| {
                let mtime = e.metadata().ok()?.modified().ok()?;
                let id = e
                    .file_name()
                    .to_string_lossy()
                    .trim_end_matches(".jsonl")
                    .to_string();
                Some((mtime, read_list_meta(&e.path(), id)))
            })
            .collect();
        metas.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
        metas.into_iter().map(|(_, m)| m).collect()
    }

    pub fn push(&mut self, mut message: Message) {
        stamp(&mut message);
        message.meta.parent = self.head.clone();
        self.head.clone_from(&message.meta.id);
        if crate::rewind::is_turn_prompt(&message) {
            self.runtime.last_prompt_id.clone_from(&message.meta.id);
        }
        self.append_record(&SessionRecord::Message {
            message: message.clone(),
        });
        self.messages.push(message);
    }

    /// 写压缩边界并替换内存历史。
    pub fn apply_compaction(&mut self, trigger: &str, parts: CompactionParts, tokens_before: u64) {
        let CompactionParts {
            mut leading,
            mut summary,
            mut preserved,
            mut attachments,
        } = parts;
        stamp(&mut summary);
        leading
            .iter_mut()
            .chain(attachments.iter_mut())
            .for_each(stamp);
        // 压缩后 provider 用量不再对应当前上下文，保留的消息不能再当计数锚点
        for message in &mut preserved {
            message.meta.usage = None;
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        self.append_record(&SessionRecord::Compaction {
            id: Some(id.clone()),
            parent: self.head.clone(),
            trigger: trigger.to_string(),
            timestamp: chrono::Local::now().to_rfc3339(),
            summary: summary.clone(),
            preserved: preserved.clone(),
            tokens_before,
            leading: leading.clone(),
            attachments: attachments.clone(),
        });
        self.head = Some(id);
        self.messages = leading;
        self.messages.push(summary);
        self.messages.extend(preserved);
        self.messages.extend(attachments);
    }

    /// 完整转录文件路径（压缩摘要里告诉模型去哪查细节）。
    pub fn transcript_path(&self) -> &std::path::Path {
        &self.file
    }

    /// 同一目录下新建的 fork 文件路径。
    pub(crate) fn sessions_dir(&self) -> PathBuf {
        self.file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    /// 检查点快照目录。
    pub(crate) fn artifact_dir(&self) -> PathBuf {
        self.file.with_extension("artifacts")
    }

    /// 追加一条非消息记录（检查点索引、文件回退）。
    pub(crate) fn append_side_record(&self, record: &SessionRecord) {
        self.append_record(record);
    }

    fn append_record(&self, record: &SessionRecord) {
        if let Err(e) = self.try_append(record) {
            tracing::warn!("session {}: cannot append record: {e}", self.id);
        }
    }

    fn try_append(&self, record: &SessionRecord) -> std::io::Result<()> {
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let line = serde_json::to_string(record)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file)?;
        writeln!(file, "{line}")
    }
}

fn retained_verifications(entries: &[GoalVerificationEntry]) -> &[GoalVerificationEntry] {
    &entries[entries
        .len()
        .saturating_sub(MAX_RETAINED_GOAL_VERIFICATIONS)..]
}

fn stamp(message: &mut Message) {
    if message.meta.id.is_none() {
        message.meta.id = Some(uuid::Uuid::new_v4().simple().to_string());
    }
    if message.meta.timestamp.is_none() {
        message.meta.timestamp = Some(chrono::Local::now().to_rfc3339());
    }
}

pub(crate) fn new_session_id() -> String {
    format!(
        "{}-{}",
        chrono::Local::now().format("%Y%m%d-%H%M%S"),
        uuid::Uuid::new_v4().simple()
    )
}

fn title_copy_path(transcript: &Path) -> PathBuf {
    transcript.with_extension("title.json")
}

/// 先写临时文件再改名：读者只会看到完整内容。
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let temp = path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let written = std::fs::write(&temp, bytes).and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// 整份写出一个新会话文件：fork 要么完整出现，要么不存在。
pub(crate) fn write_new_transcript(
    dir: &Path,
    id: &str,
    records: &[SessionRecord],
) -> Result<(), String> {
    let mut text = String::new();
    for record in records {
        let line = serde_json::to_string(record).map_err(|e| e.to_string())?;
        text.push_str(&line);
        text.push('\n');
    }
    write_atomic(&dir.join(format!("{id}.jsonl")), text.as_bytes())
        .map_err(|e| format!("cannot write session {id}: {e}"))
}

fn read_list_meta(path: &Path, id: String) -> SessionMeta {
    let first = std::fs::File::open(path)
        .ok()
        .and_then(|f| std::io::BufReader::new(f).lines().next()?.ok())
        .and_then(|line| serde_json::from_str::<SessionRecord>(&line).ok());
    let mut meta = SessionMeta {
        id,
        workspace: None,
        created_at: None,
        title: None,
        title_source: None,
        parent_id: None,
        task_type: None,
        last_outcome: read_last_outcome(path),
    };
    if let Some(SessionRecord::Meta {
        workspace,
        created_at,
        parent_id,
        task_type,
        title,
        title_source,
        ..
    }) = first
    {
        meta.workspace = workspace;
        meta.created_at = Some(created_at);
        meta.parent_id = parent_id;
        meta.task_type = task_type;
        meta.title = title;
        meta.title_source = title_source;
    }
    #[derive(Deserialize)]
    struct TitleCopy {
        title: Option<String>,
        title_source: Option<TitleSource>,
    }
    let copy = std::fs::read_to_string(title_copy_path(path))
        .ok()
        .and_then(|text| serde_json::from_str::<TitleCopy>(&text).ok());
    if let Some(copy) = copy {
        meta.title = copy.title;
        meta.title_source = copy.title_source;
    }
    meta
}

/// 结局写在一条命令的末尾，之后只会跟着标题、模式这类小记录，读文件尾部就够。
/// 尾部里没有（旧会话、上一条命令中途崩溃且写了很多）时当作不知道。
const OUTCOME_TAIL_BYTES: u64 = 64 * 1024;

fn read_last_outcome(path: &Path) -> Option<String> {
    use std::io::{Read as _, Seek as _};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(OUTCOME_TAIL_BYTES);
    file.seek(std::io::SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    // 从中间开始读时第一行是半行
    let skip = usize::from(start > 0);
    text.lines()
        .skip(skip)
        .filter(|line| line.contains("\"type\":\"outcome\""))
        .filter_map(|line| match serde_json::from_str::<SessionRecord>(line) {
            Ok(SessionRecord::Outcome { outcome, .. }) => Some(outcome),
            _ => None,
        })
        .last()
}

/// 会话目录：`NOCODE_DATA_DIR` 覆盖，否则 `~/.nocode`。
pub fn sessions_dir() -> PathBuf {
    nocode_providers::config::data_dir().join("sessions")
}

/// 删除会话时调用：清掉工具为它落盘的待办和读取记录，以及交互视图的片段与 widget 状态。
pub fn remove_tool_state(session_id: &str) {
    let storage = nocode_providers::config::data_dir();
    nocode_tools::todo::remove_persisted_todos(&storage, session_id);
    nocode_tools::read_state::remove_persisted_read_state(&storage, session_id);
    crate::gen_ui::remove_session(&storage, session_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_push_trim_roundtrip() {
        // 显式目录，不碰全局 env（并行测试安全）
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("sessions");
        let mut session = Session::create_in(dir.clone(), None, "zai".into(), "glm-4.7".into());
        session.push(Message::user_text("hello"));
        session.push(Message::assistant_text("hi"));

        let loaded = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0].text(), "hello");
        assert_eq!(loaded.provider.as_deref(), Some("zai"));
        assert_eq!(loaded.model.as_deref(), Some("glm-4.7"));
        assert!(loaded.messages[0].meta.id.is_some());
    }

    fn goal_of(session: &Session, objective: &str) -> SessionGoal {
        use crate::goals::GoalStatus;
        SessionGoal::new(
            &session.id,
            objective.to_string(),
            GoalStatus::Active,
            None,
            1_000,
        )
    }

    fn verification(goal: &SessionGoal, iteration: u32) -> GoalVerificationEntry {
        GoalVerificationEntry {
            target_id: goal.target_id.clone(),
            verification_id: format!("v{iteration}"),
            goal_iteration: iteration,
            status: crate::goals::GoalVerificationStatus::Completed,
            verification: None,
            anchor_assistant_message_id: None,
        }
    }

    #[test]
    fn the_last_goal_record_wins_on_reload() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("sessions");
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        let first = goal_of(&session, "first");
        session.store_goal(Some(first.clone()));
        let second = goal_of(&session, "second");
        session.store_goal(Some(second.clone()));
        assert_eq!(
            Session::load_from(dir.clone(), &session.id).unwrap().goal,
            Some(second)
        );

        session.store_goal(None);
        assert_eq!(Session::load_from(dir, &session.id).unwrap().goal, None);
    }

    #[test]
    fn updating_a_goal_writes_only_real_changes() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("sessions");
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        assert!(!session.update_goal(|_| true), "没有目标");

        session.store_goal(Some(goal_of(&session, "first")));
        let lines = || {
            std::fs::read_to_string(session.transcript_path())
                .unwrap()
                .lines()
                .count()
        };
        let before = lines();
        assert!(!session.clone().update_goal(|goal| {
            goal.tokens_used = 9;
            false
        }));
        assert_eq!(lines(), before);
        assert_eq!(
            session.goal.as_ref().unwrap().tokens_used,
            0,
            "没写入的修改不留在内存"
        );

        assert!(session.update_goal(|goal| {
            goal.tokens_used = 9;
            true
        }));
        let loaded = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(loaded.goal.unwrap().tokens_used, 9);
    }

    #[test]
    fn only_recent_verifications_are_kept() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("sessions");
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        let goal = goal_of(&session, "first");
        for iteration in 1..=25 {
            session.record_goal_verification(verification(&goal, iteration));
        }
        let kept = |session: &Session| {
            session
                .goal_verifications
                .iter()
                .map(|v| v.goal_iteration)
                .collect::<Vec<_>>()
        };
        assert_eq!(kept(&session), (6..=25).collect::<Vec<_>>());
        let loaded = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(kept(&loaded), (6..=25).collect::<Vec<_>>());
        assert_eq!(
            loaded.read_transcript().unwrap().goal_verifications().len(),
            25
        );
    }

    #[test]
    fn old_readers_skip_goal_records_and_new_ones_read_old_files() {
        let line = r#"{"type":"goal","goal":null,"timestamp":"t"}"#;
        assert!(matches!(
            serde_json::from_str::<SessionRecord>(line).unwrap(),
            SessionRecord::Goal { goal: None, .. }
        ));
        let line = r#"{"type":"goal","timestamp":"t"}"#;
        assert!(
            serde_json::from_str::<SessionRecord>(line).is_ok(),
            "缺字段按清除读"
        );
    }

    #[test]
    fn the_last_context_usage_record_wins_on_reload() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("sessions");
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        let item = |source: &str, chars| nocode_protocol::ContextUsageBreakdownItem {
            source: source.into(),
            chars,
        };
        session.record_context_usage(10, vec![item("messages", 40)]);
        session.record_context_usage(20, vec![item("messages", 80), item("skills", 30)]);
        let loaded = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(
            loaded.context_breakdown,
            Some((20, vec![item("messages", 80), item("skills", 30)]))
        );
    }

    #[test]
    fn truncated_tail_does_not_block_resume() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("sessions");
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        session.push(Message::user_text("hello"));
        let mut text = std::fs::read_to_string(session.transcript_path()).unwrap();
        text.push_str("{\"type\":\"message\",\"message\":{\"ro");
        std::fs::write(session.transcript_path(), text).unwrap();
        let loaded = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(loaded.messages.len(), 1);
    }

    #[test]
    fn dangling_tool_use_is_closed_on_load() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("sessions");
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        session.push(Message::new(
            nocode_providers::Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call-1".into(),
                name: "Bash".into(),
                input: serde_json::json!({}),
            }],
        ));
        let loaded = Session::load_from(dir.clone(), &session.id).unwrap();
        match &loaded.messages[1].content[0] {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => {
                assert_eq!(tool_use_id, "call-1");
                assert_eq!(content, INTERRUPTED_TOOL_RESULT);
                assert!(is_error);
            }
            other => panic!("unexpected {other:?}"),
        }
        // 第二次加载不再追加
        let again = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(again.messages.len(), 2);
    }

    #[test]
    fn compaction_replaces_history_on_replay() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("sessions");
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        session.push(Message::user_text("one"));
        session.push(Message::assistant_text("two"));
        let mut tail = Message::assistant_text("three");
        tail.meta.usage = Some(nocode_providers::Usage::default());
        session.apply_compaction(
            "auto",
            CompactionParts {
                leading: vec![Message::user_text("leading")],
                summary: Message::user_text("summary"),
                preserved: vec![tail],
                attachments: vec![Message::user_text("restored")],
            },
            1234,
        );
        session.push(Message::user_text("four"));
        assert_eq!(session.messages.len(), 5);
        assert!(session.messages[2].meta.usage.is_none());
        let loaded = Session::load_from(dir, &session.id).unwrap();
        let texts: Vec<String> = loaded.messages.iter().map(|m| m.text()).collect();
        assert_eq!(
            texts,
            vec!["leading", "summary", "three", "restored", "four"]
        );
    }

    #[test]
    fn old_records_without_meta_still_load() {
        let line = r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"x"}]}}"#;
        let record: SessionRecord = serde_json::from_str(line).unwrap();
        assert!(matches!(record, SessionRecord::Message { .. }));
        let unknown: SessionRecord =
            serde_json::from_str(r#"{"type":"future_thing","x":1}"#).unwrap();
        assert!(matches!(unknown, SessionRecord::Unknown));
    }

    fn temp_dir() -> (tempfile::TempDir, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("sessions");
        std::fs::create_dir_all(&dir).unwrap();
        (base, dir)
    }

    fn texts(session: &Session) -> Vec<String> {
        session.messages.iter().map(Message::text).collect()
    }

    /// 上一版写下的文件：消息没有 parent，压缩没有 id。
    const LEGACY: &str = concat!(
        r#"{"type":"meta","session_id":"old","created_at":"2026-01-01T00:00:00+08:00","workspace":"/w","provider":"p","model":"m"}"#,
        "\n",
        r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"one"}]}}"#,
        "\n",
        r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"two"}],"meta":{"id":"a1"}}}"#,
        "\n",
        r#"{"type":"compaction","trigger":"auto","timestamp":"2026-01-01T00:00:00+08:00","summary":{"role":"user","content":[{"type":"text","text":"summary"}]},"preserved":[{"role":"assistant","content":[{"type":"text","text":"two"}],"meta":{"id":"a1"}}],"tokens_before":5}"#,
        "\n",
        r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"three"}]}}"#,
        "\n",
    );

    #[test]
    fn legacy_transcript_loads_as_a_linear_chain() {
        let (_base, dir) = temp_dir();
        std::fs::write(dir.join("old.jsonl"), LEGACY).unwrap();
        let session = Session::load_from(dir.clone(), "old").unwrap();
        assert_eq!(texts(&session), vec!["summary", "two", "three"]);
        assert_eq!(session.workspace.as_deref(), Some("/w"));
        assert_eq!(session.messages[2].meta.id.as_deref(), Some("legacy-5"));
        assert_eq!(
            session.messages[2].meta.parent.as_deref(),
            Some("legacy-compact-4")
        );

        // 活动分支带着被压缩覆盖的消息，id 每次加载都一样，回退能指向它们
        let branch = session.read_transcript().unwrap().branch();
        let ids: Vec<&str> = branch.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids[0], "legacy-2");
        assert_eq!(ids[1], "a1");
        assert!(branch[2].boundary.is_some());
        let again = Session::load_from(dir, "old").unwrap();
        assert_eq!(again.head(), session.head());
    }

    #[test]
    fn appending_to_a_legacy_transcript_links_to_its_tail() {
        let (_base, dir) = temp_dir();
        std::fs::write(dir.join("old.jsonl"), LEGACY).unwrap();
        let mut session = Session::load_from(dir.clone(), "old").unwrap();
        session.push(Message::assistant_text("four"));
        let loaded = Session::load_from(dir, "old").unwrap();
        assert_eq!(texts(&loaded), vec!["summary", "two", "three", "four"]);
        assert_eq!(loaded.messages[3].meta.parent.as_deref(), Some("legacy-5"));
    }

    #[test]
    fn push_links_each_node_to_the_previous_head() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir, None, "p".into(), "m".into());
        session.push(Message::user_text("one"));
        session.push(Message::assistant_text("two"));
        assert_eq!(session.messages[0].meta.parent, None);
        assert_eq!(session.messages[1].meta.parent, session.messages[0].meta.id);
        assert_eq!(session.head(), session.messages[1].meta.id.as_deref());
        session.apply_compaction(
            "manual",
            CompactionParts {
                leading: Vec::new(),
                summary: Message::user_text("summary"),
                preserved: Vec::new(),
                attachments: Vec::new(),
            },
            1,
        );
        let boundary = session.head().unwrap().to_string();
        session.push(Message::user_text("three"));
        assert_eq!(
            session.messages[1].meta.parent.as_deref(),
            Some(boundary.as_str())
        );
    }

    #[test]
    fn parent_lost_with_a_failed_write_falls_back_to_file_order() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        session.push(Message::user_text("one"));
        let mut orphan = Message::assistant_text("two");
        orphan.meta.id = Some("orphan".into());
        orphan.meta.parent = Some("never-written".into());
        let line = serde_json::to_string(&SessionRecord::Message { message: orphan }).unwrap();
        let mut text = std::fs::read_to_string(session.transcript_path()).unwrap();
        text.push_str(&line);
        text.push('\n');
        std::fs::write(session.transcript_path(), text).unwrap();
        let loaded = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(texts(&loaded), vec!["one", "two"]);
    }

    #[test]
    fn rewind_moves_the_head_and_replays_the_new_branch() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        session.push(Message::user_text("one"));
        session.push(Message::assistant_text("two"));
        session.push(Message::user_text("old branch"));
        let target = session.head().unwrap().to_string();
        let head = session.messages[1].meta.id.clone();
        session.runtime.compact_failures = 3;
        assert_eq!(session.commit_rewind("r1", &target, head).unwrap(), 1);
        assert_eq!(texts(&session), vec!["one", "two"]);
        assert_eq!(session.runtime.compact_failures, 0);
        session.push(Message::user_text("new branch"));
        assert_eq!(session.runtime.last_prompt_id, session.messages[2].meta.id);

        let loaded = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(texts(&loaded), vec!["one", "two", "new branch"]);
        assert_eq!(loaded.branch_generation(), 1);
        assert_eq!(loaded.runtime.last_prompt_id, loaded.messages[2].meta.id);
        let raw = std::fs::read_to_string(loaded.transcript_path()).unwrap();
        assert!(raw.contains("old branch"));
    }

    #[test]
    fn rewind_to_the_root_empties_the_branch_and_stays_empty_on_load() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        session.push(Message::user_text("one"));
        let target = session.head().unwrap().to_string();
        session.commit_rewind("r1", &target, None).unwrap();
        assert!(session.messages.is_empty());
        let loaded = Session::load_from(dir.clone(), &session.id).unwrap();
        assert!(loaded.messages.is_empty());
        let mut loaded = loaded;
        loaded.push(Message::user_text("again"));
        let reloaded = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(texts(&reloaded), vec!["again"]);
    }

    #[test]
    fn rewind_leaving_a_dangling_tool_call_closes_it() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir, None, "p".into(), "m".into());
        session.push(Message::new(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "c1".into(),
                name: "Bash".into(),
                input: serde_json::json!({}),
            }],
        ));
        let head = session.head().map(str::to_string);
        session.push(Message::user_text("newer"));
        let target = session.head().unwrap().to_string();
        session.commit_rewind("r1", &target, head).unwrap();
        assert_eq!(session.messages.len(), 2);
        assert!(crate::reminders::is_tool_result_message(
            &session.messages[1]
        ));
    }

    #[test]
    fn rewind_record_with_a_missing_head_is_ignored() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        session.push(Message::user_text("one"));
        let record = SessionRecord::Rewind {
            rewind_id: "r1".into(),
            head: Some("gone".into()),
            target: "x".into(),
            generation: 1,
            timestamp: "t".into(),
        };
        session.append_record(&record);
        let loaded = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(texts(&loaded), vec!["one"]);
        assert_eq!(loaded.branch_generation(), 0);
    }

    #[test]
    fn model_and_mode_changes_survive_resume() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        session.set_model(Some("p2".into()), Some("m2".into()));
        session.set_mode("plan");
        let lines = std::fs::read_to_string(session.transcript_path())
            .unwrap()
            .lines()
            .count();
        // 没变化不写记录
        session.set_model(Some("p2".into()), Some("m2".into()));
        session.set_mode("plan");
        session.set_model(None, None);
        assert_eq!(
            std::fs::read_to_string(session.transcript_path())
                .unwrap()
                .lines()
                .count(),
            lines
        );

        let loaded = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(loaded.provider.as_deref(), Some("p2"));
        assert_eq!(loaded.model.as_deref(), Some("m2"));
        assert_eq!(loaded.mode.as_deref(), Some("plan"));
    }

    #[test]
    fn read_mode_takes_the_last_mode_record() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        // 刚建的会话还没有模式记录
        assert_eq!(Session::read_mode_in(&dir, &session.id), None);
        session.set_mode("plan");
        session.set_mode("yolo");
        assert_eq!(
            Session::read_mode_in(&dir, &session.id),
            Some("yolo".to_string())
        );
    }

    #[test]
    fn read_mode_ignores_other_records_and_bad_ids() {
        let (_base, dir) = temp_dir();
        let session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        // 没有模式记录的会话返回 None；非法 id 不碰文件系统
        assert_eq!(Session::read_mode_in(&dir, &session.id), None);
        assert_eq!(Session::read_mode_in(&dir, "../escape"), None);
        assert_eq!(Session::read_mode_in(&dir, "missing"), None);
    }

    #[test]
    fn latest_assistant_model_wins_for_old_sessions() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        let mut reply = Message::assistant_text("hi");
        reply.meta.model = Some("m3".into());
        session.push(reply);
        let loaded = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(loaded.model.as_deref(), Some("m3"));
    }

    #[test]
    fn titles_survive_resume_and_reach_the_list() {
        let (_base, dir) = temp_dir();
        let mut session =
            Session::create_in(dir.clone(), Some("/w".into()), "p".into(), "m".into());
        session.set_title("Fix login", TitleSource::Generated);
        let loaded = Session::load_from(dir.clone(), &session.id).unwrap();
        assert_eq!(loaded.title.as_deref(), Some("Fix login"));
        assert_eq!(loaded.title_source, TitleSource::Generated);

        let metas = Session::list_meta_in(&dir);
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].title.as_deref(), Some("Fix login"));
        assert_eq!(metas[0].title_source, Some(TitleSource::Generated));
        assert_eq!(metas[0].workspace.as_deref(), Some("/w"));
        assert!(metas[0].created_at.is_some());
    }

    #[test]
    fn list_skips_side_files() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        session.set_title("t", TitleSource::Custom);
        std::fs::create_dir_all(session.artifact_dir()).unwrap();
        assert_eq!(Session::list_meta_in(&dir).len(), 1);
    }

    #[test]
    fn records_serde() {
        let record = SessionRecord::Message {
            message: Message {
                meta: Default::default(),
                role: nocode_providers::Role::User,
                content: vec![ContentBlock::Text { text: "x".into() }],
            },
        };
        let line = serde_json::to_string(&record).unwrap();
        let back: SessionRecord = serde_json::from_str(&line).unwrap();
        match back {
            SessionRecord::Message { message } => assert_eq!(message.text(), "x"),
            _ => panic!(),
        }
    }

    fn failure(error: &str) -> nocode_protocol::TurnFailed {
        nocode_protocol::TurnFailed {
            turn_id: "t1".into(),
            error: error.into(),
            code: Some("server_error".into()),
            retryable: true,
            user_message_id: Some("u1".into()),
            reason: Some("http_status".into()),
            status_code: Some(500),
            retry_after_ms: Some(41_000),
        }
    }

    #[test]
    fn list_reads_the_last_outcome() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        let path = session.transcript_path().to_path_buf();
        session.push(Message::user_text("go"));
        // 旧会话没有结局记录
        assert_eq!(read_list_meta(&path, "x".into()).last_outcome, None);

        session.record_outcome("error", Some(failure("boom")));
        assert_eq!(
            read_list_meta(&path, "x".into()).last_outcome.as_deref(),
            Some("error")
        );

        // 结局之后的小记录不影响；下一条结局覆盖上一条
        session.set_mode("plan");
        session.push(Message::user_text("again"));
        session.record_outcome("completed", None);
        session.set_title("t", TitleSource::Custom);
        assert_eq!(
            read_list_meta(&path, "x".into()).last_outcome.as_deref(),
            Some("completed")
        );
    }

    #[test]
    fn last_outcome_is_found_past_a_large_head() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        let path = session.transcript_path().to_path_buf();
        // 文件比尾部窗口大，开头半行要跳过
        session.push(Message::user_text(
            "x".repeat(OUTCOME_TAIL_BYTES as usize * 2),
        ));
        session.record_outcome("interrupted", None);
        assert_eq!(
            read_list_meta(&path, "x".into()).last_outcome.as_deref(),
            Some("interrupted")
        );
    }

    #[test]
    fn failures_follow_the_head_they_were_written_at() {
        let (_base, dir) = temp_dir();
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        session.record_outcome("error", Some(failure("before anything")));
        session.push(Message::user_text("go"));
        let prompt = session.head().unwrap().to_string();
        session.record_outcome("error", Some(failure("first")));
        session.record_outcome("error", Some(failure("second")));
        session.record_outcome("completed", None);

        let transcript = Transcript::read(session.transcript_path(), "x").unwrap();
        assert_eq!(
            transcript.failure_at(None).unwrap().error.error,
            "before anything"
        );
        // 同一个分支头只留最后一次失败，成功的结局不抹掉它
        let at_prompt = transcript.failure_at(Some(&prompt)).unwrap();
        assert_eq!(at_prompt.error.error, "second");
        assert_eq!(at_prompt.error.status_code, Some(500));
        assert!(!at_prompt.timestamp.is_empty());
    }
}
