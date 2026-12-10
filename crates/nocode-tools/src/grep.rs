//! Grep：内容搜索。对应原 `handlers/grep.ts` 与 `adapters/src/fs/index.ts` 的 searchText。
//!
//! 优先调用系统 ripgrep；没有 rg 时退回内置实现，输出形状一致。原版在 rg 之后还用
//! 完整的 glob 字符串再过滤一遍，这会让逗号分隔和取反的 glob 失效，没有照搬。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use regex::RegexBuilder;
use serde_json::{json, Value};
use tokio::process::Command;

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};
use crate::glob::{to_display_path, walk_files, GlobMatcher, VCS_DIRECTORIES};
use crate::path_policy::{normalize_path, resolve_tool_path};
use crate::traits::{normalize_semantic_bool, normalize_semantic_number, PermissionKind, Tool};
use crate::{optional_str, optional_u64, required_str};

const MAX_GREP_MODEL_BYTES: usize = 20_000;
const DEFAULT_GREP_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_GREP_HEAD_LIMIT: usize = 250;

const GREP_TOOL_DESCRIPTION: &str = "Content search built on ripgrep. Prefer this over `grep`/`rg` via Bash \u{2014} results integrate with the permission UI and file links.\n\n- Full regex syntax (e.g. \"log.*Error\", \"function\\s+\\w+\"). Ripgrep, not grep \u{2014} escape literal braces (`interface\\{\\}`).\n- Filter with `glob` (e.g. \"**/*.tsx\") or `type` (e.g. \"js\", \"py\", \"rust\").\n- `output_mode`: \"content\" (matching lines), \"files_with_matches\" (paths only, default), or \"count\".\n- `multiline: true` for patterns that span lines.";

const TYPE_EXTENSIONS: &[(&str, &[&str])] = &[
    ("c", &[".c", ".h"]),
    ("cpp", &[".cc", ".cpp", ".cxx", ".hpp", ".hh", ".hxx"]),
    ("csharp", &[".cs"]),
    ("css", &[".css"]),
    ("go", &[".go"]),
    ("html", &[".html", ".htm"]),
    ("java", &[".java"]),
    ("js", &[".js", ".jsx", ".mjs", ".cjs"]),
    ("json", &[".json", ".jsonc"]),
    ("markdown", &[".md", ".markdown"]),
    ("md", &[".md", ".markdown"]),
    ("py", &[".py"]),
    ("python", &[".py"]),
    ("rs", &[".rs"]),
    ("rust", &[".rs"]),
    ("sh", &[".sh", ".bash", ".zsh"]),
    ("ts", &[".ts", ".tsx", ".mts", ".cts"]),
    ("tsx", &[".tsx"]),
    ("txt", &[".txt"]),
    ("yaml", &[".yaml", ".yml"]),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Content,
    FilesWithMatches,
    Count,
}

