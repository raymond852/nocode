//! TodoWrite / TodoRead：会话级任务清单。对应原 `handlers/todo.ts`。
//!
//! 一次写入替换全表。原版存进 session store；这里每个会话一个文件，放在存储根下：桌面端
//! 重启或换模型重建 agent 后还读得回来，也不受转录压缩影响。文件是唯一事实来源，不做内存
//! 缓存，否则同一会话的另一个 agent 手里会是旧清单。子 agent、没有存储根或会话 id 的上下文
//! 只用 [`crate::context::SessionState`]，子 agent 的清单不能盖掉父会话的。

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};
use crate::plan_mode::sanitize_session_id;
use crate::text_io::{write_text_file, WriteRequest};
use crate::traits::{PermissionKind, Tool, UnknownKeys};

const MAX_TODO_MODEL_BYTES: usize = 100_000;
const TODO_DIR: &str = "todos";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoPriority {
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
    pub priority: TodoPriority,
}

fn persisted_todos_path(storage_root: &Path, session_id: &str) -> Option<PathBuf> {
    let name = sanitize_session_id(session_id)?;
    Some(storage_root.join(TODO_DIR).join(format!("{name}.json")))
}

/// 删除会话时调用，清掉它落盘的清单。
pub fn remove_persisted_todos(storage_root: &Path, session_id: &str) {
    if let Some(path) = persisted_todos_path(storage_root, session_id) {
        let _ = std::fs::remove_file(path);
    }
}

/// 本次调用对应的清单文件；None = 只用内存。
fn todo_file(ctx: &ToolContext) -> Option<PathBuf> {
    if ctx.subagent_scope {
        return None;
    }
    persisted_todos_path(ctx.storage_dir.as_deref()?, ctx.session_id.as_deref()?)
}

/// 读不出来的文件按空清单处理：下一次 TodoWrite 会整表重写。
fn load_todos(path: &Path) -> Vec<TodoItem> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            tracing::warn!("failed to read todo list {}: {e}", path.display());
            return Vec::new();
        }
    };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        tracing::warn!("ignoring malformed todo list {}: {e}", path.display());
        Vec::new()
    })
}

fn read_todos(ctx: &ToolContext) -> Vec<TodoItem> {
    match todo_file(ctx) {
        Some(path) => load_todos(&path),
        None => ctx
            .session()
            .todos
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone(),
    }
}

fn store_todos(ctx: &ToolContext, todos: &[TodoItem]) -> Result<(), String> {
    let Some(path) = todo_file(ctx) else {
        *ctx.session()
            .todos
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = todos.to_vec();
        return Ok(());
    };
    let text = serde_json::to_string(todos).map_err(|e| e.to_string())?;
    write_text_file(
        &path,
        &text,
        WriteRequest {
            create_parents: true,
            ..Default::default()
        },
    )
    .map(|_| ())
    .map_err(|e| format!("Failed to save the todo list: {e}"))
}

fn budget() -> ResultBudget {
    ResultBudget::truncate(MAX_TODO_MODEL_BYTES, MAX_TODO_MODEL_BYTES)
}

fn todo_item_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "content": {"type": "string", "minLength": 1, "description": "Brief description of the task"},
            "status": {
                "type": "string",
                "enum": ["pending", "in_progress", "completed"],
                "description": "Current status of the task"
            },
            "priority": {
                "type": "string",
                "enum": ["high", "medium", "low"],
                "description": "Priority level of the task"
            }
        },
        "required": ["content", "status", "priority"],
        "additionalProperties": false
    })
}

fn summarize(todos: &[TodoItem]) -> Value {
    let count = |status: TodoStatus| todos.iter().filter(|t| t.status == status).count();
    json!({
        "total": todos.len(),
        "pending": count(TodoStatus::Pending),
        "inProgress": count(TodoStatus::InProgress),
        "completed": count(TodoStatus::Completed),
    })
}

pub struct TodoWriteTool;

