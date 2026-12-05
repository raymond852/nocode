//! 工具结果预算与落盘。对应原 `executor/result-serialization.ts`、
//! `executor/result-content-projection.ts`、`tool/result-persistence-format.ts`。
//!
//! 工具层只产出完整文本，这里决定模型实际看到什么：空输出给占位，超预算时
//! 要么落盘换成 `<persisted-output>` 信封，要么按方向截断并附说明。

use std::path::PathBuf;

use crate::context::{ToolContext, ToolOutcome};

const DEFAULT_BUDGET_BYTES: usize = 100_000;
/// 落盘信封里的预览长度（字符），独立于触发落盘的字节预算。
const PERSISTED_OUTPUT_PREVIEW_CHARS: usize = 2_000;
const MIDDLE_TRUNCATION_MAX_CHARS: usize = 10_000;
const MIDDLE_TRUNCATION_SLACK_CHARS: usize = 1_024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetStrategy {
    /// 超预算直接截断。
    Truncate,
    /// 超预算落盘，模型看信封与预览。
    Artifact,
}

impl BudgetStrategy {
    fn label(self) -> &'static str {
        match self {
            Self::Truncate => "truncate",
            Self::Artifact => "artifact",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetDirection {
    Head,
    Tail,
}

/// 大小写法：通用信封用十进制（`12 KB`），Bash 用紧凑写法（`11.7KB`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeFormat {
    Decimal,
    Compact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResultBudget {
    pub max_inline_bytes: usize,
    pub max_model_bytes: usize,
    pub strategy: BudgetStrategy,
    pub direction: BudgetDirection,
    pub size_format: SizeFormat,
    /// 按字符计的额外阈值（只有显式声明的工具才有，如 TaskOutput）。
    pub max_model_chars: Option<usize>,
}

impl Default for ResultBudget {
    fn default() -> Self {
        Self::truncate(DEFAULT_BUDGET_BYTES, DEFAULT_BUDGET_BYTES)
    }
}

impl ResultBudget {
    pub const fn truncate(max_inline_bytes: usize, max_model_bytes: usize) -> Self {
        Self {
            max_inline_bytes,
            max_model_bytes,
            strategy: BudgetStrategy::Truncate,
            direction: BudgetDirection::Head,
            size_format: SizeFormat::Decimal,
            max_model_chars: None,
        }
    }

    pub const fn artifact(max_inline_bytes: usize, max_model_bytes: usize) -> Self {
        Self {
            max_inline_bytes,
            max_model_bytes,
            strategy: BudgetStrategy::Artifact,
            direction: BudgetDirection::Head,
            size_format: SizeFormat::Decimal,
            max_model_chars: None,
        }
    }

    pub const fn tail(mut self) -> Self {
        self.direction = BudgetDirection::Tail;
        self
    }

    pub const fn compact_sizes(mut self) -> Self {
        self.size_format = SizeFormat::Compact;
        self
    }

    pub const fn max_chars(mut self, chars: usize) -> Self {
        self.max_model_chars = Some(chars);
        self
    }
}

/// 按预算投影工具结果。`bounded` 的结果已由工具自行限长，保持原文（否则多字节的
/// Bash 失败输出会被再落盘一次，只剩 2KB 开头的预览）。
pub fn apply_result_budget(
    name: &str,
    outcome: ToolOutcome,
    budget: &ResultBudget,
    ctx: &ToolContext,
    call_id: &str,
) -> ToolOutcome {
    let ToolOutcome {
        ok,
        output,
        images,
        bounded,
        artifact_path,
        stop_turn,
    } = outcome;
    let output = project_output(
        name,
        output,
        bounded,
        artifact_path.as_deref(),
        budget,
        ctx,
        call_id,
    );
    ToolOutcome {
        ok,
        output,
        images,
        bounded,
        artifact_path,
        stop_turn,
    }
}

fn project_output(
    name: &str,
    output: String,
    bounded: bool,
    known_artifact: Option<&str>,
    budget: &ResultBudget,
    ctx: &ToolContext,
    call_id: &str,
) -> String {
    if output.trim().is_empty() {
        return format!("({name} completed with no output)");
    }
    if bounded {
        return output;
    }
    let original_bytes = output.len();
    let max_model_bytes = budget.max_model_bytes.min(budget.max_inline_bytes);
    let exceeds_chars = budget
        .max_model_chars
        .is_some_and(|max| utf16_len(&output) > max);
    let persist = (original_bytes > max_model_bytes || exceeds_chars)
        && budget.strategy == BudgetStrategy::Artifact;
    let artifact = if persist {
        write_artifact(ctx, name, call_id, &output)
    } else {
        None
    };
    // 带字符阈值的结果落盘失败时保留原文，不再落入另一套截断提示
    if (original_bytes <= max_model_bytes && !exceeds_chars)
        || (exceeds_chars && persist && artifact.is_none())
    {
        return output;
    }
    if let Some(path) = &artifact {
        return format_persisted_output(
            &output,
            original_bytes,
            &path.display().to_string(),
            budget.size_format,
        );
    }
    let hint = known_artifact
        .map(|path| format!("artifactPath={path}, "))
        .unwrap_or_default();
    let suffix = format!(
        "\n\n[Tool output truncated by resultBudget: {hint}originalBytes={original_bytes}, maxModelBytes={max_model_bytes}, strategy={}]",
        budget.strategy.label()
    );
    fit_content_with_suffix(&output, max_model_bytes, &suffix, budget.direction)
}

/// 整段写到会话的产物目录；失败时返回 None，调用方退回截断，工具调用不因此失败。
fn write_artifact(ctx: &ToolContext, name: &str, call_id: &str, content: &str) -> Option<PathBuf> {
    let dir = ctx.artifact_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{}-{}.txt", sanitize(name), sanitize(call_id)));
    std::fs::write(&path, content).ok()?;
    Some(path)
}

/// 二进制产物（MCP 的大图）：和文本产物同一个目录，扩展名按 mime 定（原版 `extensionForMimeType`）。
/// 一次调用可能存好几份，文件名带序号。写不进去时返回 None。
pub fn write_binary_artifact(
    ctx: &ToolContext,
    name: &str,
    call_id: &str,
    index: usize,
    mime_type: &str,
    bytes: &[u8],
) -> Option<PathBuf> {
    let dir = ctx.artifact_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let extension = binary_extension(mime_type);
    let path = dir.join(format!(
        "{}-{}-{index}{extension}",
        sanitize(name),
        sanitize(call_id)
    ));
    std::fs::write(&path, bytes).ok()?;
    Some(path)
}

fn binary_extension(mime_type: &str) -> &'static str {
    let mime = mime_type.split(';').next().unwrap_or_default().trim();
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => ".png",
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => ".bin",
    }
}