#[derive(Debug, Clone)]
struct SearchRequest {
    root: PathBuf,
    pattern: String,
    glob: Option<String>,
    mode: OutputMode,
    before: Option<u64>,
    after: Option<u64>,
    context: Option<u64>,
    only_matching: bool,
    ignore_case: bool,
    file_type: Option<String>,
    head_limit: Option<usize>,
    offset: usize,
    multiline: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchEntry {
    path: PathBuf,
    line_number: Option<u64>,
    text: String,
    count: u64,
}

#[derive(Debug, Default)]
struct ParsedSearch {
    entries: Vec<SearchEntry>,
    files: Vec<PathBuf>,
    num_matches: u64,
}

struct SearchOutput {
    mode: OutputMode,
    files: Vec<PathBuf>,
    entries: Vec<SearchEntry>,
    num_matches: u64,
    applied_limit: Option<usize>,
    applied_offset: Option<usize>,
}

pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "Grep"
    }

    fn description(&self) -> &str {
        GREP_TOOL_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "The regular expression pattern to search for in file contents"},
                "path": {"type": "string", "description": "File or directory to search in (rg PATH). Defaults to current working directory."},
                "glob": {"type": "string", "description": "Glob pattern to filter files (e.g. \"*.js\", \"*.{ts,tsx}\") - maps to rg --glob"},
                "output_mode": {
                    "type": "string",
                    "enum": ["content", "files_with_matches", "count"],
                    "description": "Output mode: \"content\" shows matching lines (supports -A/-B/-C context, -n line numbers, head_limit), \"files_with_matches\" shows file paths (supports head_limit), \"count\" shows match counts (supports head_limit). Defaults to \"files_with_matches\"."
                },
                "-B": {"type": "number", "description": "Number of lines to show before each match (rg -B). Requires output_mode: \"content\", ignored otherwise."},
                "-A": {"type": "number", "description": "Number of lines to show after each match (rg -A). Requires output_mode: \"content\", ignored otherwise."},
                "-C": {"type": "number", "description": "Alias for context."},
                "context": {"type": "number", "description": "Number of lines to show before and after each match (rg -C). Requires output_mode: \"content\", ignored otherwise."},
                "-n": {"type": "boolean", "description": "Show line numbers in output (rg -n). Requires output_mode: \"content\", ignored otherwise. Defaults to true."},
                "-i": {"type": "boolean", "description": "Case insensitive search (rg -i)"},
                "-o": {"type": "boolean", "description": "Print only the matched (non-empty) parts of each matching line, one match per output line (rg -o / --only-matching). Requires output_mode: \"content\", ignored otherwise. Defaults to false."},
                "type": {"type": "string", "description": "File type to search (rg --type). Common types: js, py, rust, go, java, etc. More efficient than include for standard file types."},
                "head_limit": {"type": "number", "description": "Limit output to first N lines/entries, equivalent to \"| head -N\". Works across all output modes: content (limits output lines), files_with_matches (limits file paths), count (limits count entries). Defaults to 250 when unspecified. Pass 0 for unlimited (use sparingly \u{2014} large result sets waste context)."},
                "offset": {"type": "number", "description": "Skip first N lines/entries before applying head_limit, equivalent to \"| tail -n +N | head -N\". Works across all output modes. Defaults to 0."},
                "multiline": {"type": "boolean", "description": "Enable multiline mode where . matches newlines and patterns can span lines (rg -U --multiline-dotall). Default: false."}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn normalize_input(&self, mut input: Value) -> Value {
        for key in ["-B", "-A", "-C", "context", "head_limit", "offset"] {
            normalize_semantic_number(&mut input, key);
        }
        for key in ["-n", "-i", "-o", "multiline"] {
            normalize_semantic_bool(&mut input, key);
        }
        input
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::artifact(MAX_GREP_MODEL_BYTES, MAX_GREP_MODEL_BYTES)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let pattern = match required_str(input, "pattern") {
            Ok(p) => p,
            Err(e) => return ToolOutcome::err(e),
        };
        let cwd = ctx.cwd();
        let root = match optional_str(input, "path").filter(|p| !p.is_empty()) {
            Some(path) => match resolve_tool_path(path, &cwd) {
                Ok(root) => root,
                Err(e) => return ToolOutcome::err(e),
            },
            None => cwd.clone(),
        };
        let context = optional_u64(input, "context").or_else(|| optional_u64(input, "-C"));
        let request = SearchRequest {
            root,
            pattern,
            glob: optional_str(input, "glob")
                .filter(|g| !g.is_empty())
                .map(str::to_string),
            mode: match optional_str(input, "output_mode") {
                Some("content") => OutputMode::Content,
                Some("count") => OutputMode::Count,
                _ => OutputMode::FilesWithMatches,
            },
            before: optional_u64(input, "-B").or(context),
            after: optional_u64(input, "-A").or(context),
            context,
            only_matching: input.get("-o").and_then(Value::as_bool).unwrap_or(false),
            ignore_case: input.get("-i").and_then(Value::as_bool).unwrap_or(false),
            file_type: optional_str(input, "type").map(str::to_string),
            head_limit: optional_u64(input, "head_limit").map(|n| n as usize),
            offset: optional_u64(input, "offset").unwrap_or(0) as usize,
            multiline: input
                .get("multiline")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        let show_line_numbers = input.get("-n").and_then(Value::as_bool).unwrap_or(true);
        match search_text(&request, ctx).await {
            Ok(result) => ToolOutcome::ok(format_output(&result, &cwd, show_line_numbers)),
            Err(message) => ToolOutcome::err(message),
        }
    }
}

