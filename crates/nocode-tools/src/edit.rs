//! Edit：精确字符串替换。对应原 `handlers/edit.ts`。
//!
//! 文件先按原编码解码、行尾归一成 LF 后匹配，写回时恢复编码与行尾。失败一律走
//! `<tool_use_error>` 信封，模型可以修正后重试。

use std::path::Path;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};
use crate::edit_matchers::{
    find_edit_match, normalize_replacement_for_match, preserve_quote_style, EditMatch,
};
use crate::memory_stamp::stamp_memory_origin;
use crate::path_policy::{resolve_tool_path, EMPTY_PATH_MESSAGE};
use crate::read::missing_file_message;
use crate::read_state::{ReadFileEntry, ReadFileState};
use crate::text_io::{
    self, detect_line_endings, normalize_line_endings, FsErrorCode, TextFile, WriteRequest,
};
use crate::traits::{normalize_semantic_bool, PermissionKind, Tool};
use crate::write::{FILE_NOT_READ_MESSAGE, FILE_STALE_MESSAGE, FILE_STATE_CURRENT_SUFFIX};
use crate::{optional_str, required_str};

const EDIT_PROVIDER_DESCRIPTION: &str = "Performs exact string replacement in a file.\n\n- You must Read the file in this conversation before editing, or the call will fail.\n- `old_string` must match the file exactly, including indentation, and be unique \u{2014} the edit fails otherwise. Strip the Read line prefix (line number + tab) before matching.\n- `replace_all: true` replaces every occurrence instead.";
const NON_UNIQUE_OLD_STRING_MESSAGE: &str =
    "old_string is not unique in the file. Provide more surrounding context or set replace_all to true.";
const MAX_EDIT_FILE_SIZE_BYTES: u64 = 1024 * 1024 * 1024;

pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "Edit"
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(30))
    }

    fn description(&self) -> &str {
        EDIT_PROVIDER_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": {"type": "string", "description": "The absolute path to the file to modify"},
                "old_string": {"type": "string", "description": "The text to replace"},
                "new_string": {
                    "type": "string",
                    "description": "The text to replace it with (must be different from old_string)"
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace all occurrences of old_string (default false)"
                }
            },
            "required": ["file_path", "old_string", "new_string"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::Write
    }

    fn normalize_input(&self, mut input: Value) -> Value {
        normalize_semantic_bool(&mut input, "replace_all");
        input
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::truncate(1_000_000, 100_000)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let file_path = optional_str(input, "file_path")
            .unwrap_or_default()
            .to_string();
        let (old_string, new_string) = match (
            required_str(input, "old_string"),
            required_str(input, "new_string"),
        ) {
            (Ok(old), Ok(new)) => (old, new),
            (Err(e), _) | (_, Err(e)) => return ToolOutcome::err(e),
        };
        let replace_all = input
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match edit_file(&file_path, &old_string, &new_string, replace_all, ctx) {
            Ok(message) => ToolOutcome::ok(message),
            Err(message) => ToolOutcome::failure(message),
        }
    }
}

