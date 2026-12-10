//! 自定义斜杠命令：markdown 文件 + 模板展开 + shell 展开。
//!
//! 对齐原版 `packages/adapters/src/commands/`、`packages/contracts/src/commands/` 与
//! `packages/bootstrap/src/custom-command-shell-expansion.ts`：递归发现，相对路径的
//! 分隔符变成 `:`；正文模板支持 `$ARGUMENTS` 与 `$1..$n`；模板展开后再执行
//! `` !`cmd` `` 与 ```` ```! ```` 块，用 stdout 替换。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use regex::{Captures, Regex};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::config::{load_for_workspace, DiagnosticSeverity};
use crate::extensions::{
    read_capped, resolve_roots, ExtensionDiagnostic, ExtensionOptions, ExtensionRoot,
    ExtensionScope, ExtensionSource,
};
use crate::frontmatter;

const COMMAND_EXTENSION: &str = ".md";
const MAX_COMMAND_NAME_CHARS: usize = 64;
pub const MAX_COMMAND_BYTES: usize = 100_000;
const MAX_DESCRIPTION_LENGTH: usize = 1024;
const MAX_SCAN_DEPTH: usize = 12;
/// 认得的 frontmatter 键（不报未知）。`allowed-tools`、`model` 认得但不生效。
const SAFE_FRONTMATTER_KEYS: [&str; 6] = [
    "allowed-tools",
    "argument-hint",
    "description",
    "disable-noninteractive",
    "model",
    "skills",
];

const ALL_ARGUMENTS_TOKEN: &str = "$ARGUMENTS";
const SHELL_EXPANSION_TIMEOUT: Duration = Duration::from_millis(30_000);
const SHELL_EXPANSION_OUTPUT_BYTES: usize = 128 * 1024;
const SHELL_ERROR_PREVIEW_CHARS: usize = 2_000;

#[derive(Debug, Clone, Default)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub path: PathBuf,
    /// 去掉 frontmatter 的正文。
    pub body: String,
    pub disable_non_interactive: bool,
    pub scope: ExtensionScope,
    pub skills: Vec<String>,
    pub source: ExtensionSource,
}

/// 一次发现的结果。
#[derive(Debug, Clone, Default)]
pub struct CommandDiscovery {
    pub commands: Vec<CustomCommand>,
    pub diagnostics: Vec<ExtensionDiagnostic>,
}

fn diagnostic(
    code: &'static str,
    severity: DiagnosticSeverity,
    message: String,
    path: &Path,
    subject: Option<&str>,
) -> ExtensionDiagnostic {
    ExtensionDiagnostic {
        code,
        severity,
        message,
        path: Some(path.to_path_buf()),
        subject: subject.map(str::to_string),
    }
}

fn scan_failed(error: &std::io::Error, path: &Path) -> ExtensionDiagnostic {
    diagnostic(
        "custom_command_scan_failed",
        DiagnosticSeverity::Warning,
        error.to_string(),
        path,
        None,
    )
}

fn scan_markdown_files(
    directory: &Path,
    depth: usize,
    diagnostics: &mut Vec<ExtensionDiagnostic>,
) -> Vec<PathBuf> {
    if depth > MAX_SCAN_DEPTH {
        return Vec::new();
    }
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(e) => {
            diagnostics.push(scan_failed(&e, directory));
            return Vec::new();
        }
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    paths.sort();
    let mut out = Vec::new();
    for path in paths {
        // 悬空链接或无权限：跳过该条目，继续扫描其余命令
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            out.extend(scan_markdown_files(&path, depth + 1, diagnostics));
        } else if meta.is_file() && has_command_extension(&path) {
            out.push(path);
        }
    }
    out
}

fn has_command_extension(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        name.to_string_lossy()
            .to_lowercase()
            .ends_with(COMMAND_EXTENSION)
    })
}

fn normalize_name(name: &str) -> String {
    name.trim().trim_start_matches('/').to_lowercase()
}

fn name_from_path(path: &Path, root: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
    let stem = &relative[..relative.len().saturating_sub(COMMAND_EXTENSION.len())];
    let joined = stem
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(":");
    normalize_name(&joined)
}

