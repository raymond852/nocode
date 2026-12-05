//! TaskOutput：读取后台任务的状态与输出。对应原 `handlers/task-output*.ts`。

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};
use crate::tasks::{TaskSnapshot, TaskStatus, TASK_TYPE_AGENT, TASK_TYPE_BASH};
use crate::traits::{
    normalize_semantic_bool, normalize_semantic_number, PermissionKind, Tool, UnknownKeys,
};

const TASK_OUTPUT_DEFAULT_LENGTH: usize = 32_000;
const TASK_OUTPUT_MAX_LENGTH: usize = 160_000;
const TASK_OUTPUT_PERSIST_THRESHOLD_CHARS: usize = 100_000;
const TASK_OUTPUT_RESULT_BUDGET_BYTES: usize = 400_000;
const TASK_OUTPUT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const TASK_OUTPUT_DEFAULT_TIMEOUT_MS: u64 = 30_000;
const TASK_OUTPUT_MAX_TIMEOUT_MS: u64 = 600_000;
const TASK_OUTPUT_FILE_TAIL_BYTES: u64 = 8 * 1024 * 1024;
const TASK_OUTPUT_RUNNING_BASH_PREFIX_BYTES: u64 = 30_000;

const TASK_OUTPUT_DESCRIPTION: &str = "DEPRECATED: Background tasks return their output file path in the tool result, and you receive a <task-notification> with the same path when the task completes.
- For bash tasks: prefer using the Read tool on that output file path \u{2014} it contains stdout/stderr.
- For local_agent tasks: use the Agent tool result directly. Do NOT Read the .output file \u{2014} it is a symlink to the full subagent conversation transcript (JSONL) and will overflow your context window.
- For remote_agent tasks: prefer using the Read tool on the output file path \u{2014} it contains the streamed remote session output (same as bash).

- Retrieves output from a running or completed task (background shell, agent, or remote session)
- Takes a task_id parameter identifying the task
- Returns the task output along with status information
- Use block=true (default) to wait for task completion
- Use block=false for non-blocking check of current status
- Task IDs can be found using the /tasks command
- Works with all task types: background shells, async agents, and remote sessions";

pub struct TaskOutputTool;

#[async_trait]
impl Tool for TaskOutputTool {
    fn name(&self) -> &str {
        "TaskOutput"
    }

    fn aliases(&self) -> &[&str] {
        &[
            "AgentOutputTool",
            "BashOutputTool",
            "AgentOutput",
            "BashOutput",
        ]
    }

    fn description(&self) -> &str {
        TASK_OUTPUT_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": {"type": "string", "description": "The task ID to get output from"},
                "block": {"type": "boolean", "default": true, "description": "Whether to wait for completion"},
                "timeout": {
                    "type": "number",
                    "minimum": 0,
                    "maximum": TASK_OUTPUT_MAX_TIMEOUT_MS,
                    "default": TASK_OUTPUT_DEFAULT_TIMEOUT_MS,
                    "description": "Max wait time in ms"
                }
            },
            "required": ["task_id", "block", "timeout"],
            "additionalProperties": false
        })
    }

    /// 原版是 `.strict()`：多余的参数报给模型。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Reject
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    /// provider schema 要求三个字段都显式传入，但运行时有默认值：先补齐再过校验。
    fn normalize_input(&self, mut input: Value) -> Value {
        normalize_semantic_bool(&mut input, "block");
        normalize_semantic_number(&mut input, "timeout");
        if let Some(fields) = input.as_object_mut() {
            fields.entry("block").or_insert(json!(true));
            fields
                .entry("timeout")
                .or_insert(json!(TASK_OUTPUT_DEFAULT_TIMEOUT_MS));
        }
        input
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::artifact(
            TASK_OUTPUT_RESULT_BUDGET_BYTES,
            TASK_OUTPUT_RESULT_BUDGET_BYTES,
        )
        .max_chars(TASK_OUTPUT_PERSIST_THRESHOLD_CHARS)
        .compact_sizes()
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let task_id = input
            .get("task_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if task_id.is_empty() {
            return ToolOutcome::failure("Task ID is required");
        }
        let Some(initial) = ctx.tasks.get(task_id) else {
            return ToolOutcome::failure(format!("No task found with ID: {task_id}"));
        };
        let block = input.get("block").and_then(Value::as_bool).unwrap_or(true);
        if !block {
            return finish(initial, RetrievalStatus::NotReady, ctx).await;
        }
        let timeout_ms = input
            .get("timeout")
            .and_then(Value::as_f64)
            .map_or(TASK_OUTPUT_DEFAULT_TIMEOUT_MS, |ms| {
                ms.clamp(0.0, TASK_OUTPUT_MAX_TIMEOUT_MS as f64) as u64
            });
        let started = Instant::now();
        let deadline = Duration::from_millis(timeout_ms);
        let task = loop {
            if ctx.cancel.is_cancelled() {
                return ToolOutcome::err("TaskOutput was cancelled while waiting for the task");
            }
            let Some(task) = ctx.tasks.get(task_id) else {
                return ToolOutcome::ok(format_result(RetrievalStatus::Timeout, None));
            };
            if !task.status.is_active() || started.elapsed() >= deadline {
                break task;
            }
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => {
                    return ToolOutcome::err("TaskOutput was cancelled while waiting for the task")
                }
                _ = tokio::time::sleep(TASK_OUTPUT_POLL_INTERVAL) => {}
            }
        };
        finish(task, RetrievalStatus::Timeout, ctx).await
    }
}

