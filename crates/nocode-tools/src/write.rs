//! Write：覆盖或新建文件。对应原 `handlers/write.ts`。
//!
//! 已存在的文件必须先 Read 且未过期；沿用读到的编码与行尾，原子写入。

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};
use crate::memory_stamp::stamp_memory_origin;
use crate::path_policy::resolve_tool_path;
use crate::read_state::{ReadFileEntry, ReadFileState};
use crate::required_str;
use crate::text_io::{self, FsErrorCode, TextFile, WriteRequest};
use crate::traits::{PermissionKind, Tool};

const WRITE_PROVIDER_DESCRIPTION: &str = "Writes a file to the local filesystem, overwriting if one exists.\n\nWhen to use: creating a new file, or fully replacing one you've already Read. Overwriting an existing file you haven't Read will fail. For partial changes, use Edit instead.";
pub const FILE_NOT_READ_MESSAGE: &str =
    "File has not been read yet. Read it first before writing to it.";
pub const FILE_STALE_MESSAGE: &str =
    "File has been modified since read, either by the user or by a linter. Read it again before attempting to write it.";
pub const FILE_STATE_CURRENT_SUFFIX: &str =
    " (file state is current in your context \u{2014} no need to Read it back)";

pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &str {
        "Write"
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(30))
    }

    fn description(&self) -> &str {
        WRITE_PROVIDER_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": {
                    "type": "string",
                    "description": "The absolute path to the file to write (must be absolute, not relative)"
                },
                "content": {"type": "string", "description": "The content to write to the file"}
            },
            "required": ["file_path", "content"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::Write
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::truncate(1_000_000, 100_000)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let (file_path, content) = match (
            required_str(input, "file_path"),
            required_str(input, "content"),
        ) {
            (Ok(path), Ok(content)) => (path, content),
            (Err(e), _) | (_, Err(e)) => return ToolOutcome::err(e),
        };
        let path = match resolve_tool_path(&file_path, &ctx.cwd()) {
            Ok(path) => path,
            Err(e) => return ToolOutcome::err(e),
        };

        let original = match text_io::read_text_file(&path) {
            Ok(file) => Some(file),
            Err(e) if e.code == FsErrorCode::NotFound => None,
            Err(e) => return ToolOutcome::err(e.message),
        };
        let session = ctx.session();
        if let Some(file) = &original {
            let state = session.read_files.lock().unwrap_or_else(|p| p.into_inner());
            if let Err(message) = assert_fresh(&path, file, &state) {
                return ToolOutcome::err(message);
            }
        }

        let to_write = stamp_memory_origin(&content, &path, ctx);
        let request = WriteRequest {
            encoding: original.as_ref().map(|f| f.encoding),
            line_endings: original.as_ref().map(|f| f.line_endings),
            expected: original.as_ref().map(|f| &f.revision),
            create_parents: true,
        };
        let revision = match text_io::write_text_file(&path, &to_write, request) {
            Ok(revision) => revision,
            Err(e) => return ToolOutcome::err(e.message),
        };
        session
            .read_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .set(ReadFileEntry::after_write(
                "Write", &path, to_write, &revision,
            ));

        let updated = original
            .as_ref()
            .is_some_and(|file| !file.content.is_empty());
        ToolOutcome::ok(if updated {
            format!(
                "The file {file_path} has been updated successfully.{FILE_STATE_CURRENT_SUFFIX}"
            )
        } else {
            format!("File created successfully at: {file_path}{FILE_STATE_CURRENT_SUFFIX}")
        })
    }
}