fn edit_file(
    file_path: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
    ctx: &ToolContext,
) -> Result<String, String> {
    if old_string == new_string {
        return Err(
            "No changes to make: old_string and new_string are exactly the same.".to_string(),
        );
    }
    if file_path.is_empty() {
        return Err(EMPTY_PATH_MESSAGE.to_string());
    }
    let cwd = ctx.cwd();
    let path = resolve_tool_path(file_path, &cwd)?;

    let info = match std::fs::metadata(&path) {
        Ok(info) => info,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if old_string.is_empty() {
                return write_result(ctx, &path, file_path, "", new_string, replace_all, None);
            }
            return Err(missing_file_message(&path, &cwd));
        }
        Err(e) => return Err(text_io::map_io_error(e, &path).message),
    };
    if info.len() > MAX_EDIT_FILE_SIZE_BYTES {
        return Err(
            "File is too large to edit (1GB). Maximum editable file size is 1GB.".to_string(),
        );
    }

    let read = text_io::read_text_file(&path).map_err(|e| match e.code {
        FsErrorCode::NotFound => missing_file_message(&path, &cwd),
        _ => e.message,
    })?;
    let content = normalize_line_endings(&read.content);
    let old_normalized = normalize_line_endings(old_string);
    let requested_new = normalize_line_endings(new_string);
    let session = ctx.session();

    if old_string.is_empty() {
        if !content.trim().is_empty() {
            return Err("Cannot create new file - file already exists.".to_string());
        }
        read_state_failure(
            &path,
            &read,
            &session.read_files.lock().unwrap_or_else(|p| p.into_inner()),
        )?;
        return write_result(
            ctx,
            &path,
            file_path,
            &content,
            &requested_new,
            replace_all,
            Some(&read),
        );
    }

    if path.to_string_lossy().ends_with(".ipynb") {
        return Err(
            "File is a Jupyter Notebook, which this tool cannot edit. Modify the notebook JSON with Bash or Write instead."
                .to_string(),
        );
    }

    read_state_failure(
        &path,
        &read,
        &session.read_files.lock().unwrap_or_else(|p| p.into_inner()),
    )?;

    let (actual_old, strategy) = match find_edit_match(&content, &old_normalized, replace_all) {
        EditMatch::NotFound => {
            return Err(format!(
                "String to replace not found in file.\nString: {old_string}"
            ))
        }
        EditMatch::Ambiguous { candidate_count } => {
            return Err(ambiguous_message(candidate_count, old_string))
        }
        EditMatch::Matched {
            actual, strategy, ..
        } => (actual, strategy),
    };
    let match_count = content.matches(actual_old.as_str()).count();
    if !replace_all && match_count > 1 {
        return Err(ambiguous_message(match_count, old_string));
    }

    let normalized_new = normalize_replacement_for_match(strategy, &requested_new);
    let actual_new = preserve_quote_style(&old_normalized, &actual_old, &normalized_new);
    let new_content = apply_edit(&content, &actual_old, &actual_new, replace_all);
    write_result(
        ctx,
        &path,
        file_path,
        &content,
        &new_content,
        replace_all,
        Some(&read),
    )
}

fn read_state_failure(
    path: &Path,
    current: &TextFile,
    state: &ReadFileState,
) -> Result<(), String> {
    let Some(last) = state.get(path).filter(|entry| !entry.is_partial_view) else {
        return Err(FILE_NOT_READ_MESSAGE.to_string());
    };
    // 亚毫秒级精度不稳定，只在整数毫秒晚于读取记录或大小变化时判过期
    let changed = current.revision.mtime_ms_floor() > last.mtime_ms
        || last.size_bytes != current.revision.size_bytes;
    if !changed || (last.is_strict_full_read() && last.content == current.content) {
        return Ok(());
    }
    Err(FILE_STALE_MESSAGE.to_string())
}

fn ambiguous_message(match_count: usize, old_string: &str) -> String {
    if match_count > 0 {
        format!(
            "Found {match_count} matches of the string to replace, but replace_all is false. To replace all occurrences, set replace_all to true. To replace only one occurrence, please provide more context to uniquely identify the instance.\nString: {old_string}"
        )
    } else {
        NON_UNIQUE_OLD_STRING_MESSAGE.to_string()
    }
}

/// 删除整行时连同行尾一起删，不留空行。
fn apply_edit(content: &str, old_string: &str, new_string: &str, replace_all: bool) -> String {
    let with_newline = format!("{old_string}\n");
    let search = if new_string.is_empty()
        && !old_string.ends_with('\n')
        && content.contains(&with_newline)
    {
        with_newline.as_str()
    } else {
        old_string
    };
    if replace_all {
        content.replace(search, new_string)
    } else {
        content.replacen(search, new_string, 1)
    }
}