async fn finish(
    task: TaskSnapshot,
    active_status: RetrievalStatus,
    ctx: &ToolContext,
) -> ToolOutcome {
    let active = task.status.is_active();
    let task_id = task.task_id.clone();
    let projected = project(task).await;
    if active {
        return ToolOutcome::ok(format_result(active_status, Some(&projected)));
    }
    // 投影成功之后才算结果已交付；提前标记会在读取失败或取消时吞掉完成通知
    if ctx.cancel.is_cancelled() {
        return ToolOutcome::err("TaskOutput was cancelled while waiting for the task");
    }
    ctx.tasks.mark_notified(&task_id);
    ToolOutcome::ok(format_result(RetrievalStatus::Success, Some(&projected)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetrievalStatus {
    Success,
    NotReady,
    Timeout,
}

impl RetrievalStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::NotReady => "not_ready",
            Self::Timeout => "timeout",
        }
    }
}

/// 给模型看的任务投影。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ProjectedTask {
    task_id: String,
    task_type: String,
    status: String,
    output: String,
    exit_code: Option<i32>,
    error: Option<String>,
    output_file: Option<String>,
}

async fn project(task: TaskSnapshot) -> ProjectedTask {
    tokio::task::spawn_blocking(move || project_blocking(&task))
        .await
        .unwrap_or_default()
}

fn project_blocking(task: &TaskSnapshot) -> ProjectedTask {
    let path = task.output_file.as_deref();
    let read = if task.task_type == TASK_TYPE_BASH && task.status == TaskStatus::Running {
        // 运行中要看到开头而不是末尾：命令的报错与进度提示通常在头部
        read_running_prefix(path)
    } else {
        read_tail(path)
    };
    let available = read.is_some();
    let disk_output = read.unwrap_or_default();
    let output = if task.task_type == TASK_TYPE_AGENT {
        task.result
            .clone()
            .filter(|r| !r.is_empty())
            .unwrap_or(disk_output)
    } else {
        disk_output
    };
    ProjectedTask {
        task_id: task.task_id.clone(),
        task_type: task.task_type.clone(),
        status: task.status.as_str().to_string(),
        output,
        exit_code: task.exit_code,
        error: if task.task_type == TASK_TYPE_BASH {
            None
        } else {
            task.error.clone()
        },
        output_file: path.filter(|_| available).map(|p| p.display().to_string()),
    }
}

fn read_running_prefix(path: Option<&Path>) -> Option<String> {
    let file = std::fs::File::open(path?).ok()?;
    let mut buffer = Vec::new();
    file.take(TASK_OUTPUT_RUNNING_BASH_PREFIX_BYTES)
        .read_to_end(&mut buffer)
        .ok()?;
    Some(String::from_utf8_lossy(&buffer).into_owned())
}

fn read_tail(path: Option<&Path>) -> Option<String> {
    let mut file = std::fs::File::open(path?).ok()?;
    let size = file.metadata().ok()?.len();
    let start = size.saturating_sub(TASK_OUTPUT_FILE_TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer).ok()?;
    let omitted = size.saturating_sub(buffer.len() as u64);
    let content = String::from_utf8_lossy(&buffer);
    Some(if omitted > 0 {
        format!(
            "[{}KB of earlier output omitted]\n{content}",
            (omitted as f64 / 1024.0).round() as u64
        )
    } else {
        content.into_owned()
    })
}