pub(crate) fn sanitize(segment: &str) -> String {
    let cleaned: String = segment
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

/// `<persisted-output>` 信封：大小、完整路径，再加一段在换行处收尾的预览。
pub fn format_persisted_output(
    content: &str,
    original_bytes: usize,
    path: &str,
    format: SizeFormat,
) -> String {
    let (preview, has_more) = preview_first_chars(content, PERSISTED_OUTPUT_PREVIEW_CHARS);
    let size = |bytes: usize| match format {
        SizeFormat::Decimal => format_decimal_bytes(bytes),
        SizeFormat::Compact => format_compact_bytes(bytes),
    };
    let mut lines = vec![
        "<persisted-output>".to_string(),
        format!(
            "Output too large ({}). Full output saved to: {path}",
            size(original_bytes)
        ),
        String::new(),
        format!("Preview (first {}):", size(PERSISTED_OUTPUT_PREVIEW_CHARS)),
        preview.to_string(),
    ];
    if has_more {
        lines.push("...".to_string());
    }
    lines.push("</persisted-output>".to_string());
    lines.join("\n")
}

fn preview_first_chars(content: &str, max_chars: usize) -> (&str, bool) {
    let Some((end, _)) = content.char_indices().nth(max_chars) else {
        return (content, false);
    };
    let head = &content[..end];
    let end = match head.rfind('\n') {
        Some(index) if head[..index].chars().count() * 2 > max_chars => index,
        _ => end,
    };
    (&content[..end], true)
}

pub fn format_decimal_bytes(bytes: usize) -> String {
    let rounded = |divisor: f64| (bytes as f64 / divisor).round() as u64;
    if bytes < 1_000 {
        format!("{bytes} B")
    } else if bytes < 1_000_000 {
        format!("{} KB", rounded(1e3))
    } else if bytes < 1_000_000_000 {
        format!("{} MB", rounded(1e6))
    } else {
        format!("{} GB", rounded(1e9))
    }
}

pub fn format_compact_bytes(bytes: usize) -> String {
    if bytes == 0 {
        return "0 bytes".to_string();
    }
    let kb = bytes as f64 / 1024.0;
    if kb < 1.0 {
        return format!("{bytes} bytes");
    }
    if kb < 1024.0 {
        return format!("{}KB", trim_single_decimal(kb));
    }
    let mb = kb / 1024.0;
    if mb < 1024.0 {
        return format!("{}MB", trim_single_decimal(mb));
    }
    format!("{}GB", trim_single_decimal(mb / 1024.0))
}

pub(crate) fn trim_single_decimal(value: f64) -> String {
    let text = format!("{value:.1}");
    text.strip_suffix(".0").map(str::to_string).unwrap_or(text)
}

/// 留头（或留尾）并把说明放在末尾，总长不超过 `max_bytes`。
pub fn fit_content_with_suffix(
    content: &str,
    max_bytes: usize,
    suffix: &str,
    direction: BudgetDirection,
) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let suffix = fit_to_bytes(suffix, max_bytes, BudgetDirection::Head);
    let remaining = max_bytes - suffix.len();
    if remaining == 0 {
        return suffix.to_string();
    }
    format!("{}{suffix}", fit_to_bytes(content, remaining, direction))
}

