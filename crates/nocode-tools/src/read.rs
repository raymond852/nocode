//! Read：读文本文件。对应原 `handlers/read.ts`、`handlers/read-text.ts`。
//!
//! 整文件读取有两道闸：256KiB 大小上限（只在没给 limit 时生效）和 25000 token
//! 上限；后者对整文件读取退化成部分视图，对带范围的读取直接报错。同一视图、
//! 文件未变时返回 "Wasted call" 存根，不写状态。

use std::path::Path;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::budget::{utf16_len, ResultBudget};
use crate::context::{ToolContext, ToolOutcome};
use crate::edit_matchers::levenshtein;
use crate::path_policy::resolve_tool_path;
use crate::read_image;
use crate::read_pdf;
use crate::read_state::{now_ms, ReadFileEntry, READ_FILE_STATE_SCHEMA_VERSION};
use crate::read_video;
use crate::text_io::{self, FsError, FsErrorCode, RangeRequest, Revision, TextRange};
use crate::traits::{normalize_semantic_number, ModelCapabilities, PermissionKind, Tool};
use crate::{optional_str, optional_u64, required_str};

pub const READ_MAX_FILE_SIZE_BYTES: usize = 256 * 1024;
pub const READ_MAX_OUTPUT_TOKENS: u64 = 25_000;
const READ_PARTIAL_VIEW_FIT_RATIO: f64 = 0.85;
const READ_PARTIAL_VIEW_SHRINK_RATIO: f64 = 0.7;
const READ_PARTIAL_VIEW_SHRINK_STEPS: usize = 6;
const READ_TRUNCATION_BANNER_PREFIX: &str = "[Truncated: PARTIAL view \u{2014} ";
/// 中文按两个估算字符计，再除以共享的字符除数。
const ESTIMATED_TOKEN_CHAR_DIVISOR: u64 = 3;

pub const READ_FILE_UNCHANGED_STUB: &str =
    "Wasted call \u{2014} file unchanged since your last Read. Refer to that earlier tool_result instead.";

const READ_PROVIDER_DESCRIPTION: &str = "Reads a file from the local filesystem.\n\n- `file_path` must be an absolute path.\n- Reads up to 2000 lines by default.\n- When you already know which part of the file you need, only read that part. This can be important for larger files.\n- Results are returned using cat -n format, with line numbers starting at 1\n- Reads images (PNG, JPG, \u{2026}) and presents them visually.\n- Reads videos (MP4, MOV, WEBM, \u{2026}) and presents them as video input (subject to NoCode's video input limit).\n- Reading a directory, a missing file, or an empty file returns an error or system reminder rather than content.\n- Do NOT re-read a file you just edited to verify \u{2014} Edit/Write would have errored if the change failed, and the harness tracks file state for you.";

const BLOCKING_DEVICE_PATHS: &[&str] = &[
    "/dev/console",
    "/dev/fd/0",
    "/dev/fd/1",
    "/dev/fd/2",
    "/dev/full",
    "/dev/random",
    "/dev/stderr",
    "/dev/stdin",
    "/dev/stdout",
    "/dev/tty",
    "/dev/urandom",
    "/dev/zero",
];

const UNSUPPORTED_BINARY_EXTENSIONS: &[&str] = &[
    ".7z", ".a", ".bin", ".bz2", ".class", ".dll", ".dmg", ".dylib", ".exe", ".gz", ".jar", ".o",
    ".pyc", ".rar", ".so", ".tar", ".tgz", ".wasm", ".zip",
];

/// Read 的说明与入参随模型变化：支持 PDF 的模型多一个 `pages` 字段
/// （原 `resolveModelContract`）。agent 按 (provider, model) 组装，实例不跨模型复用。
pub struct ReadTool {
    capabilities: ModelCapabilities,
    description: String,
}

impl ReadTool {
    pub fn for_model(capabilities: ModelCapabilities) -> Self {
        let description = if capabilities.supports_pdf {
            read_pdf::provider_description(READ_PROVIDER_DESCRIPTION)
        } else {
            READ_PROVIDER_DESCRIPTION.to_string()
        };
        Self {
            capabilities,
            description,
        }
    }
}

