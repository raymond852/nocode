//! AgentEvent → 协议通知的映射。

use nocode_providers::Usage;
use serde::Serialize;
use serde_json::{json, Value};

use crate::goals::GoalVerificationEntry;
use crate::AgentEvent;

/// 一次目标完成校验在协议上的一面（通知与订阅快照共用）。
pub(super) fn goal_verification_wire(
    entry: GoalVerificationEntry,
) -> nocode_protocol::GoalVerification {
    let (passed, reason, next_action) = match entry.verification {
        Some(verdict) => (
            Some(verdict.passed),
            Some(verdict.reason),
            verdict.next_action,
        ),
        None => (None, None, None),
    };
    nocode_protocol::GoalVerification {
        target_id: entry.target_id,
        verification_id: entry.verification_id,
        goal_iteration: entry.goal_iteration,
        status: entry.status.as_str().to_string(),
        passed,
        reason,
        next_action,
        anchor_message_id: entry.anchor_assistant_message_id,
    }
}

/// 通知组装上下文：turn.started 附 mode / provider / model。
pub(super) struct TurnMeta {
    pub mode: String,
    pub provider: String,
    pub model: String,
}

pub(super) fn to_params<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(json!({}))
}

pub(super) fn usage_wire(usage: &Usage) -> nocode_protocol::TurnUsage {
    nocode_protocol::TurnUsage {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_input_tokens: usage.cache_read_input_tokens,
        cache_creation_input_tokens: usage.cache_creation_input_tokens,
    }
}

