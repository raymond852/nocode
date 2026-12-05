//! 方法名常量 + 类型化参数/结果。
//!
//! 客户端 → Agent 的方法在 turn 结束时才返回（结果经通知流式下发），
//! 这样 serve 模式天然串行化，避免乱序。排进输入队列的 `turn.submit` 例外：
//! 准入后立即返回回执（`stop_reason = "queued"`），turn 由队列提升时只走通知。

use serde::{Deserialize, Serialize};
use serde_json::Value;

// ---------- 客户端 → Agent ----------

pub const METHOD_SESSION_NEW: &str = "session.new";
pub const METHOD_TURN_SUBMIT: &str = "turn.submit";
pub const METHOD_SESSION_SET_MODE: &str = "session.set_mode";
pub const METHOD_MODELS_LIST: &str = "models.list";
pub const METHOD_SESSION_SET_MODEL: &str = "session.set_model";
pub const METHOD_INTERRUPT: &str = "interrupt";
pub const METHOD_PERMISSION_RESPONSE: &str = "permission.response";
pub const METHOD_QUEUE_DELETE_ITEM: &str = "queue.delete_item";
pub const METHOD_QUEUE_REORDER_ITEM: &str = "queue.reorder_item";
pub const METHOD_QUEUE_SEND_NOW: &str = "queue.send_now";
pub const METHOD_QUEUE_SET_AUTO_DRAIN: &str = "queue.set_auto_drain";
/// 订阅一个会话：返回已落盘转录 + 在飞 turn 的事件回放，之后实时推送。
pub const METHOD_SESSION_SUBSCRIBE: &str = "session.subscribe";
pub const METHOD_SESSION_UNSUBSCRIBE: &str = "session.unsubscribe";
/// 订阅会话索引：返回活跃会话快照，之后推送 `session.status`。
pub const METHOD_SESSIONS_WATCH: &str = "sessions.watch";
/// 手动压缩（独立于 turn）。
pub const METHOD_SESSION_COMPACT: &str = "session.compact";
pub const METHOD_SESSION_FORK: &str = "session.fork";
/// 建立划词辅助对话：继承父会话的上下文，界面从空白开始，不进任务列表。
pub const METHOD_SESSION_SIDE_CHAT: &str = "session.side_chat";
/// 重启任务：停掉在跑的工作、卸载运行时，再从历史加载一份新的（原版 `session/lifecycle/restart`）。
pub const METHOD_SESSION_RESTART: &str = "session.restart";
pub const METHOD_TURN_EDIT: &str = "turn.edit";
pub const METHOD_FILE_REWIND_PREVIEW: &str = "file_rewind.preview";
pub const METHOD_FILE_REWIND_APPLY: &str = "file_rewind.apply";
pub const METHOD_SLASH_LIST: &str = "slash.list";
pub const METHOD_SLASH_ROUTE: &str = "slash.route";
/// 调整思考强度（下一轮生效）。
pub const METHOD_SESSION_SET_EFFORT: &str = "session.set_effort";
pub const METHOD_QUESTION_RESPONSE: &str = "question.response";
/// 用户第一次操作提问卡片：停掉这个提问的自动继续（原版 `snoozeAutoResolution`）。
pub const METHOD_QUESTION_SNOOZE: &str = "question.snooze";
pub const METHOD_PLAN_RESPONSE: &str = "plan.response";
/// 停止一个后台任务（后台 Bash、后台子 agent）。
pub const METHOD_TASK_STOP: &str = "task.stop";
/// 手动暂停浏览器操作（浏览器工具在暂停期间阻塞等待）。
pub const METHOD_BROWSER_PAUSE: &str = "browser.pause";
/// 恢复浏览器操作（页面胶囊与 Web UI 的「继续」都走它）。
pub const METHOD_BROWSER_RESUME: &str = "browser.resume";

// ---------- Agent → 客户端通知 ----------

