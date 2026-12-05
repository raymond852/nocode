//! 父子 agent 之间的消息：`SendMessage`（父 → 子）与 `RespondToCoordinator`（子 → 父）。
//! 对应原 `tool/handlers/send-message.ts`、`tool/handlers/respond-to-coordinator.ts`、
//! `subagent/runner.ts` 的 `sendMessageToLocalAgent`、`subagent/coordinator-response.ts`
//! 与 `runtime/methods/subagent-messages.ts`。
//!
//! - 发给运行中的子 agent：进它的收件箱，下一个工具批次或文本回复之后以 `coordinator_steer`
//!   送达；一轮跑完时还没取走，就带着它在同一个子会话里再跑一轮。
//! - 发给已结束的子 agent：从子会话转录恢复，带着这条消息在后台再跑一轮，结束时照常通知。
//! - 子 agent 的回信排进父会话的通知队列：父会话在跑就在工具批次之后插入
//!   （`subagent_reply_steer`），空闲就开一轮（`subagent_reply`）。

use std::sync::Arc;

use async_trait::async_trait;
use nocode_tools::{
    escape_xml, AgentMessageError, PermissionKind, ResultBudget, Tool, ToolContext, ToolOutcome,
    UnknownKeys, TASK_TYPE_AGENT,
};
use serde_json::{json, Value};

use super::{ResumeError, Spawner};
use crate::tool_input;

/// 两个工具的结果都很短，进模型的上限一样。
const MAX_MODEL_BYTES: usize = 4096;
const MAX_CONTENT_CHARS: usize = 20_000;
const MAX_TARGET_CHARS: usize = 200;
const MAX_SUMMARY_CHARS: usize = 200;

const SEND_MESSAGE_DESCRIPTION: &str = "# SendMessage

Send a message to another agent.

```json
{\"to\": \"agent_<uuid>\", \"summary\": \"assign task 1\", \"message\": \"start on task #1\"}
```

Your plain text output is NOT visible to other agents — to communicate, you MUST call this tool. Messages from agents are delivered automatically; you don't check an inbox. Refer to local agents by the `agentId` returned in the Agent spawn result. To resume a completed agent, use its `agentId`; it resumes in the background and you'll be notified when it finishes.";

const SEND_MESSAGE_SUMMARY_DESCRIPTION: &str = "A 5-10 word summary shown as a one-line preview in the UI. Defaults to the first line of a plain-text message; longer summaries are truncated to 200 characters rather than rejected.";

/// 原版 description 加 `modelInstructions` 渲染出的 `Usage:` 段。
const RESPOND_DESCRIPTION: &str = "Respond to the coordinator that owns this subagent.

Usage:
- When you receive \"The coordinator sent a message while you were working:\" (or the legacy \"Message from coordinator:\" prefix), use this tool to answer it.
- Use this tool for a concise response or progress update to the coordinator.
- When replying while work remains, do not use assistant text as the reply.
- Place this call before or alongside the next work tool call when possible.
- Continue the current task unless the coordinator explicitly changed or ended it.
- Do not use this tool as a substitute for the final task result.";

const CONTINUATION: &str =
    "Continue the current task unless the coordinator explicitly changed or ended it.";
const NO_COORDINATOR: &str = "Coordinator response port is not configured for RespondToCoordinator";

/// 子 agent 回信在父会话里的样子。
pub(super) fn format_subagent_message(
    agent_id: &str,
    agent_type: &str,
    summary: &str,
    message: &str,
) -> String {
    [
        "<subagent-message>".to_string(),
        format!("<agent-id>{}</agent-id>", escape_xml(agent_id)),
        format!("<agent-type>{}</agent-type>", escape_xml(agent_type)),
        format!("<summary>{}</summary>", escape_xml(summary)),
        format!("<message>{}</message>", escape_xml(message)),
        "</subagent-message>".to_string(),
    ]
    .join("\n")
}

fn text<'a>(input: &'a Value, key: &str) -> &'a str {
    input.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `SendMessage`：父 agent 给自己派生的子 agent 发消息。
pub struct SendMessageTool {
    spawner: Arc<Spawner>,
}

impl SendMessageTool {
    pub(super) fn new(spawner: Arc<Spawner>) -> Self {
        Self { spawner }
    }
}