async fn search_text(request: &SearchRequest, ctx: &ToolContext) -> Result<SearchOutput, String> {
    let pattern = request.pattern.trim();
    if pattern.is_empty() {
        return Err("Grep pattern must not be empty".to_string());
    }
    let info = std::fs::metadata(&request.root)
        .map_err(|e| crate::text_io::map_io_error(e, &request.root).message)?;
    if !info.is_file() && !info.is_dir() {
        return Err(format!(
            "Grep search path must be a file or directory: {}",
            request.root.display()
        ));
    }
    let output_root = if info.is_dir() {
        request.root.clone()
    } else {
        request
            .root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    };
    let target = if info.is_dir() {
        ".".to_string()
    } else {
        request
            .root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let args = ripgrep_args(request, &target);
    let parsed = match run_ripgrep(&args, &output_root, ctx).await {
        Ok(RipgrepOutcome { code, stdout, stderr }) => {
            if code == 2 {
                return Err(map_ripgrep_error(&stderr, &request.root, pattern));
            }
            if code != 0 && code != 1 {
                let detail = if stderr.is_empty() { "unknown error" } else { &stderr };
                return Err(format!("ripgrep exited with code {code}: {detail}"));
            }
            if request.mode == OutputMode::Content {
                parse_json_output(&stdout, &output_root, request.only_matching)
            } else {
                parse_count_output(&stdout, &output_root)
            }
        }
        Err(RipgrepFailure::Unavailable) => {
            let request = request.clone();
            let cancel = ctx.cancel.clone();
            tokio::task::spawn_blocking(move || builtin_search(&request, || cancel.is_cancelled()))
                .await
                .map_err(|e| format!("grep task failed: {e}"))??
        }
        Err(RipgrepFailure::Cancelled) => return Err("Grep was cancelled".to_string()),
        Err(RipgrepFailure::TimedOut) => {
            return Err(format!(
                "ripgrep search timed out after {DEFAULT_GREP_TIMEOUT_MS}ms. The search was terminated before it completed."
            ))
        }
    };
    let files = sort_paths_by_mtime(parsed.files);
    Ok(finish_search(
        request,
        files,
        parsed.entries,
        parsed.num_matches,
    ))
}

fn ripgrep_args(request: &SearchRequest, target: &str) -> Vec<String> {
    let mut args: Vec<String> = [
        "--no-config",
        "--hidden",
        "--color",
        "never",
        "--no-heading",
        "--with-filename",
        "--max-columns",
        "500",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for dir in VCS_DIRECTORIES {
        args.extend([
            "--glob".to_string(),
            format!("!{dir}"),
            "--glob".to_string(),
            format!("!**/{dir}/**"),
        ]);
    }
    if request.multiline {
        args.extend(["-U".to_string(), "--multiline-dotall".to_string()]);
    }
    if request.ignore_case {
        args.push("-i".to_string());
    }
    if request.mode == OutputMode::Content {
        args.push("--json".to_string());
        if request.only_matching {
            args.push("--only-matching".to_string());
        }
        if let Some(context) = request.context {
            args.extend(["-C".to_string(), context.to_string()]);
        } else {
            if let Some(before) = request.before {
                args.extend(["-B".to_string(), before.to_string()]);
            }
            if let Some(after) = request.after {
                args.extend(["-A".to_string(), after.to_string()]);
            }
        }
    } else {
        args.push("-c".to_string());
    }
    if let Some(glob) = &request.glob {
        for pattern in split_glob_patterns(glob) {
            args.extend(["--glob".to_string(), pattern]);
        }
    }
    if let Some(file_type) = &request.file_type {
        for pattern in file_type_globs(file_type) {
            args.extend(["--glob".to_string(), pattern]);
        }
    }
    args.extend([
        "-e".to_string(),
        request.pattern.trim().to_string(),
        "--".to_string(),
        target.to_string(),
    ]);
    args
}

fn split_glob_patterns(glob: &str) -> Vec<String> {
    let mut patterns = Vec::new();
    for raw in glob.split_whitespace() {
        if raw.contains('{') && raw.contains('}') {
            patterns.push(raw.to_string());
        } else {
            patterns.extend(raw.split(',').map(str::to_string));
        }
    }
    patterns.retain(|p| !p.trim().is_empty());
    patterns
}

fn file_type_extensions(file_type: &str) -> Vec<String> {
    let lowered = file_type.to_lowercase();
    let normalized = lowered.strip_prefix('.').unwrap_or(&lowered);
    let valid = !normalized.is_empty()
        && normalized
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-'));
    if !valid {
        return Vec::new();
    }
    match TYPE_EXTENSIONS.iter().find(|(name, _)| *name == normalized) {
        Some((_, extensions)) => extensions.iter().map(|e| e.to_string()).collect(),
        None => vec![format!(".{normalized}")],
    }
}

fn file_type_globs(file_type: &str) -> Vec<String> {
    file_type_extensions(file_type)
        .into_iter()
        .flat_map(|extension| [format!("*{extension}"), format!("**/*{extension}")])
        .collect()
}

struct RipgrepOutcome {
    code: i32,
    stdout: String,
    stderr: String,
}

enum RipgrepFailure {
    Unavailable,
    Cancelled,
    TimedOut,
}

async fn run_ripgrep(
    args: &[String],
    cwd: &Path,
    ctx: &ToolContext,
) -> Result<RipgrepOutcome, RipgrepFailure> {
    let mut command = Command::new("rg");
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::process::hide_console_window_async(&mut command);
    let child = command
        .spawn()
        .map_err(|_| RipgrepFailure::Unavailable)?;
    let run = child.wait_with_output();
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => Err(RipgrepFailure::Cancelled),
        _ = tokio::time::sleep(Duration::from_millis(DEFAULT_GREP_TIMEOUT_MS)) => Err(RipgrepFailure::TimedOut),
        output = run => match output {
            Ok(output) => Ok(RipgrepOutcome {
                code: output.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            }),
            Err(_) => Err(RipgrepFailure::Unavailable),
        },
    }
}

fn map_ripgrep_error(stderr: &str, path: &Path, pattern: &str) -> String {
    let message = if stderr.trim().is_empty() {
        format!("ripgrep failed while searching {}", path.display())
    } else {
        stderr.trim().to_string()
    };
    let normalized = message.to_lowercase();
    if normalized.contains("regex parse error")
        || normalized.contains("error parsing regex")
        || normalized.contains("unclosed")
    {
        return format!("Invalid grep regular expression: {pattern}");
    }
    message
}

fn parse_json_output(stdout: &str, root: &Path, only_matching: bool) -> ParsedSearch {
    let mut parsed = ParsedSearch::default();
    let mut files: Vec<PathBuf> = Vec::new();
    for line in stdout.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind != "match" && kind != "context" {
            continue;
        }
        let data = &event["data"];
        let Some(raw_path) = data["path"]["text"].as_str() else {
            continue;
        };
        let path = normalize_path(&root.join(raw_path));
        let matched = kind == "match";
        if matched {
            if !files.contains(&path) {
                files.push(path.clone());
            }
            parsed.num_matches += 1;
        }
        let line_number = data["line_number"].as_u64();
        if only_matching && matched {
            let submatches = data["submatches"].as_array().filter(|s| !s.is_empty());
            if let Some(submatches) = submatches {
                for submatch in submatches {
                    let text = submatch["match"]["text"].as_str().unwrap_or_default();
                    parsed
                        .entries
                        .extend(only_matching_entries(&path, text, line_number));
                }
                continue;
            }
        }
        parsed.entries.push(SearchEntry {
            path,
            line_number,
            text: strip_trailing_line_ending(data["lines"]["text"].as_str().unwrap_or_default())
                .to_string(),
            count: 0,
        });
    }
    parsed.files = files;
    parsed
}