pub const NOTIF_TURN_STARTED: &str = "turn.started";
pub const NOTIF_MESSAGE_DELTA: &str = "message.delta";
pub const NOTIF_MESSAGE_COMPLETED: &str = "message.completed";
pub const NOTIF_TOOL_STARTED: &str = "tool.started";
pub const NOTIF_TOOL_FINISHED: &str = "tool.finished";
/// 工具运行中的进度：Bash 的输出尾窗、MCP 的 progress。结束时客户端清掉。
pub const NOTIF_TOOL_PROGRESS: &str = "tool.progress";
pub const NOTIF_PERMISSION_REQUEST: &str = "permission.request";
pub const NOTIF_TURN_COMPLETED: &str = "turn.completed";
pub const NOTIF_TURN_FAILED: &str = "turn.failed";
pub const NOTIF_REASONING_DELTA: &str = "reasoning.delta";
pub const NOTIF_USAGE_UPDATED: &str = "usage.updated";
pub const NOTIF_MODEL_RETRY: &str = "model.retry";
pub const NOTIF_STREAM_RECOVERY: &str = "stream.recovery";
pub const NOTIF_COMPACTION_STARTED: &str = "compaction.started";
pub const NOTIF_COMPACTION_FINISHED: &str = "compaction.finished";
pub const NOTIF_GUIDE_DELIVERED: &str = "guide.delivered";
pub const NOTIF_QUEUE_UPDATED: &str = "queue.updated";
pub const NOTIF_WARNING: &str = "warning";
/// 会话的权限模式变了（工具切换、计划审批、别的连接）。
pub const NOTIF_MODE_CHANGED: &str = "mode.changed";
/// 会话的模型变了（任一连接切换）：别的窗口的模型选择器跟着变。
pub const NOTIF_MODEL_CHANGED: &str = "model.changed";
/// 本地命令（`/goal` 等）给用户看的文本。不进转录。
pub const NOTIF_COMMAND_OUTPUT: &str = "command.output";
/// 活动分支被截断：客户端重新订阅。
pub const NOTIF_CONVERSATION_REWOUND: &str = "conversation.rewound";
pub const NOTIF_GOAL_CHANGED: &str = "goal.changed";
pub const NOTIF_GOAL_VERIFICATION: &str = "goal.verification";
/// 用户输入已进入会话（多端同步与回放用）。
pub const NOTIF_USER_MESSAGE: &str = "user.message";
pub const NOTIF_TODOS_UPDATED: &str = "todos.updated";
pub const NOTIF_SUBAGENT_STARTED: &str = "subagent.started";
pub const NOTIF_SUBAGENT_FINISHED: &str = "subagent.finished";
/// 后台任务（后台 Bash、子 agent）启动、变化或结束。
pub const NOTIF_TASK_UPDATED: &str = "task.updated";
/// 浏览器扩展连接 / agent 标签页 / 暂停状态变化。
pub const NOTIF_BROWSER_STATE: &str = "browser.state";
pub const NOTIF_QUESTION_REQUEST: &str = "question.request";
/// 提问的自动继续变了：轮到它开始倒计时，或者停表了。截止时刻是绝对时间，回放不重置。
pub const NOTIF_QUESTION_AUTO_RESOLUTION: &str = "question.auto_resolution";
pub const NOTIF_PLAN_REQUEST: &str = "plan.request";
/// 权限 / 提问 / 计划审批已结束（被回答或随 turn 取消），其它端收起卡片。
pub const NOTIF_REQUEST_RESOLVED: &str = "request.resolved";
/// 会话索引：状态变化（idle | running | waiting）。
pub const NOTIF_SESSION_STATUS: &str = "session.status";
/// 会话索引：标题变了（首句兜底、模型生成、用户改名）。
pub const NOTIF_SESSION_TITLE_UPDATED: &str = "session.title_updated";
/// 任务重启完了：订阅着它的客户端重新订阅，拿新运行时的快照。
pub const NOTIF_SESSION_RESTARTED: &str = "session.restarted";