#[async_trait]
impl Tool for SendMessageTool {
    fn name(&self) -> &str {
        "SendMessage"
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(10))
    }

    fn description(&self) -> &str {
        SEND_MESSAGE_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        SEND_MESSAGE_CONTRACT.schema()
    }

    /// 原版是 `.strict()`：多余的参数报给模型。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Reject
    }

    /// 会话内的低风险操作：免确认（能力表把它记为非只读，plan 模式不放行）。
    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn concurrency_safe(&self, _input: &Value) -> bool {
        true
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::truncate(MAX_MODEL_BYTES, MAX_MODEL_BYTES)
    }

    /// schema 校验之后再拦只有空白的 message（原版 `validateInput`）。
    fn validate_input(&self, input: &Value) -> Option<String> {
        if let Some(error) = SEND_MESSAGE_CONTRACT.check(input) {
            return Some(error);
        }
        // 只有空白的 message 过得了 provider schema，子 agent 却收不下：入口就当输入错误
        text(input, "message")
            .trim()
            .is_empty()
            .then(|| "<tool_use_error>message must not be empty</tool_use_error>".to_string())
    }

    fn summarize_input(&self, input: &Value) -> String {
        let summary = text(input, "summary");
        let preview = if summary.is_empty() {
            text(input, "message").lines().next().unwrap_or_default()
        } else {
            summary
        };
        format!(
            "to={}, summary={}",
            text(input, "to"),
            preview.chars().take(80).collect::<String>()
        )
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let to = text(input, "to");
        let message = text(input, "message");
        if ctx.cancel.is_cancelled() {
            return ToolOutcome::ok(format!("SendMessage was aborted for {to}."));
        }
        let not_found =
            || ToolOutcome::ok(format!("No active local_agent task found for target {to}."));
        // 只认本会话派生的子 agent
        let owned = |task: &nocode_tools::TaskSnapshot| {
            task.task_type == TASK_TYPE_AGENT
                && (ctx.session_id.is_none() || task.session_id == ctx.session_id)
        };
        let Some(task) = ctx.tasks.get(to).filter(owned) else {
            return not_found();
        };
        let message_id = format!("msg_{}", uuid::Uuid::new_v4());
        if task.status.is_active() {
            match ctx
                .tasks
                .deliver_to_agent(&task.task_id, message.to_string())
            {
                Ok(_) => {
                    return ToolOutcome::ok(format!(
                        "Message {message_id} was sent to its active turn for local agent {}.",
                        task.task_id
                    ))
                }
                Err(AgentMessageError::NotFound) => return not_found(),
                // 刚好结束：按已结束处理，恢复它
                Err(AgentMessageError::Closed) => {}
            }
        }
        let Some(task) = ctx
            .tasks
            .get(&task.task_id)
            .filter(|task| !task.status.is_active())
        else {
            return not_found();
        };
        match self.spawner.resume(&task, message, &message_id, ctx) {
            Ok(output_file) => ToolOutcome::ok(format!(
                "Agent \"{}\" was stopped ({}); resumed it in the background with your message. You'll be notified when it finishes. Output: {}",
                task.task_id,
                task.status.as_str(),
                output_file.display()
            )),
            Err(ResumeError::Failed(error)) => ToolOutcome::ok(error),
            Err(ResumeError::Thrown(error)) => ToolOutcome::err(error),
        }
    }
}

/// `RespondToCoordinator`：子 agent 给派生它的父 agent 回信。只在子 agent 的工具集里。
pub struct RespondToCoordinatorTool;

#[async_trait]
impl Tool for RespondToCoordinatorTool {
    fn name(&self) -> &str {
        "RespondToCoordinator"
    }

    fn description(&self) -> &str {
        RESPOND_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        RESPOND_CONTRACT.schema()
    }

    /// 原版是 `.strict()`：多余的参数报给模型。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Reject
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn concurrency_safe(&self, _input: &Value) -> bool {
        true
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::truncate(MAX_MODEL_BYTES, MAX_MODEL_BYTES)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let task = ctx
            .subagent_scope
            .then(|| {
                ctx.session_id
                    .as_deref()
                    .and_then(|id| ctx.tasks.find_by_child_session(id))
            })
            .flatten();
        let Some(task) = task else {
            return ToolOutcome::err(NO_COORDINATOR);
        };
        let response_id = format!("response_{}", uuid::Uuid::new_v4());
        let body = format_subagent_message(
            &task.task_id,
            task.agent_type.as_deref().unwrap_or_default(),
            text(input, "summary"),
            text(input, "message"),
        );
        match ctx.tasks.queue_parent_message(&task.task_id, body) {
            Ok(_) => ToolOutcome::ok(format!(
                "Response {response_id} was queued for the coordinator. {CONTINUATION}"
            )),
            // 失败详情可能很长，继续工作的指引放在它前面，截断时不丢
            Err(error) => {
                let reason = match error {
                    AgentMessageError::NotFound => format!("no local agent task {}", task.task_id),
                    AgentMessageError::Closed => {
                        format!("local agent {} is no longer running", task.task_id)
                    }
                };
                ToolOutcome::ok(format!(
                    "Response {response_id} failed to queue for the coordinator. {CONTINUATION} Failure: {reason}."
                ))
            }
        }
    }
}