/// 多行匹配里一个 submatch 跨多行：拆开逐行输出，空行丢弃；空匹配留一条空文本。
fn only_matching_entries(path: &Path, text: &str, line_number: Option<u64>) -> Vec<SearchEntry> {
    let entry = |offset: u64, text: &str| SearchEntry {
        path: path.to_path_buf(),
        line_number: line_number.map(|n| n + offset),
        text: text.to_string(),
        count: 0,
    };
    let lines: Vec<(u64, &str)> = text
        .split('\n')
        .enumerate()
        .map(|(i, l)| (i as u64, l.strip_suffix('\r').unwrap_or(l)))
        .filter(|(_, l)| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return vec![entry(0, "")];
    }
    lines
        .into_iter()
        .map(|(offset, line)| entry(offset, line))
        .collect()
}

fn strip_trailing_line_ending(text: &str) -> &str {
    let text = text.strip_suffix('\n').unwrap_or(text);
    text.strip_suffix('\r').unwrap_or(text)
}

fn parse_count_output(stdout: &str, root: &Path) -> ParsedSearch {
    let mut parsed = ParsedSearch::default();
    for line in stdout.lines() {
        let Some((raw_path, count)) = line.rsplit_once(':') else {
            continue;
        };
        let Ok(count) = count.trim().parse::<u64>() else {
            continue;
        };
        if count == 0 || raw_path.is_empty() {
            continue;
        }
        let path = normalize_path(&root.join(raw_path));
        parsed.files.push(path.clone());
        parsed.num_matches += count;
        parsed.entries.push(SearchEntry {
            path,
            line_number: None,
            text: String::new(),
            count,
        });
    }
    parsed
}

fn sort_paths_by_mtime(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut with_times: Vec<(PathBuf, SystemTime)> = paths
        .into_iter()
        .map(|path| {
            let mtime = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (path, mtime)
        })
        .collect();
    with_times.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    with_times.dedup_by(|a, b| a.0 == b.0);
    with_times.into_iter().map(|(path, _)| path).collect()
}

