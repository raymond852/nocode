//! 压缩后的补回：重读最近碰过的文件、plan 文件，重述摘要吃掉的公告。
//!
//! 对应原 `core/src/runtime/helpers/compact-post-reminders.ts`、
//! `plan-file-continuity.ts` 与 `methods/compact-active.ts` 的附件部分。
//! 原版的读取状态表这里没有，候选由历史推导：上一次补回的文件带结构化记录留在历史里，
//! 第二次压缩仍能看到它们。补回了全文的文件另给出读取记录，压缩后工具的读取状态只留这几条。

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use nocode_providers::{ContentBlock, Message};
use nocode_tools::read_state::{ReadFileEntry, READ_FILE_STATE_SCHEMA_VERSION};
use nocode_tools::text_io::Revision;
use serde_json::json;
use tokio::sync::Mutex;

use crate::context::announcements::{self, Announcer};
use crate::memories;
use crate::permission::PermissionGate;
use crate::reminders::{self, reminder_message};
use crate::session::Session;

const POST_COMPACT_MAX_FILES: usize = 5;
const POST_COMPACT_MAX_FILE_TOKENS: u64 = 5_000;
const POST_COMPACT_MAX_TOTAL_TOKENS: u64 = 50_000;
const READ_MAX_FILE_SIZE_BYTES: u64 = 256 * 1024;
const PLAN_MODE_MAX_PLAN_CHARS: u64 = 20_000;
const PLAN_FILE_REFERENCE_MAX_BYTES: u64 = PLAN_MODE_MAX_PLAN_CHARS * 4 + 1024;
const ESTIMATED_TOKEN_CHAR_DIVISOR: u64 = 3;
const RESTORE_SOURCE_TOOLS: [&str; 3] = ["Read", "Write", "Edit"];
const SKIPPED_MEDIA_EXTENSIONS: [&str; 11] = [
    ".jpg", ".jpeg", ".png", ".gif", ".webp", ".mp4", ".mov", ".webm", ".mpeg", ".mpg", ".pdf",
];

/// 同视图、文件未变时 Read 的模型可见结果。
pub const READ_FILE_UNCHANGED_STUB: &str =
    "Wasted call — file unchanged since your last Read. Refer to that earlier tool_result instead.";

/// 文本的 token 粗估：中文按两个估算字符计入。
pub fn estimate_text_tokens(text: &str) -> u64 {
    let chinese = text
        .chars()
        .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
        .count() as u64;
    let total = text.encode_utf16().count() as u64;
    (chinese + total).div_ceil(ESTIMATED_TOKEN_CHAR_DIVISOR)
}

/// 每个文件一条，后面的记录覆盖前面的。
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileRecord {
    path: PathBuf,
    /// 工具输入的原始写法；相对写法的 deny 规则要按它再判定一次。
    requested_path: Option<String>,
    read_at_ms: Option<i64>,
    restored_from_session: bool,
}

impl FileRecord {
    /// 本进程写入的记录按文件 mtime 排序；冷恢复出的记录按读取时间排序。缺 mtime 时用读取时间。
    /// 原版在读取时记下 mtime，这里在压缩时取，外部改过的文件排得更靠前。
    fn recency(&self) -> i64 {
        let read_at = self.read_at_ms.unwrap_or(0);
        if self.restored_from_session {
            return read_at;
        }
        std::fs::metadata(&self.path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(read_at)
    }
}

/// 工具输入里的文件路径（旧工具用 `path`）。
fn input_file_path(input: &serde_json::Value) -> Option<&str> {
    input
        .get("file_path")
        .or_else(|| input.get("path"))
        .and_then(|value| value.as_str())
        .filter(|path| !path.is_empty())
}

/// 词法规整：读取状态的路径键不触碰文件系统，文件删了也能比较。
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_path(cwd: &Path, file_path: &str) -> PathBuf {
    normalize_path(&cwd.join(file_path))
}

fn timestamp_ms(message: &Message) -> Option<i64> {
    let timestamp = message.meta.timestamp.as_deref()?;
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .map(|parsed| parsed.timestamp_millis())
}

/// 工具调用的结果：只有成功的调用才算碰过文件。
fn tool_results(messages: &[Message]) -> HashMap<&str, (&str, bool)> {
    let mut results = HashMap::new();
    for message in messages {
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } = block
            {
                results.insert(tool_use_id.as_str(), (content.as_str(), *is_error));
            }
        }
    }
    results
}

