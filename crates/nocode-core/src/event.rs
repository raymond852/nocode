//! Agent 事件：turn 循环对外的一切输出。

use nocode_providers::Usage;

use crate::goals::{GoalVerificationEntry, SessionGoal};

#[derive(Debug, Clone)]
pub enum AgentEvent {
    TurnStarted {
        turn_id: String,
    },
    TextDelta(String),
    /// 模型思考内容增量。
    ThinkingDelta(String),
    /// 单次模型回复的完整文本（该 segment）。
    MessageCompleted {
        text: String,
    },
    /// 编辑重发截断了活动分支，新一轮马上开始。`transcript_len` 是截断后、新输入落盘前的转录长度，
    /// 订阅方的回放从这里算起。
    ConversationRewound {
        transcript_len: u64,
    },
    ToolStarted {
        call_id: String,
        name: String,
        summary: String,
    },
    /// 工具运行中的进度，见 [`nocode_tools::ToolProgress`]。
    ToolProgress {
        call_id: String,
        progress: nocode_tools::ToolProgress,
    },
    ToolFinished {
        call_id: String,
        ok: bool,
        output: String,
        /// Write / Edit 改动前后的行级 diff。
        file_diff: Option<nocode_protocol::FileDiff>,
        /// 随结果回传的媒体（浏览器截图）；通常为空。
        images: Vec<nocode_tools::ToolImage>,
    },
    TurnCompleted {
        turn_id: String,
        stop_reason: String,
    },
    TurnFailed {
        turn_id: String,
        error: String,
        code: String,
        retryable: bool,
        /// 模型请求失败的原因、HTTP 状态码和建议的等待；别的失败没有。
        reason: Option<String>,
        status_code: Option<u16>,
        retry_after_ms: Option<u64>,
    },
    /// 请求失败，退避后重试（尚未收到任何模型输出）。
    RetryScheduled {
        attempt: u32,
        max_retries: u32,
        delay_ms: u64,
        reason: String,
    },
    /// 流中断：已显示的未提交输出作废，从上一条已提交消息重新请求。
    StreamRecovery {
        attempt: u32,
        max_retries: u32,
        error: String,
    },
    /// 一次模型调用结束后的用量；`context_tokens` 是当前上下文占用。
    UsageUpdated {
        usage: Usage,
        context_tokens: u64,
        context_window: u64,
        /// 主回合请求的上下文按来源分解；子 agent 不下发。
        breakdown: Vec<nocode_protocol::ContextUsageBreakdownItem>,
    },
    /// 同一个 `id` 再来一次是自动压缩在重试：`status` 为 `retrying`，`reason` 是上一次的失败。
    CompactionStarted {
        id: String,
        trigger: String,
        /// 第几次、最多几次；只试一次的操作没有。
        attempt: Option<u32>,
        max_attempts: Option<u32>,
        status: Option<String>,
        reason: Option<String>,
    },
    CompactionFinished {
        id: String,
        trigger: String,
        /// `completed` / `skipped` / `failed` / `interrupted`。
        status: String,
        tokens_before: u64,
        tokens_after: u64,
        error: Option<String>,
        attempt: Option<u32>,
        max_attempts: Option<u32>,
    },
    /// 排队的引导输入已写入历史，模型下一次请求会看到。
    GuideDelivered {
        text: String,
    },
    Warning {
        message: String,
    },
    /// 会话目标变化。`action`：`set` / `cleared` / `status_updated` / `run_started` /
    /// `run_finished` / `summary_updated`；`source`：`command` / `runtime`。
    /// `goal` 是变化后的目标，`None` 表示已清除。
    GoalChanged {
        action: String,
        source: String,
        goal: Option<SessionGoal>,
    },
    /// 目标完成校验的进度。
    GoalVerification(GoalVerificationEntry),
}