#[async_trait]
impl Tool for TodoWriteTool {
    fn name(&self) -> &str {
        "TodoWrite"
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(30))
    }

    fn description(&self) -> &str {
        "Create and update a task list for the current session. The list is rendered to the user as your working plan.\n\n- Each todo has `content`, `status` (\"pending\" | \"in_progress\" | \"completed\"), and `priority` (\"high\" | \"medium\" | \"low\").\n- Send the full list each call; it replaces the previous one.\n- Keep one item `in_progress` at a time and mark it `completed` when done."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "items": todo_item_schema(),
                    "description": "The complete updated todo list. At most one item may be in_progress at a time."
                }
            },
            "required": ["todos"],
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

    /// 只读但有序：同批多次写入要按调用顺序生效。
    fn concurrency_safe(&self, _input: &Value) -> bool {
        false
    }

    fn result_budget(&self) -> ResultBudget {
        budget()
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let todos: Vec<TodoItem> = match input.get("todos").cloned().map(serde_json::from_value) {
            Some(Ok(todos)) => todos,
            Some(Err(e)) => {
                return ToolOutcome::failure(format!("InputValidationError: TodoWrite: {e}"))
            }
            None => return ToolOutcome::err("missing `todos` array"),
        };
        if todos.iter().any(|todo| todo.content.is_empty()) {
            return ToolOutcome::failure(
                "InputValidationError: TodoWrite: todo content must not be empty",
            );
        }
        let old_todos = read_todos(ctx);
        if let Err(message) = store_todos(ctx, &todos) {
            return ToolOutcome::err(message);
        }
        ToolOutcome::ok(
            json!({"oldTodos": old_todos, "todos": todos, "summary": summarize(&todos)})
                .to_string(),
        )
    }
}

pub struct TodoReadTool;

