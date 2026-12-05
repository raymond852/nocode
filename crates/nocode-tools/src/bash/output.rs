//! Bash 结果到模型内容。对应原 `bash-output.ts`、`bash-model-content.ts`、
//! `bash-gh-rate-limit.ts` 与 `bash-image-output.ts`。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use base64::alphabet::STANDARD;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::DecodePaddingMode;
use base64::Engine;
use regex::Regex;

use super::cwd::append_cwd_stderr_suffix;
use super::exec::{ExecResult, ExecStatus};
use super::semantics::{semantic_non_error_exit, strip_hint_lines};
use crate::budget::{format_persisted_output, truncate_middle_for_model, SizeFormat};
use crate::context::{ToolImage, ToolOutcome};
use crate::read_image::{detect_media_type, resize_to_fit};
use crate::read_state::now_ms;

const MAX_IMAGE_FILE_BYTES: u64 = 20 * 1024 * 1024;
const GH_RATE_LIMIT_HINT_COOLDOWN_MS: u64 = 60_000;
const GH_RATE_LIMIT_HINT: &str = "<system-reminder>GitHub API rate limit exceeded (5,000/hr shared across all tools and agents). Run `gh api rate_limit --jq .resources` and sleep until reset before further gh calls. If polling in a loop, use ScheduleWakeup instead of retrying.</system-reminder>";
const READ_TOOL_NAME: &str = "Read";
/// 图片结果的文本部分，理由同 Read 的图片占位。
const BASH_IMAGE_PLACEHOLDER: &str = "Bash image";

/// 容忍缺失填充与尾部多余位，与 Node 的 `Buffer.from(_, "base64")` 一致。
const LENIENT_BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// 转入后台时的信息。
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundInfo {
    pub task_id: String,
    pub output_path: PathBuf,
    /// 因超时自动转后台时的超时时长。
    pub timed_out_after_ms: Option<f64>,
}

/// 一次 Bash 调用的结果，字段对应原 `BashOutput` 里影响模型内容的部分。
#[derive(Debug, Default)]
pub struct BashOutput {
    pub stdout: String,
    pub stderr: String,
    pub interrupted: bool,
    pub provider_error: bool,
    pub exit_code: Option<i32>,
    pub stdout_truncated: bool,
    pub persisted_path: Option<PathBuf>,
    pub persisted_size: u64,
    pub background: Option<BackgroundInfo>,
    pub stale_hint: Option<String>,
    pub gh_hint: Option<String>,
    pub image: Option<ToolImage>,
}

/// 失败判定：退出非零，且不是 grep 没匹配这类语义上的正常结果。
pub fn is_provider_error(command: &str, status: ExecStatus, exit_code: Option<i32>) -> bool {
    match (status, exit_code) {
        (ExecStatus::Failed, Some(code)) if code != 0 => {
            semantic_non_error_exit(command, code).is_none()
        }
        _ => false,
    }
}

pub fn to_bash_output(
    result: &ExecResult,
    command: &str,
    stderr_suffix: Option<&str>,
) -> BashOutput {
    let provider_error = is_provider_error(command, result.status, result.exit_code);
    let stdout = if provider_error {
        result.stdout.text.clone()
    } else {
        strip_hint_lines(&result.stdout.text)
    };
    let image = if provider_error {
        None
    } else {
        prepare_image_output(
            &stdout,
            result.stdout.artifact_path.as_deref(),
            result.stdout.bytes,
        )
    };
    let gh_hint = if provider_error {
        None
    } else {
        gh_rate_limit_hint(command, &result.stdout.text)
    };
    BashOutput {
        stdout,
        stderr: append_cwd_stderr_suffix(result.error.as_deref().unwrap_or(""), stderr_suffix),
        interrupted: result.timed_out || result.cancelled,
        provider_error,
        exit_code: result.exit_code,
        stdout_truncated: result.stdout.truncated,
        persisted_path: result.stdout.artifact_path.clone(),
        persisted_size: result.stdout.bytes,
        gh_hint,
        image,
        ..Default::default()
    }
}