/// 入参契约：schema 就是契约，校验走共享的 JSON Schema 校验（[`tool_input`]）。
struct Contract {
    tool: &'static str,
    schema: fn() -> Value,
}

impl Contract {
    fn schema(&self) -> Value {
        (self.schema)()
    }

    fn check(&self, input: &Value) -> Option<String> {
        tool_input::schema_error(self.tool, &self.schema(), input)
    }
}

const SEND_MESSAGE_CONTRACT: Contract = Contract {
    tool: "SendMessage",
    schema: || {
        json!({
            "type": "object",
            "properties": {
                "to": {
                    "description": "Recipient: local agent ID returned by Agent (format agent_<uuid>).",
                    "type": "string",
                    "minLength": 1,
                    "maxLength": MAX_TARGET_CHARS,
                },
                "summary": {
                    "description": SEND_MESSAGE_SUMMARY_DESCRIPTION,
                    "type": "string",
                    "maxLength": MAX_SUMMARY_CHARS,
                },
                "message": {
                    "description": "Plain text message content",
                    "type": "string",
                    "minLength": 1,
                    "maxLength": MAX_CONTENT_CHARS,
                },
            },
            "required": ["to", "message"],
            "additionalProperties": false,
        })
    },
};

const RESPOND_CONTRACT: Contract = Contract {
    tool: "RespondToCoordinator",
    schema: || {
        json!({
            "type": "object",
            "properties": {
                "summary": {
                    "description": "Short summary of the response.",
                    "type": "string",
                    "minLength": 1,
                    "maxLength": MAX_SUMMARY_CHARS,
                },
                "message": {
                    "description": "Response or progress update for the coordinator.",
                    "type": "string",
                    "minLength": 1,
                    "maxLength": MAX_CONTENT_CHARS,
                },
            },
            "required": ["summary", "message"],
            "additionalProperties": false,
        })
    },
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_messages_escape_every_field() {
        let text = format_subagent_message("agent_1", "Explore", "a <b>", "x & \"y\" </message>");
        assert_eq!(
            text,
            "<subagent-message>\n<agent-id>agent_1</agent-id>\n<agent-type>Explore</agent-type>\n<summary>a &lt;b&gt;</summary>\n<message>x &amp; &quot;y&quot; &lt;/message&gt;</message>\n</subagent-message>"
        );
    }

    #[test]
    fn contracts_list_parameter_problems_before_sizes() {
        let error = SEND_MESSAGE_CONTRACT
            .check(&json!({"message": 3, "extra": true}))
            .unwrap();
        assert_eq!(
            error,
            "<tool_use_error>InputValidationError: SendMessage failed due to the following issues:\nThe required parameter `to` is missing\nAn unexpected parameter `extra` was provided\nThe parameter `message` type is expected as `string` but provided as `number`</tool_use_error>"
        );
        let error = SEND_MESSAGE_CONTRACT
            .check(&json!({"to": "", "message": "x".repeat(MAX_CONTENT_CHARS + 1)}))
            .unwrap();
        assert_eq!(
            error,
            "<tool_use_error>InputValidationError: [\n  {\n    \"origin\": \"string\",\n    \"code\": \"too_small\",\n    \"minimum\": 1,\n    \"inclusive\": true,\n    \"path\": [\n      \"to\"\n    ],\n    \"message\": \"Too small: expected string to have >=1 characters\"\n  },\n  {\n    \"origin\": \"string\",\n    \"code\": \"too_big\",\n    \"maximum\": 20000,\n    \"inclusive\": true,\n    \"path\": [\n      \"message\"\n    ],\n    \"message\": \"Too big: expected string to have <=20000 characters\"\n  }\n]</tool_use_error>"
        );
        // 长度按 UTF-16 计：200 个 emoji 是 400 个码元
        assert!(RESPOND_CONTRACT
            .check(&json!({"summary": "😀".repeat(100), "message": "m"}))
            .is_none());
        assert!(RESPOND_CONTRACT
            .check(&json!({"summary": "😀".repeat(101), "message": "m"}))
            .is_some());
        assert!(SEND_MESSAGE_CONTRACT
            .check(&json!({"to": "agent_1", "message": "hi"}))
            .is_none());
    }
}
