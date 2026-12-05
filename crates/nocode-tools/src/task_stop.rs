//! TaskStop：按 ID 停止后台任务。对应原 `handlers/task-stop.ts`。

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};
use crate::task_output::ordered_json;
use crate::tasks::TaskStopError;
use crate::traits::{PermissionKind, Tool, UnknownKeys};

const MAX_TASK_STOP_MODEL_BYTES: usize = 100_000;
const TASK_STOP_LOOKUP_FAILURE_GUIDANCE: &str = "This lookup failure does not mean the task has completed or stopped; use the full task_id returned when the task started to stop it.";

const TASK_STOP_DESCRIPTION: &str = "\n- Stops a running background task by its ID\n- Takes a task_id parameter identifying the task to stop\n- Returns a success or failure status\n- Use this tool when you need to terminate a long-running task\n";

pub struct TaskStopTool;

#[async_trait]
impl Tool for TaskStopTool {
    fn name(&self) -> &str {
        "TaskStop"
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(10))
    }

    fn aliases(&self) -> &[&str] {
        &["KillShell", "KillBash"]
    }

    fn description(&self) -> &str {
        TASK_STOP_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": {"type": "string", "description": "The ID of the background task to stop"},
                "shell_id": {"type": "string", "description": "Deprecated: use task_id instead"}
            },
            "additionalProperties": false
        })
    }

    /// 原版是 `.strict()`：多余的参数报给模型。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Reject
    }

    /// 无需审批，只影响本会话启动的任务。
    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::truncate(MAX_TASK_STOP_MODEL_BYTES, MAX_TASK_STOP_MODEL_BYTES)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let field = |key: &str| {
            input
                .get(key)
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
        };
        let Some(task_id) = field("task_id").or_else(|| field("shell_id")) else {
            return ToolOutcome::err("Missing required parameter: task_id");
        };
        // 模型自己停的：子 agent 的终态通知写成「was stopped by NoCode」
        match ctx
            .tasks
            .stop_by(task_id, Some(crate::tasks::STOPPED_BY_MODEL))
        {
            Ok(task) => {
                let subject = task
                    .command
                    .clone()
                    .unwrap_or_else(|| task.task_type.clone());
                let mut fields = vec![
                    (
                        "message",
                        json!(format!("Successfully stopped task: {task_id} ({subject})")),
                    ),
                    ("task_id", json!(task_id)),
                    ("task_type", json!(task.task_type)),
                ];
                if let Some(command) = &task.command {
                    fields.push(("command", json!(command)));
                }
                ToolOutcome::ok(ordered_json(fields))
            }
            Err(TaskStopError::NotRunning(status)) => ToolOutcome::err(format!(
                "Task {task_id} is not running (status: {})",
                status.as_str()
            )),
            Err(TaskStopError::NotSupported) => {
                ToolOutcome::err(format!("Task {task_id} cannot be stopped"))
            }
            Err(TaskStopError::NotFound) => ToolOutcome::err(format!(
                "Invalid task ID \"{task_id}\". {TASK_STOP_LOOKUP_FAILURE_GUIDANCE}"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::{TaskCompletion, TaskControl, TaskSnapshot, TaskStatus, TASK_TYPE_BASH};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[derive(Default)]
    struct Flag(AtomicBool);

    impl TaskControl for Flag {
        fn stop(&self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn ctx() -> ToolContext {
        ToolContext::new(std::env::temp_dir())
    }

    fn task(id: &str) -> TaskSnapshot {
        let mut task = TaskSnapshot::new(id, TASK_TYPE_BASH, "demo");
        task.command = Some("sleep 100".to_string());
        task
    }

    #[tokio::test]
    async fn stopping_a_running_task_reports_success_in_field_order() {
        let ctx = ctx();
        let control = Arc::new(Flag::default());
        ctx.tasks.register(task("exec_1"), Some(control.clone()));
        let out = TaskStopTool
            .execute(&json!({"task_id": "exec_1"}), &ctx)
            .await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            out.output,
            r#"{"message":"Successfully stopped task: exec_1 (sleep 100)","task_id":"exec_1","task_type":"local_bash","command":"sleep 100"}"#
        );
        assert!(control.0.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn the_deprecated_field_still_works() {
        let ctx = ctx();
        ctx.tasks
            .register(task("exec_1"), Some(Arc::new(Flag::default())));
        let out = TaskStopTool
            .execute(&json!({"shell_id": "exec_1"}), &ctx)
            .await;
        assert!(out.ok, "{}", out.output);
    }

    #[tokio::test]
    async fn each_failure_has_its_own_text() {
        let ctx = ctx();
        assert_eq!(
            TaskStopTool.execute(&json!({}), &ctx).await.output,
            "Missing required parameter: task_id"
        );
        assert_eq!(
            TaskStopTool.execute(&json!({"task_id": "x"}), &ctx).await.output,
            "Invalid task ID \"x\". This lookup failure does not mean the task has completed or stopped; use the full task_id returned when the task started to stop it."
        );
        ctx.tasks.register(task("exec_1"), None);
        assert_eq!(
            TaskStopTool
                .execute(&json!({"task_id": "exec_1"}), &ctx)
                .await
                .output,
            "Task exec_1 cannot be stopped"
        );
        ctx.tasks
            .finish("exec_1", TaskCompletion::new(TaskStatus::Completed));
        assert_eq!(
            TaskStopTool
                .execute(&json!({"task_id": "exec_1"}), &ctx)
                .await
                .output,
            "Task exec_1 is not running (status: completed)"
        );
    }
}