// ---------- 参数类型 ----------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionNewParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// 新会话的初始协作模式；缺省沿用连接默认。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 新会话的思考强度。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionNewResult {
    pub session_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnSubmitParams {
    #[serde(default)]
    pub text: String,
    /// 目标会话；缺省 = 本连接当前会话。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// startNow | queue | guide；缺省时运行中按 followup 模式路由，空闲时直接开跑。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    /// 暂停队列（空闲 + 队列非空 + autoDrain 关）的裁决：clearQueueAndSend | keepQueueAndSend。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_queue_disposition: Option<String>,
    /// 裁决时看到的队列项；队列已被另一端改动时拒绝，不按旧确认清空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_held_queue_item_ids: Option<Vec<String>>,
    /// 随消息提交的附件，由运行时解析成内容块或提醒。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<TurnAttachment>,
}

/// 尚未解析的附件描述：`content` 是 data URL、内联文本或 URL。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TurnAttachment {
    /// file | image | video | pdf | url
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// clipboard-text | topic-history
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnSubmitResult {
    pub turn_id: String,
    pub stop_reason: String,
    /// 只有排进队列的提交才有：实际投递方式（guide | queue）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_length: Option<u32>,
}

/// 订阅一个会话。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSubscribeParams {
    pub session_id: String,
}

/// 一条缓冲下来的通知（在飞 turn 的回放）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReplayEvent {
    pub method: String,
    pub params: Value,
}

/// 队列里的一条待投递输入。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueItem {
    pub queue_item_id: String,
    pub text: String,
    /// 实际投递方式：guide | queue。
    pub delivery: String,
    /// 请求的投递方式；guide 回退成 queue 时与 `delivery` 不同。
    pub requested_delivery: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason_code: Option<String>,
    /// queued | reserved | promoting。
    pub dispatch_state: String,
    pub target_turn_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<TurnAttachment>,
    /// `compact` 表示排队的手动压缩，此时 `text` 只用于显示；普通输入缺省。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// 会话输入队列快照：`queue.updated` 的载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueState {
    pub session_id: String,
    pub items: Vec<QueueItem>,
    pub auto_drain: bool,
    /// 每次变化 +1；通知可能合并，客户端只认最大的那份。
    pub revision: u64,
    /// 队列为何暂停：stopped | error。用户手动暂停时为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueItemParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub queue_item_id: String,
}

/// `before_queue_item_id` 缺省或找不到时移到队尾。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueReorderItemParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub queue_item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_queue_item_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueSetAutoDrainParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub auto_drain: bool,
}

/// 未命中（并发 drain / 重复操作）不算错误：`ok = false`，由客户端回滚乐观更新。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueOpResult {
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSubscribeResult {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// idle | running | waiting
    pub status: String,
    pub mode: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// 在飞 turn 之前已落盘的转录（消息 + 压缩标记）。
    pub messages: Vec<Value>,
    /// 在飞 turn 至今的事件，按序回放即可追上。
    pub events: Vec<ReplayEvent>,
    pub queue: QueueState,
    /// 当前目标；没有时缺省。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<Value>,
    /// 当前目标已落盘的完成校验，按发生顺序；状态面板据此划分迭代。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub goal_verifications: Vec<GoalVerification>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// 最近一次主回合请求的上下文来源分解；之后历史变过、占用对不上时缺省。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub breakdown: Vec<ContextUsageBreakdownItem>,
    /// 本进程里这个会话启动过的后台任务。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<BackgroundTask>,
    /// 父会话（fork 出来的会话）：时间线上「从对话中派生」点了回到它。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// `fork`、`selection_side_chat`；普通会话缺省。辅助对话里不能编辑、重试、分叉和设目标。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStatusEntry {
    pub session_id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// 本状态因何结束：completed | failed | interrupted（回到 idle 时给出）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionsWatchResult {
    pub sessions: Vec<SessionStatusEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionCompactParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// 用户给摘要的额外指示（`/compact <指示>`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCompactResult {
    /// completed | skipped | failed | interrupted；运行中提交时是 queued。
    pub status: String,
    pub message: String,
    #[serde(default)]
    pub tokens_before: u64,
    #[serde(default)]
    pub tokens_after: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionSetEffortParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// 模型 `reasoningLevel.values` 之一；None = 模型默认。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSetEffortResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// 切换协作模式：mode ∈ build | plan | edit | yolo。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionSetModeParams {
    #[serde(default)]
    pub mode: String,
    /// 目标会话；缺省 = 本连接当前会话（没有则只改连接默认）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSetModeResult {
    pub mode: String,
}