fn restored_file_of(message: &Message) -> Option<(PathBuf, Option<String>)> {
    if message.meta.source.as_deref() != Some(reminders::SOURCE_FILE_RESTORE) {
        return None;
    }
    let record = message.meta.data.as_ref()?.get("restoredFile")?;
    let path = PathBuf::from(record.get("path")?.as_str()?);
    let requested = record
        .get("requestedPath")
        .and_then(|value| value.as_str())
        .map(str::to_string);
    Some((path, requested))
}

/// 历史里 Read、Write、Edit 碰过的文件，按最近写入顺序。
/// 返回 file_unchanged 的 Read 只指向更早的结果，不算一次读取。
fn file_records(history: &[Message], cwd: &Path, resumed_messages: usize) -> Vec<FileRecord> {
    let results = tool_results(history);
    let mut records: Vec<FileRecord> = Vec::new();
    let mut set = |record: FileRecord| {
        records.retain(|existing| existing.path != record.path);
        records.push(record);
    };
    for (index, message) in history.iter().enumerate() {
        let read_at_ms = timestamp_ms(message);
        let restored_from_session = index < resumed_messages;
        if let Some((path, requested_path)) = restored_file_of(message) {
            set(FileRecord {
                path,
                requested_path,
                read_at_ms,
                restored_from_session,
            });
            continue;
        }
        for block in &message.content {
            let ContentBlock::ToolUse { id, name, input } = block else {
                continue;
            };
            if !RESTORE_SOURCE_TOOLS
                .iter()
                .any(|tool| tool.eq_ignore_ascii_case(name))
            {
                continue;
            }
            let Some(requested) = input_file_path(input) else {
                continue;
            };
            match results.get(id.as_str()) {
                Some((_, false)) => {}
                _ => continue,
            }
            if is_unchanged_read(name, id, &results) {
                continue;
            }
            let path = resolve_path(cwd, requested);
            let requested_path =
                (requested != path.to_string_lossy()).then(|| requested.to_string());
            set(FileRecord {
                path,
                requested_path,
                read_at_ms,
                restored_from_session,
            });
        }
    }
    records
}

fn is_unchanged_read(name: &str, id: &str, results: &HashMap<&str, (&str, bool)>) -> bool {
    name.eq_ignore_ascii_case("Read")
        && results
            .get(id)
            .is_some_and(|(content, _)| *content == READ_FILE_UNCHANGED_STUB)
}

/// 保留段里 Read 过的文件已在上下文中，不补回。
fn preserved_read_paths(preserved: &[Message], cwd: &Path) -> Vec<PathBuf> {
    let results = tool_results(preserved);
    let mut paths = Vec::new();
    for message in preserved {
        for block in &message.content {
            let ContentBlock::ToolUse { id, name, input } = block else {
                continue;
            };
            if !name.eq_ignore_ascii_case("Read") || is_unchanged_read(name, id, &results) {
                continue;
            }
            if let Some(path) = input_file_path(input) {
                paths.push(resolve_path(cwd, path));
            }
        }
    }
    paths
}

fn should_skip_path(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/");
    ["/.codex/memories/", "/docs/superpowers/plans/", "/.git/"]
        .iter()
        .any(|fragment| normalized.contains(fragment))
}

enum FileRead {
    Skipped,
    TooLarge,
    Text(String, Revision),
}

fn read_for_restore(path: &Path) -> FileRead {
    let lower = path.to_string_lossy().to_lowercase();
    if SKIPPED_MEDIA_EXTENSIONS
        .iter()
        .any(|extension| lower.ends_with(extension))
    {
        return FileRead::Skipped;
    }
    let Ok(metadata) = std::fs::metadata(path) else {
        return FileRead::Skipped;
    };
    if metadata.len() > READ_MAX_FILE_SIZE_BYTES {
        return FileRead::TooLarge;
    }
    match std::fs::read_to_string(path) {
        Ok(content) => FileRead::Text(content, Revision::from_metadata(&metadata)),
        Err(_) => FileRead::Skipped,
    }
}