/// 写前新鲜度校验：没读过或只看过部分视图算未读；版本变了但严格完整读过且内容
/// 一致时放行（touch、格式化后恢复之类不算改动）。
fn assert_fresh(
    path: &std::path::Path,
    current: &TextFile,
    state: &ReadFileState,
) -> Result<(), String> {
    let Some(last) = state.get(path).filter(|entry| !entry.is_partial_view) else {
        return Err(FILE_NOT_READ_MESSAGE.to_string());
    };
    let revision = &current.revision;
    let changed = last.revision_id != revision.id
        || revision.mtime_ms_floor() > last.mtime_ms
        || last.size_bytes != revision.size_bytes;
    if !changed || (last.is_strict_full_read() && last.content == current.content) {
        return Ok(());
    }
    Err(FILE_STALE_MESSAGE.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::ReadTool;
    use std::fs;
    use std::time::{Duration, SystemTime};
    use tempfile::tempdir;

    async fn write(ctx: &ToolContext, path: &str, content: &str) -> ToolOutcome {
        WriteTool
            .execute(&json!({"file_path": path, "content": content}), ctx)
            .await
    }

    async fn read(ctx: &ToolContext, path: &str) -> ToolOutcome {
        ReadTool::default()
            .execute(&json!({"file_path": path}), ctx)
            .await
    }

    fn bump_mtime(path: &std::path::Path) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
    }

    #[tokio::test]
    async fn creates_files_with_parents_and_reports_creation() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = write(&ctx, "deep/er/a.txt", "hello").await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            out.output,
            "File created successfully at: deep/er/a.txt (file state is current in your context \u{2014} no need to Read it back)"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("deep/er/a.txt")).unwrap(),
            "hello"
        );
    }

    #[tokio::test]
    async fn overwriting_an_unread_file_fails() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "old").unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = write(&ctx, "a.txt", "new").await;
        assert!(!out.ok);
        assert_eq!(out.output, FILE_NOT_READ_MESSAGE);
        assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), "old");
    }

    #[tokio::test]
    async fn read_then_write_updates_and_a_second_write_needs_no_read() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "old").unwrap();
        let ctx = ToolContext::new(dir.path());
        read(&ctx, "a.txt").await;
        let out = write(&ctx, "a.txt", "new").await;
        assert!(out.ok, "{}", out.output);
        assert!(out
            .output
            .starts_with("The file a.txt has been updated successfully."));
        assert!(write(&ctx, "a.txt", "newer").await.ok);
        assert_eq!(
            fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "newer"
        );
    }

    #[tokio::test]
    async fn an_empty_existing_file_counts_as_created() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "").unwrap();
        let ctx = ToolContext::new(dir.path());
        read(&ctx, "a.txt").await;
        let out = write(&ctx, "a.txt", "x").await;
        assert!(
            out.output
                .starts_with("File created successfully at: a.txt"),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn external_change_after_read_is_stale() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        fs::write(&path, "old\n").unwrap();
        let ctx = ToolContext::new(dir.path());
        read(&ctx, "a.txt").await;
        fs::write(&path, "changed by someone\n").unwrap();
        let out = write(&ctx, "a.txt", "new").await;
        assert_eq!(out.output, FILE_STALE_MESSAGE);
        assert_eq!(fs::read_to_string(&path).unwrap(), "changed by someone\n");
    }

    #[tokio::test]
    async fn touching_a_fully_read_file_is_forgiven() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        fs::write(&path, "same").unwrap();
        let ctx = ToolContext::new(dir.path());
        read(&ctx, "a.txt").await;
        bump_mtime(&path);
        assert!(write(&ctx, "a.txt", "new").await.ok);
    }

    #[tokio::test]
    async fn a_ranged_read_is_not_forgiven_for_a_touch() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        fs::write(&path, "a\nb\n").unwrap();
        let ctx = ToolContext::new(dir.path());
        ReadTool::default()
            .execute(&json!({"file_path": "a.txt", "limit": 1}), &ctx)
            .await;
        bump_mtime(&path);
        assert_eq!(write(&ctx, "a.txt", "new").await.output, FILE_STALE_MESSAGE);
    }

    #[tokio::test]
    async fn a_partial_view_does_not_count_as_read() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("w.txt"),
            "0123456789012345678\n".repeat(11_000),
        )
        .unwrap();
        let ctx = ToolContext::new(dir.path());
        assert!(read(&ctx, "w.txt").await.ok);
        assert_eq!(
            write(&ctx, "w.txt", "new").await.output,
            FILE_NOT_READ_MESSAGE
        );
    }

    #[tokio::test]
    async fn a_context_seed_counts_as_read_unless_it_is_partial() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("MEMORY.md");
        fs::write(&path, "- a\n").unwrap();
        let seeded = |partial| {
            let ctx = ToolContext::new(dir.path());
            let file = text_io::read_text_file(&path).unwrap();
            ctx.session()
                .read_files
                .lock()
                .unwrap()
                .set(ReadFileEntry::from_context(&path, &file, partial));
            ctx
        };
        assert_eq!(
            write(&seeded(true), "MEMORY.md", "- b\n").await.output,
            FILE_NOT_READ_MESSAGE
        );
        // 不是 Read 的视图：之后的 Read 给正文，不给 Wasted call 存根
        assert_eq!(
            read(&seeded(false), "MEMORY.md").await.output,
            "1\t- a\n2\t"
        );
        assert!(write(&seeded(false), "MEMORY.md", "- b\n").await.ok);
    }

    #[tokio::test]
    async fn encoding_and_line_endings_are_preserved() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("g.txt");
        fs::write(&path, b"\xd6\xd0\r\n\xce\xc4\r\n").unwrap();
        let ctx = ToolContext::new(dir.path());
        read(&ctx, "g.txt").await;
        assert!(write(&ctx, "g.txt", "文\n中\n").await.ok);
        assert_eq!(fs::read(&path).unwrap(), b"\xce\xc4\r\n\xd6\xd0\r\n");
    }

    #[tokio::test]
    async fn a_binary_target_reports_the_encoding_error() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("b.bin"), [0u8, 1, 2]).unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = write(&ctx, "b.bin", "x").await;
        assert!(
            out.output
                .starts_with("Unsupported or binary text encoding: "),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn child_agents_do_not_inherit_read_state() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "old").unwrap();
        let parent = ToolContext::new(dir.path());
        read(&parent, "a.txt").await;
        let child = parent.isolated();
        assert_eq!(
            write(&child, "a.txt", "new").await.output,
            FILE_NOT_READ_MESSAGE
        );
    }

    #[tokio::test]
    async fn reads_saved_at_the_end_of_a_turn_survive_a_restart() {
        let dir = tempdir().unwrap();
        let storage = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "old").unwrap();
        fs::write(dir.path().join("b.txt"), "old").unwrap();
        let session = |ctx: ToolContext| ctx.for_turn(Default::default(), Some("s1".to_string()));
        let before = session(ToolContext::new(dir.path()).with_storage_dir(storage.path()));
        read(&before, "a.txt").await;
        before.save_read_state();
        // 子 agent 的读取不落盘
        let child = before.isolated();
        read(&child, "b.txt").await;
        child.save_read_state();

        // 新进程：同一个存储根、同一个会话
        let after = session(ToolContext::new(dir.path()).with_storage_dir(storage.path()));
        assert!(write(&after, "a.txt", "new").await.ok);
        assert_eq!(
            write(&after, "b.txt", "new").await.output,
            FILE_NOT_READ_MESSAGE
        );
        // 别的会话看不到
        let other = ToolContext::new(dir.path()).with_storage_dir(storage.path());
        let other = other.for_turn(Default::default(), Some("s2".to_string()));
        assert_eq!(
            write(&other, "a.txt", "newer").await.output,
            FILE_NOT_READ_MESSAGE
        );

        crate::read_state::remove_persisted_read_state(storage.path(), "s1");
        let removed = session(ToolContext::new(dir.path()).with_storage_dir(storage.path()));
        assert_eq!(
            write(&removed, "a.txt", "again").await.output,
            FILE_NOT_READ_MESSAGE
        );
    }
}