/// 可选模型项（models.list 数据源 = config.toml [providers.*] + 内置预设）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEntry {
    pub provider: String,
    pub model: String,
    pub current: bool,
    /// 模型支持的思考强度，从低到高；不支持时为空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_levels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_image: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsListResult {
    pub models: Vec<ModelEntry>,
}

/// 会话级模型切换：缺省 provider/model 表示沿用当前值。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionSetModelParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSetModelResult {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionResponseParams {
    pub request_id: String,
    /// "allow" | "allow_always" | "allow_project" | "deny"
    pub decision: String,
    /// 拒绝时给模型看的说明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
}

// ---------- 通知载荷 ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnStarted {
    pub turn_id: String,
    /// 当前协作模式（build | plan | edit | yolo）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// 本 turn 使用的 provider / model（会话级 set_model 后可见变化）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 开始时刻（Unix 毫秒）。重新订阅时回放出来的计时从这里算，不从收到事件那一刻算。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageDelta {
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageCompleted {
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReasoningDelta {
    pub text: String,
}

/// 一次模型调用结束后的用量与上下文占用。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageUpdated {
    pub usage: TurnUsage,
    pub context_tokens: u64,
    pub context_window: u64,
    /// 本次请求的上下文按来源的字符占用，缺失时不下发。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub breakdown: Vec<ContextUsageBreakdownItem>,
}

/// 上下文占用的一个来源。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsageBreakdownItem {
    /// `system_prompt` / `meta_user_context` / `skills` / `system_tool_schemas` /
    /// `mcp_tool_schemas` / `messages`。
    pub source: String,
    pub chars: u64,
}

/// 请求失败，退避后重试。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRetry {
    pub attempt: u32,
    pub max_retries: u32,
    pub delay_ms: u64,
    pub reason: String,
}

/// 流中断后重新请求：客户端要丢弃本次尚未完成的流式输出。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamRecovery {
    pub attempt: u32,
    pub max_retries: u32,
    pub error: String,
}

/// 同一个 `id` 再来一次是自动压缩在重试（`status` 为 `retrying`），界面就地更新那个标记。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionStarted {
    pub id: String,
    pub trigger: String,
    /// 第几次、最多几次；只试一次的操作（手动、反应式）没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// 重试时上一次失败的原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionFinished {
    pub id: String,
    pub trigger: String,
    /// completed | skipped | failed | interrupted
    pub status: String,
    pub tokens_before: u64,
    pub tokens_after: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuideDelivered {
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Warning {
    pub message: String,
}

/// 会话目标变化。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalChanged {
    /// `set` / `cleared` / `status_updated` / `run_started` / `run_finished` / `summary_updated`。
    pub action: String,
    /// `command` / `runtime`。
    pub source: String,
    /// 变化后的目标；`null` 表示已清除。
    #[serde(default)]
    pub goal: Option<Value>,
}

/// 目标完成校验的进度。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalVerification {
    pub target_id: String,
    pub verification_id: String,
    /// 第几次校验；同一次校验的各个状态上不变。
    pub goal_iteration: u32,
    /// `started` / `completed` / `failed_closed` / `cancelled`。
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
    /// 校验时最后一条 assistant 消息的 id：它和之前的待办属于这一次迭代。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_message_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolStarted {
    pub call_id: String,
    pub name: String,
    /// 工具入参摘要（完整参数可能含大文件内容）。
    pub summary: String,
    /// 完整入参（过大时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
}

/// 工具进度（原版 `ToolCallProgressPayload`）。Bash 带 `elapsed_ms` 和 `output_tail`（输出末尾 4 KiB），
/// MCP 带 `progress`、`total`、`message`。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ToolProgress {
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolFinished {
    pub call_id: String,
    pub ok: bool,
    pub output: String,
    /// Write / Edit 改动前后的行级 diff；读不出文本或文件过大时没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_diff: Option<FileDiff>,
    /// 随结果回传的图片（浏览器截图等，base64 原文）；没有时省略。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ToolImageBlock>,
}