/// `^[a-z0-9][a-z0-9_:-]{0,63}$`
fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return false,
    }
    name.len() <= MAX_COMMAND_NAME_CHARS
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | ':' | '-'))
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// 没写 description 时取正文第一个非空行，去掉标题和列表记号。
fn description_from_body(body: &str) -> Option<String> {
    body.lines()
        .map(|candidate| {
            let line = candidate.trim_start_matches('#');
            let line = if line.len() == candidate.len() {
                line
            } else {
                line.trim_start()
            };
            line.strip_prefix(['-', '*'])
                .map_or(line, str::trim_start)
                .trim()
        })
        .find(|line| !line.is_empty())
        .map(|line| truncate_chars(line, MAX_DESCRIPTION_LENGTH))
}

fn parse_command(
    path: &Path,
    root: &ExtensionRoot,
    diagnostics: &mut Vec<ExtensionDiagnostic>,
) -> Option<CustomCommand> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            diagnostics.push(diagnostic(
                "custom_command_read_failed",
                DiagnosticSeverity::Warning,
                e.to_string(),
                path,
                None,
            ));
            return None;
        }
    };
    let raw = String::from_utf8_lossy(&bytes);

    let name = name_from_path(path, &root.path);
    if !is_valid_name(&name) {
        diagnostics.push(diagnostic(
            "custom_command_invalid_name",
            DiagnosticSeverity::Error,
            format!("Invalid custom command name: {name}"),
            path,
            Some(&name),
        ));
        return None;
    }

    let parsed = frontmatter::extract(&raw)
        .map(|text| frontmatter::parse_flat(&text, false))
        .unwrap_or_default();
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    for line in &parsed.invalid_lines {
        diagnostics.push(diagnostic(
            "custom_command_invalid_frontmatter",
            DiagnosticSeverity::Warning,
            format!("Invalid frontmatter line {line} in {file_name}"),
            path,
            None,
        ));
    }
    let body = frontmatter::strip(&raw).trim().to_string();
    let Some(description) = parsed
        .scalar("description")
        .or_else(|| description_from_body(&body))
    else {
        diagnostics.push(diagnostic(
            "custom_command_invalid_frontmatter",
            DiagnosticSeverity::Error,
            format!(
                "Custom command must include a description or non-empty body: {}",
                path.display()
            ),
            path,
            Some(&name),
        ));
        return None;
    };
    for key in &parsed.keys {
        if !SAFE_FRONTMATTER_KEYS.contains(&key.as_str()) {
            diagnostics.push(diagnostic(
                "custom_command_unknown_frontmatter",
                DiagnosticSeverity::Warning,
                format!("Unknown custom command frontmatter key: {key}"),
                path,
                Some(&name),
            ));
        }
    }

    let value = |key: &str| parsed.values.get(key).map(String::as_str);
    Some(CustomCommand {
        name: match &root.namespace {
            Some(namespace) => format!("{}/{name}", namespace.to_lowercase()),
            None => name,
        },
        description: truncate_chars(&description, MAX_DESCRIPTION_LENGTH),
        argument_hint: parsed.scalar("argument-hint"),
        path: path.to_path_buf(),
        body,
        disable_non_interactive: frontmatter::boolean(value("disable-noninteractive")),
        scope: root.scope,
        skills: frontmatter::list(value("skills")),
        source: root.source,
    })
}