fn write_result(
    ctx: &ToolContext,
    path: &Path,
    file_path: &str,
    original: &str,
    new_content: &str,
    replace_all: bool,
    read: Option<&TextFile>,
) -> Result<String, String> {
    let to_write = stamp_memory_origin(new_content, path, ctx);
    let revision = text_io::write_text_file(
        path,
        &to_write,
        WriteRequest {
            encoding: read.map(|r| r.encoding),
            line_endings: Some(
                read.map_or_else(|| detect_line_endings(original), |r| r.line_endings),
            ),
            expected: read.map(|r| &r.revision),
            create_parents: true,
        },
    )
    .map_err(|e| e.message)?;
    ctx.session()
        .read_files
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .set(ReadFileEntry::after_write(
            "Edit", path, to_write, &revision,
        ));
    Ok(if replace_all {
        format!("The file {file_path} has been updated. All occurrences were successfully replaced.{FILE_STATE_CURRENT_SUFFIX}")
    } else {
        format!("The file {file_path} has been updated successfully.{FILE_STATE_CURRENT_SUFFIX}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::ReadTool;
    use std::fs;
    use std::time::{Duration, SystemTime};
    use tempfile::tempdir;

    fn seeded(content: &[u8]) -> (tempfile::TempDir, ToolContext) {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), content).unwrap();
        let ctx = ToolContext::new(dir.path());
        (dir, ctx)
    }

    async fn read(ctx: &ToolContext) {
        let out = ReadTool::default()
            .execute(&json!({"file_path": "a.txt"}), ctx)
            .await;
        assert!(out.ok, "{}", out.output);
    }

    async fn edit(ctx: &ToolContext, old: &str, new: &str) -> ToolOutcome {
        EditTool
            .execute(
                &json!({"file_path": "a.txt", "old_string": old, "new_string": new}),
                ctx,
            )
            .await
    }

    fn body(dir: &tempfile::TempDir) -> Vec<u8> {
        fs::read(dir.path().join("a.txt")).unwrap()
    }

    #[tokio::test]
    async fn replaces_a_unique_match_and_keeps_state_current() {
        let (dir, ctx) = seeded(b"alpha beta");
        read(&ctx).await;
        let out = edit(&ctx, "beta", "gamma").await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            out.output,
            "The file a.txt has been updated successfully. (file state is current in your context \u{2014} no need to Read it back)"
        );
        assert_eq!(body(&dir), b"alpha gamma");
        // 第二次编辑不用重新 Read
        assert!(edit(&ctx, "alpha", "omega").await.ok);
    }

    #[tokio::test]
    async fn identical_strings_are_rejected_first() {
        let (_dir, ctx) = seeded(b"x");
        let out = edit(&ctx, "same", "same").await;
        assert_eq!(
            out.output,
            "<tool_use_error>No changes to make: old_string and new_string are exactly the same.</tool_use_error>"
        );
    }

    #[tokio::test]
    async fn empty_path_uses_the_failure_envelope() {
        let ctx = ToolContext::new("/tmp");
        let out = EditTool
            .execute(
                &json!({"file_path": "", "old_string": "a", "new_string": "b"}),
                &ctx,
            )
            .await;
        assert_eq!(
            out.output,
            "<tool_use_error>Tool path must not be empty</tool_use_error>"
        );
    }

    #[tokio::test]
    async fn unread_and_stale_files_are_refused() {
        let (dir, ctx) = seeded(b"content\n");
        assert_eq!(
            edit(&ctx, "content", "x").await.output,
            format!("<tool_use_error>{FILE_NOT_READ_MESSAGE}</tool_use_error>")
        );
        read(&ctx).await;
        fs::write(dir.path().join("a.txt"), b"content changed\n").unwrap();
        assert_eq!(
            edit(&ctx, "content", "x").await.output,
            format!("<tool_use_error>{FILE_STALE_MESSAGE}</tool_use_error>")
        );
        assert_eq!(body(&dir), b"content changed\n");
    }

    #[tokio::test]
    async fn mtime_change_with_identical_full_read_content_is_forgiven() {
        let (dir, ctx) = seeded(b"content");
        read(&ctx).await;
        let file = fs::File::options()
            .write(true)
            .open(dir.path().join("a.txt"))
            .unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        assert!(edit(&ctx, "content", "x").await.ok);
    }

    #[tokio::test]
    async fn missing_string_reports_what_was_searched() {
        let (_dir, ctx) = seeded(b"content");
        read(&ctx).await;
        assert_eq!(
            edit(&ctx, "absent", "x").await.output,
            "<tool_use_error>String to replace not found in file.\nString: absent</tool_use_error>"
        );
    }

    #[tokio::test]
    async fn multiple_matches_need_replace_all() {
        let (dir, ctx) = seeded(b"foo foo foo");
        read(&ctx).await;
        let out = edit(&ctx, "foo", "bar").await;
        assert!(!out.ok);
        assert!(out.output.starts_with("<tool_use_error>Found 3 matches of the string to replace, but replace_all is false."), "{}", out.output);
        let all = EditTool
            .execute(
                &json!({"file_path": "a.txt", "old_string": "foo", "new_string": "bar", "replace_all": true}),
                &ctx,
            )
            .await;
        assert_eq!(
            all.output,
            "The file a.txt has been updated. All occurrences were successfully replaced. (file state is current in your context \u{2014} no need to Read it back)"
        );
        assert_eq!(body(&dir), b"bar bar bar");
    }

    #[tokio::test]
    async fn empty_old_string_creates_a_file() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = EditTool
            .execute(
                &json!({"file_path": "new/b.txt", "old_string": "", "new_string": "hi"}),
                &ctx,
            )
            .await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(fs::read(dir.path().join("new/b.txt")).unwrap(), b"hi");
    }

    #[tokio::test]
    async fn empty_old_string_on_a_real_file_is_refused_but_a_blank_file_is_filled() {
        let (_dir, ctx) = seeded(b"data");
        assert_eq!(
            edit(&ctx, "", "x").await.output,
            "<tool_use_error>Cannot create new file - file already exists.</tool_use_error>"
        );
        let (blank_dir, blank) = seeded(b"  \n");
        read(&blank).await;
        assert!(edit(&blank, "", "filled").await.ok);
        assert_eq!(body(&blank_dir), b"filled");
    }

    #[tokio::test]
    async fn missing_file_suggests_a_sibling() {
        let (_dir, ctx) = seeded(b"x");
        let out = EditTool
            .execute(
                &json!({"file_path": "b.txt", "old_string": "x", "new_string": "y"}),
                &ctx,
            )
            .await;
        assert!(
            out.output.starts_with(
                "<tool_use_error>File does not exist. Note: your current working directory is "
            ),
            "{}",
            out.output
        );
        assert!(
            out.output
                .ends_with(" Did you mean a.txt?</tool_use_error>"),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn crlf_files_keep_their_endings() {
        let (dir, ctx) = seeded(b"one\r\ntwo\r\nthree\r\n");
        read(&ctx).await;
        assert!(edit(&ctx, "one\ntwo", "ONE\nTWO").await.ok);
        assert_eq!(body(&dir), b"ONE\r\nTWO\r\nthree\r\n");
    }

    #[tokio::test]
    async fn non_utf8_files_are_not_corrupted() {
        let (dir, ctx) = seeded(b"\xd6\xd0\xce\xc4 tail\n");
        read(&ctx).await;
        let out = edit(&ctx, "tail", "\u{5c3e}").await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(body(&dir), b"\xd6\xd0\xce\xc4 \xce\xb2\n");
    }

    #[tokio::test]
    async fn deletion_removes_the_trailing_newline_too() {
        let (dir, ctx) = seeded(b"keep\ndrop\nkeep too\n");
        read(&ctx).await;
        assert!(edit(&ctx, "drop", "").await.ok);
        assert_eq!(body(&dir), b"keep\nkeep too\n");
    }

    #[tokio::test]
    async fn straight_quotes_edit_curly_text_and_keep_the_style() {
        let (dir, ctx) = seeded("say \u{201c}hello\u{201d} now".as_bytes());
        read(&ctx).await;
        assert!(edit(&ctx, "\"hello\"", "\"world\"").await.ok);
        assert_eq!(
            String::from_utf8(body(&dir)).unwrap(),
            "say \u{201c}world\u{201d} now"
        );
    }

    #[tokio::test]
    async fn dollar_signs_in_the_replacement_stay_literal() {
        let (dir, ctx) = seeded(b"price");
        read(&ctx).await;
        assert!(edit(&ctx, "price", "$& $1 $$").await.ok);
        assert_eq!(body(&dir), b"$& $1 $$");
    }

    #[tokio::test]
    async fn notebooks_are_refused() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("n.ipynb"), "{}").unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = EditTool
            .execute(
                &json!({"file_path": "n.ipynb", "old_string": "{", "new_string": "["}),
                &ctx,
            )
            .await;
        assert!(out.output.contains("Jupyter Notebook"), "{}", out.output);
    }

    #[test]
    fn replace_all_accepts_semantic_booleans() {
        let normalized = EditTool.normalize_input(json!({"replace_all": "yes"}));
        assert_eq!(normalized, json!({"replace_all": true}));
    }
}