/// 工具结果携带的图片。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolImageBlock {
    /// MIME 类型，如 `image/png`。
    pub media_type: String,
    /// base64 原文（不含 data: 前缀）。
    pub data: String,
}

/// 浏览器扩展连接 / agent 标签页 / 暂停状态变化。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserState {
    /// `extension_connected` / `extension_disconnected` / `tab_opened` /
    /// `tab_navigated` / `paused` / `resumed` / `tab_closed`。
    pub state: String,
    /// 触发它的会话（browser 工具的调用方）；扩展级事件没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// agent 标签页当前 URL。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// agent 标签页当前标题。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// 一次文件改动的行级 diff，计数覆盖整个文件，补丁过长时截断。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    pub additions: u32,
    pub deletions: u32,
    /// 统一格式的 hunk（`@@ -a,b +c,d @@` 起头，上下文 3 行）。
    pub patch: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub request_id: String,
    pub tool: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
    /// 权限级别：read_only | write | execute。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// 只能一次性确认：这次的决定不会被记住。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub once_only: bool,
    /// Bash 的「始终允许此命令」会记住的前缀（`git push`），最多 5 条；建议是整串命令时没有。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rule_prefixes: Vec<String>,
}

/// 本地命令的输出。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandOutput {
    pub text: String,
}

/// 模式变更。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModeChanged {
    pub mode: String,
}

/// 模型变更。换了模型时推理强度回到模型默认，`effort` 是变更后的值。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelChanged {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// 标题变更（原版 `SessionTitleUpdatedPayload`）。`source`：`first_input`、`generated`、`custom`、`default`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionTitleUpdated {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_title: Option<String>,
    pub source: String,
}

/// AskUserQuestion 的一个选项。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
    /// 选中时展示的预览（mockup、代码片段）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// 一个问题（字段名与原版工具入参一致）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Question {
    pub question: String,
    pub header: String,
    pub options: Vec<QuestionOption>,
    #[serde(default, rename = "multiSelect")]
    pub multi_select: bool,
}

/// 向用户提问。客户端用 `question.response` 作答。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuestionRequest {
    pub request_id: String,
    pub questions: Vec<Question>,
    /// 倒计时（毫秒），到期按未作答处理；None = 一直等待。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// 提问的自动继续（原版 `InteractionAutoResolution`）。`state`：`countdown` 表示到
/// `deadline_at`（Unix 毫秒）还没人回答就按空答案继续；`snoozed` 表示停表了，一直等回答。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuestionAutoResolution {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_at: Option<i64>,
}

/// `question.auto_resolution` 通知。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuestionAutoResolutionUpdated {
    pub request_id: String,
    pub auto_resolution: QuestionAutoResolution,
}

/// `question.snooze` 的参数。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuestionSnoozeParams {
    pub request_id: String,
}

/// `question.snooze` 的结果：`snoozed` = 这次停了表。已经停过、还没开始计时或请求不在了是 false。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuestionSnoozeResult {
    pub snoozed: bool,
}

/// 用户补充的备注与预览。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct QuestionAnnotation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// `answers`：问题全文 → 答案（多选以 `, ` 连接）。`dismissed` = 用户关闭未作答。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct QuestionResponseParams {
    pub request_id: String,
    #[serde(default)]
    pub answers: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub annotations: std::collections::BTreeMap<String, QuestionAnnotation>,
    #[serde(default)]
    pub dismissed: bool,
}

/// 计划审批请求（ExitPlanMode）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlanRequest {
    pub request_id: String,
    /// 计划正文（markdown）。
    pub plan: String,
    /// 计划文件路径（已落盘时）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_path: Option<String>,
}

/// 计划审批结果。`decision`：approve | reject；`mode` 是批准后切换到的协作模式。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct PlanResponseParams {
    pub request_id: String,
    pub decision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
}

/// 请求已结束。`outcome`：answered | cancelled。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RequestResolved {
    pub request_id: String,
    pub outcome: String,
}

/// 一条输入进入会话。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UserMessage {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<TurnAttachment>,
    /// 定时任务派发的输入：发起它的任务 id。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
}