pub(crate) fn add_line_numbers(content: &str) -> String {
    content
        .strip_suffix('\n')
        .unwrap_or(content)
        .split('\n')
        .enumerate()
        .map(|(index, line)| format!("{}\t{}", index + 1, line.strip_suffix('\r').unwrap_or(line)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_read_result(content: &str) -> String {
    if content.is_empty() {
        return "<system-reminder>Warning: the file exists but the contents are empty.</system-reminder>".to_string();
    }
    add_line_numbers(content)
}

fn format_file_reference(path: &Path) -> String {
    format!(
        "Note: {} was read before the last conversation was summarized, but the contents are too large to include. Use Read tool if you need to access it.",
        path.display()
    )
}

/// 补回的正文；补回全文时附带读取记录。只给引用提示的文件不记，之后 Read 拿到正文，
/// Edit / Write 要求先读（原版把超出 token 上限的记成部分视图，效果相同）。
fn restored_content(path: &Path, read: FileRead) -> Option<(String, Option<ReadFileEntry>)> {
    let (content, revision) = match read {
        FileRead::Skipped => return None,
        FileRead::TooLarge => return Some((format_file_reference(path), None)),
        FileRead::Text(content, revision) => (content, revision),
    };
    if estimate_text_tokens(&content) > POST_COMPACT_MAX_FILE_TOKENS {
        return Some((format_file_reference(path), None));
    }
    let input = serde_json::to_string(&json!({ "file_path": path.display().to_string() }))
        .unwrap_or_default();
    let body = format!(
        "Called the Read tool with the following input: {input}\nResult of calling the Read tool:\n{}",
        format_read_result(&content)
    );
    let entry = ReadFileEntry {
        schema_version: READ_FILE_STATE_SCHEMA_VERSION,
        tool: Some("Read".to_string()),
        path: path.to_string_lossy().into_owned(),
        content,
        offset: None,
        limit: None,
        is_partial_view: false,
        read_at_ms: chrono::Utc::now().timestamp_millis().max(0) as u64,
        revision_id: revision.id.clone(),
        mtime_ms: revision.mtime_ms_floor(),
        size_bytes: revision.size_bytes,
    };
    Some((body, Some(entry)))
}

/// 压缩后补回文件的范围。
pub struct RestoreScope<'a> {
    pub history: &'a [Message],
    pub preserved: &'a [Message],
    pub cwd: &'a Path,
    /// plan 文件、上下文前缀里的指令文件和 MEMORY.md。
    pub excluded: Vec<PathBuf>,
    /// 恢复时从磁盘读到的消息条数，这部分按读取时间排序。
    pub resumed_messages: usize,
}

#[cfg(test)]
pub fn restore_files(scope: &RestoreScope<'_>, denied: impl Fn(&str) -> bool) -> Vec<Message> {
    restore_files_with_reads(scope, denied).0
}

/// 按时间从新到旧选文件，重读磁盘上的当前内容，另给出补回了全文的文件的读取记录。
/// 先选再读：读取失败或被跳过的文件照样占名额。只跳过 deny；ask 规则照常读取，不弹确认。
fn restore_files_with_reads(
    scope: &RestoreScope<'_>,
    denied: impl Fn(&str) -> bool,
) -> (Vec<Message>, Vec<ReadFileEntry>) {
    let mut excluded: HashSet<PathBuf> = scope
        .excluded
        .iter()
        .map(|path| normalize_path(path))
        .collect();
    excluded.extend(preserved_read_paths(scope.preserved, scope.cwd));

    let mut candidates: Vec<(i64, FileRecord)> =
        file_records(scope.history, scope.cwd, scope.resumed_messages)
            .into_iter()
            .filter(|record| !should_skip_path(&record.path))
            .filter(|record| !excluded.contains(&record.path))
            .map(|record| (record.recency(), record))
            .collect();
    candidates.sort_by(|left, right| right.0.cmp(&left.0));
    candidates.truncate(POST_COMPACT_MAX_FILES);

    let mut restored = Vec::new();
    let mut reads = Vec::new();
    let mut total_tokens = 0;
    for (_, record) in candidates {
        let path_text = record.path.to_string_lossy();
        let is_denied = denied(&path_text) || record.requested_path.as_deref().is_some_and(&denied);
        if is_denied {
            continue;
        }
        let Some((content, read)) = restored_content(&record.path, read_for_restore(&record.path))
        else {
            continue;
        };
        let tokens = estimate_text_tokens(&content);
        // 总量超限的文件丢掉，不放提示；后面更小的文件仍可放入
        if total_tokens + tokens > POST_COMPACT_MAX_TOTAL_TOKENS {
            continue;
        }
        total_tokens += tokens;
        let mut data = json!({ "restoredFile": { "path": path_text } });
        if let Some(requested) = &record.requested_path {
            data["restoredFile"]["requestedPath"] = json!(requested);
        }
        restored.push(reminder_message(reminders::SOURCE_FILE_RESTORE, &content).with_data(data));
        reads.extend(read);
    }
    (restored, reads)
}

/// 已批准计划的文件：`<workspace>/.nocode/plans/plan-<session>.md`。
pub fn approved_plan_file_path(workspace: &Path, session_id: &str) -> PathBuf {
    let mut sanitized = String::new();
    let mut in_run = false;
    for c in session_id.trim().chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            sanitized.push(c);
            in_run = false;
        } else if !in_run {
            sanitized.push('-');
            in_run = true;
        }
    }
    let sanitized = sanitized.trim_matches('-');
    workspace
        .join(".nocode")
        .join("plans")
        .join(format!("plan-{sanitized}.md"))
}