impl Default for ReadTool {
    fn default() -> Self {
        Self::for_model(ModelCapabilities::default())
    }
}

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "Read"
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(30))
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "file_path": {"type": "string", "description": "The absolute path to the file to read"},
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "The line number to start reading from. Only provide if the file is too large to read at once"
                },
                "limit": {
                    "type": "integer",
                    "exclusiveMinimum": 0,
                    "description": "The number of lines to read. Only provide if the file is too large to read at once."
                }
            },
            "required": ["file_path"],
            "additionalProperties": false
        });
        if self.capabilities.supports_pdf {
            schema["properties"]["pages"] =
                json!({"type": "string", "description": read_pdf::READ_PDF_PAGES_DESCRIPTION});
        }
        schema
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn normalize_input(&self, mut input: Value) -> Value {
        normalize_semantic_number(&mut input, "offset");
        normalize_semantic_number(&mut input, "limit");
        input
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::truncate(READ_MAX_FILE_SIZE_BYTES, READ_MAX_FILE_SIZE_BYTES)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let file_path = match required_str(input, "file_path") {
            Ok(path) => path,
            Err(e) => return ToolOutcome::err(e),
        };
        let pages = optional_str(input, "pages");
        if let Some(message) = pages.and_then(|p| read_pdf::pages_validation_failure(&file_path, p))
        {
            return ToolOutcome::failure(message);
        }
        if let Some(message) = preflight_failure(&file_path) {
            return ToolOutcome::failure(message);
        }
        let cwd = ctx.cwd();
        let path = match resolve_tool_path(&file_path, &cwd) {
            Ok(path) => path,
            Err(e) => return ToolOutcome::err(e),
        };
        let image_mime = read_image::infer_image_mime(&path);
        let video_mime = read_video::infer_video_mime(&path);
        let read_as_pdf =
            self.capabilities.supports_pdf && read_pdf::is_pdf_path(&path.to_string_lossy());
        // 媒体分支各自读文件，文件不存在时的提示统一在这里给
        if (image_mime.is_some() || video_mime.is_some() || read_as_pdf)
            && matches!(std::fs::metadata(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            return ToolOutcome::err(missing_file_message(&path, &cwd));
        }
        if let Some(mime) = image_mime {
            return read_image::read_image_file(&path, mime).await;
        }
        if let Some(mime) = video_mime {
            return read_video::read_video_file(&path, mime).await;
        }
        if read_as_pdf {
            let supports_image = self.capabilities.supports_image;
            return match read_pdf::read_pdf_file(&path, pages, supports_image, &ctx.cancel).await {
                Ok(outcome) => outcome,
                Err(error) if error.code == FsErrorCode::NotFound => {
                    ToolOutcome::err(missing_file_message(&path, &cwd))
                }
                Err(error) => ToolOutcome::err(error.message),
            };
        }
        let offset = optional_u64(input, "offset");
        let limit = optional_u64(input, "limit");
        let task_path = path.clone();
        let task_ctx = ctx.clone();
        let joined = tokio::task::spawn_blocking(move || {
            read_text_view(&task_path, offset, limit, &task_ctx)
        })
        .await;
        match joined {
            Ok(Ok(output)) => ToolOutcome::ok(output),
            Ok(Err(ReadFailure::Message(message))) => ToolOutcome::err(message),
            Ok(Err(ReadFailure::Fs(error))) if error.code == FsErrorCode::NotFound => {
                ToolOutcome::err(missing_file_message(&path, &cwd))
            }
            Ok(Err(ReadFailure::Fs(error))) => ToolOutcome::err(error.message),
            Err(e) => ToolOutcome::err(format!("read task failed: {e}")),
        }
    }
}

enum ReadFailure {
    Fs(FsError),
    Message(String),
}

impl From<FsError> for ReadFailure {
    fn from(error: FsError) -> Self {
        Self::Fs(error)
    }
}