/// 在给定根上发现，同名先到先得。
pub fn discover_roots(roots: &[ExtensionRoot], options: &ExtensionOptions) -> CommandDiscovery {
    let mut out = CommandDiscovery::default();
    let mut seen = HashSet::new();
    for root in roots {
        let files = match std::fs::metadata(&root.path) {
            Ok(meta) if meta.is_dir() => scan_markdown_files(&root.path, 0, &mut out.diagnostics),
            Ok(_) => Vec::new(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                out.diagnostics.push(scan_failed(&e, &root.path));
                Vec::new()
            }
        };
        for file in files {
            let Some(command) = parse_command(&file, root, &mut out.diagnostics) else {
                continue;
            };
            if options
                .disabled_paths
                .contains(file.to_string_lossy().as_ref())
            {
                continue;
            }
            if !seen.insert(command.name.clone()) {
                out.diagnostics.push(diagnostic(
                    "custom_command_duplicate_name",
                    DiagnosticSeverity::Warning,
                    format!("Duplicate custom command ignored: {}", command.name),
                    &file,
                    Some(&command.name),
                ));
                continue;
            }
            out.commands.push(command);
        }
    }
    out.commands.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

/// 按参数发现。
pub fn discover_with(workspace: &Path, options: &ExtensionOptions) -> CommandDiscovery {
    discover_roots(&resolve_roots(workspace, "commands", options), options)
}

/// 全量发现（读工作区配置）。
pub fn discover(workspace: &Path) -> Vec<CustomCommand> {
    let config = load_for_workspace(workspace);
    discover_with(workspace, &ExtensionOptions::for_commands(&config)).commands
}

/// 显式 roots 版本（测试与多来源复用）。
pub fn discover_in(roots: Vec<PathBuf>) -> Vec<CustomCommand> {
    let roots: Vec<ExtensionRoot> = roots
        .into_iter()
        .map(|path| ExtensionRoot {
            path,
            ..Default::default()
        })
        .collect();
    discover_roots(&roots, &ExtensionOptions::default()).commands
}

/// 读取命令正文，超过上限从尾部截断。
pub fn load(command: &CustomCommand, max_bytes: usize) -> Result<CustomCommand, String> {
    let (bytes, _) = read_capped(&command.path, max_bytes).map_err(|e| e.to_string())?;
    let raw = String::from_utf8_lossy(&bytes);
    let mut loaded = command.clone();
    loaded.body = frontmatter::strip(&raw).trim().to_string();
    Ok(loaded)
}

/// 按名字加载（大小写不敏感，可带前导 `/`）。
pub fn load_named(
    commands: &[CustomCommand],
    name: &str,
    max_bytes: usize,
) -> Result<CustomCommand, String> {
    let normalized = normalize_name(name);
    let command = commands
        .iter()
        .find(|command| command.name == normalized)
        .ok_or_else(|| format!("Custom command not found: {name}"))?;
    load(command, max_bytes)
}

/// 按 shell 规则切参数：引号成组，反斜杠转义下一个字符，末尾孤立的反斜杠保留。
pub fn split_arguments(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaping = false;
    for c in input.chars() {
        if escaping {
            current.push(c);
            escaping = false;
        } else if c == '\\' {
            escaping = true;
        } else if let Some(open) = quote {
            if c == open {
                quote = None;
            } else {
                current.push(c);
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c.is_whitespace() {
            if !current.is_empty() {
                args.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    if escaping {
        current.push('\\');
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

fn positional_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"\$(\d+)").expect("positional pattern"))
}

/// 模板展开结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateExpansion {
    pub body: String,
    pub argument_count: usize,
    pub used_arguments_placeholder: bool,
}

/// 展开 `$ARGUMENTS` 与 `$N`。超出范围的 `$N` 变空；没用占位符时把参数追加在末尾。
pub fn expand_template(body: &str, args: &str) -> TemplateExpansion {
    let args = args.trim();
    let positional = split_arguments(args);
    let mut used = body.contains(ALL_ARGUMENTS_TOKEN);
    let replaced = body.replace(ALL_ARGUMENTS_TOKEN, args);
    let pattern = positional_pattern();
    used = used || pattern.is_match(&replaced);
    let replaced = pattern.replace_all(&replaced, |caps: &Captures<'_>| {
        caps[1]
            .parse::<usize>()
            .ok()
            .and_then(|index| index.checked_sub(1))
            .and_then(|offset| positional.get(offset))
            .cloned()
            .unwrap_or_default()
    });
    let mut expanded = replaced.into_owned();
    if !args.is_empty() && !used {
        expanded = format!("{}\n\nUser arguments:\n{args}", expanded.trim_end());
    }
    TemplateExpansion {
        body: expanded,
        argument_count: positional.len(),
        used_arguments_placeholder: used,
    }
}

/// 拼成提交给模型的消息。
pub fn format_prompt(command: &CustomCommand, body: &str) -> String {
    let mut lines = vec![
        format!("Run custom command /{}.", command.name),
        format!(
            "Command source: {}/{}.",
            command.scope.as_str(),
            command.source.as_str()
        ),
    ];
    if !command.skills.is_empty() {
        let names = command
            .skills
            .iter()
            .map(|skill| format!("`{skill}`"))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Required skills: {names}."));
        lines.push(format!(
            "Before following the command body, call the Skill tool for {names}."
        ));
    }
    lines.push(String::new());
    lines.push(body.trim().to_string());
    lines.join("\n")
}

/// 把 `/name args` 展开为最终用户消息；不执行 shell 语法，见 [`expand_with_shell`]。
#[cfg(test)]
pub fn expand(cmd: &CustomCommand, args: &str) -> String {
    format_prompt(cmd, &expand_template(&cmd.body, args).body)
}

/// shell 展开的运行环境。
#[derive(Debug, Clone, Default)]
pub struct ShellExpansionContext {
    pub working_directory: PathBuf,
    pub session_id: Option<String>,
    pub cancel: Option<CancellationToken>,
}

struct ShellMatch {
    command: String,
    start: usize,
    end: usize,
}

fn inline_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"!`([^`]*)`").expect("inline shell pattern"))
}