/// TodoWrite 的待办全量。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodosUpdated {
    pub todos: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentStarted {
    /// 父会话里 Agent 工具的调用 id。
    pub call_id: String,
    pub subagent_type: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentFinished {
    pub call_id: String,
    pub ok: bool,
    pub output: String,
}

/// 后台任务快照（`task.updated` 与订阅快照）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundTask {
    pub task_id: String,
    /// local_bash | local_agent
    pub task_type: String,
    /// pending | running | completed | failed | killed | lost
    pub status: String,
    pub description: String,
    /// 启动它的工具调用 id（子 agent 即父会话里 Agent 工具的调用 id）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_file: Option<String>,
    /// 子 agent 在后台运行；前台子 agent 随 Agent 工具调用结束。
    #[serde(default)]
    pub background: bool,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStopParams {
    pub session_id: String,
    pub task_id: String,
}

/// 一轮 turn 的 token 用量（provider 返回则透传，缺失字段省略）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnCompleted {
    pub turn_id: String,
    pub stop_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TurnUsage>,
    /// 最后一条可编辑的用户输入和 assistant 回复的消息 id，编辑、分叉和撤销以它们为目标。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_message_id: Option<String>,
}

/// `turn.edit`：编辑最后一条用户输入并重发，响应在新一轮结束时回。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnEditParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub target_message_id: String,
    pub text: String,
    /// 缺省保留原附件；给了就整体替换，空列表表示清空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<TurnAttachment>>,
    /// `preserve`（默认）或 `rewind`（这一轮的文件改动一起撤销）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionForkParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub target_message_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionForkResult {
    pub session_id: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSideChatParams {
    pub parent_session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSideChatResult {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRestartParams {
    pub session_id: String,
}

/// `file_rewind.*` 的目标：`message_id` 所在的那一轮。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRewindParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub message_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SlashListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// 新任务还没有会话时的工作区。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlashRouteParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub text: String,
    #[serde(default)]
    pub has_attachments: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnFailed {
    pub turn_id: String,
    pub error: String,
    /// 稳定错误码（rate_limited、context_exceeded 等）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// 重发同一输入是否可能成功。
    #[serde(default)]
    pub retryable: bool,
    /// 这一轮已经落盘的用户输入：失败后它仍可编辑、重发。没落盘就没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_message_id: Option<String>,
    /// 模型请求失败的原因（原版 `ModelFailureReason`：timeout、tls_error、proxy_error 等）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 模型服务回的 HTTP 状态码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    /// 模型服务建议的等待（Retry-After），毫秒。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_roundtrip() {
        let p = TurnSubmitParams {
            text: "hello".into(),
            ..Default::default()
        };
        let v = serde_json::to_value(&p).unwrap();
        // 没选投递方式时线上形状不变，旧客户端照常工作
        assert_eq!(v, serde_json::json!({"text": "hello"}));
        let back: TurnSubmitParams = serde_json::from_value(v).unwrap();
        assert_eq!(back.text, "hello");
        assert!(back.delivery.is_none());
        let with_attachment: TurnSubmitParams = serde_json::from_value(serde_json::json!({
            "text": "x",
            "attachments": [{ "type": "image", "path": "a.png", "mimeType": "image/png" }],
        }))
        .unwrap();
        assert_eq!(with_attachment.attachments[0].kind, "image");
        assert_eq!(
            with_attachment.attachments[0].mime_type.as_deref(),
            Some("image/png")
        );
    }

    #[test]
    fn turn_submit_targets_a_session_with_inline_images() {
        let back: TurnSubmitParams = serde_json::from_value(serde_json::json!({
            "text": "看图",
            "session_id": "s1",
            "attachments": [
                {"type": "image", "content": "data:image/png;base64,AAAA", "filename": "a.png"},
                {"type": "file", "path": ".nocode/attachments/1-a.txt", "filename": "a.txt"},
            ],
            "delivery": "queue",
        }))
        .unwrap();
        assert_eq!(back.session_id.as_deref(), Some("s1"));
        assert_eq!(
            back.attachments[0].content.as_deref(),
            Some("data:image/png;base64,AAAA")
        );
        assert_eq!(back.attachments[1].filename.as_deref(), Some("a.txt"));
        assert_eq!(back.delivery.as_deref(), Some("queue"));
    }

    #[test]
    fn question_uses_original_field_names() {
        let q: Question = serde_json::from_value(serde_json::json!({
            "question": "用哪个库？",
            "header": "Library",
            "options": [{"label": "A", "description": "甲"}, {"label": "B"}],
            "multiSelect": true,
        }))
        .unwrap();
        assert!(q.multi_select);
        assert_eq!(q.options[1].description, "");
        let v = serde_json::to_value(&q).unwrap();
        assert_eq!(v["multiSelect"], true);
    }

    #[test]
    fn set_mode_params_default_and_missing_params() {
        // params 整体缺失时（serde_json::from_value(json!({}))）应能落到默认值
        let p: SessionSetModeParams =
            serde_json::from_value(Value::Object(Default::default())).unwrap();
        assert_eq!(p.mode, "");
        let p2: SessionSetModeParams =
            serde_json::from_value(serde_json::json!({"mode": "plan"})).unwrap();
        assert_eq!(p2.mode, "plan");
    }

    #[test]
    fn set_model_params_options() {
        let v = serde_json::to_value(SessionSetModelParams::default()).unwrap();
        assert!(v.as_object().unwrap().is_empty());
        let back: SessionSetModelParams =
            serde_json::from_value(serde_json::json!({"provider": "zai"})).unwrap();
        assert_eq!(back.provider.as_deref(), Some("zai"));
        assert!(back.model.is_none());
    }

    #[test]
    fn turn_started_optional_fields_omitted_when_none() {
        let v = serde_json::to_value(TurnStarted {
            turn_id: "t1".into(),
            mode: None,
            provider: None,
            model: None,
            started_at: None,
        })
        .unwrap();
        assert!(v.get("mode").is_none());
        assert!(v.get("provider").is_none());
        assert!(v.get("model").is_none());
        assert!(v.get("started_at").is_none());
        let v2 = serde_json::to_value(TurnStarted {
            turn_id: "t1".into(),
            mode: Some("plan".into()),
            provider: Some("zai".into()),
            model: Some("glm-4.7".into()),
            started_at: Some(1_700_000_000_000),
        })
        .unwrap();
        assert_eq!(v2["mode"], "plan");
        assert_eq!(v2["model"], "glm-4.7");
        assert_eq!(v2["started_at"], 1_700_000_000_000_i64);
    }

    #[test]
    fn turn_completed_usage_omitted_when_none() {
        let v = serde_json::to_value(TurnCompleted {
            turn_id: "t1".into(),
            stop_reason: "end_turn".into(),
            usage: None,
            user_message_id: None,
            assistant_message_id: None,
        })
        .unwrap();
        assert!(v.get("usage").is_none());
        assert!(v.get("user_message_id").is_none());
        let v2 = serde_json::to_value(TurnCompleted {
            turn_id: "t1".into(),
            stop_reason: "end_turn".into(),
            usage: Some(TurnUsage {
                input_tokens: 100,
                output_tokens: 20,
                cache_read_input_tokens: None,
                cache_creation_input_tokens: Some(6),
            }),
            user_message_id: Some("u1".into()),
            assistant_message_id: Some("a1".into()),
        })
        .unwrap();
        assert_eq!(v2["usage"]["input_tokens"], 100);
        assert_eq!(v2["user_message_id"], "u1");
        assert_eq!(v2["assistant_message_id"], "a1");
        assert!(v2["usage"].get("cache_read_input_tokens").is_none());
        assert_eq!(v2["usage"]["cache_creation_input_tokens"], 6);
    }

    #[test]
    fn models_list_result_roundtrip() {
        let r = ModelsListResult {
            models: vec![ModelEntry {
                provider: "zai".into(),
                model: "glm-4.7".into(),
                current: true,
                reasoning_levels: Vec::new(),
                context_window: None,
                supports_image: None,
            }],
        };
        let back: ModelsListResult =
            serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
        assert_eq!(back.models.len(), 1);
        assert!(back.models[0].current);
    }
}