fn format_result(status: RetrievalStatus, task: Option<&ProjectedTask>) -> String {
    let mut blocks = vec![format!(
        "<retrieval_status>{}</retrieval_status>",
        status.as_str()
    )];
    if let Some(task) = task {
        blocks.push(format!("<task_id>{}</task_id>", task.task_id));
        blocks.push(format!("<task_type>{}</task_type>", task.task_type));
        blocks.push(format!("<status>{}</status>", task.status));
        if let Some(code) = task.exit_code {
            blocks.push(format!("<exit_code>{code}</exit_code>"));
        }
        if !task.output.trim().is_empty() {
            // 没有真实文件时 task_id 不是可读路径，不能写成 Full output，留给外层落盘
            let content = match &task.output_file {
                Some(path) => truncate_task_output(&task.output, path, configured_length()),
                None => task.output.clone(),
            };
            blocks.push(format!("<output>\n{}\n</output>", content.trim_end()));
        }
        if let Some(error) = task.error.as_deref().filter(|e| !e.is_empty()) {
            blocks.push(format!("<error>{error}</error>"));
        }
    }
    blocks.join("\n\n")
}

fn configured_length() -> usize {
    resolve_task_output_length(std::env::var("TASK_MAX_OUTPUT_LENGTH").ok().as_deref())
}

fn resolve_task_output_length(configured: Option<&str>) -> usize {
    match configured
        .map(str::trim)
        .and_then(|value| value.parse::<i64>().ok())
    {
        Some(parsed) if parsed > 0 => (parsed as usize).min(TASK_OUTPUT_MAX_LENGTH),
        _ => TASK_OUTPUT_DEFAULT_LENGTH,
    }
}

/// 长度按 UTF-16 码元计，超长时保留尾部并指向完整文件。
fn truncate_task_output(output: &str, path: &str, max_length: usize) -> String {
    let units: Vec<u16> = output.encode_utf16().collect();
    if units.len() <= max_length {
        return output.to_string();
    }
    let prefix = format!("[Truncated. Full output: {path}]\n\n");
    let tail_length = max_length.saturating_sub(prefix.encode_utf16().count());
    let tail = String::from_utf16_lossy(&units[units.len() - tail_length..]);
    format!("{prefix}{tail}")
}