fn fenced_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"(?s)```!\s*\r?\n?(.*?)```").expect("fenced shell pattern"))
}

fn context_variable_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(
            r"\$\{(CLAUDE_CODE_SESSION_ID|CLAUDE_PLUGIN_DATA|CLAUDE_PLUGIN_ROOT|CLAUDE_PROJECT_DIR|CLAUDE_SESSION_ID|CLAUDE_SKILL_DIR|NOCODE_PLUGIN_DATA|NOCODE_PLUGIN_ROOT|NOCODE_PROJECT_DIR|NOCODE_SESSION_ID|NOCODE_SKILL_DIR)\}",
        )
        .expect("context variable pattern")
    })
}

fn collect_shell_matches(content: &str) -> Vec<ShellMatch> {
    let mut matches = Vec::new();
    let mut cursor = 0;
    while cursor < content.len() {
        let inline = inline_pattern().captures_at(content, cursor);
        let fenced = fenced_pattern().captures_at(content, cursor);
        let span = |caps: &Captures<'_>| caps.get(0).map_or(0, |m| m.start());
        // 位置相同时围栏优先
        let (caps, is_fenced) = match (inline, fenced) {
            (None, None) => break,
            (Some(inline), Some(fenced)) if span(&fenced) > span(&inline) => (inline, false),
            (_, Some(fenced)) => (fenced, true),
            (Some(inline), None) => (inline, false),
        };
        let Some(whole) = caps.get(0) else { break };
        let command = caps.get(1).map_or("", |m| m.as_str());
        let command = if is_fenced {
            let command = command
                .strip_prefix("\r\n")
                .or_else(|| command.strip_prefix('\n'))
                .unwrap_or(command);
            let command = command
                .strip_suffix("\r\n")
                .or_else(|| command.strip_suffix('\n'))
                .unwrap_or(command);
            command.trim()
        } else {
            command.trim()
        };
        matches.push(ShellMatch {
            command: command.to_string(),
            start: whole.start(),
            end: whole.end(),
        });
        cursor = whole.end().max(cursor + 1);
    }
    matches
}