fn plan_file_reference(path: &Path) -> Option<Message> {
    if std::fs::metadata(path).ok()?.len() > PLAN_FILE_REFERENCE_MAX_BYTES {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    if content.trim().is_empty() {
        return None;
    }
    let body = format!(
        "A plan file exists from plan mode at: {}\n\nPlan contents:\n\n{content}\n\nIf this plan is relevant to the current work and not already complete, continue working on it.",
        path.display()
    );
    Some(reminder_message(
        reminders::SOURCE_PLAN_FILE_REFERENCE,
        &body,
    ))
}

/// [`build`] 的输入。
pub struct PostCompactInput<'a> {
    pub session: &'a Arc<Mutex<Session>>,
    pub announcer: Option<&'a Announcer<'a>>,
    pub gate: &'a dyn PermissionGate,
    pub pre_compact: &'a [Message],
    pub preserved: &'a [Message],
    pub workspace: &'a Path,
    pub cwd: &'a Path,
}

/// 摘要两侧的公告：保留段非空时 `leading` 放在摘要之前。
#[derive(Debug, Default)]
pub struct PostCompact {
    pub leading: Vec<Message>,
    pub attachments: Vec<Message>,
    /// 压缩提交后工具读取状态里只留这些（原版 `replaceReadFileStateAfterCompact`）。
    pub read_files: Vec<ReadFileEntry>,
}