/// TaskStop 共用：把序列化字段的顺序固定下来（`json!` 的 map 按键排序）。
pub(crate) fn ordered_json(fields: Vec<(&str, Value)>) -> String {
    let body = fields
        .into_iter()
        .map(|(key, value)| format!("{}:{value}", Value::String(key.to_string())))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{body}}}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::{TaskCompletion, TaskSnapshot};

    fn ctx() -> ToolContext {
        ToolContext::new(std::env::temp_dir())
    }

    fn bash_task(dir: &Path, id: &str, content: &str) -> TaskSnapshot {
        let file = dir.join(format!("{id}.log"));
        std::fs::write(&file, content).unwrap();
        let mut task = TaskSnapshot::new(id, TASK_TYPE_BASH, "demo");
        task.output_file = Some(file);
        task
    }

    fn call(task_id: &str, block: bool, timeout: u64) -> Value {
        json!({"task_id": task_id, "block": block, "timeout": timeout})
    }

    #[test]
    fn defaults_are_filled_before_validation() {
        let filled = TaskOutputTool.normalize_input(json!({"task_id": "x", "block": "false"}));
        assert_eq!(
            filled,
            json!({"task_id": "x", "block": false, "timeout": 30_000})
        );
    }

    #[tokio::test]
    async fn unknown_tasks_are_reported_through_the_failure_envelope() {
        let out = TaskOutputTool
            .execute(&call("nope", false, 0), &ctx())
            .await;
        assert!(!out.ok);
        assert_eq!(
            out.output,
            "<tool_use_error>No task found with ID: nope</tool_use_error>"
        );
        let empty = TaskOutputTool.execute(&call("", false, 0), &ctx()).await;
        assert_eq!(
            empty.output,
            "<tool_use_error>Task ID is required</tool_use_error>"
        );
    }

    #[tokio::test]
    async fn a_running_task_is_not_ready_and_shows_its_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx();
        ctx.tasks
            .register(bash_task(dir.path(), "exec_1", "hello\n"), None);
        let out = TaskOutputTool
            .execute(&call("exec_1", false, 0), &ctx)
            .await;
        assert!(out.ok);
        assert_eq!(
            out.output,
            "<retrieval_status>not_ready</retrieval_status>\n\n<task_id>exec_1</task_id>\n\n<task_type>local_bash</task_type>\n\n<status>running</status>\n\n<output>\nhello\n</output>"
        );
        // 没拿到终态结果，通知必须还在
        ctx.tasks
            .finish("exec_1", TaskCompletion::new(TaskStatus::Completed));
        assert!(ctx.tasks.has_pending_notifications(None));
    }

    #[tokio::test]
    async fn a_terminal_read_suppresses_the_notification() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx();
        ctx.tasks
            .register(bash_task(dir.path(), "exec_1", "done\n"), None);
        let mut completion = TaskCompletion::new(TaskStatus::Failed);
        completion.exit_code = Some(3);
        ctx.tasks.finish("exec_1", completion);
        let out = TaskOutputTool
            .execute(&call("exec_1", false, 0), &ctx)
            .await;
        assert!(
            out.output
                .starts_with("<retrieval_status>success</retrieval_status>"),
            "{}",
            out.output
        );
        assert!(
            out.output.contains("<status>failed</status>"),
            "{}",
            out.output
        );
        assert!(
            out.output.contains("<exit_code>3</exit_code>"),
            "{}",
            out.output
        );
        assert!(!ctx.tasks.has_pending_notifications(None));
    }

    #[tokio::test]
    async fn blocking_waits_for_completion() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx();
        ctx.tasks
            .register(bash_task(dir.path(), "exec_1", "x"), None);
        let registry = ctx.tasks.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            registry.finish("exec_1", TaskCompletion::new(TaskStatus::Completed));
        });
        let out = TaskOutputTool
            .execute(&call("exec_1", true, 5_000), &ctx)
            .await;
        assert!(
            out.output
                .starts_with("<retrieval_status>success</retrieval_status>"),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn blocking_times_out_with_the_current_state() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx();
        ctx.tasks
            .register(bash_task(dir.path(), "exec_1", "x"), None);
        let out = TaskOutputTool.execute(&call("exec_1", true, 0), &ctx).await;
        assert!(
            out.output
                .starts_with("<retrieval_status>timeout</retrieval_status>"),
            "{}",
            out.output
        );
        assert!(
            out.output.contains("<status>running</status>"),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn cancellation_interrupts_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx();
        ctx.tasks
            .register(bash_task(dir.path(), "exec_1", "x"), None);
        ctx.cancel.cancel();
        let out = TaskOutputTool
            .execute(&call("exec_1", true, 5_000), &ctx)
            .await;
        assert!(!out.ok);
        assert_eq!(
            out.output,
            "TaskOutput was cancelled while waiting for the task"
        );
    }

    #[tokio::test]
    async fn agent_tasks_prefer_their_result() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx();
        let mut task = bash_task(dir.path(), "agent_1", "raw transcript");
        task.task_type = TASK_TYPE_AGENT.to_string();
        ctx.tasks.register(task, None);
        let mut completion = TaskCompletion::new(TaskStatus::Completed);
        completion.result = Some("final answer".to_string());
        ctx.tasks.finish("agent_1", completion);
        let out = TaskOutputTool
            .execute(&call("agent_1", false, 0), &ctx)
            .await;
        assert!(
            out.output.contains("<output>\nfinal answer\n</output>"),
            "{}",
            out.output
        );
        assert!(!out.output.contains("raw transcript"), "{}", out.output);
    }

    #[test]
    fn output_is_cut_to_the_tail_with_a_pointer() {
        let cut = truncate_task_output(&"x".repeat(200), "/tmp/o.log", 100);
        assert!(cut.starts_with("[Truncated. Full output: /tmp/o.log]\n\nxxx"));
        assert_eq!(cut.chars().count(), 100);
        assert_eq!(truncate_task_output("short", "/p", 100), "short");
    }

    #[test]
    fn output_length_comes_from_the_environment_value() {
        assert_eq!(resolve_task_output_length(None), 32_000);
        assert_eq!(resolve_task_output_length(Some("abc")), 32_000);
        assert_eq!(resolve_task_output_length(Some("-5")), 32_000);
        assert_eq!(resolve_task_output_length(Some("1000")), 1_000);
        assert_eq!(resolve_task_output_length(Some("999999")), 160_000);
    }

    #[test]
    fn large_files_report_what_was_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.log");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(TASK_OUTPUT_FILE_TAIL_BYTES + 2048).unwrap();
        let read = read_tail(Some(&path)).unwrap();
        assert!(
            read.starts_with("[2KB of earlier output omitted]\n"),
            "{}",
            &read[..40]
        );
    }

    #[test]
    fn a_vanished_file_projects_as_empty_without_a_path() {
        let mut task = TaskSnapshot::new("x", TASK_TYPE_BASH, "demo");
        task.output_file = Some(std::path::PathBuf::from("/nonexistent/nocode-task.log"));
        task.status = TaskStatus::Completed;
        let projected = project_blocking(&task);
        assert_eq!(projected.output, "");
        assert_eq!(projected.output_file, None);
    }

    #[test]
    fn ordered_json_keeps_field_order() {
        let text = ordered_json(vec![("z", json!("a\"b")), ("a", json!(1))]);
        assert_eq!(text, r#"{"z":"a\"b","a":1}"#);
        let _: serde_json::Map<String, Value> = serde_json::from_str(&text).unwrap();
    }
}