/// 没有插件子系统：插件变量和 skill 变量一样总是缺上下文。
fn assert_context_available(
    command: &CustomCommand,
    session_id: Option<&str>,
    shell_command: &str,
) -> Result<(), String> {
    let name = &command.name;
    for caps in context_variable_pattern().captures_iter(shell_command) {
        let variable = &caps[1];
        match variable {
            "CLAUDE_SKILL_DIR" | "NOCODE_SKILL_DIR" => {
                return Err(format!(
                    "Custom command /{name} variable requires a skill context: {variable}"
                ));
            }
            "CLAUDE_CODE_SESSION_ID" | "CLAUDE_SESSION_ID" | "NOCODE_SESSION_ID"
                if session_id.is_none() =>
            {
                return Err(format!(
                    "Custom command /{name} variable requires a runtime session context: {variable}"
                ));
            }
            "CLAUDE_PLUGIN_DATA"
            | "CLAUDE_PLUGIN_ROOT"
            | "NOCODE_PLUGIN_DATA"
            | "NOCODE_PLUGIN_ROOT" => {
                return Err(format!(
                    "Custom command /{name} variable requires a plugin context: {variable}"
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn shell_environment(
    session_id: Option<&str>,
    working_directory: &Path,
) -> BTreeMap<&'static str, String> {
    let directory = working_directory.to_string_lossy().into_owned();
    let mut env = BTreeMap::from([
        ("CLAUDE_PROJECT_DIR", directory.clone()),
        ("NOCODE_PROJECT_DIR", directory),
    ]);
    if let Some(session) = session_id {
        for key in [
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_SESSION_ID",
            "NOCODE_SESSION_ID",
        ] {
            env.insert(key, session.to_string());
        }
    }
    env
}

struct ShellOutcome {
    status: &'static str,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    error: Option<String>,
}

impl ShellOutcome {
    fn failed(status: &'static str, error: String) -> Self {
        Self {
            status,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            error: Some(error),
        }
    }
}

/// 读到上限后继续排空管道，否则子进程写满管道会卡住。
async fn read_limited<R: tokio::io::AsyncRead + Unpin>(mut reader: R, limit: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => return kept,
            Ok(count) => {
                let room = limit.saturating_sub(kept.len());
                kept.extend_from_slice(&buffer[..count.min(room)]);
            }
        }
    }
}

fn shell_process(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    let mut process = {
        let mut process = tokio::process::Command::new("cmd");
        process.arg("/C").arg(command);
        process
    };
    #[cfg(not(windows))]
    let mut process = {
        let mut process = tokio::process::Command::new("bash");
        process.arg("-c").arg(command);
        process
    };
    nocode_tools::process::hide_console_window_async(&mut process);
    process
}

async fn run_shell(
    command: &str,
    working_directory: &Path,
    env: &BTreeMap<&'static str, String>,
    cancel: Option<&CancellationToken>,
    timeout: Duration,
) -> ShellOutcome {
    let mut process = shell_process(command);
    process
        .current_dir(working_directory)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    process.process_group(0);
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(e) => return ShellOutcome::failed("spawn_error", e.to_string()),
    };
    let pid = child.id();
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return ShellOutcome::failed("spawn_error", "missing stdio pipes".to_string());
    };
    let stdout = tokio::spawn(read_limited(stdout, SHELL_EXPANSION_OUTPUT_BYTES));
    let stderr = tokio::spawn(read_limited(stderr, SHELL_EXPANSION_OUTPUT_BYTES));

    let token = cancel.cloned().unwrap_or_default();
    let waited = tokio::select! {
        status = child.wait() => Ok(status),
        () = tokio::time::sleep(timeout) => Err("timed_out"),
        () = token.cancelled() => Err("cancelled"),
    };
    let (status, exit_code, error) = match waited {
        Ok(Ok(status)) => ("completed", status.code(), None),
        Ok(Err(e)) => ("failed", None, Some(e.to_string())),
        Err(status) => {
            if let Some(pid) = pid {
                let _ = crate::mcp::process_tree::terminate_process_tree(pid).await;
            }
            let _ = child.kill().await;
            (status, None, None)
        }
    };
    let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
    // 后台子进程可能继承管道不退出，这里不无限等
    let drain = Duration::from_millis(500);
    let stdout = tokio::time::timeout(drain, stdout)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let stderr = tokio::time::timeout(drain, stderr)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    ShellOutcome {
        status,
        exit_code,
        stdout: text(stdout),
        stderr: text(stderr),
        error,
    }
}

fn preview(text: &str) -> String {
    text.trim()
        .chars()
        .take(SHELL_ERROR_PREVIEW_CHARS)
        .collect()
}

fn format_shell_error(
    command: &CustomCommand,
    shell_command: &str,
    outcome: &ShellOutcome,
) -> String {
    let details = [
        outcome.error.clone().unwrap_or_default(),
        preview(&outcome.stderr),
        preview(&outcome.stdout),
    ]
    .into_iter()
    .find(|text| !text.is_empty())
    .unwrap_or_else(|| format!("status={}", outcome.status));
    let exit = outcome
        .exit_code
        .map_or_else(|| outcome.status.to_string(), |code| code.to_string());
    [
        format!("Custom command /{} shell expansion failed.", command.name),
        format!("Command: {shell_command}"),
        format!("Exit: {exit}"),
        format!("Details: {details}"),
    ]
    .join("\n")
}

async fn run_expansion(
    command: &CustomCommand,
    shell_command: &str,
    context: &ShellExpansionContext,
    timeout: Duration,
) -> Result<String, String> {
    if shell_command.is_empty() {
        return Ok(String::new());
    }
    let session_id = context.session_id.as_deref();
    assert_context_available(command, session_id, shell_command)?;
    let env = shell_environment(session_id, &context.working_directory);
    let outcome = run_shell(
        shell_command,
        &context.working_directory,
        &env,
        context.cancel.as_ref(),
        timeout,
    )
    .await;
    if outcome.status == "completed" && outcome.exit_code.unwrap_or(0) == 0 {
        return Ok(outcome.stdout.trim_end().to_string());
    }
    Err(format_shell_error(command, shell_command, &outcome))
}

/// 执行正文里的 shell 语法，用 stdout 替换；非零退出让整条命令失败。
pub async fn expand_shell_syntax(
    command: &CustomCommand,
    content: &str,
    context: &ShellExpansionContext,
) -> Result<String, String> {
    let mut output = String::new();
    let mut cursor = 0;
    for found in collect_shell_matches(content) {
        output.push_str(&content[cursor..found.start]);
        let replacement =
            run_expansion(command, &found.command, context, SHELL_EXPANSION_TIMEOUT).await?;
        output.push_str(&replacement);
        cursor = found.end;
    }
    output.push_str(&content[cursor..]);
    Ok(output)
}

/// 完整展开：模板 → shell → 消息格式。
pub async fn expand_with_shell(
    command: &CustomCommand,
    args: &str,
    context: &ShellExpansionContext,
) -> Result<String, String> {
    let expanded = expand_template(&command.body, args);
    let body = expand_shell_syntax(command, &expanded.body, context).await?;
    Ok(format_prompt(command, &body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_cmd(root: &Path, name: &str, content: &str) -> PathBuf {
        let file = root.join(format!("{name}.md"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content).unwrap();
        file
    }

    fn roots(paths: &[&Path]) -> Vec<ExtensionRoot> {
        paths
            .iter()
            .map(|path| ExtensionRoot {
                path: path.to_path_buf(),
                ..Default::default()
            })
            .collect()
    }

    fn found(root: &Path) -> CommandDiscovery {
        discover_roots(&roots(&[root]), &ExtensionOptions::default())
    }

    #[test]
    fn first_root_wins_on_duplicate_names() {
        let data = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let user = data.path().join("commands");
        let project = ws.path().join(".nocode/commands");
        write_cmd(
            &user,
            "deploy",
            "---\ndescription: 部署\n---\nDeploy $ARGUMENTS",
        );
        write_cmd(
            &project,
            "deploy",
            "---\ndescription: 项目版\n---\nProject deploy",
        );
        write_cmd(&project, "review", "Review $1 and $2");

        let found = discover_roots(&roots(&[&user, &project]), &ExtensionOptions::default());

        assert_eq!(found.commands.len(), 2);
        let deploy = found.commands.iter().find(|c| c.name == "deploy").unwrap();
        assert_eq!(deploy.description, "部署"); // 用户根优先
        let diagnostic = &found.diagnostics[0];
        assert_eq!(diagnostic.code, "custom_command_duplicate_name");
        assert_eq!(
            diagnostic.message,
            "Duplicate custom command ignored: deploy"
        );
    }

    #[test]
    fn nested_files_become_colon_names_and_are_lowercased() {
        let tmp = tempfile::tempdir().unwrap();
        write_cmd(tmp.path(), "Frontend/Build", "Build it");
        write_cmd(tmp.path(), "sub/deep/x", "Deep");
        std::fs::write(tmp.path().join("UPPER.MD"), "Upper ext").unwrap();
        std::fs::write(tmp.path().join("notes.txt"), "skip").unwrap();
        let names: Vec<String> = found(tmp.path())
            .commands
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, vec!["frontend:build", "sub:deep:x", "upper"]);
    }

    #[test]
    fn scan_depth_is_limited() {
        let tmp = tempfile::tempdir().unwrap();
        let shallow = (0..12)
            .map(|i| format!("d{i}"))
            .collect::<Vec<_>>()
            .join("/");
        let deep = (0..13)
            .map(|i| format!("d{i}"))
            .collect::<Vec<_>>()
            .join("/");
        write_cmd(tmp.path(), &format!("{shallow}/ok"), "x");
        write_cmd(tmp.path(), &format!("{deep}/toodeep"), "x");
        let found = found(tmp.path());
        assert_eq!(found.commands.len(), 1);
        assert!(found.commands[0].name.ends_with(":ok"));
    }

    #[test]
    fn invalid_names_and_empty_files_are_diagnosed() {
        let tmp = tempfile::tempdir().unwrap();
        write_cmd(tmp.path(), "bad name", "x");
        write_cmd(tmp.path(), "empty", "");
        write_cmd(tmp.path(), "ok-name", "y");
        let found = found(tmp.path());
        assert_eq!(found.commands.len(), 1);
        assert_eq!(found.commands[0].name, "ok-name");
        assert_eq!(found.diagnostics[0].code, "custom_command_invalid_name");
        assert_eq!(
            found.diagnostics[0].message,
            "Invalid custom command name: bad name"
        );
        assert_eq!(found.diagnostics[0].severity, DiagnosticSeverity::Error);
        assert_eq!(
            found.diagnostics[1].code,
            "custom_command_invalid_frontmatter"
        );
        assert!(found.diagnostics[1]
            .message
            .starts_with("Custom command must include a description or non-empty body: "));
    }

    #[test]
    fn frontmatter_fields_are_read_and_unknown_keys_flagged() {
        let tmp = tempfile::tempdir().unwrap();
        write_cmd(
            tmp.path(),
            "full",
            "---\nallowed-tools: [Read, Grep]\nargument-hint: <file>\ndescription: \"Do it\"\ndisable-noninteractive: yes\nmodel: openai/gpt\nskills: a, b\nmystery: 1\n---\nBody",
        );
        let found = found(tmp.path());
        let command = &found.commands[0];
        assert_eq!(command.argument_hint.as_deref(), Some("<file>"));
        assert_eq!(command.description, "Do it");
        assert!(command.disable_non_interactive);
        assert_eq!(command.skills, vec!["a", "b"]);
        assert_eq!(command.body, "Body");
        assert_eq!(
            found.diagnostics[0].message,
            "Unknown custom command frontmatter key: mystery"
        );
        assert_eq!(found.diagnostics[0].severity, DiagnosticSeverity::Warning);
    }

    #[test]
    fn description_falls_back_to_the_first_body_line() {
        let tmp = tempfile::tempdir().unwrap();
        write_cmd(tmp.path(), "heading", "\n\n## Review the code\n\nmore");
        write_cmd(tmp.path(), "bullet", "- do a thing\n");
        let commands = found(tmp.path()).commands;
        assert_eq!(commands[0].description, "do a thing");
        assert_eq!(commands[1].description, "Review the code");
    }

    #[test]
    fn disabled_paths_are_removed_from_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let file = write_cmd(tmp.path(), "off", "x");
        write_cmd(tmp.path(), "on", "y");
        let mut options = ExtensionOptions::default();
        options
            .disabled_paths
            .insert(file.to_string_lossy().into_owned());
        let found = discover_roots(&roots(&[tmp.path()]), &options);
        assert_eq!(found.commands.len(), 1);
    }

    #[test]
    fn walk_up_finds_agents_commands_with_real_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = root.join("repo");
        let cwd = repo.join("sub");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        write_cmd(&repo.join(".agents/commands"), "top", "Top");
        write_cmd(&root.join("home/.nocode/commands"), "mine", "Mine");
        let options = ExtensionOptions {
            home: Some(root.join("home")),
            ..Default::default()
        };
        let commands = discover_with(&cwd, &options).commands;
        assert_eq!(commands.len(), 2);
        assert_eq!(
            expand(&commands[0], ""),
            "Run custom command /mine.\nCommand source: user/nocode.\n\nMine"
        );
        assert_eq!(
            expand(&commands[1], ""),
            "Run custom command /top.\nCommand source: project/agents.\n\nTop"
        );
    }

    fn command(body: &str) -> CustomCommand {
        CustomCommand {
            name: "greet".to_string(),
            body: body.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn expands_positional_arguments_with_quotes() {
        assert_eq!(
            expand(&command("Hello $1 and $2!"), "\"alice smith\" bob"),
            "Run custom command /greet.\nCommand source: project/nocode.\n\nHello alice smith and bob!"
        );
    }

    #[test]
    fn dollar_ten_is_not_dollar_one_and_unknown_positions_are_empty() {
        let expansion = expand_template("[$1][$10][$3]", "a");
        assert_eq!(expansion.body, "[a][][]");
        assert_eq!(expansion.argument_count, 1);
        assert!(expansion.used_arguments_placeholder);
    }

    #[test]
    fn arguments_and_positionals_expand_together() {
        let expansion = expand_template("all=$ARGUMENTS first=$1", "x y");
        assert_eq!(expansion.body, "all=x y first=x");
    }

    #[test]
    fn positional_markers_inside_arguments_are_expanded_too() {
        // 原版先替换 `$ARGUMENTS`，所以参数文本里的 `$1` 也会被当占位符
        assert_eq!(expand_template("$ARGUMENTS", "a $1").body, "a a");
    }

    #[test]
    fn unused_arguments_are_appended_on_their_own_line() {
        let out = expand(&command("Static prompt\n"), "extra stuff");
        assert!(
            out.ends_with("Static prompt\n\nUser arguments:\nextra stuff"),
            "{out}"
        );
        assert_eq!(expand_template("Static", "").body, "Static");
    }

    #[test]
    fn required_skills_are_listed_before_the_body() {
        let mut cmd = command("Body");
        cmd.skills = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            expand(&cmd, ""),
            "Run custom command /greet.\nCommand source: project/nocode.\nRequired skills: `a`, `b`.\nBefore following the command body, call the Skill tool for `a`, `b`.\n\nBody"
        );
    }

    #[test]
    fn argument_splitting_honours_quotes_and_escapes() {
        assert_eq!(
            split_arguments(r#"a "b c" 'd e' f\ g"#),
            vec!["a", "b c", "d e", "f g"]
        );
        assert_eq!(split_arguments(r#"tail\"#), vec!["tail\\"]);
        assert_eq!(split_arguments("  "), Vec::<String>::new());
        assert_eq!(split_arguments(r#"'it\'s'"#), vec!["it's"]);
    }

    #[test]
    fn loading_truncates_and_reports_unknown_names() {
        let tmp = tempfile::tempdir().unwrap();
        write_cmd(tmp.path(), "big", &"z".repeat(50));
        let commands = found(tmp.path()).commands;
        let loaded = load_named(&commands, "/BIG", 10).unwrap();
        assert_eq!(loaded.body.len(), 10);
        assert_eq!(
            load_named(&commands, "nope", 10).unwrap_err(),
            "Custom command not found: nope"
        );
    }

    fn shell_context(dir: &Path) -> ShellExpansionContext {
        ShellExpansionContext {
            working_directory: dir.to_path_buf(),
            session_id: Some("sess-1".to_string()),
            cancel: None,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inline_and_fenced_shell_run_in_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        std::fs::write(dir.join("marker.txt"), "found\n").unwrap();
        let body = "A: !`cat marker.txt`\nB:\n```!\nprintf 'x\\n'\necho \"$NOCODE_SESSION_ID $NOCODE_PROJECT_DIR\"\n```\nC: !``end";
        let out = expand_shell_syntax(&command(body), body, &shell_context(&dir))
            .await
            .unwrap();
        assert_eq!(
            out,
            format!("A: found\nB:\nx\nsess-1 {}\nC: end", dir.display())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_runs_after_templating() {
        let tmp = tempfile::tempdir().unwrap();
        let out = expand_with_shell(&command("!`echo $1`"), "hello", &shell_context(tmp.path()))
            .await
            .unwrap();
        assert_eq!(
            out,
            "Run custom command /greet.\nCommand source: project/nocode.\n\nhello"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_zero_exit_fails_the_whole_command() {
        let tmp = tempfile::tempdir().unwrap();
        let error = expand_shell_syntax(
            &command(""),
            "before !`echo oops >&2; exit 3` after",
            &shell_context(tmp.path()),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            "Custom command /greet shell expansion failed.\nCommand: echo oops >&2; exit 3\nExit: 3\nDetails: oops"
        );
    }

    #[test]
    fn context_variables_need_their_context() {
        let cmd = command("");
        let check =
            |session: Option<&str>, shell: &str| assert_context_available(&cmd, session, shell);
        assert_eq!(
            check(None, "echo ${NOCODE_SKILL_DIR}").unwrap_err(),
            "Custom command /greet variable requires a skill context: NOCODE_SKILL_DIR"
        );
        assert_eq!(
            check(None, "echo ${CLAUDE_SESSION_ID}").unwrap_err(),
            "Custom command /greet variable requires a runtime session context: CLAUDE_SESSION_ID"
        );
        assert_eq!(
            check(Some("s"), "echo ${NOCODE_PLUGIN_ROOT}").unwrap_err(),
            "Custom command /greet variable requires a plugin context: NOCODE_PLUGIN_ROOT"
        );
        assert!(check(
            Some("s"),
            "echo ${NOCODE_SESSION_ID} ${NOCODE_PROJECT_DIR}"
        )
        .is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeouts_and_cancellation_kill_the_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let context = shell_context(tmp.path());
        let error = run_expansion(
            &command(""),
            "sleep 30",
            &context,
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert!(error.contains("Exit: timed_out"), "{error}");
        assert!(error.contains("Details: status=timed_out"), "{error}");

        let cancel = CancellationToken::new();
        let mut context = shell_context(tmp.path());
        context.cancel = Some(cancel.clone());
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            trigger.cancel();
        });
        let error = run_expansion(&command(""), "sleep 30", &context, Duration::from_secs(10))
            .await
            .unwrap_err();
        assert!(error.contains("Exit: cancelled"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_beyond_the_cap_is_dropped_without_blocking_the_process() {
        let tmp = tempfile::tempdir().unwrap();
        let out = run_expansion(
            &command(""),
            "head -c 300000 /dev/zero | tr '\\0' 'a'",
            &shell_context(tmp.path()),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert_eq!(out.len(), SHELL_EXPANSION_OUTPUT_BYTES);
    }

    #[test]
    fn empty_commands_and_fences_have_stable_spans() {
        let matches = collect_shell_matches("!`` then ```!\n```");
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].command, "");
        assert_eq!(matches[1].command, "");
    }
}