/// 在字符边界上截到不超过 `max_bytes`。
pub fn fit_to_bytes(value: &str, max_bytes: usize, direction: BudgetDirection) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    match direction {
        BudgetDirection::Head => {
            let mut end = max_bytes;
            while !value.is_char_boundary(end) {
                end -= 1;
            }
            &value[..end]
        }
        BudgetDirection::Tail => {
            let mut start = value.len() - max_bytes;
            while !value.is_char_boundary(start) {
                start += 1;
            }
            &value[start..]
        }
    }
}

/// 模型可见的错误文本：不超过上限加余量时原样返回，否则保留头尾各一半，中间换成
/// 截断说明；被截掉的部分里已有的说明按其记录的原字符数累计，数字反映原文长度。
pub fn truncate_middle_for_model(text: &str) -> String {
    let total = text.chars().count();
    if total <= MIDDLE_TRUNCATION_MAX_CHARS + MIDDLE_TRUNCATION_SLACK_CHARS {
        return text.to_string();
    }
    let head_chars = MIDDLE_TRUNCATION_MAX_CHARS / 2;
    let tail_chars = MIDDLE_TRUNCATION_MAX_CHARS - head_chars;
    let byte_at = |chars: usize| {
        text.char_indices()
            .nth(chars)
            .map_or(text.len(), |(i, _)| i)
    };
    let head_end = byte_at(head_chars);
    let tail_start = byte_at(total - tail_chars);
    let mut truncated = total - head_chars - tail_chars;
    for marker in regex::Regex::new(r"\n\n\.\.\. \[(\d+) characters truncated\] \.\.\.\n\n")
        .expect("marker pattern")
        .captures_iter(&text[head_end..tail_start])
    {
        let whole = marker.get(0).map_or(0, |m| m.as_str().chars().count());
        let digits = &marker[1];
        if digits.len() <= 15 {
            if let Ok(recorded) = digits.parse::<usize>() {
                if recorded >= whole {
                    truncated += recorded - whole;
                }
            }
        }
    }
    format!(
        "{}\n\n... [{truncated} characters truncated] ...\n\n{}",
        &text[..head_end],
        &text[tail_start..]
    )
}