fn apply_head_limit<T>(
    items: Vec<T>,
    head_limit: Option<usize>,
    offset: usize,
) -> (Vec<T>, Option<usize>, Option<usize>) {
    let applied_offset = (offset > 0).then_some(offset);
    let remaining = items.len().saturating_sub(offset);
    if head_limit == Some(0) {
        return (
            items.into_iter().skip(offset).collect(),
            None,
            applied_offset,
        );
    }
    let limit = head_limit.unwrap_or(DEFAULT_GREP_HEAD_LIMIT);
    let truncated = remaining > limit;
    let sliced = items.into_iter().skip(offset).take(limit).collect();
    (sliced, truncated.then_some(limit), applied_offset)
}

fn finish_search(
    request: &SearchRequest,
    files: Vec<PathBuf>,
    entries: Vec<SearchEntry>,
    num_matches: u64,
) -> SearchOutput {
    if request.mode == OutputMode::FilesWithMatches {
        let (files, applied_limit, applied_offset) =
            apply_head_limit(files, request.head_limit, request.offset);
        return SearchOutput {
            mode: request.mode,
            files,
            entries: Vec::new(),
            num_matches,
            applied_limit,
            applied_offset,
        };
    }
    let (entries, applied_limit, applied_offset) =
        apply_head_limit(entries, request.head_limit, request.offset);
    SearchOutput {
        mode: request.mode,
        files,
        entries,
        num_matches,
        applied_limit,
        applied_offset,
    }
}

fn format_output(result: &SearchOutput, cwd: &Path, show_line_numbers: bool) -> String {
    let limit_info = format_limit_info(result.applied_limit, result.applied_offset);
    let plural = |count: u64, noun: &str| {
        if count == 1 {
            noun.to_string()
        } else {
            format!("{noun}s")
        }
    };
    match result.mode {
        OutputMode::Content => {
            let lines: Vec<String> = result
                .entries
                .iter()
                .map(|entry| {
                    let path = to_display_path(&entry.path, cwd);
                    match entry.line_number {
                        Some(line) if show_line_numbers => format!("{path}:{line}:{}", entry.text),
                        _ => format!("{path}:{}", entry.text),
                    }
                })
                .collect();
            let content = if lines.is_empty() {
                "No matches found".to_string()
            } else {
                lines.join("\n")
            };
            match limit_info {
                Some(info) => format!("{content}\n\n[Showing results with pagination = {info}]"),
                None => content,
            }
        }
        OutputMode::Count => {
            let lines: Vec<String> = result
                .entries
                .iter()
                .map(|entry| format!("{}:{}", to_display_path(&entry.path, cwd), entry.count))
                .collect();
            let content = if lines.is_empty() {
                "No matches found".to_string()
            } else {
                lines.join("\n")
            };
            let files = result.files.len() as u64;
            let summary = format!(
                "Found {} total {} across {files} {}.",
                result.num_matches,
                plural(result.num_matches, "occurrence"),
                plural(files, "file")
            );
            let pagination = limit_info
                .map(|i| format!(" with pagination = {i}"))
                .unwrap_or_default();
            format!("{content}\n\n{summary}{pagination}")
        }
        OutputMode::FilesWithMatches => {
            if result.files.is_empty() {
                return "No files found".to_string();
            }
            let count = result.files.len() as u64;
            let names: Vec<String> = result
                .files
                .iter()
                .map(|f| to_display_path(f, cwd))
                .collect();
            let info = limit_info.map(|i| format!(" {i}")).unwrap_or_default();
            format!(
                "Found {count} {}{info}\n{}",
                plural(count, "file"),
                names.join("\n")
            )
        }
    }
}