fn read_text_view(
    path: &Path,
    offset: Option<u64>,
    limit: Option<u64>,
    ctx: &ToolContext,
) -> Result<String, ReadFailure> {
    let info = std::fs::metadata(path).map_err(|e| text_io::map_io_error(e, path))?;
    let stat = Revision::from_metadata(&info);
    let session = ctx.session();
    {
        let state = session.read_files.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(cached) = state.get(path) {
            if is_same_read_view(cached, offset, limit) && is_cached_read_fresh(cached, &stat) {
                return Ok(READ_FILE_UNCHANGED_STUB.to_string());
            }
        }
    }
    let range = text_io::read_text_range(
        path,
        RangeRequest {
            offset_line: to_range_offset_line(offset),
            limit_lines: limit,
            max_bytes: limit.is_none().then_some(READ_MAX_FILE_SIZE_BYTES as u64),
        },
    )?;
    let allow_partial = offset.is_none_or(|o| o <= 1) && limit.is_none();
    let view = range_to_view(&range, path, offset, allow_partial)?;
    let entry = ReadFileEntry {
        schema_version: READ_FILE_STATE_SCHEMA_VERSION,
        tool: Some("Read".to_string()),
        path: path.to_string_lossy().into_owned(),
        content: view.content.clone(),
        offset,
        limit,
        // offset/limit 是范围视图，不算部分视图；部分视图只表示内容被工具截断
        is_partial_view: view.truncated_by_token_cap,
        read_at_ms: now_ms(),
        revision_id: stat.id.clone(),
        mtime_ms: stat.mtime_ms_floor(),
        size_bytes: stat.size_bytes,
    };
    session
        .read_files
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .set(entry);
    Ok(view.format())
}

/// 给模型的文本视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextView {
    pub content: String,
    pub num_lines: u64,
    pub start_line: u64,
    pub total_lines: u64,
    pub truncated_by_token_cap: bool,
    pub partial_view_notice: Option<String>,
}

impl TextView {
    /// 原版把部分视图提示放进工具批次之后的附件；这里没有那条通道，按
    /// `formatReadTextOutput` 的形状放在结果开头，模型同样能看到。
    pub fn format(&self) -> String {
        let prefix = self
            .partial_view_notice
            .as_deref()
            .map(|notice| format!("{}\n\n", warning(notice)))
            .unwrap_or_default();
        if self.content.is_empty() {
            if self.num_lines >= 1 && self.total_lines > 1 {
                return format!("{prefix}{}", add_read_line_numbers("", self.start_line));
            }
            let body = if self.num_lines >= 1 || self.total_lines == 0 {
                "Warning: the file exists but the contents are empty.".to_string()
            } else {
                format!(
                    "Warning: the file exists but is shorter than the provided offset ({}). The file has {} lines.",
                    self.start_line, self.total_lines
                )
            };
            return format!("{prefix}{}", warning(&body));
        }
        format!(
            "{prefix}{}",
            add_read_line_numbers(&self.content, self.start_line)
        )
    }
}

fn warning(body: &str) -> String {
    format!("<system-reminder>{body}</system-reminder>")
}