#[async_trait]
impl Tool for TodoReadTool {
    fn name(&self) -> &str {
        "TodoRead"
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(30))
    }

    fn description(&self) -> &str {
        "Read the current session todo list"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    /// 原版是 `.strict()`：多余的参数报给模型。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Reject
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn result_budget(&self) -> ResultBudget {
        budget()
    }

    async fn execute(&self, _input: &Value, ctx: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok(json!({"todos": read_todos(ctx)}).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn ctx() -> ToolContext {
        ToolContext::new(std::env::temp_dir())
    }

    /// 每次都是新的上下文，相当于重启或重建 agent。
    fn session_ctx(storage: &Path, session: &str) -> ToolContext {
        ToolContext::new(std::env::temp_dir())
            .with_storage_dir(storage.to_path_buf())
            .for_turn(Default::default(), Some(session.into()))
    }

    fn list(content: &str) -> Value {
        json!({"todos": [{"content": content, "status": "pending", "priority": "high"}]})
    }

    async fn stored(ctx: &ToolContext) -> Vec<TodoItem> {
        let read = TodoReadTool.execute(&json!({}), ctx).await;
        let parsed: Value = serde_json::from_str(&read.output).unwrap();
        serde_json::from_value(parsed["todos"].clone()).unwrap()
    }

    #[tokio::test]
    async fn write_replaces_the_list_and_returns_old_todos() {
        let ctx = ctx();
        let first = json!({"todos": [{"content": "a", "status": "pending", "priority": "high"}]});
        let out = TodoWriteTool.execute(&first, &ctx).await;
        assert!(out.ok, "{}", out.output);
        let parsed: Value = serde_json::from_str(&out.output).unwrap();
        assert_eq!(parsed["oldTodos"], json!([]));
        assert_eq!(
            parsed["summary"],
            json!({"total": 1, "pending": 1, "inProgress": 0, "completed": 0})
        );

        let second = json!({"todos": [
            {"content": "b", "status": "in_progress", "priority": "low"},
            {"content": "c", "status": "in_progress", "priority": "low"}
        ]});
        let out = TodoWriteTool.execute(&second, &ctx).await;
        let parsed: Value = serde_json::from_str(&out.output).unwrap();
        assert_eq!(parsed["oldTodos"][0]["content"], "a");
        assert_eq!(parsed["summary"]["inProgress"], 2);

        let items = stored(&ctx).await;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].content, "b");
    }

    #[tokio::test]
    async fn sessions_keep_separate_lists() {
        let base = ctx();
        let one = base.for_turn(Default::default(), Some("s1".into()));
        let two = base.for_turn(Default::default(), Some("s2".into()));
        let input = json!({"todos": [{"content": "a", "status": "pending", "priority": "high"}]});
        TodoWriteTool.execute(&input, &one).await;
        let read = TodoReadTool.execute(&json!({}), &two).await;
        assert_eq!(read.output, r#"{"todos":[]}"#);
    }

    #[tokio::test]
    async fn invalid_items_are_rejected_without_touching_the_store() {
        let ctx = ctx();
        let missing = json!({"todos": [{"content": "a", "status": "pending"}]});
        assert!(!TodoWriteTool.execute(&missing, &ctx).await.ok);
        let bad_status = json!({"todos": [{"content": "a", "status": "doing", "priority": "low"}]});
        assert!(!TodoWriteTool.execute(&bad_status, &ctx).await.ok);
        let empty = json!({"todos": [{"content": "", "status": "pending", "priority": "low"}]});
        assert!(!TodoWriteTool.execute(&empty, &ctx).await.ok);
        let read = TodoReadTool.execute(&json!({}), &ctx).await;
        assert_eq!(read.output, r#"{"todos":[]}"#);
    }

    #[tokio::test]
    async fn the_list_survives_a_rebuilt_context() {
        let storage = tempdir().unwrap();
        let first = session_ctx(storage.path(), "s1");
        assert!(TodoWriteTool.execute(&list("a"), &first).await.ok);

        let rebuilt = session_ctx(storage.path(), "s1");
        assert_eq!(stored(&rebuilt).await[0].content, "a");
        let out = TodoWriteTool.execute(&list("b"), &rebuilt).await;
        let parsed: Value = serde_json::from_str(&out.output).unwrap();
        assert_eq!(parsed["oldTodos"][0]["content"], "a");
    }

    #[tokio::test]
    async fn an_agent_never_serves_a_stale_list() {
        let storage = tempdir().unwrap();
        let (one, two) = (
            session_ctx(storage.path(), "s1"),
            session_ctx(storage.path(), "s1"),
        );
        assert!(TodoWriteTool.execute(&list("old"), &one).await.ok);
        assert!(TodoWriteTool.execute(&list("new"), &two).await.ok);
        assert_eq!(stored(&one).await[0].content, "new");
    }

    #[tokio::test]
    async fn persisted_sessions_stay_separate() {
        let storage = tempdir().unwrap();
        let one = session_ctx(storage.path(), "s1");
        assert!(TodoWriteTool.execute(&list("a"), &one).await.ok);
        assert!(stored(&session_ctx(storage.path(), "s2")).await.is_empty());
    }

    #[tokio::test]
    async fn subagents_cannot_overwrite_the_parent_list() {
        let storage = tempdir().unwrap();
        let parent = session_ctx(storage.path(), "s1");
        assert!(TodoWriteTool.execute(&list("parent"), &parent).await.ok);

        let child = parent.isolated();
        assert!(stored(&child).await.is_empty());
        assert!(TodoWriteTool.execute(&list("child"), &child).await.ok);
        assert_eq!(stored(&child).await[0].content, "child");
        assert_eq!(stored(&parent).await[0].content, "parent");
    }

    #[tokio::test]
    async fn a_malformed_file_reads_as_empty_and_the_next_write_repairs_it() {
        let storage = tempdir().unwrap();
        let ctx = session_ctx(storage.path(), "s1");
        let path = persisted_todos_path(storage.path(), "s1").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();

        assert!(stored(&ctx).await.is_empty());
        assert!(TodoWriteTool.execute(&list("a"), &ctx).await.ok);
        assert_eq!(stored(&ctx).await[0].content, "a");
    }

    #[tokio::test]
    async fn a_failed_save_is_reported_to_the_model() {
        let storage = tempdir().unwrap();
        // 目录位置被普通文件占住，写入必然失败
        std::fs::write(storage.path().join(TODO_DIR), "").unwrap();
        let ctx = session_ctx(storage.path(), "s1");
        let out = TodoWriteTool.execute(&list("a"), &ctx).await;
        assert!(!out.ok);
        assert!(
            out.output.starts_with("Failed to save the todo list"),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn removing_a_session_clears_its_list() {
        let storage = tempdir().unwrap();
        let ctx = session_ctx(storage.path(), "s1");
        assert!(TodoWriteTool.execute(&list("a"), &ctx).await.ok);
        remove_persisted_todos(storage.path(), "s1");
        assert!(stored(&ctx).await.is_empty());
        // 没有文件时什么也不做
        remove_persisted_todos(storage.path(), "s1");
    }

    #[tokio::test]
    async fn without_a_session_nothing_touches_the_disk() {
        let storage = tempdir().unwrap();
        let ctx =
            ToolContext::new(std::env::temp_dir()).with_storage_dir(storage.path().to_path_buf());
        assert!(TodoWriteTool.execute(&list("a"), &ctx).await.ok);
        assert_eq!(stored(&ctx).await[0].content, "a");
        assert!(!storage.path().join(TODO_DIR).exists());
    }
}