fn format_limit_info(limit: Option<usize>, offset: Option<usize>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(limit) = limit {
        parts.push(format!("limit: {limit}"));
    }
    if let Some(offset) = offset {
        parts.push(format!("offset: {offset}"));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// 内置兜底：没有 rg 时用。glob 支持取反，语义与 rg 的 `--glob` 接近。
fn builtin_search(
    request: &SearchRequest,
    cancelled: impl Fn() -> bool,
) -> Result<ParsedSearch, String> {
    let pattern = request.pattern.trim();
    let regex = RegexBuilder::new(pattern)
        .case_insensitive(request.ignore_case)
        .dot_matches_new_line(request.multiline)
        .multi_line(request.multiline)
        .build()
        .map_err(|_| format!("Invalid grep regular expression: {pattern}"))?;

    let is_file = request.root.is_file();
    let walk_root = if is_file {
        request
            .root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    } else {
        request.root.clone()
    };
    let include: Vec<GlobMatcher>;
    let exclude: Vec<GlobMatcher>;
    {
        let patterns = request
            .glob
            .as_deref()
            .map(split_glob_patterns)
            .unwrap_or_default();
        let (negated, positive): (Vec<_>, Vec<_>) =
            patterns.into_iter().partition(|p| p.starts_with('!'));
        include = positive
            .iter()
            .map(|p| GlobMatcher::new(p))
            .collect::<Result<_, _>>()?;
        exclude = negated
            .iter()
            .map(|p| GlobMatcher::new(&p[1..]))
            .collect::<Result<_, _>>()?;
    }
    let extensions = request.file_type.as_deref().map(file_type_extensions);

    let candidates: Vec<PathBuf> = if is_file {
        vec![request.root.clone()]
    } else {
        walk_files(&walk_root)
            .filter(|entry| {
                let relative = entry
                    .path()
                    .strip_prefix(&walk_root)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .into_owned();
                let name = entry.file_name().to_string_lossy();
                (include.is_empty() || include.iter().any(|g| g.is_match(&relative, &name)))
                    && !exclude.iter().any(|g| g.is_match(&relative, &name))
                    && extensions
                        .as_ref()
                        .is_none_or(|exts| exts.iter().any(|e| name.ends_with(e.as_str())))
            })
            .map(walkdir::DirEntry::into_path)
            .collect()
    };

    let mut parsed = ParsedSearch::default();
    for path in candidates {
        if cancelled() {
            return Err("Grep was cancelled".to_string());
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = content
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        let lines = if lines.last() == Some(&"") {
            &lines[..lines.len() - 1]
        } else {
            &lines[..]
        };
        let matched_lines = matching_lines(&regex, &content, lines, request.multiline);
        if matched_lines.is_empty() {
            continue;
        }
        parsed.files.push(path.clone());
        parsed.num_matches += matched_lines.len() as u64;
        match request.mode {
            OutputMode::Count => parsed.entries.push(SearchEntry {
                path,
                line_number: None,
                text: String::new(),
                count: matched_lines.len() as u64,
            }),
            OutputMode::FilesWithMatches => {}
            OutputMode::Content => {
                let before = request.before.unwrap_or(0) as usize;
                let after = request.after.unwrap_or(0) as usize;
                let mut wanted: BTreeMap<usize, bool> = BTreeMap::new();
                for &line in &matched_lines {
                    for index in line.saturating_sub(before)
                        ..=(line + after).min(lines.len().saturating_sub(1))
                    {
                        wanted.entry(index).or_insert(false);
                    }
                }
                for &line in &matched_lines {
                    wanted.insert(line, true);
                }
                for (index, is_match) in wanted {
                    let text = lines.get(index).copied().unwrap_or_default();
                    if request.only_matching && is_match {
                        for found in regex.find_iter(text) {
                            parsed.entries.extend(only_matching_entries(
                                &path,
                                found.as_str(),
                                Some(index as u64 + 1),
                            ));
                        }
                    } else {
                        parsed.entries.push(SearchEntry {
                            path: path.clone(),
                            line_number: Some(index as u64 + 1),
                            text: text.to_string(),
                            count: 0,
                        });
                    }
                }
            }
        }
    }
    Ok(parsed)
}

fn matching_lines(
    regex: &regex::Regex,
    content: &str,
    lines: &[&str],
    multiline: bool,
) -> Vec<usize> {
    if !multiline {
        return lines
            .iter()
            .enumerate()
            .filter(|(_, l)| regex.is_match(l))
            .map(|(i, _)| i)
            .collect();
    }
    let mut starts = vec![0usize];
    starts.extend(content.match_indices('\n').map(|(i, _)| i + 1));
    let line_of = |offset: usize| starts.partition_point(|s| *s <= offset).saturating_sub(1);
    let mut matched: Vec<usize> = Vec::new();
    for found in regex.find_iter(content) {
        let first = line_of(found.start());
        let last = line_of(found.end().saturating_sub(1).max(found.start()));
        matched.extend(first..=last);
    }
    matched.sort_unstable();
    matched.dedup();
    matched
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn rg_available() -> bool {
        std::process::Command::new("rg")
            .arg("--version")
            .output()
            .is_ok()
    }

    fn fixture() -> tempfile::TempDir {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(
            dir.path().join("src/a.rs"),
            "fn alpha() {}\nlet x = 1;\nfn beta() {}\n",
        )
        .unwrap();
        fs::write(dir.path().join("src/b.ts"), "function alpha() {}\n").unwrap();
        fs::write(dir.path().join(".hidden.rs"), "fn alpha() {}\n").unwrap();
        fs::write(dir.path().join(".git/config"), "fn alpha() {}\n").unwrap();
        dir
    }

    async fn grep(dir: &tempfile::TempDir, input: Value) -> ToolOutcome {
        GrepTool
            .execute(&input, &ToolContext::new(dir.path()))
            .await
    }

    fn request(root: &Path, pattern: &str, mode: OutputMode) -> SearchRequest {
        SearchRequest {
            root: root.to_path_buf(),
            pattern: pattern.to_string(),
            glob: None,
            mode,
            before: None,
            after: None,
            context: None,
            only_matching: false,
            ignore_case: false,
            file_type: None,
            head_limit: None,
            offset: 0,
            multiline: false,
        }
    }

    #[test]
    fn args_put_the_pattern_behind_dash_e() {
        let args = ripgrep_args(&request(Path::new("/w"), "-v", OutputMode::Count), ".");
        assert_eq!(&args[args.len() - 4..], ["-e", "-v", "--", "."]);
        assert!(args.windows(2).any(|w| w == ["--max-columns", "500"]));
        assert!(args.contains(&"--hidden".to_string()));
        assert!(args.contains(&"!**/.jj/**".to_string()));
        assert!(args.contains(&"-c".to_string()));
    }

    #[test]
    fn context_flag_beats_before_and_after() {
        let mut r = request(Path::new("/w"), "x", OutputMode::Content);
        r.context = Some(2);
        r.before = Some(2);
        r.after = Some(1);
        let args = ripgrep_args(&r, ".");
        assert!(args.windows(2).any(|w| w == ["-C", "2"]));
        assert!(!args.contains(&"-B".to_string()));
    }

    #[test]
    fn globs_split_on_spaces_and_commas_but_not_inside_braces() {
        assert_eq!(
            split_glob_patterns("*.js,*.ts  *.css"),
            vec!["*.js", "*.ts", "*.css"]
        );
        assert_eq!(split_glob_patterns("*.{ts,tsx}"), vec!["*.{ts,tsx}"]);
    }

    #[test]
    fn types_map_to_extensions_and_unknown_types_pass_through() {
        assert_eq!(file_type_globs("rust"), vec!["*.rs", "**/*.rs"]);
        assert_eq!(file_type_globs(".zig"), vec!["*.zig", "**/*.zig"]);
        assert!(file_type_globs("bad type").is_empty());
    }

    #[test]
    fn head_limit_semantics() {
        let items: Vec<u32> = (0..300).collect();
        let (kept, limit, offset) = apply_head_limit(items.clone(), None, 0);
        assert_eq!((kept.len(), limit, offset), (250, Some(250), None));
        let (kept, limit, offset) = apply_head_limit(items.clone(), Some(0), 10);
        assert_eq!((kept.len(), limit, offset), (290, None, Some(10)));
        let (kept, limit, offset) = apply_head_limit(items, Some(5), 298);
        assert_eq!((kept, limit, offset), (vec![298, 299], None, Some(298)));
    }

    #[test]
    fn only_matching_splits_multiline_submatches() {
        let entries = only_matching_entries(Path::new("/a"), "x\r\n\ny", Some(3));
        assert_eq!(entries.len(), 2);
        assert_eq!(
            (entries[0].line_number, entries[0].text.as_str()),
            (Some(3), "x")
        );
        assert_eq!(
            (entries[1].line_number, entries[1].text.as_str()),
            (Some(5), "y")
        );
        assert_eq!(only_matching_entries(Path::new("/a"), "", Some(1)).len(), 1);
    }

    #[tokio::test]
    async fn default_mode_lists_files_including_hidden_but_not_vcs() {
        if !rg_available() {
            return;
        }
        let dir = fixture();
        let out = grep(&dir, json!({"pattern": "alpha"})).await;
        assert!(out.ok, "{}", out.output);
        let mut lines: Vec<_> = out.output.lines().collect();
        assert_eq!(lines.remove(0), "Found 3 files");
        lines.sort();
        assert_eq!(lines, vec![".hidden.rs", "src/a.rs", "src/b.ts"]);
    }

    #[tokio::test]
    async fn content_mode_prints_path_line_text() {
        if !rg_available() {
            return;
        }
        let dir = fixture();
        let out = grep(&dir, json!({"pattern": "beta", "output_mode": "content"})).await;
        assert_eq!(out.output, "src/a.rs:3:fn beta() {}");
        let no_numbers = grep(
            &dir,
            json!({"pattern": "beta", "output_mode": "content", "-n": false}),
        )
        .await;
        assert_eq!(no_numbers.output, "src/a.rs:fn beta() {}");
    }

    #[tokio::test]
    async fn context_lines_and_only_matching() {
        if !rg_available() {
            return;
        }
        let dir = fixture();
        let out = grep(
            &dir,
            json!({"pattern": "let x", "output_mode": "content", "-C": 1}),
        )
        .await;
        assert_eq!(
            out.output,
            "src/a.rs:1:fn alpha() {}\nsrc/a.rs:2:let x = 1;\nsrc/a.rs:3:fn beta() {}"
        );
        let only = grep(
            &dir,
            json!({"pattern": "al.*a", "output_mode": "content", "-o": true, "glob": "*.rs"}),
        )
        .await;
        let lines: Vec<_> = only.output.lines().collect();
        assert!(lines.contains(&"src/a.rs:1:alpha"), "{lines:?}");
    }

    #[tokio::test]
    async fn count_mode_summarizes() {
        if !rg_available() {
            return;
        }
        let dir = fixture();
        let out = grep(
            &dir,
            json!({"pattern": "fn |function", "output_mode": "count", "path": "src"}),
        )
        .await;
        let mut parts = out.output.split("\n\n");
        let mut counts: Vec<_> = parts.next().unwrap().lines().collect();
        counts.sort();
        assert_eq!(counts, vec!["src/a.rs:2", "src/b.ts:1"]);
        assert_eq!(
            parts.next().unwrap(),
            "Found 3 total occurrences across 2 files."
        );
    }

    #[tokio::test]
    async fn no_matches_are_success() {
        if !rg_available() {
            return;
        }
        let dir = fixture();
        assert_eq!(
            grep(&dir, json!({"pattern": "zzz"})).await.output,
            "No files found"
        );
        let content = grep(&dir, json!({"pattern": "zzz", "output_mode": "content"})).await;
        assert!(content.ok);
        assert_eq!(content.output, "No matches found");
    }

    #[tokio::test]
    async fn leading_dash_pattern_is_a_pattern() {
        if !rg_available() {
            return;
        }
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "--flag here\n").unwrap();
        let out = grep(&dir, json!({"pattern": "--flag", "output_mode": "content"})).await;
        assert_eq!(out.output, "a.txt:1:--flag here");
    }

    #[tokio::test]
    async fn invalid_regex_maps_to_the_original_message() {
        if !rg_available() {
            return;
        }
        let dir = fixture();
        let out = grep(&dir, json!({"pattern": "(unclosed"})).await;
        assert!(!out.ok);
        assert_eq!(out.output, "Invalid grep regular expression: (unclosed");
    }

    #[tokio::test]
    async fn pagination_notice_in_content_mode() {
        if !rg_available() {
            return;
        }
        let dir = fixture();
        let out = grep(
            &dir,
            json!({"pattern": "fn", "output_mode": "content", "head_limit": 1, "glob": "a.rs"}),
        )
        .await;
        assert!(
            out.output
                .ends_with("\n\n[Showing results with pagination = limit: 1]"),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn empty_pattern_is_rejected() {
        let dir = fixture();
        assert_eq!(
            grep(&dir, json!({"pattern": "  "})).await.output,
            "Grep pattern must not be empty"
        );
    }

    #[tokio::test]
    async fn single_file_target_works() {
        if !rg_available() {
            return;
        }
        let dir = fixture();
        let out = grep(
            &dir,
            json!({"pattern": "alpha", "path": "src/a.rs", "output_mode": "content"}),
        )
        .await;
        assert_eq!(out.output, "src/a.rs:1:fn alpha() {}");
    }

    #[test]
    fn builtin_fallback_matches_the_ripgrep_shape() {
        let dir = fixture();
        let mut r = request(dir.path(), "alpha", OutputMode::FilesWithMatches);
        let parsed = builtin_search(&r, || false).unwrap();
        assert_eq!(parsed.files.len(), 3);

        r.mode = OutputMode::Content;
        r.glob = Some("*.rs,!.hidden.rs".to_string());
        r.after = Some(1);
        let parsed = builtin_search(&r, || false).unwrap();
        let rendered: Vec<_> = parsed
            .entries
            .iter()
            .map(|e| (e.line_number, e.text.as_str()))
            .collect();
        assert_eq!(
            rendered,
            vec![(Some(1), "fn alpha() {}"), (Some(2), "let x = 1;")]
        );

        r = request(dir.path(), "fn alpha\\(\\) \\{\\}\nlet", OutputMode::Count);
        r.multiline = true;
        let parsed = builtin_search(&r, || false).unwrap();
        assert_eq!(parsed.num_matches, 2);
    }

    #[test]
    fn builtin_fallback_reports_invalid_patterns() {
        let dir = fixture();
        let r = request(dir.path(), "(unclosed", OutputMode::Count);
        assert_eq!(
            builtin_search(&r, || false).unwrap_err(),
            "Invalid grep regular expression: (unclosed"
        );
    }
}