/// `N<TAB>line` 格式；行号不补齐。
pub fn add_read_line_numbers(content: &str, start_line: u64) -> String {
    content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .enumerate()
        .map(|(index, line)| format!("{}\t{line}", index as u64 + start_line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn to_range_offset_line(offset: Option<u64>) -> u64 {
    match offset {
        Some(o) if o > 1 => o - 1,
        _ => 0,
    }
}

fn range_to_view(
    range: &TextRange,
    path: &Path,
    offset: Option<u64>,
    allow_partial: bool,
) -> Result<TextView, ReadFailure> {
    let token_count = estimate_tokens(&range.content);
    if token_count > READ_MAX_OUTPUT_TOKENS {
        let display = path.display().to_string();
        if allow_partial {
            if let Some(view) = token_cap_partial_view(range, token_count, &display) {
                return Ok(view);
            }
        }
        return Err(ReadFailure::Message(format!(
            "File content ({token_count} tokens) exceeds maximum allowed tokens ({READ_MAX_OUTPUT_TOKENS}). Use offset and limit parameters to read specific portions of the file, or search for specific content instead of reading the whole file."
        )));
    }
    let start_line = if offset == Some(0) {
        0
    } else {
        range.start_line
    };
    let empty_file = range.content.is_empty()
        && range.line_count == 0
        && start_line == 1
        && range.total_lines == 0;
    Ok(TextView {
        content: range.content.clone(),
        num_lines: if empty_file { 1 } else { range.line_count },
        start_line,
        total_lines: if empty_file { 1 } else { range.total_lines },
        truncated_by_token_cap: false,
        partial_view_notice: None,
    })
}

/// 部分视图：按 行数 × 上限 / 全文 token × 0.85 估算保留行数，超出时按 0.7 逐步缩小；
/// 用完缩小次数仍放不下（单行过长或前段很密）时改按字符截取。
fn token_cap_partial_view(
    range: &TextRange,
    token_count: u64,
    file_path: &str,
) -> Option<TextView> {
    let content = &range.content;
    let lines: Vec<&str> = split_lines_keeping_cr_out(content);
    let fits = |text: &str| estimate_tokens(text) <= READ_MAX_OUTPUT_TOKENS;
    let content_len = utf16_len(content);
    let chars_per_token = (content_len as f64 / token_count as f64).max(0.5);
    let total = lines.len() as f64;
    let estimated = (total * READ_MAX_OUTPUT_TOKENS as f64 / token_count as f64
        * READ_PARTIAL_VIEW_FIT_RATIO)
        .floor();
    let mut line_count = estimated.min(total).max(1.0) as usize;
    let mut view = lines[..line_count].join("\n");
    for _ in 0..READ_PARTIAL_VIEW_SHRINK_STEPS {
        if fits(&view) || line_count <= 1 {
            break;
        }
        line_count = ((line_count as f64 * READ_PARTIAL_VIEW_SHRINK_RATIO).floor() as usize).max(1);
        view = lines[..line_count].join("\n");
    }

    let mut by_characters = false;
    if !fits(&view) || view.trim().is_empty() {
        let mut char_count = ((READ_MAX_OUTPUT_TOKENS as f64
            * chars_per_token
            * READ_PARTIAL_VIEW_FIT_RATIO)
            .floor() as usize)
            .max(1);
        for _ in 0..READ_PARTIAL_VIEW_SHRINK_STEPS {
            view = first_utf16_units(content, char_count).to_string();
            if fits(&view) {
                break;
            }
            char_count =
                ((char_count as f64 * READ_PARTIAL_VIEW_SHRINK_RATIO).floor() as usize).max(1);
        }
        // 缩小次数用完仍放不下时不返回超限视图，由调用方按 token 超限报错
        if !fits(&view) {
            return None;
        }
        by_characters = true;
    }

    let shown_lines = if by_characters {
        view.split('\n').count() as u64
    } else {
        line_count as u64
    };
    let last_shown_line = range.start_line + shown_lines - 1;
    let tokens = format!("{token_count} tokens, cap {READ_MAX_OUTPUT_TOKENS}");
    let notice = if !by_characters && last_shown_line < range.total_lines {
        format!(
            "{READ_TRUNCATION_BANNER_PREFIX}{file_path}: showing lines {}-{last_shown_line} of {} total ({tokens}). Call Read with offset={} limit={shown_lines} for the next page, or Grep to find a specific section. Do NOT answer from this page alone if the answer may be further in the file.]",
            range.start_line,
            range.total_lines,
            last_shown_line + 1
        )
    } else {
        format!(
            "{READ_TRUNCATION_BANNER_PREFIX}{file_path}: showing the first {} of {content_len} characters ({tokens}); this file has very long lines and cannot be paginated by line. Use Grep to find a specific section, or Read with offset/limit to page through it. Do NOT answer from this excerpt alone if the answer may be elsewhere in the file.]",
            utf16_len(&view)
        )
    };
    Some(TextView {
        content: view,
        num_lines: shown_lines,
        start_line: range.start_line,
        total_lines: range.total_lines,
        truncated_by_token_cap: true,
        partial_view_notice: Some(notice),
    })
}

fn split_lines_keeping_cr_out(content: &str) -> Vec<&str> {
    content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

/// 前 `units` 个 UTF-16 单元，不切开代理对。
fn first_utf16_units(text: &str, units: usize) -> &str {
    let mut seen = 0;
    for (index, c) in text.char_indices() {
        if seen + c.len_utf16() > units {
            return &text[..index];
        }
        seen += c.len_utf16();
    }
    text
}

/// 与原版 `estimateTokens` 相同的粗估。
pub fn estimate_tokens(text: &str) -> u64 {
    let mut chinese = 0u64;
    let mut other = 0u64;
    for c in text.chars() {
        if ('\u{4e00}'..='\u{9fff}').contains(&c) {
            chinese += 1;
        } else {
            other += c.len_utf16() as u64;
        }
    }
    (chinese * 2 + other).div_ceil(ESTIMATED_TOKEN_CHAR_DIVISOR)
}

/// 只按该文件最近一次视图去重，且这个视图必须来自 Read：Edit/Write 之后模型并没
/// 看过写入后的内容，不能回存根。
fn is_same_read_view(entry: &ReadFileEntry, offset: Option<u64>, limit: Option<u64>) -> bool {
    entry.tool.as_deref().is_none_or(|tool| tool == "Read")
        && entry.offset.unwrap_or(1) == offset.unwrap_or(1)
        && entry.limit == limit
}

fn is_cached_read_fresh(entry: &ReadFileEntry, stat: &Revision) -> bool {
    !entry.is_partial_view
        && entry.mtime_ms == stat.mtime_ms_floor()
        && entry.size_bytes == stat.size_bytes
}

/// 输入预检：设备文件与已知二进制扩展名在碰文件系统之前就拒绝。
pub fn preflight_failure(file_path: &str) -> Option<String> {
    let lowered = file_path.to_lowercase();
    if BLOCKING_DEVICE_PATHS.contains(&lowered.as_str()) {
        return Some(format!(
            "Cannot read '{file_path}': this device file would block or produce infinite output."
        ));
    }
    let base = lowered.rsplit('/').next().unwrap_or(&lowered);
    let dot = base.rfind('.')?;
    if dot == 0 {
        return None;
    }
    let extension = &base[dot..];
    UNSUPPORTED_BINARY_EXTENSIONS.contains(&extension).then(|| {
        format!(
            "This tool cannot read binary files. The file appears to be a binary {extension} file. Please use appropriate tools for binary file analysis."
        )
    })
}

/// 文件不存在时的提示，顺带猜一个相近的文件名。
pub fn missing_file_message(path: &Path, cwd: &Path) -> String {
    let mut message = format!(
        "File does not exist. Note: your current working directory is {}.",
        cwd.display()
    );
    if let Some(suggestion) = find_similar_filename(path) {
        message.push_str(&format!(" Did you mean {suggestion}?"));
    }
    message
}

fn find_similar_filename(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    let target = path.file_name()?.to_string_lossy().into_owned();
    let stem = |name: &str| {
        Path::new(name)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
    };
    let target_stem = stem(&target);
    let mut entries: Vec<String> = std::fs::read_dir(parent)
        .ok()?
        .flatten()
        .filter(|entry| {
            entry
                .file_type()
                .is_ok_and(|kind| kind.is_file() || kind.is_symlink())
        })
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| *name != target)
        .collect();
    entries.sort();
    if let Some(same) = entries.iter().find(|name| stem(name) == target_stem) {
        return Some(same.clone());
    }
    let target_chars: Vec<char> = target.chars().collect();
    entries
        .into_iter()
        .find(|name| levenshtein(&name.chars().collect::<Vec<_>>(), &target_chars) <= 3)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn ctx(dir: &tempfile::TempDir) -> ToolContext {
        ToolContext::new(dir.path())
    }

    async fn read(ctx: &ToolContext, input: Value) -> ToolOutcome {
        ReadTool::default().execute(&input, ctx).await
    }

    #[test]
    fn line_numbers_are_unpadded_and_start_at_the_given_line() {
        assert_eq!(add_read_line_numbers("a\nb", 1), "1\ta\n2\tb");
        assert_eq!(add_read_line_numbers("a\r\nb", 7), "7\ta\n8\tb");
    }

    #[test]
    fn tokens_weigh_chinese_double() {
        assert_eq!(estimate_tokens("abc"), 1);
        assert_eq!(estimate_tokens("abcd"), 2);
        assert_eq!(estimate_tokens("中文"), 2);
        assert_eq!(estimate_tokens(""), 0);
    }

    #[tokio::test]
    async fn reads_a_relative_path_with_tab_numbering() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        let out = read(&ctx(&dir), json!({"file_path": "a.txt"})).await;
        assert!(out.ok);
        assert_eq!(out.output, "1\tone\n2\ttwo\n3\t");
    }

    #[tokio::test]
    async fn paths_outside_the_workspace_are_allowed() {
        let workspace = tempdir().unwrap();
        let elsewhere = tempdir().unwrap();
        let file = elsewhere.path().join("sibling.txt");
        std::fs::write(&file, "x").unwrap();
        let out = read(&ctx(&workspace), json!({"file_path": file})).await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(out.output, "1\tx");
    }

    #[tokio::test]
    async fn offset_is_one_based_and_limit_cuts() {
        let dir = tempdir().unwrap();
        let body: String = (1..=10).map(|i| format!("l{i}\n")).collect();
        std::fs::write(dir.path().join("a.txt"), body).unwrap();
        let out = read(
            &ctx(&dir),
            json!({"file_path": "a.txt", "offset": 3, "limit": 2}),
        )
        .await;
        assert_eq!(out.output, "3\tl3\n4\tl4");
    }

    #[tokio::test]
    async fn offset_one_and_zero_mean_the_start() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x\ny").unwrap();
        let one = read(&ctx(&dir), json!({"file_path": "a.txt", "offset": 1})).await;
        assert_eq!(one.output, "1\tx\n2\ty");
        let zero = read(&ctx(&dir), json!({"file_path": "a.txt", "offset": 0})).await;
        assert_eq!(zero.output, "0\tx\n1\ty");
    }

    #[tokio::test]
    async fn empty_and_past_eof_reminders() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("empty.txt"), "").unwrap();
        std::fs::write(dir.path().join("short.txt"), "a\nb").unwrap();
        let empty = read(&ctx(&dir), json!({"file_path": "empty.txt"})).await;
        assert_eq!(
            empty.output,
            "<system-reminder>Warning: the file exists but the contents are empty.</system-reminder>"
        );
        let past = read(&ctx(&dir), json!({"file_path": "short.txt", "offset": 9})).await;
        assert_eq!(
            past.output,
            "<system-reminder>Warning: the file exists but is shorter than the provided offset (9). The file has 2 lines.</system-reminder>"
        );
    }

    #[tokio::test]
    async fn a_blank_line_view_gets_a_numbered_empty_line() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x\n\ny\n").unwrap();
        let out = read(
            &ctx(&dir),
            json!({"file_path": "a.txt", "offset": 2, "limit": 1}),
        )
        .await;
        assert_eq!(out.output, "2\t");
    }

    #[tokio::test]
    async fn second_identical_read_is_the_wasted_call_stub() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        let c = ctx(&dir);
        assert_eq!(read(&c, json!({"file_path": "a.txt"})).await.output, "1\tx");
        let second = read(&c, json!({"file_path": "a.txt"})).await;
        assert!(second.ok);
        assert_eq!(second.output, READ_FILE_UNCHANGED_STUB);
        // 不同视图重新读
        assert_eq!(
            read(&c, json!({"file_path": "a.txt", "limit": 1}))
                .await
                .output,
            "1\tx"
        );
    }

    #[tokio::test]
    async fn reads_dropped_by_compaction_return_the_content_again() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        let c = ctx(&dir);
        assert_eq!(read(&c, json!({"file_path": "a.txt"})).await.output, "1\tx");
        // 那次读取的结果被摘要掉了，再读要给正文，不能给占位
        c.replace_read_state(Vec::new());
        assert_eq!(read(&c, json!({"file_path": "a.txt"})).await.output, "1\tx");
    }

    #[tokio::test]
    async fn stub_is_not_returned_after_the_file_changes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "x").unwrap();
        let c = ctx(&dir);
        read(&c, json!({"file_path": "a.txt"})).await;
        std::fs::write(&path, "xyz").unwrap();
        assert_eq!(
            read(&c, json!({"file_path": "a.txt"})).await.output,
            "1\txyz"
        );
    }

    #[tokio::test]
    async fn sessions_do_not_share_the_stub() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        let base = ctx(&dir);
        let one = base.for_turn(Default::default(), Some("s1".into()));
        let two = base.for_turn(Default::default(), Some("s2".into()));
        read(&one, json!({"file_path": "a.txt"})).await;
        assert_eq!(
            read(&two, json!({"file_path": "a.txt"})).await.output,
            "1\tx"
        );
    }

    #[tokio::test]
    async fn large_whole_file_is_rejected_but_a_limited_read_passes() {
        let dir = tempdir().unwrap();
        let body = "short line\n".repeat(30_000);
        std::fs::write(dir.path().join("big.txt"), &body).unwrap();
        let c = ctx(&dir);
        let out = read(&c, json!({"file_path": "big.txt"})).await;
        assert!(!out.ok);
        assert!(
            out.output
                .starts_with("File content (322.3KB) exceeds maximum allowed size (256KB)."),
            "{}",
            out.output
        );
        let limited = read(&c, json!({"file_path": "big.txt", "limit": 2})).await;
        assert_eq!(limited.output, "1\tshort line\n2\tshort line");
        // offset 不解除大小闸门
        let offset = read(&c, json!({"file_path": "big.txt", "offset": 5})).await;
        assert!(!offset.ok);
    }

    #[tokio::test]
    async fn over_token_cap_whole_read_becomes_a_partial_view() {
        let dir = tempdir().unwrap();
        // 约 25 万字符：过 token 上限但没过字节上限
        let body = "0123456789012345678\n".repeat(11_000);
        std::fs::write(dir.path().join("wide.txt"), &body).unwrap();
        let c = ctx(&dir);
        let out = read(&c, json!({"file_path": "wide.txt"})).await;
        assert!(out.ok, "{}", out.output);
        assert!(
            out.output
                .starts_with("<system-reminder>[Truncated: PARTIAL view \u{2014} "),
            "{}",
            &out.output[..200]
        );
        assert!(out.output.contains("showing lines 1-3187 of 11001 total (73334 tokens, cap 25000). Call Read with offset=3188 limit=3187 for the next page"), "{}", &out.output[..400]);
        // 部分视图不算读过
        let session = c.session();
        let state = session.read_files.lock().unwrap();
        assert!(
            state
                .get(&dir.path().join("wide.txt"))
                .unwrap()
                .is_partial_view
        );
    }

    #[tokio::test]
    async fn over_token_cap_ranged_read_is_an_error() {
        let dir = tempdir().unwrap();
        let body = "0123456789012345678\n".repeat(11_000);
        std::fs::write(dir.path().join("wide.txt"), &body).unwrap();
        let out = read(
            &ctx(&dir),
            json!({"file_path": "wide.txt", "offset": 1, "limit": 9000}),
        )
        .await;
        assert!(!out.ok);
        assert!(
            out.output
                .starts_with("File content (60000 tokens) exceeds maximum allowed tokens (25000)."),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn single_long_line_is_cut_by_characters() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("line.txt"), "a".repeat(200_000)).unwrap();
        let out = read(&ctx(&dir), json!({"file_path": "line.txt"})).await;
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("showing the first 63749 of 200000 characters (66667 tokens, cap 25000); this file has very long lines"), "{}", &out.output[..300]);
    }

    #[tokio::test]
    async fn missing_file_suggests_a_sibling() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "").unwrap();
        let c = ctx(&dir);
        let same_stem = read(&c, json!({"file_path": "config.yaml"})).await;
        assert!(!same_stem.ok);
        assert_eq!(
            same_stem.output,
            format!(
                "File does not exist. Note: your current working directory is {}. Did you mean config.toml?",
                dir.path().display()
            )
        );
        let close = read(&c, json!({"file_path": "confg.toml"})).await;
        assert!(
            close.output.ends_with("Did you mean config.toml?"),
            "{}",
            close.output
        );
        let far = read(&c, json!({"file_path": "unrelated_name.rs"})).await;
        assert!(!far.output.contains("Did you mean"), "{}", far.output);
    }

    #[tokio::test]
    async fn device_and_binary_paths_fail_preflight_with_the_envelope() {
        let dir = tempdir().unwrap();
        let c = ctx(&dir);
        let device = read(&c, json!({"file_path": "/dev/zero"})).await;
        assert_eq!(
            device.output,
            "<tool_use_error>Cannot read '/dev/zero': this device file would block or produce infinite output.</tool_use_error>"
        );
        let binary = read(&c, json!({"file_path": "lib/App.CLASS"})).await;
        assert_eq!(
            binary.output,
            "<tool_use_error>This tool cannot read binary files. The file appears to be a binary .class file. Please use appropriate tools for binary file analysis.</tool_use_error>"
        );
        assert_eq!(preflight_failure(".o"), None);
        assert_eq!(preflight_failure("archive.tar.gz").is_some(), true);
    }

    #[tokio::test]
    async fn directories_and_binary_content_report_clear_errors() {
        let dir = tempdir().unwrap();
        let c = ctx(&dir);
        let as_dir = read(&c, json!({"file_path": "."})).await;
        assert_eq!(
            as_dir.output,
            format!(
                "Cannot read directory as text file: {}",
                dir.path().display()
            )
        );
        std::fs::write(dir.path().join("blob"), [0u8, 1, 2]).unwrap();
        let blob = read(&c, json!({"file_path": "blob"})).await;
        assert!(
            blob.output
                .starts_with("Unsupported or binary text encoding: "),
            "{}",
            blob.output
        );
    }

    #[tokio::test]
    async fn gbk_content_is_decoded() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("g.txt"), b"\xd6\xd0\xce\xc4").unwrap();
        assert_eq!(
            read(&ctx(&dir), json!({"file_path": "g.txt"})).await.output,
            "1\t中文"
        );
    }

    #[test]
    fn numeric_strings_are_normalized_before_validation() {
        let normalized = ReadTool::default()
            .normalize_input(json!({"file_path": "a", "offset": "3", "limit": "2"}));
        assert_eq!(
            normalized,
            json!({"file_path": "a", "offset": 3, "limit": 2})
        );
    }

    fn pdf_tool() -> ReadTool {
        ReadTool::for_model(ModelCapabilities {
            supports_image: true,
            supports_pdf: true,
            ..Default::default()
        })
    }

    #[test]
    fn the_contract_follows_the_model() {
        let plain = ReadTool::default();
        assert!(plain.input_schema()["properties"].get("pages").is_none());
        assert!(!plain.description().contains("`pages`"));
        let pdf = pdf_tool();
        assert_eq!(pdf.input_schema()["properties"]["pages"]["type"], "string");
        assert!(pdf.description().contains(
            "presents them visually. Reads PDFs via the `pages` parameter (e.g. \"1-5\", max 20 pages/request; required for PDFs over 10 pages)."
        ));
        assert!(plain
            .description()
            .contains("- Reads videos (MP4, MOV, WEBM, \u{2026})"));
    }

    #[tokio::test]
    async fn pdf_files_are_plain_files_for_models_without_pdf_input() {
        let dir = tempdir().unwrap();
        let c = ctx(&dir);
        std::fs::write(dir.path().join("notes.pdf"), "not really a pdf\n").unwrap();
        let plain = read(&c, json!({"file_path": "notes.pdf"})).await;
        assert!(plain.ok, "{}", plain.output);
        assert!(
            plain.output.contains("not really a pdf"),
            "{}",
            plain.output
        );
        let native = pdf_tool()
            .execute(&json!({"file_path": "notes.pdf"}), &c)
            .await;
        assert_eq!(
            native.output,
            format!(
                "<tool_use_error>File is not a valid PDF (missing %PDF- header): {}</tool_use_error>",
                dir.path().join("notes.pdf").display()
            )
        );
    }

    #[tokio::test]
    async fn pages_are_validated_before_the_file_is_touched() {
        let dir = tempdir().unwrap();
        let c = ctx(&dir);
        let out = pdf_tool()
            .execute(&json!({"file_path": "none.pdf", "pages": "5-"}), &c)
            .await;
        assert_eq!(
            out.output,
            "<tool_use_error>Page range \"5-\" exceeds maximum of 20 pages per request. Please use a smaller range.</tool_use_error>"
        );
    }

    #[tokio::test]
    async fn missing_media_gets_the_missing_file_hint() {
        let dir = tempdir().unwrap();
        let c = ctx(&dir);
        std::fs::write(dir.path().join("clip.mp4"), b"x").unwrap();
        for name in ["clip.mov", "photo.png"] {
            let out = read(&c, json!({"file_path": name})).await;
            assert!(!out.ok);
            assert!(
                out.output.starts_with("File does not exist."),
                "{}",
                out.output
            );
        }
        let out = pdf_tool()
            .execute(&json!({"file_path": "none.pdf"}), &c)
            .await;
        assert!(
            out.output.starts_with("File does not exist."),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn video_files_are_returned_as_media() {
        let dir = tempdir().unwrap();
        let c = ctx(&dir);
        std::fs::write(dir.path().join("clip.mp4"), b"abc").unwrap();
        let out = read(&c, json!({"file_path": "clip.mp4"})).await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(out.output, "Read video");
        assert_eq!(out.images[0].media_type, "video/mp4");
    }
}