/// 模型内容。失败结果保持纯文本，正文按字符保留头尾，有确定上限。
pub fn format_model_content(output: &BashOutput) -> ToolOutcome {
    if output.provider_error {
        return ToolOutcome::err(format_provider_error_content(output)).bounded();
    }
    if let Some(image) = &output.image {
        return ToolOutcome::ok(BASH_IMAGE_PLACEHOLDER).with_images(vec![image.clone()]);
    }
    let parts = [
        format_stdout_content(output),
        format_stderr(output),
        format_background_info(output),
        output
            .stale_hint
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_string(),
        output.gh_hint.as_deref().unwrap_or("").trim().to_string(),
    ];
    let text = join_non_empty(&parts);
    match &output.persisted_path {
        Some(path) if output.background.is_none() => {
            ToolOutcome::ok(text).with_artifact_path(path.to_string_lossy().into_owned())
        }
        _ => ToolOutcome::ok(text),
    }
}

fn join_non_empty(parts: &[String]) -> String {
    parts
        .iter()
        .filter(|part| !part.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_provider_error_content(output: &BashOutput) -> String {
    let parts = [
        format!("Exit code {}", output.exit_code.unwrap_or_default()),
        format_stdout(&output.stdout),
        format_stderr(output),
    ];
    truncate_middle_for_model(join_non_empty(&parts).trim())
}

fn format_stdout_content(output: &BashOutput) -> String {
    let stdout = format_stdout(&output.stdout);
    match &output.persisted_path {
        Some(path) if output.background.is_none() => format_persisted_output(
            &stdout,
            output.persisted_size as usize,
            &path.to_string_lossy(),
            SizeFormat::Compact,
        ),
        _ => stdout,
    }
}

/// 去掉开头的空行和结尾空白：`^(\s*\n)+` 与 `trimEnd`。
fn format_stdout(stdout: &str) -> String {
    static LEADING_BLANK_LINES: OnceLock<Regex> = OnceLock::new();
    let blank = LEADING_BLANK_LINES.get_or_init(|| Regex::new(r"^(\s*\n)+").expect("静态正则合法"));
    blank.replace(stdout, "").trim_end().to_string()
}

fn format_stderr(output: &BashOutput) -> String {
    let mut message = output.stderr.trim().to_string();
    if output.interrupted {
        if !message.is_empty() {
            message.push('\n');
        }
        message.push_str("<error>Command was aborted before completion</error>");
    }
    message
}

fn format_background_info(output: &BashOutput) -> String {
    let Some(background) = &output.background else {
        return String::new();
    };
    let task_id = &background.task_id;
    let path = background.output_path.display();
    let output_text = format!(" Output is being written to: {path}.");
    let read_hint = format!(" To check interim output, use {READ_TOOL_NAME} on that file path.");
    match background.timed_out_after_ms {
        Some(timed_out_after_ms) => {
            let seconds = ((timed_out_after_ms / 1000.0).round() as i64).max(1);
            format!(
                "Command did not complete within its {seconds}s timeout and was moved to the background (ID: {task_id}).{output_text} You will be notified when it completes.{read_hint}"
            )
        }
        None => format!(
            "Command running in background with ID: {task_id}.{output_text} You will be notified when it completes.{read_hint}"
        ),
    }
}

fn gh_command_regex() -> &'static Regex {
    static COMMAND: OnceLock<Regex> = OnceLock::new();
    COMMAND.get_or_init(|| {
        Regex::new(r"(?:^|[;&|]|(?-u:\b)(?:then|do)(?-u:\b))\s*gh(\s+)").expect("静态正则合法")
    })
}

/// 命令里有没有会打 GitHub API 的 gh 调用。原版用负向先行排除 `gh auth` 等子命令；
/// `\s+` 还能回退，所以空白多于一个时先行总能成立。
fn runs_gh_api_command(command: &str) -> bool {
    gh_command_regex().captures_iter(command).any(|found| {
        let spaces = found.get(1).expect("捕获组必然存在");
        if spaces.as_str().chars().count() >= 2 {
            return true;
        }
        let rest = &command[spaces.end()..];
        !["auth", "help", "version", "alias", "completion", "config"]
            .iter()
            .any(|word| {
                rest.strip_prefix(word).is_some_and(|after| {
                    !after
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                })
            })
    })
}

fn gh_rate_limit_hint(command: &str, output: &str) -> Option<String> {
    static RATE_LIMIT: OnceLock<Regex> = OnceLock::new();
    static NEXT_HINT_AT_MS: AtomicU64 = AtomicU64::new(0);
    let pattern = RATE_LIMIT.get_or_init(|| {
        Regex::new(r"(?i)API rate limit (?:already )?exceeded|exceeded a secondary rate limit|(?-u:\b)RATE_LIMITED(?-u:\b)")
            .expect("静态正则合法")
    });
    if !runs_gh_api_command(command) || !pattern.is_match(output) {
        return None;
    }
    let now = now_ms();
    if now < NEXT_HINT_AT_MS.load(Ordering::Relaxed) {
        return None;
    }
    NEXT_HINT_AT_MS.store(now + GH_RATE_LIMIT_HINT_COOLDOWN_MS, Ordering::Relaxed);
    Some(GH_RATE_LIMIT_HINT.to_string())
}

/// stdout 是一个图片 data URL 时转成图片块。这是 best-effort 能力：解码失败回退文本，
/// 不把坏图片发给 provider。
fn prepare_image_output(
    inline: &str,
    artifact_path: Option<&Path>,
    artifact_size: u64,
) -> Option<ToolImage> {
    let source = strip_hint_lines(&read_image_source(inline, artifact_path, artifact_size));
    let (data, media_type) = parse_image_data_url(&source)?;
    match resize_to_fit(&data, &media_type) {
        Some((resized, resized_type)) => Some(ToolImage {
            media_type: resized_type,
            data: base64::engine::general_purpose::STANDARD.encode(resized),
        }),
        // 魔数对得上时缩放只是预算优化，失败也不能把图片降级成 data URI 文本
        None if detect_media_type(&data) == Some(media_type.as_str()) => Some(ToolImage {
            media_type,
            data: base64::engine::general_purpose::STANDARD.encode(data),
        }),
        None => None,
    }
}

fn read_image_source(inline: &str, artifact_path: Option<&Path>, artifact_size: u64) -> String {
    let Some(path) = artifact_path else {
        return inline.to_string();
    };
    if artifact_size > MAX_IMAGE_FILE_BYTES {
        return inline.to_string();
    }
    // artifact 临时文件缺失时回退 inline 输出，保留 Bash 原始结果
    std::fs::read(path).map_or_else(
        |_| inline.to_string(),
        |bytes| String::from_utf8_lossy(&bytes).into_owned(),
    )
}

/// 解析 `data:image/...;base64,...`，返回解码后的字节与规整后的媒体类型。
fn parse_image_data_url(value: &str) -> Option<(Vec<u8>, String)> {
    let rest = value.trim();
    let prefix = rest.get(..5)?;
    if !prefix.eq_ignore_ascii_case("data:") {
        return None;
    }
    let (media_type, payload) = rest[5..].split_once(';')?;
    let payload = payload
        .get(..7)
        .filter(|head| head.eq_ignore_ascii_case("base64,"))
        .map(|_| &payload[7..])?;
    let subtype = media_type
        .get(..6)
        .filter(|head| head.eq_ignore_ascii_case("image/"))
        .map(|_| &media_type[6..])?;
    if subtype.is_empty()
        || !subtype
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".+_-".contains(c))
    {
        return None;
    }
    if !is_valid_base64_payload(payload) {
        return None;
    }
    let data = LENIENT_BASE64
        .decode(payload)
        .ok()
        .filter(|data| !data.is_empty())?;
    let lower = media_type.to_ascii_lowercase();
    Some((
        data,
        if lower == "image/jpg" {
            "image/jpeg".to_string()
        } else {
            lower
        },
    ))
}