/// JS `string.length` 的等价计数（UTF-16 代码单元），原版的字符阈值与提示都按它算。
pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(output: String, budget: ResultBudget, ctx: &ToolContext) -> String {
        apply_result_budget("Demo", ToolOutcome::ok(output), &budget, ctx, "call_1").output
    }

    #[test]
    fn empty_output_gets_the_placeholder() {
        let ctx = ToolContext::default();
        assert_eq!(
            apply(" \n".to_string(), ResultBudget::default(), &ctx),
            "(Demo completed with no output)"
        );
    }

    #[test]
    fn truncation_keeps_the_head_and_reports_the_strategy() {
        let ctx = ToolContext::default();
        let out = apply("字".repeat(40_000), ResultBudget::default(), &ctx);
        assert!(out.len() <= 100_000);
        assert!(out.starts_with('字'));
        assert!(out.ends_with(
            "[Tool output truncated by resultBudget: originalBytes=120000, maxModelBytes=100000, strategy=truncate]"
        ));
    }

    #[test]
    fn tail_budget_keeps_the_end() {
        let ctx = ToolContext::default();
        let body = format!("{}END", "a".repeat(500));
        let out = apply(body, ResultBudget::truncate(200, 200).tail(), &ctx);
        assert!(out.contains("END"), "{out}");
    }

    #[test]
    fn artifact_strategy_persists_the_whole_output() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path()).with_storage_dir(dir.path());
        let body = format!("{}\n{}", "x".repeat(1_500), "y".repeat(5_000));
        let out = apply(body.clone(), ResultBudget::artifact(1_000, 1_000), &ctx);
        assert!(
            out.starts_with("<persisted-output>\nOutput too large (7 KB). Full output saved to: "),
            "{out}"
        );
        assert!(out.contains("Preview (first 2 KB):\n"), "{out}");
        assert!(out.ends_with("...\n</persisted-output>"), "{out}");
        let path = out
            .lines()
            .nth(1)
            .unwrap()
            .split("saved to: ")
            .nth(1)
            .unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), body);
    }

    #[test]
    fn artifact_write_failure_falls_back_to_truncation() {
        let dir = tempfile::tempdir().unwrap();
        // 存储根是普通文件时目录建不起来
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "").unwrap();
        let ctx = ToolContext::new(dir.path()).with_storage_dir(&blocker);
        let out = apply(
            "z".repeat(5_000),
            ResultBudget::artifact(1_000, 1_000),
            &ctx,
        );
        assert!(out.contains("strategy=artifact]"), "{out}");
        assert!(out.len() <= 1_000);
    }

    #[test]
    fn binary_artifacts_take_their_extension_from_the_mime_type() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(dir.path()).with_storage_dir(dir.path());
        ctx.session_id = Some("s1".into());
        let png =
            write_binary_artifact(&ctx, "mcp__a__shot", "call/1", 1, "Image/PNG; x=y", b"png")
                .unwrap();
        assert_eq!(png, ctx.artifact_dir().join("mcp__a__shot-call_1-1.png"));
        assert_eq!(std::fs::read(&png).unwrap(), b"png");
        let jpeg = write_binary_artifact(&ctx, "t", "c", 2, "image/jpg", b"j").unwrap();
        assert!(jpeg.ends_with("t-c-2.jpg"), "{jpeg:?}");
        let other = write_binary_artifact(&ctx, "t", "c", 3, "image/tiff", b"x").unwrap();
        assert!(other.ends_with("t-c-3.bin"), "{other:?}");
    }

    #[test]
    fn bounded_results_pass_through_untouched() {
        let ctx = ToolContext::default();
        let body = "字".repeat(50_000);
        let outcome = apply_result_budget(
            "Bash",
            ToolOutcome::err(body.clone()).bounded(),
            &ResultBudget::truncate(30_000, 30_000),
            &ctx,
            "call_1",
        );
        assert_eq!(outcome.output, body);
    }

    #[test]
    fn preview_stops_at_a_late_newline_only() {
        let late = format!("{}\n{}", "a".repeat(1_500), "b".repeat(1_000));
        assert_eq!(
            preview_first_chars(&late, 2_000),
            ("a".repeat(1_500).as_str(), true)
        );
        let early = format!("{}\n{}", "a".repeat(100), "b".repeat(3_000));
        let (preview, more) = preview_first_chars(&early, 2_000);
        assert_eq!(preview.chars().count(), 2_000);
        assert!(more);
    }

    #[test]
    fn size_formats_match_the_original() {
        assert_eq!(format_decimal_bytes(999), "999 B");
        assert_eq!(format_decimal_bytes(1_499), "1 KB");
        assert_eq!(format_decimal_bytes(2_500_000), "3 MB");
        assert_eq!(format_compact_bytes(12_000), "11.7KB");
        assert_eq!(format_compact_bytes(2_048), "2KB");
        assert_eq!(format_compact_bytes(500), "500 bytes");
        assert_eq!(format_compact_bytes(0), "0 bytes");
    }

    #[test]
    fn middle_truncation_keeps_both_ends_and_accumulates_inner_markers() {
        let short = "a".repeat(11_024);
        assert_eq!(truncate_middle_for_model(&short), short);
        let text = format!("HEAD{}TAIL", "m".repeat(20_000));
        let out = truncate_middle_for_model(&text);
        assert!(out.starts_with("HEAD") && out.ends_with("TAIL"));
        assert!(
            out.contains("\n\n... [10008 characters truncated] ...\n\n"),
            "{}",
            out.len()
        );

        let inner = format!(
            "{}\n\n... [500 characters truncated] ...\n\n{}",
            "a".repeat(8_000),
            "b".repeat(8_000)
        );
        let marker_chars = "\n\n... [500 characters truncated] ...\n\n".chars().count();
        let expected = inner.chars().count() - 10_000 + 500 - marker_chars;
        assert!(truncate_middle_for_model(&inner)
            .contains(&format!("[{expected} characters truncated]")));
    }
}