/// 映射一个事件。`None` 表示不对外发（如 turn.completed 由 turn 任务带 usage 统一下发）。
pub(super) fn event_notification(
    ev: AgentEvent,
    meta: &TurnMeta,
    turn_id: &mut String,
    failed: &mut Option<String>,
) -> Option<(&'static str, Value)> {
    let pair = match ev {
        AgentEvent::TurnStarted { turn_id: t } => {
            *turn_id = t.clone();
            (
                nocode_protocol::NOTIF_TURN_STARTED,
                to_params(&nocode_protocol::TurnStarted {
                    turn_id: t,
                    mode: Some(meta.mode.clone()),
                    provider: Some(meta.provider.clone()),
                    model: Some(meta.model.clone()),
                    started_at: Some(chrono::Utc::now().timestamp_millis()),
                }),
            )
        }
        AgentEvent::TextDelta(text) => (
            nocode_protocol::NOTIF_MESSAGE_DELTA,
            to_params(&nocode_protocol::MessageDelta { text }),
        ),
        AgentEvent::MessageCompleted { text } => (
            nocode_protocol::NOTIF_MESSAGE_COMPLETED,
            to_params(&nocode_protocol::MessageCompleted { text }),
        ),
        AgentEvent::ToolStarted {
            call_id,
            name,
            summary,
        } => (
            nocode_protocol::NOTIF_TOOL_STARTED,
            to_params(&nocode_protocol::ToolStarted {
                call_id,
                name,
                summary,
                input: None,
            }),
        ),
        AgentEvent::ToolProgress { call_id, progress } => (
            nocode_protocol::NOTIF_TOOL_PROGRESS,
            to_params(&nocode_protocol::ToolProgress {
                call_id,
                elapsed_ms: progress.elapsed_ms,
                progress: progress.progress,
                total: progress.total,
                message: progress.message,
                output_tail: progress.output_tail,
            }),
        ),
        AgentEvent::ToolFinished {
            call_id,
            ok,
            output,
            file_diff,
            images,
        } => (
            nocode_protocol::NOTIF_TOOL_FINISHED,
            to_params(&nocode_protocol::ToolFinished {
                call_id,
                ok,
                output,
                file_diff,
                images: images
                    .into_iter()
                    .map(|image| nocode_protocol::ToolImageBlock {
                        media_type: image.media_type,
                        data: image.data,
                    })
                    .collect(),
            }),
        ),
        // 总线要先调整回放起点，自己发通知
        AgentEvent::ConversationRewound { .. } => return None,
        // turn.completed 由 turn 任务在 submit 返回后带 usage 统一下发
        AgentEvent::TurnCompleted { .. } => return None,
        AgentEvent::TurnFailed {
            turn_id: t,
            error,
            code,
            retryable,
            reason,
            status_code,
            retry_after_ms,
        } => {
            *failed = Some(error.clone());
            (
                nocode_protocol::NOTIF_TURN_FAILED,
                to_params(&nocode_protocol::TurnFailed {
                    turn_id: t,
                    error,
                    code: Some(code),
                    retryable,
                    user_message_id: None,
                    reason,
                    status_code,
                    retry_after_ms,
                }),
            )
        }
        AgentEvent::ThinkingDelta(text) => (
            nocode_protocol::NOTIF_REASONING_DELTA,
            to_params(&nocode_protocol::ReasoningDelta { text }),
        ),
        AgentEvent::UsageUpdated {
            usage,
            context_tokens,
            context_window,
            breakdown,
        } => (
            nocode_protocol::NOTIF_USAGE_UPDATED,
            to_params(&nocode_protocol::UsageUpdated {
                usage: usage_wire(&usage),
                context_tokens,
                context_window,
                breakdown,
            }),
        ),
        AgentEvent::RetryScheduled {
            attempt,
            max_retries,
            delay_ms,
            reason,
        } => (
            nocode_protocol::NOTIF_MODEL_RETRY,
            to_params(&nocode_protocol::ModelRetry {
                attempt,
                max_retries,
                delay_ms,
                reason,
            }),
        ),
        AgentEvent::StreamRecovery {
            attempt,
            max_retries,
            error,
        } => (
            nocode_protocol::NOTIF_STREAM_RECOVERY,
            to_params(&nocode_protocol::StreamRecovery {
                attempt,
                max_retries,
                error,
            }),
        ),
        AgentEvent::CompactionStarted {
            id,
            trigger,
            attempt,
            max_attempts,
            status,
            reason,
        } => (
            nocode_protocol::NOTIF_COMPACTION_STARTED,
            to_params(&nocode_protocol::CompactionStarted {
                id,
                trigger,
                attempt,
                max_attempts,
                status,
                reason,
            }),
        ),
        AgentEvent::CompactionFinished {
            id,
            trigger,
            status,
            tokens_before,
            tokens_after,
            error,
            attempt,
            max_attempts,
        } => (
            nocode_protocol::NOTIF_COMPACTION_FINISHED,
            to_params(&nocode_protocol::CompactionFinished {
                id,
                trigger,
                status,
                tokens_before,
                tokens_after,
                error,
                attempt,
                max_attempts,
            }),
        ),
        AgentEvent::GuideDelivered { text } => (
            nocode_protocol::NOTIF_GUIDE_DELIVERED,
            to_params(&nocode_protocol::GuideDelivered { text }),
        ),
        AgentEvent::Warning { message } => (
            nocode_protocol::NOTIF_WARNING,
            to_params(&nocode_protocol::Warning { message }),
        ),
        AgentEvent::GoalChanged {
            action,
            source,
            goal,
        } => (
            nocode_protocol::NOTIF_GOAL_CHANGED,
            to_params(&nocode_protocol::GoalChanged {
                action,
                source,
                goal: goal.and_then(|goal| serde_json::to_value(goal).ok()),
            }),
        ),
        AgentEvent::GoalVerification(entry) => (
            nocode_protocol::NOTIF_GOAL_VERIFICATION,
            to_params(&goal_verification_wire(entry)),
        ),
    };
    Some(pair)
}

/// 把 `session_id` 并入通知参数：一条连接上多路复用多个会话。
pub(super) fn with_session_id(mut params: Value, session_id: &str) -> Value {
    if let Some(obj) = params.as_object_mut() {
        obj.insert("session_id".into(), json!(session_id));
    }
    params
}