/// 压缩附件顺序：文件恢复 → plan 文件 → plan 提醒 → agent 列表 → 技能列表 → 环境 → 模型 → 输出风格。
pub async fn build(input: &PostCompactInput<'_>) -> PostCompact {
    let (session_id, resumed_messages, instruction_paths) = {
        let session = input.session.lock().await;
        let paths = session
            .runtime
            .context
            .as_ref()
            .map(|state| state.instruction_paths.clone())
            .unwrap_or_default();
        (session.id.clone(), session.runtime.resumed_messages, paths)
    };
    let plan_path = approved_plan_file_path(input.workspace, &session_id);
    let memory_index = input
        .announcer
        .and_then(|announcer| announcer.config.memory_root.as_ref())
        .map(|root| root.join(memories::MEMORY_INDEX_FILE_NAME));
    let mut excluded = vec![plan_path.clone()];
    excluded.extend(memory_index);
    excluded.extend(instruction_paths);

    let (mut attachments, mut read_files) = restore_files_with_reads(
        &RestoreScope {
            history: input.pre_compact,
            preserved: input.preserved,
            cwd: input.cwd,
            excluded,
            resumed_messages,
        },
        |path| input.gate.read_denied(path),
    );
    attachments.extend(plan_file_reference(&plan_path));
    // 保留段可能已带本次收集的完整提醒；只有简短提醒时完整说明已被摘要，仍要重发
    if !reminders::has_full_mode_reminder(input.preserved) {
        if let Some(body) = reminders::mode_reminder(&[], input.gate.plan_active()) {
            attachments.push(reminder_message(reminders::SOURCE_RUNTIME_MODE, &body));
        }
    }

    let Some(announcer) = input.announcer else {
        return PostCompact {
            leading: Vec::new(),
            attachments,
            read_files,
        };
    };
    {
        let mut session = input.session.lock().await;
        announcer.ensure_state(&mut session);
        // 指令公告压缩后照样重发，里面的 MEMORY.md 仍算读过
        read_files.extend(
            session
                .runtime
                .context
                .as_ref()
                .and_then(|state| state.memory_index_read.clone()),
        );
        attachments.extend(announcer.compact_listings(&session, input.preserved));
    }
    attachments.extend(announcer.restate_after_compact(input.pre_compact, input.preserved));
    // 保留段为空时由下一次请求的请求前公告追加在末尾，Git 也在那时读取
    let leading = if input.preserved.is_empty() {
        Vec::new()
    } else {
        announcements::compact_leading_announcements(input.session, announcer, input.preserved)
            .await
    };
    PostCompact {
        leading,
        attachments,
        read_files,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nocode_providers::Role;

    fn call(id: &str, name: &str, path: &str) -> Message {
        Message::new(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: id.into(),
                name: name.into(),
                input: json!({ "file_path": path }),
            }],
        )
    }

    fn result(id: &str, content: &str, is_error: bool) -> Message {
        Message::new(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: content.into(),
                is_error,
                images: Vec::new(),
            }],
        )
    }

    fn read(history: &mut Vec<Message>, path: &Path) {
        let id = format!("t{}", history.len());
        history.push(call(&id, "Read", &path.display().to_string()));
        history.push(result(&id, "ok", false));
    }

    fn scope<'a>(
        history: &'a [Message],
        preserved: &'a [Message],
        cwd: &'a Path,
    ) -> RestoreScope<'a> {
        RestoreScope {
            history,
            preserved,
            cwd,
            excluded: Vec::new(),
            resumed_messages: 0,
        }
    }

    fn set_mtime(path: &Path, seconds: u64) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
            .unwrap();
    }

    #[test]
    fn restored_file_is_reread_with_line_numbers() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("a.txt");
        std::fs::write(&path, "first\r\nsecond\n").unwrap();
        let mut history = Vec::new();
        read(&mut history, &path);
        // 文件在读取之后又改了，补回的是当前内容
        std::fs::write(&path, "first\r\nchanged\n").unwrap();
        let restored = restore_files(&scope(&history, &[], root.path()), |_| false);
        assert_eq!(restored.len(), 1);
        let body = reminders::reminder_body(&restored[0]).unwrap();
        assert_eq!(
            body,
            format!(
                "Called the Read tool with the following input: {{\"file_path\":\"{}\"}}\nResult of calling the Read tool:\n1\tfirst\n2\tchanged",
                path.display()
            )
        );
        assert_eq!(
            restored[0].meta.source.as_deref(),
            Some(reminders::SOURCE_FILE_RESTORE)
        );
    }

    #[test]
    fn newest_five_are_selected_and_failed_reads_keep_their_slot() {
        let root = tempfile::tempdir().unwrap();
        let mut history = Vec::new();
        for index in 0..6 {
            let path = root.path().join(format!("f{index}.txt"));
            std::fs::write(&path, format!("file {index}")).unwrap();
            set_mtime(&path, 1_000 + index);
            read(&mut history, &path);
        }
        // 最新的文件读不到：占名额，f0 也进不来
        std::fs::remove_file(root.path().join("f5.txt")).unwrap();
        set_mtime(&root.path().join("f4.txt"), 2_000);
        // 被删的文件没有 mtime，按读取时间排；给它一个最新的读取时间
        history[10].meta.timestamp = Some("2100-01-01T00:00:00+00:00".into());
        let restored = restore_files(&scope(&history, &[], root.path()), |_| false);
        let bodies: Vec<String> = restored.iter().map(Message::text).collect();
        assert_eq!(bodies.len(), 4, "{bodies:?}");
        assert!(bodies[0].contains("file 4"));
        assert!(bodies[3].contains("file 1"));
    }

    #[test]
    fn oversized_files_become_references() {
        let root = tempfile::tempdir().unwrap();
        let by_tokens = root.path().join("tokens.txt");
        std::fs::write(&by_tokens, "x".repeat(15_001)).unwrap();
        let by_bytes = root.path().join("bytes.txt");
        std::fs::write(&by_bytes, "y".repeat(READ_MAX_FILE_SIZE_BYTES as usize + 1)).unwrap();
        let mut history = Vec::new();
        read(&mut history, &by_tokens);
        read(&mut history, &by_bytes);
        let restored = restore_files(&scope(&history, &[], root.path()), |_| false);
        assert_eq!(restored.len(), 2);
        assert!(restored.iter().any(|message| message.text().contains(&format!(
            "Note: {} was read before the last conversation was summarized, but the contents are too large to include. Use Read tool if you need to access it.",
            by_tokens.display()
        ))));
        assert!(restored
            .iter()
            .all(|message| message.text().contains("too large to include")));
    }

    #[test]
    fn only_full_restores_leave_a_read_record() {
        let root = tempfile::tempdir().unwrap();
        let small = root.path().join("small.txt");
        std::fs::write(&small, "kept\n").unwrap();
        let big = root.path().join("big.txt");
        std::fs::write(&big, "x".repeat(15_001)).unwrap();
        let mut history = Vec::new();
        read(&mut history, &small);
        read(&mut history, &big);
        let (restored, reads) =
            restore_files_with_reads(&scope(&history, &[], root.path()), |_| false);
        assert_eq!(restored.len(), 2);
        // 只给了引用提示的文件不算读过
        assert_eq!(reads.len(), 1);
        assert_eq!(Path::new(&reads[0].path), small);
        assert_eq!(reads[0].content, "kept\n");
        assert!(reads[0].is_strict_full_read());
        let revision = Revision::from_metadata(&std::fs::metadata(&small).unwrap());
        assert_eq!(reads[0].revision_id, revision.id);
    }

    #[test]
    fn preserved_reads_are_excluded_unless_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let kept = root.path().join("kept.txt");
        let unchanged = root.path().join("unchanged.txt");
        std::fs::write(&kept, "kept").unwrap();
        std::fs::write(&unchanged, "unchanged").unwrap();
        let mut history = Vec::new();
        read(&mut history, &kept);
        read(&mut history, &unchanged);
        // 保留段的相对路径按工作目录解析
        let preserved = vec![
            call("p1", "Read", "./kept.txt"),
            result("p1", "kept", false),
            call("p2", "Read", &unchanged.display().to_string()),
            result("p2", READ_FILE_UNCHANGED_STUB, false),
        ];
        let restored = restore_files(&scope(&history, &preserved, root.path()), |_| false);
        assert_eq!(restored.len(), 1);
        assert!(restored[0].text().contains("unchanged.txt"));
    }

    #[test]
    fn failed_and_unknown_calls_are_not_candidates() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("a.txt");
        std::fs::write(&path, "x").unwrap();
        let text = path.display().to_string();
        let history = vec![
            call("t1", "Read", &text),
            result("t1", "denied", true),
            call("t2", "Bash", &text),
            result("t2", "ok", false),
            call("t3", "Read", &text),
            result("t3", READ_FILE_UNCHANGED_STUB, false),
        ];
        assert!(restore_files(&scope(&history, &[], root.path()), |_| false).is_empty());
    }

    #[test]
    fn write_edit_and_legacy_names_count() {
        let root = tempfile::tempdir().unwrap();
        for name in ["w.txt", "e.txt", "l.txt"] {
            std::fs::write(root.path().join(name), name).unwrap();
        }
        let dir = root.path().display().to_string();
        let mut legacy = call("t3", "read", "");
        if let ContentBlock::ToolUse { input, .. } = &mut legacy.content[0] {
            *input = json!({ "path": format!("{dir}/l.txt") });
        }
        let history = vec![
            call("t1", "Write", &format!("{dir}/w.txt")),
            result("t1", "ok", false),
            call("t2", "Edit", &format!("{dir}/e.txt")),
            result("t2", "ok", false),
            legacy,
            result("t3", "ok", false),
        ];
        assert_eq!(
            restore_files(&scope(&history, &[], root.path()), |_| false).len(),
            3
        );
    }

    #[test]
    fn deny_is_checked_on_both_spellings() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".env"), "SECRET=1").unwrap();
        let history = vec![call("t1", "Read", ".env"), result("t1", "ok", false)];
        let restored = restore_files(&scope(&history, &[], root.path()), |path| path == ".env");
        assert!(restored.is_empty());
        assert_eq!(
            restore_files(&scope(&history, &[], root.path()), |_| false).len(),
            1
        );
    }

    #[test]
    fn excluded_media_and_internal_paths_are_skipped() {
        let root = tempfile::tempdir().unwrap();
        let git = root.path().join(".git");
        std::fs::create_dir_all(&git).unwrap();
        let mut history = Vec::new();
        for path in [
            git.join("config"),
            root.path().join("a.png"),
            root.path().join("rules.md"),
        ] {
            std::fs::write(&path, "x").unwrap();
            read(&mut history, &path);
        }
        let mut restore = scope(&history, &[], root.path());
        restore.excluded = vec![root.path().join("rules.md")];
        assert!(restore_files(&restore, |_| false).is_empty());
    }

    #[test]
    fn restored_files_stay_candidates_for_the_next_compaction() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("a.txt");
        std::fs::write(&path, "x").unwrap();
        let mut history = Vec::new();
        read(&mut history, &path);
        let first = restore_files(&scope(&history, &[], root.path()), |_| false);
        let second = restore_files(&scope(&first, &[], root.path()), |_| false);
        assert_eq!(second.len(), 1);
    }

    #[test]
    fn total_budget_drops_silently_and_smaller_files_still_fit() {
        let root = tempfile::tempdir().unwrap();
        let mut history = Vec::new();
        for (index, size) in [4_900, 4_900, 100].iter().enumerate() {
            let path = root.path().join(format!("f{index}.txt"));
            std::fs::write(&path, "x".repeat(size * 3)).unwrap();
            set_mtime(&path, 2_000 - index as u64);
            read(&mut history, &path);
        }
        let restored = restore_files(&scope(&history, &[], root.path()), |_| false);
        assert_eq!(restored.len(), 3);
        assert_eq!(estimate_text_tokens(&"中".repeat(3)), 2);
        assert_eq!(estimate_text_tokens("abcd"), 2);
    }

    #[test]
    fn plan_file_path_sanitizes_the_session_id() {
        assert_eq!(
            approved_plan_file_path(Path::new("/w"), " a/b c "),
            Path::new("/w/.nocode/plans/plan-a-b-c.md")
        );
    }

    #[test]
    fn plan_reference_wraps_nonempty_plans() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("plan.md");
        assert!(plan_file_reference(&path).is_none());
        std::fs::write(&path, "  \n").unwrap();
        assert!(plan_file_reference(&path).is_none());
        std::fs::write(&path, "1. do it").unwrap();
        let body = reminders::reminder_body(&plan_file_reference(&path).unwrap()).unwrap();
        assert_eq!(
            body,
            format!(
                "A plan file exists from plan mode at: {}\n\nPlan contents:\n\n1. do it\n\nIf this plan is relevant to the current work and not already complete, continue working on it.",
                path.display()
            )
        );
    }
}