/// `length % 4 != 1` 且 `^[A-Za-z0-9+/]+={0,2}$`。
fn is_valid_base64_payload(value: &str) -> bool {
    let body = value.trim_end_matches('=');
    value.len() % 4 != 1
        && !body.is_empty()
        && value.len() - body.len() <= 2
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash::exec::StreamResult;

    const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";

    fn result(status: ExecStatus, exit_code: Option<i32>, text: &str) -> ExecResult {
        ExecResult {
            status,
            exit_code,
            stdout: StreamResult {
                text: text.to_string(),
                bytes: text.len() as u64,
                ..Default::default()
            },
            timed_out: false,
            cancelled: false,
            error: None,
            resolved_cwd: None,
            started_at_ms: 0,
        }
    }

    #[test]
    fn failures_lead_with_the_exit_code() {
        let mut failed = result(ExecStatus::Failed, Some(3), "\n\nout\n");
        failed.error = Some("oops".into());
        let outcome = format_model_content(&to_bash_output(&failed, "make", None));
        assert!(!outcome.ok);
        assert!(outcome.bounded);
        assert_eq!(outcome.output, "Exit code 3\nout\noops");
    }

    #[test]
    fn semantic_exits_stay_plain_output() {
        let matched = result(ExecStatus::Failed, Some(1), "");
        let output = to_bash_output(&matched, "grep x f", None);
        assert!(!output.provider_error);
        assert!(format_model_content(&output).ok);
    }

    #[test]
    fn signal_deaths_are_not_provider_errors() {
        assert!(!is_provider_error("cmd", ExecStatus::Failed, None));
        assert!(!is_provider_error("cmd", ExecStatus::TimedOut, Some(143)));
        assert!(is_provider_error("cmd", ExecStatus::Failed, Some(2)));
    }

    #[test]
    fn interruption_is_visible_to_the_model() {
        let mut timed_out = result(ExecStatus::TimedOut, Some(143), "partial\n");
        timed_out.timed_out = true;
        timed_out.error = Some("Command timed out after 1s".into());
        let outcome = format_model_content(&to_bash_output(&timed_out, "make", None));
        assert!(outcome.ok);
        assert_eq!(
            outcome.output,
            "partial\nCommand timed out after 1s\n<error>Command was aborted before completion</error>"
        );
    }

    #[test]
    fn stdout_keeps_inner_blank_lines_only() {
        assert_eq!(format_stdout("  \n\n a\n\nb  \n"), " a\n\nb");
        assert_eq!(format_stdout(""), "");
    }

    #[test]
    fn hint_lines_are_hidden_from_successful_output() {
        let hinted = result(
            ExecStatus::Completed,
            Some(0),
            "a\n<claude-code-hint x=\"1\" />\nb\n",
        );
        assert_eq!(to_bash_output(&hinted, "ls", None).stdout, "a\n\nb\n");
    }

    #[test]
    fn truncated_output_becomes_a_persisted_envelope() {
        let mut big = result(ExecStatus::Completed, Some(0), "head of the output");
        big.stdout.bytes = 123_456;
        big.stdout.truncated = true;
        big.stdout.artifact_path = Some(PathBuf::from("/tmp/nocode-missing/x-stdout.log"));
        let outcome = format_model_content(&to_bash_output(&big, "ls", None));
        assert!(
            outcome.output.starts_with("<persisted-output>"),
            "{}",
            outcome.output
        );
        assert!(outcome.output.contains("/tmp/nocode-missing/x-stdout.log"));
        assert!(outcome.output.contains("120.6KB"), "{}", outcome.output);
        assert_eq!(
            outcome.artifact_path.as_deref(),
            Some("/tmp/nocode-missing/x-stdout.log")
        );
    }

    #[test]
    fn background_messages_match_the_lifecycle() {
        let path = PathBuf::from("/t/out.log");
        let explicit = BashOutput {
            background: Some(BackgroundInfo {
                task_id: "exec_1".into(),
                output_path: path.clone(),
                timed_out_after_ms: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            format_model_content(&explicit).output,
            "Command running in background with ID: exec_1. Output is being written to: /t/out.log. You will be notified when it completes. To check interim output, use Read on that file path."
        );
        let auto = BashOutput {
            background: Some(BackgroundInfo {
                task_id: "exec_2".into(),
                output_path: path,
                timed_out_after_ms: Some(400.0),
            }),
            ..Default::default()
        };
        assert_eq!(
            format_model_content(&auto).output,
            "Command did not complete within its 1s timeout and was moved to the background (ID: exec_2). Output is being written to: /t/out.log. You will be notified when it completes. To check interim output, use Read on that file path."
        );
    }

    #[test]
    fn gh_detection_skips_local_subcommands() {
        for command in [
            "gh pr list",
            "ls; gh api x",
            "if x; then gh run list; fi",
            "true && gh  auth status",
            "gh authx",
        ] {
            assert!(runs_gh_api_command(command), "{command}");
        }
        for command in [
            "gh auth status",
            "gh help",
            "gh config get x",
            "sigh pr list",
            "ghx a",
        ] {
            assert!(!runs_gh_api_command(command), "{command}");
        }
    }

    #[test]
    fn gh_rate_limits_add_a_reminder_once() {
        let first = gh_rate_limit_hint("gh api x", "HTTP 403: API rate limit exceeded for user");
        assert_eq!(first.as_deref(), Some(GH_RATE_LIMIT_HINT));
        assert_eq!(
            gh_rate_limit_hint("gh api x", "API rate limit already exceeded"),
            None
        );
        assert_eq!(gh_rate_limit_hint("ls", "API rate limit exceeded"), None);
    }

    #[test]
    fn image_data_urls_become_image_blocks() {
        let url = format!("data:image/PNG;base64,{PNG_1X1}\n");
        let done = result(ExecStatus::Completed, Some(0), &url);
        let output = to_bash_output(&done, "./screenshot", None);
        let image = output.image.as_ref().expect("image");
        assert_eq!(image.media_type, "image/png");
        let outcome = format_model_content(&output);
        assert_eq!(outcome.output, BASH_IMAGE_PLACEHOLDER);
        assert_eq!(outcome.images.len(), 1);
    }

    #[test]
    fn broken_images_fall_back_to_text() {
        let broken = "data:image/png;base64,AAAA";
        let done = result(ExecStatus::Completed, Some(0), broken);
        let output = to_bash_output(&done, "./x", None);
        assert!(output.image.is_none());
        assert_eq!(format_model_content(&output).output, broken);
    }

    #[test]
    fn data_url_parsing_is_strict_about_shape() {
        assert_eq!(
            parse_image_data_url("data:image/jpg;base64,AAAA").map(|parsed| parsed.1),
            Some("image/jpeg".to_string())
        );
        assert_eq!(
            parse_image_data_url("DATA:image/gif;BASE64,AAAA").map(|parsed| parsed.1),
            Some("image/gif".to_string())
        );
        for value in [
            "plain text",
            "data:text/plain;base64,AAAA",
            "data:image/png;base64,",
            "data:image/png;base64,A",
            "data:image/png;base64,AA AA",
            "data:image/;base64,AAAA",
            "data:image/png,AAAA",
            "data:image/png;base64,====",
        ] {
            assert_eq!(parse_image_data_url(value), None, "{value}");
        }
    }

    #[test]
    fn cwd_suffix_lands_in_stderr() {
        let done = result(ExecStatus::Completed, Some(0), "x");
        let output = to_bash_output(&done, "cd /", Some("Shell cwd was reset to /w"));
        assert_eq!(
            format_model_content(&output).output,
            "x\nShell cwd was reset to /w"
        );
    }
}
