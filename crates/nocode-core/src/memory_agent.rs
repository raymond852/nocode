//! 记忆后台 agent（抽取、Dream）的公共部分：路径约束、工具策略、记忆清单与循环。
//!
//! 与主循环共用投影、媒体策略和工具批次。发给模型的工具目录和主循环相同，
//! 执行权限只在 tool-use 边界收窄。

use std::collections::HashMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::SecondsFormat;
use nocode_providers::{CompletionRequest, ContentBlock, Message, ModelClient, Role, SystemBlock};
use nocode_tools::{Tool, ToolContext};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::{AgentConfig, AgentHandle};
use crate::memories::MEMORY_INDEX_FILE_NAME;
use crate::model_step::PendingCall;
use crate::permission::{AlwaysAllowGate, PermissionGate};
use crate::post_compact::normalize_path;
use crate::request_messages::{self, ProjectionOptions};
use crate::session::Session;
use crate::tool_batch::run_batch;

const MEMORY_AGENT_MISSING_RESULT: &str = "Tool call returned no result";
const MANIFEST_FILE_LIMIT: usize = 200;
const MANIFEST_PREVIEW_LINE_LIMIT: usize = 30;
const MEMORY_RECALL_TYPES: [&str; 4] = ["user", "feedback", "project", "reference"];
const SENSITIVE_MEMORY_PATH_SEGMENTS: [&str; 20] = [
    ".git",
    "hooks",
    ".husky",
    ".githooks",
    "node_modules",
    ".vscode",
    ".idea",
    "head",
    "config",
    "objects",
    "refs",
    ".claude",
    ".nocode",
    "skills",
    "commands",
    "agents",
    ".cargo",
    ".devcontainer",
    ".yarn",
    ".mvn",
];
/// 这些 find 谓词会执行命令或写文件。
const FIND_WRITE_PREDICATES: [&str; 9] = [
    "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fprintf", "-fls",
];

/// 工具名大小写不敏感：工具集还在从小写迁到规范名。
fn canonical_tool_name(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// 工具入参里的文件路径；`path` 是旧字段。
pub(crate) fn input_file_path(input: &Value) -> Option<&str> {
    input
        .get("file_path")
        .or_else(|| input.get("path"))
        .and_then(Value::as_str)
}

/// 记忆 agent 用到的路径基准。
#[derive(Debug, Clone, Copy)]
pub struct MemoryPaths<'a> {
    pub root: &'a Path,
    pub working_directory: &'a Path,
}

/// 词法折叠后穿透已存在部分的 symlink，不存在的尾部保持拼接。
fn resolve_existing_prefix(path: &Path) -> PathBuf {
    let normalized = normalize_path(path);
    let mut existing = normalized.as_path();
    let mut suffix = Vec::new();
    loop {
        if let Ok(mut resolved) = existing.canonicalize() {
            resolved.extend(suffix.iter().rev());
            return resolved;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                suffix.push(name);
                existing = parent;
            }
            _ => return normalized,
        }
    }
}

/// 路径落在记忆目录内时返回解析后的路径；目录本身不算。
pub fn resolve_contained_memory_file_path(
    file_path: &str,
    paths: MemoryPaths<'_>,
) -> Option<PathBuf> {
    let resolved = resolve_existing_prefix(&paths.working_directory.join(file_path));
    let relative = resolved
        .strip_prefix(resolve_existing_prefix(paths.root))
        .ok()?;
    (!relative.as_os_str().is_empty()).then_some(resolved)
}

fn normalize_sensitive_segment(segment: &str) -> String {
    let is_control = |c: char| matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}');
    let lowered: String = segment
        .to_lowercase()
        .chars()
        .filter(|c| !is_control(*c))
        .collect();
    let name = lowered.split(':').next().unwrap_or_default();
    name.trim_end_matches(['.', ' ']).to_string()
}

/// 相对记忆目录的路径含 `.git`、`hooks`、`skills` 之类的段。
pub fn contains_sensitive_memory_path_segment(relative: &str) -> bool {
    relative.split(['/', '\\']).any(|segment| {
        SENSITIVE_MEMORY_PATH_SEGMENTS.contains(&normalize_sensitive_segment(segment).as_str())
    })
}

/// [`resolve_contained_memory_file_path`] 之外再排除敏感路径段。
pub fn resolve_safe_memory_file_path(file_path: &str, paths: MemoryPaths<'_>) -> Option<PathBuf> {
    let resolved = resolve_contained_memory_file_path(file_path, paths)?;
    let root = resolve_existing_prefix(paths.root);
    let relative = resolved
        .strip_prefix(root)
        .ok()?
        .to_string_lossy()
        .into_owned();
    (!contains_sensitive_memory_path_segment(&relative)).then_some(resolved)
}

/// 把命令拆成简单命令的 argv。只认引号、转义和 `|`、`&&`、`||`、`;`、换行；
/// 重定向、命令替换、变量展开、后台执行都返回 None，调用方一律按不安全处理。
pub(crate) fn parse_simple_commands(command: &str) -> Option<Vec<Vec<String>>> {
    fn end_word(word: &mut Option<String>, argv: &mut Vec<String>) {
        argv.extend(word.take());
    }
    fn end_command(
        word: &mut Option<String>,
        argv: &mut Vec<String>,
        commands: &mut Vec<Vec<String>>,
    ) {
        end_word(word, argv);
        if !argv.is_empty() {
            commands.push(std::mem::take(argv));
        }
    }
    let mut commands = Vec::new();
    let mut argv = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => end_word(&mut word, &mut argv),
            '\n' | ';' => end_command(&mut word, &mut argv, &mut commands),
            '|' => {
                chars.next_if_eq(&'|');
                end_command(&mut word, &mut argv, &mut commands);
            }
            '&' => {
                chars.next_if_eq(&'&')?;
                end_command(&mut word, &mut argv, &mut commands);
            }
            '\'' => {
                let current = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '\'' => break,
                        quoted => current.push(quoted),
                    }
                }
            }
            '"' => {
                let current = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '"' => break,
                        '$' | '`' => return None,
                        '\\' => match chars.next()? {
                            escaped @ ('"' | '\\' | '$' | '`') => current.push(escaped),
                            '\n' => {}
                            other => {
                                current.push('\\');
                                current.push(other);
                            }
                        },
                        quoted => current.push(quoted),
                    }
                }
            }
            '\\' => word.get_or_insert_with(String::new).push(chars.next()?),
            '<' | '>' | '$' | '`' | '(' | ')' | '{' | '}' => return None,
            other => word.get_or_insert_with(String::new).push(other),
        }
    }
    end_command(&mut word, &mut argv, &mut commands);
    Some(commands)
}

fn is_read_only_invocation(argv: &[String]) -> bool {
    let Some((program, arguments)) = argv.split_first() else {
        return false;
    };
    match program.as_str() {
        "ls" | "cat" | "stat" | "wc" | "head" | "grep" | "egrep" | "fgrep" | "du" | "pwd"
        | "basename" | "dirname" | "realpath" => true,
        // 跟随模式不会自己结束；`tail *` 也可能把目录里叫 `-f` 的文件展开成选项
        // （主分类器对 tail 不管 glob），所以展开结果可能以 `-` 开头的词一并拒绝
        "tail" => !arguments.iter().any(|a| {
            a.starts_with("--follow")
                || (a.starts_with('-') && !a.starts_with("--") && a.contains(['f', 'F']))
                || a.starts_with(['*', '?', '['])
                || (a.starts_with('-') && a.contains(['*', '?', '[']))
        }),
        "find" => !arguments
            .iter()
            .any(|a| FIND_WRITE_PREDICATES.contains(&a.as_str())),
        _ => false,
    }
}

/// 两道都过才算只读：这里的程序白名单比主分类器窄（没有 git，tail 不许跟随）；
/// 主分类器再把关字面 argv 看不出的风险，比如 `find . *` 的未引号 glob 会把
/// 目录里叫 `-delete` 的文件展开成 find 的谓词。记忆 agent 走 AlwaysAllowGate，
/// 这里放行就直接执行，没有人工确认兜底。
fn is_read_only_bash_command(command: &str) -> bool {
    parse_simple_commands(command).is_some_and(|commands| {
        !commands.is_empty() && commands.iter().all(|argv| is_read_only_invocation(argv))
    }) && nocode_tools::bash::is_runtime_read_only_bash_command(command, None)
}

fn is_recursive_option(argument: &str) -> bool {
    argument == "--recursive"
        || argument.strip_prefix('-').is_some_and(|flags| {
            flags
                .chars()
                .take_while(char::is_ascii_alphabetic)
                .any(|c| matches!(c, 'r' | 'R'))
        })
}

fn is_contained_markdown_bash_removal(command: &str, paths: MemoryPaths<'_>) -> bool {
    let Some(commands) = parse_simple_commands(command) else {
        return false;
    };
    let [argv] = commands.as_slice() else {
        return false;
    };
    let Some(("rm", arguments)) = argv.split_first().map(|(p, a)| (p.as_str(), a)) else {
        return false;
    };
    let mut after_options = false;
    let mut path_count = 0;
    for argument in arguments {
        // 选项位置的 glob 同样会展开（`-*` 展开成目录里 `-` 开头的文件名）
        if argument.contains(['*', '?', '[']) {
            return false;
        }
        if !after_options {
            if argument == "--" {
                after_options = true;
                continue;
            }
            if argument.starts_with('-') {
                if is_recursive_option(argument) {
                    return false;
                }
                continue;
            }
        }
        if !Path::new(argument).is_absolute() || !argument.ends_with(".md") {
            return false;
        }
        if resolve_contained_memory_file_path(argument, paths).is_none() {
            return false;
        }
        path_count += 1;
    }
    path_count > 0
}

fn is_contained_markdown_mutation(input: &Value, paths: MemoryPaths<'_>) -> bool {
    input_file_path(input).is_some_and(|file_path| {
        file_path.ends_with(".md") && resolve_safe_memory_file_path(file_path, paths).is_some()
    })
}

// 拒绝结果会进入下一轮请求，Bash 与其他工具的文案不同
fn deny_memory_agent_bash(root: &Path) -> String {
    format!(
        "Only read-only shell commands and rm with all paths inside {} are permitted in this context (ls, find, grep, cat, stat, wc, head, tail, and similar)",
        root.display()
    )
}

fn deny_memory_agent_tool(root: &Path) -> String {
    format!(
        "only Read, Grep, Glob, read-only Bash, and Edit/Write within {} are allowed",
        root.display()
    )
}

/// 记忆 agent 的工具策略：`Err` 里是回给模型的拒绝原因。
pub fn evaluate_memory_agent_tool_policy(
    name: &str,
    input: &Value,
    tools: &[Arc<dyn Tool>],
    paths: MemoryPaths<'_>,
) -> Result<(), String> {
    if !tools.iter().any(|tool| tool.name() == name) {
        return Err(format!(
            "<tool_use_error>Error: No such tool available: {name}</tool_use_error>"
        ));
    }
    match canonical_tool_name(name).as_str() {
        "write" | "edit" if is_contained_markdown_mutation(input, paths) => Ok(()),
        "bash" => {
            let command = input
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if is_read_only_bash_command(command)
                || is_contained_markdown_bash_removal(command, paths)
            {
                Ok(())
            } else {
                Err(deny_memory_agent_bash(paths.root))
            }
        }
        "read" | "grep" | "glob" => Ok(()),
        _ => Err(deny_memory_agent_tool(paths.root)),
    }
}

/// `MEMORY.md` 之外的一个记忆文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryManifestEntry {
    pub description: Option<String>,
    pub file_path: PathBuf,
    /// 相对记忆目录，`/` 分隔。
    pub filename: String,
    pub mtime_ms: i64,
    pub memory_type: Option<String>,
}

fn collect_memory_paths(directory: &Path, paths: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            collect_memory_paths(&path, paths);
            continue;
        }
        let candidate = path.extension().is_some_and(|extension| extension == "md")
            && path
                .file_name()
                .is_some_and(|name| name != MEMORY_INDEX_FILE_NAME);
        // is_file 跟随 symlink：失效的链接不进清单
        if candidate && path.is_file() {
            paths.push(path);
        }
    }
}

fn read_manifest_entry(root: &Path, path: PathBuf) -> Option<MemoryManifestEntry> {
    let modified = std::fs::metadata(&path).ok()?.modified().ok();
    let file = std::fs::File::open(&path).ok()?;
    let preview: Vec<String> = std::io::BufReader::new(file)
        .lines()
        .take(MANIFEST_PREVIEW_LINE_LIMIT)
        .collect::<Result<_, _>>()
        .ok()?;
    let preview = preview.join("\n");
    let (entries, _) = crate::frontmatter::parse(&preview);
    let field = |key: &str| {
        entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, value)| value.clone())
    };
    let filename = path
        .strip_prefix(root)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    Some(MemoryManifestEntry {
        description: field("description").filter(|d| !d.is_empty()),
        filename,
        mtime_ms: modified.map_or(0, |t| {
            chrono::DateTime::<chrono::Utc>::from(t).timestamp_millis()
        }),
        memory_type: crate::memories::memory_type(&preview, &entries)
            .filter(|t| MEMORY_RECALL_TYPES.contains(&t.as_str())),
        file_path: path,
    })
}

/// 记忆目录清单，新→旧，最多 200 个；单个读不了的文件不影响其他文件。
pub fn scan_memory_manifest(root: &Path) -> Vec<MemoryManifestEntry> {
    let mut paths = Vec::new();
    collect_memory_paths(root, &mut paths);
    let mut manifest: Vec<MemoryManifestEntry> = paths
        .into_iter()
        .filter_map(|path| read_manifest_entry(root, path))
        .collect();
    manifest.sort_by_key(|entry| std::cmp::Reverse(entry.mtime_ms));
    manifest.truncate(MANIFEST_FILE_LIMIT);
    manifest
}

pub fn format_memory_manifest(manifest: &[MemoryManifestEntry]) -> String {
    let lines: Vec<String> = manifest
        .iter()
        .map(|entry| {
            let kind = entry
                .memory_type
                .as_ref()
                .map(|t| format!("[{t}] "))
                .unwrap_or_default();
            let timestamp = chrono::DateTime::from_timestamp_millis(entry.mtime_ms)
                .unwrap_or_default()
                .to_rfc3339_opts(SecondsFormat::Millis, true);
            let base = format!("- {kind}{} ({timestamp})", entry.filename);
            match &entry.description {
                Some(description) => format!("{base}: {description}"),
                None => base,
            }
        })
        .collect();
    lines.join("\n")
}

/// 调度时抓下的主循环上下文；之后主循环继续跑也不影响这份快照。
#[derive(Clone)]
pub struct MemoryAgentContext {
    pub(crate) client: Arc<dyn ModelClient>,
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    pub(crate) tool_ctx: ToolContext,
    pub(crate) config: AgentConfig,
    pub(crate) session_id: String,
    pub(crate) memory_root: PathBuf,
    pub(crate) working_directory: PathBuf,
    pub(crate) provider_entries: Vec<Message>,
    pub(crate) system_blocks: Vec<SystemBlock>,
}

impl MemoryAgentContext {
    pub(crate) fn paths(&self) -> MemoryPaths<'_> {
        MemoryPaths {
            root: &self.memory_root,
            working_directory: &self.working_directory,
        }
    }

    /// 主循环同一套投影、媒体策略和缓存标记。
    fn render_request(&self, entries: &[Message]) -> Result<CompletionRequest, String> {
        let options = ProjectionOptions {
            model: &self.config.model,
            strip_all_thinking: false,
            mid_conversation_system: self.config.mid_conversation_system,
            fold_reminders: self.config.fold_reminders,
        };
        let mut messages = request_messages::project(entries, &options);
        crate::media::project_for_model(&mut messages, self.config.input_format.as_ref()).map_err(
            |_| crate::media::MEDIA_BUDGET_CURRENT_ATTACHMENT_TOO_LARGE_ERROR.to_string(),
        )?;
        let cache_breakpoints = messages
            .iter()
            .rposition(|message| message.role != Role::System)
            .into_iter()
            .collect();
        Ok(CompletionRequest {
            system_blocks: self.system_blocks.clone(),
            messages,
            tools: crate::tool_definitions(&self.tools),
            cache_breakpoints,
            ..self.config.auxiliary_request(&self.session_id)
        })
    }

    /// 写工具和指向记忆目录的读工具换一份以记忆目录为根的上下文：记忆目录在工作区之外。
    fn in_memory_scope(&self, call: &PendingCall) -> bool {
        match canonical_tool_name(&call.name).as_str() {
            "write" | "edit" => true,
            "read" | "grep" | "glob" => input_file_path(&call.input).is_some_and(|path| {
                let resolved = resolve_existing_prefix(&self.working_directory.join(path));
                resolved.starts_with(resolve_existing_prefix(&self.memory_root))
            }),
            _ => false,
        }
    }

    /// 连续的同作用域调用一批执行，调用之间的先后不变。
    async fn execute_calls(
        &self,
        calls: Vec<PendingCall>,
        cancel: &CancellationToken,
    ) -> HashMap<String, ContentBlock> {
        let gate: Arc<dyn PermissionGate> = Arc::new(AlwaysAllowGate);
        let base = self
            .tool_ctx
            .for_turn(cancel.clone(), Some(self.session_id.clone()));
        let mut scoped = base.clone();
        scoped.cwd = Arc::new(Mutex::new(self.memory_root.clone()));
        scoped.workspace = self.memory_root.clone();
        let (tx, _) = mpsc::channel(1);
        let mut results = HashMap::new();
        for run in calls.chunk_by(|a, b| self.in_memory_scope(a) == self.in_memory_scope(b)) {
            let ctx = if self.in_memory_scope(&run[0]) {
                &scoped
            } else {
                &base
            };
            let batch = run_batch(
                &self.tools,
                &gate,
                ctx,
                &tx,
                cancel,
                self.config.max_tool_concurrency,
                run.to_vec(),
            )
            .await;
            for block in batch.results {
                if let ContentBlock::ToolResult { tool_use_id, .. } = &block {
                    results.insert(tool_use_id.clone(), block);
                }
            }
        }
        results
    }
}

fn error_result(id: &str, content: String) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: id.to_string(),
        content,
        is_error: true,
        images: Vec::new(),
    }
}

/// 记忆 agent 的循环：快照 + prompt 起步，直到模型不再调用工具或用完轮数。
/// `observe` 看到每个通过策略的调用。返回用掉的轮数。
pub(crate) async fn run_memory_agent_loop(
    context: &MemoryAgentContext,
    operation: &str,
    prompt: String,
    max_turns: u32,
    cancel: &CancellationToken,
    mut observe: impl FnMut(&PendingCall) + Send,
) -> Result<u32, String> {
    let mut entries = context.provider_entries.clone();
    entries.push(Message::user_text(prompt));
    let mut turns = 0;
    while turns < max_turns {
        if cancel.is_cancelled() {
            return Err("memory agent was aborted".into());
        }
        let request = context.render_request(&entries)?;
        let idle_ms = context.config.stream_idle_timeout_ms;
        let meter = context.config.usage_meter(&context.session_id, operation);
        let reply =
            crate::auxiliary::generate(&context.client, request, idle_ms, cancel, meter).await?;
        turns += 1;
        let mut assistant = Message::new(Role::Assistant, reply.blocks.clone());
        assistant.meta.model = Some(context.config.model.clone());
        entries.push(assistant);
        if reply.calls.is_empty() {
            break;
        }

        let mut denied = HashMap::new();
        let mut allowed = Vec::new();
        for call in &reply.calls {
            match evaluate_memory_agent_tool_policy(
                &call.name,
                &call.input,
                &context.tools,
                context.paths(),
            ) {
                Ok(()) => {
                    observe(call);
                    allowed.push(call.clone());
                }
                Err(reason) => {
                    denied.insert(call.id.clone(), reason);
                }
            }
        }
        let mut executed = context.execute_calls(allowed, cancel).await;
        // 每个 tool_use 都要有结果，否则下一次请求被 provider 拒绝
        let results = reply
            .calls
            .iter()
            .map(|call| match denied.remove(&call.id) {
                Some(reason) => error_result(&call.id, reason),
                None => executed.remove(&call.id).unwrap_or_else(|| {
                    error_result(&call.id, MEMORY_AGENT_MISSING_RESULT.to_string())
                }),
            })
            .collect();
        entries.push(Message::tool_results(results));
    }
    Ok(turns)
}

impl AgentHandle {
    /// 抓主循环上下文。会话还没发过请求（没有冻结的 system）时返回 None。
    pub(crate) fn capture_memory_context(
        &self,
        session: &Session,
        memory_root: PathBuf,
    ) -> Option<MemoryAgentContext> {
        let (_, system_blocks) = session.runtime.system_blocks.clone()?;
        let tool_ctx = self.tool_context().isolated();
        Some(MemoryAgentContext {
            client: self.model_client(),
            tools: self
                .tool_set()
                .iter()
                .filter(|t| t.name() != "ToolSearch")
                .cloned()
                .collect(),
            working_directory: tool_ctx.cwd(),
            tool_ctx,
            config: self.config().clone(),
            session_id: session.id.clone(),
            memory_root,
            provider_entries: session.messages.clone(),
            system_blocks,
        })
    }

    /// 启用了记忆时的记忆目录。
    pub(crate) fn enabled_memory_root(&self) -> Option<PathBuf> {
        self.config().context.as_ref()?.memory_root.clone()
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use async_trait::async_trait;
    use futures::Stream;
    use nocode_providers::{
        CompletionRequest, ModelClient, ProviderError, RetryPolicy, StopReason, StreamEvent, Usage,
    };
    use nocode_tools::ToolContext;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::Arc;
    use tokio::sync::{mpsc, Mutex};

    use crate::context::announcements::ContextConfig;
    use crate::{AgentConfig, AgentEvent, AgentHandle, AlwaysAllowGate, Session};

    pub(crate) type Events = Vec<StreamEvent>;

    fn stop(reason: StopReason) -> StreamEvent {
        StreamEvent::MessageStop {
            stop_reason: reason,
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
                ..Usage::default()
            },
        }
    }

    pub(crate) fn text(reply: &str) -> Events {
        vec![
            StreamEvent::TextDelta(reply.into()),
            stop(StopReason::EndTurn),
        ]
    }

    pub(crate) fn tool_calls(calls: &[(&str, &str, serde_json::Value)]) -> Events {
        let mut events = Vec::new();
        for (id, name, input) in calls {
            events.push(StreamEvent::ToolUseStart {
                id: (*id).into(),
                name: (*name).into(),
            });
            events.push(StreamEvent::ToolInputDelta {
                id: (*id).into(),
                json: input.to_string(),
            });
        }
        events.push(stop(StopReason::ToolUse));
        events
    }

    /// 按顺序回复脚本；脚本用完时回 "ok"。
    #[derive(Default)]
    pub(crate) struct Client {
        pub replies: Mutex<VecDeque<Events>>,
        pub requests: Mutex<Vec<CompletionRequest>>,
    }

    impl Client {
        pub(crate) fn new(replies: Vec<Events>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                requests: Mutex::default(),
            }
        }
    }

    #[async_trait]
    impl ModelClient for Client {
        async fn stream(
            &self,
            req: &CompletionRequest,
        ) -> Result<
            Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>,
            ProviderError,
        > {
            self.requests.lock().await.push(req.clone());
            let events = self
                .replies
                .lock()
                .await
                .pop_front()
                .unwrap_or_else(|| text("ok"));
            if events.is_empty() {
                return Err(ProviderError::Http {
                    status: 500,
                    body: "scripted failure".into(),
                });
            }
            Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
        }
    }

    pub(crate) struct Harness {
        _base: tempfile::TempDir,
        pub client: Arc<Client>,
        pub agent: AgentHandle,
        pub session: Arc<Mutex<Session>>,
        pub memory_root: std::path::PathBuf,
    }

    pub(crate) fn harness(replies: Vec<Events>) -> Harness {
        harness_with(replies, |config| config)
    }

    pub(crate) fn harness_with(
        replies: Vec<Events>,
        adjust: impl FnOnce(AgentConfig) -> AgentConfig,
    ) -> Harness {
        let base = tempfile::tempdir().unwrap();
        let workspace = base.path().join("workspace");
        let memory_root = base.path().join("memory");
        std::fs::create_dir_all(&workspace).unwrap();
        let client = Arc::new(Client::new(replies));
        let context = ContextConfig {
            memory_root: Some(memory_root.clone()),
            ..ContextConfig::default()
        };
        let config = adjust(AgentConfig {
            model: "m".into(),
            memory_extraction: true,
            workspace: Some(workspace.clone()),
            context: Some(Arc::new(context)),
            retry: RetryPolicy {
                base_delay_ms: 0,
                jitter: false,
                ..RetryPolicy::default()
            },
            ..AgentConfig::default()
        });
        let agent = AgentHandle::new(
            client.clone(),
            nocode_tools::default_tools(),
            Arc::new(ToolContext::new(&workspace)),
            Arc::new(AlwaysAllowGate),
            config,
        );
        let dir = base.path().join("sessions");
        let session = Session::create_in(dir, Some(path_text(&workspace)), "p".into(), "m".into());
        Harness {
            _base: base,
            client,
            agent,
            session: Arc::new(Mutex::new(session)),
            memory_root,
        }
    }

    pub(crate) fn path_text(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    impl Harness {
        pub(crate) async fn submit(&self, input: &str) {
            let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
            let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
            self.agent
                .submit(self.session.clone(), input, tx)
                .await
                .unwrap();
            drain.await.unwrap();
        }

        pub(crate) async fn drain(&self) {
            self.agent.drain_memory_extractions(&self.session).await;
        }

        pub(crate) async fn request_count(&self) -> usize {
            self.client.requests.lock().await.len()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use serde_json::json;

    struct Paths {
        _base: tempfile::TempDir,
        root: PathBuf,
        cwd: PathBuf,
    }

    fn paths() -> Paths {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("memory");
        let cwd = base.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        Paths {
            _base: base,
            root,
            cwd,
        }
    }

    impl Paths {
        fn memory(&self) -> MemoryPaths<'_> {
            MemoryPaths {
                root: &self.root,
                working_directory: &self.cwd,
            }
        }

        fn file(&self, name: &str) -> String {
            self.root.join(name).to_string_lossy().into_owned()
        }
    }

    #[test]
    fn contained_paths_stay_inside_the_memory_root() {
        let p = paths();
        assert!(resolve_contained_memory_file_path(&p.file("a.md"), p.memory()).is_some());
        assert!(resolve_contained_memory_file_path(&p.file("new/dir/a.md"), p.memory()).is_some());
        assert!(resolve_contained_memory_file_path(&p.file("../escape.md"), p.memory()).is_none());
        assert!(resolve_contained_memory_file_path(&p.file(""), p.memory()).is_none());
        assert!(resolve_contained_memory_file_path("relative.md", p.memory()).is_none());
    }

    #[test]
    fn relative_paths_resolve_against_the_working_directory() {
        let p = paths();
        assert!(resolve_contained_memory_file_path("../memory/a.md", p.memory()).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_cannot_lead_out_of_the_memory_root() {
        let p = paths();
        std::os::unix::fs::symlink(&p.cwd, p.root.join("link")).unwrap();
        assert!(resolve_contained_memory_file_path(&p.file("link/a.md"), p.memory()).is_none());
    }

    #[test]
    fn sensitive_segments_are_refused_after_normalization() {
        let p = paths();
        assert!(resolve_safe_memory_file_path(&p.file("fact.md"), p.memory()).is_some());
        for bad in [
            ".git/hooks.md",
            "skills/x.md",
            "SKILLS/x.md",
            ".Claude./x.md",
            "agents:x/y.md",
        ] {
            assert!(
                resolve_safe_memory_file_path(&p.file(bad), p.memory()).is_none(),
                "{bad}"
            );
        }
        assert!(contains_sensitive_memory_path_segment(
            "a/\u{200d}.git/b.md"
        ));
    }

    #[test]
    fn simple_commands_are_split_on_shell_operators() {
        let parsed =
            parse_simple_commands("ls -la | tail -5 && cat 'a b' ; grep \"x\\|y\" f").unwrap();
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[1], ["tail", "-5"]);
        assert_eq!(parsed[2], ["cat", "a b"]);
        assert_eq!(parsed[3], ["grep", "x\\|y", "f"]);
    }

    #[test]
    fn unparseable_shell_is_rejected() {
        for bad in [
            "cat a > b",
            "cat < a",
            "echo $(rm x)",
            "echo `rm x`",
            "cat \"$HOME/x\"",
            "sleep 1 &",
            "(ls)",
            "cat 'unterminated",
            "cat \"unterminated",
            "cat a\\",
        ] {
            assert_eq!(parse_simple_commands(bad), None, "{bad}");
        }
    }

    #[test]
    fn read_only_commands_are_recognized() {
        for good in [
            "ls -la /tmp",
            "cat a.md",
            "grep -rn \"term\" /x --include=\"*.jsonl\" | tail -50",
            "find . -name '*.md'",
            "wc -l a; head -3 b",
            "ls *.md",
            "cat /m/*.md",
            "tail -n 5 /m/*.jsonl",
        ] {
            assert!(is_read_only_bash_command(good), "{good}");
        }
        for bad in [
            "",
            "rm a.md",
            "git log",
            "sed -i s/a/b/ f",
            "find . -delete",
            "find . -exec rm {} ;",
            "tail -f log",
            "tail --follow=name log",
            "ls && touch x",
            "/bin/rm x",
            "FOO=1 ls",
            // 未引号 glob 会把目录里 `-delete`、`-f` 这类文件名展开成谓词/选项
            "find . *",
            "find . -name *.md",
            "tail *",
            "tail -n 5 -*",
        ] {
            assert!(!is_read_only_bash_command(bad), "{bad}");
        }
    }

    #[test]
    fn bash_removal_must_name_markdown_files_inside_the_root() {
        let p = paths();
        let good = format!("rm -f {} -- {}", p.file("a.md"), p.file("b.md"));
        assert!(is_contained_markdown_bash_removal(&good, p.memory()));
        for bad in [
            "rm a.md".to_string(),
            format!("rm -rf {}", p.file("a.md")),
            format!("rm -fR {}", p.file("a.md")),
            format!("rm --recursive {}", p.file("a.md")),
            format!("rm {}", p.file("*.md")),
            format!("rm -* {}", p.file("a.md")),
            format!("rm {}", p.file("a.txt")),
            format!("rm {}", p.file("../a.md")),
            format!("rm {0}; rm {0}", p.file("a.md")),
            format!("FOO=1 rm {}", p.file("a.md")),
            format!("rm {} > /tmp/x", p.file("a.md")),
            "rm -f".to_string(),
        ] {
            assert!(
                !is_contained_markdown_bash_removal(&bad, p.memory()),
                "{bad}"
            );
        }
    }

    fn policy(name: &str, input: Value, tools: &[Arc<dyn Tool>], p: &Paths) -> Result<(), String> {
        evaluate_memory_agent_tool_policy(name, &input, tools, p.memory())
    }

    #[test]
    fn the_policy_allows_reads_and_contained_markdown_writes() {
        let p = paths();
        let tools = nocode_tools::default_tools();
        assert!(policy("Read", json!({"file_path": "/etc/hosts"}), &tools, &p).is_ok());
        assert!(policy("Grep", json!({"pattern": "x"}), &tools, &p).is_ok());
        assert!(policy("Glob", json!({"pattern": "*"}), &tools, &p).is_ok());
        assert!(policy("Write", json!({"file_path": p.file("a.md")}), &tools, &p).is_ok());
        assert!(policy("Edit", json!({"file_path": p.file("a.md")}), &tools, &p).is_ok());
        assert!(policy("Bash", json!({"command": "ls"}), &tools, &p).is_ok());
        let removal = format!("rm {}", p.file("a.md"));
        assert!(policy("Bash", json!({"command": removal}), &tools, &p).is_ok());
    }

    #[test]
    fn the_policy_refuses_everything_else_with_the_original_text() {
        let p = paths();
        let tools = nocode_tools::default_tools();
        let root = p.root.display();
        let tool_denied = format!(
            "only Read, Grep, Glob, read-only Bash, and Edit/Write within {root} are allowed"
        );
        for (name, input) in [
            ("Write", json!({"file_path": "/tmp/x.md"})),
            ("Write", json!({"file_path": p.file("a.txt")})),
            ("Write", json!({"file_path": p.file("skills/a.md")})),
            ("Edit", json!({})),
            ("TodoWrite", json!({})),
            ("WebFetch", json!({"url": "https://example.com"})),
        ] {
            assert_eq!(
                policy(name, input, &tools, &p),
                Err(tool_denied.clone()),
                "{name}"
            );
        }
        let bash = policy("Bash", json!({"command": "touch x"}), &tools, &p).unwrap_err();
        assert_eq!(
            bash,
            format!("Only read-only shell commands and rm with all paths inside {root} are permitted in this context (ls, find, grep, cat, stat, wc, head, tail, and similar)")
        );
    }

    #[test]
    fn tools_missing_from_the_catalog_get_the_no_such_tool_error() {
        let p = paths();
        let denied = policy("Agent", json!({}), &nocode_tools::default_tools(), &p).unwrap_err();
        assert_eq!(
            denied,
            "<tool_use_error>Error: No such tool available: Agent</tool_use_error>"
        );
    }

    fn write(root: &Path, name: &str, content: &str, age_secs: u64) {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        let time = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn the_manifest_reads_frontmatter_and_sorts_newest_first() {
        let p = paths();
        write(&p.root, "MEMORY.md", "# index", 0);
        write(
            &p.root,
            "old.md",
            "---\nname: old\ndescription: Old fact\nmetadata:\n  type: user\n---\nbody",
            100,
        );
        write(
            &p.root,
            "sub/new.md",
            "---\ndescription: \"New fact\"\ntype: project\n---\n",
            0,
        );
        write(&p.root, "plain.md", "no frontmatter", 50);
        write(&p.root, "weird.md", "---\ntype: nonsense\n---\n", 200);
        write(&p.root, "notes.txt", "skip", 0);
        let manifest = scan_memory_manifest(&p.root);
        let names: Vec<&str> = manifest.iter().map(|e| e.filename.as_str()).collect();
        assert_eq!(names, ["sub/new.md", "plain.md", "old.md", "weird.md"]);
        assert_eq!(manifest[0].memory_type.as_deref(), Some("project"));
        assert_eq!(manifest[0].description.as_deref(), Some("New fact"));
        assert_eq!(manifest[1].description, None);
        assert_eq!(manifest[2].memory_type.as_deref(), Some("user"));
        assert_eq!(manifest[3].memory_type, None);
    }

    #[test]
    fn the_manifest_of_a_missing_directory_is_empty() {
        assert!(scan_memory_manifest(Path::new("/nonexistent/memory/root")).is_empty());
    }

    #[test]
    fn manifest_lines_carry_type_time_and_description() {
        let entry = |memory_type: Option<&str>, description: Option<&str>| MemoryManifestEntry {
            description: description.map(str::to_string),
            file_path: PathBuf::from("/m/a.md"),
            filename: "a.md".into(),
            mtime_ms: 1_700_000_000_000,
            memory_type: memory_type.map(str::to_string),
        };
        let lines = format_memory_manifest(&[entry(Some("user"), Some("Fact")), entry(None, None)]);
        assert_eq!(
            lines,
            "- [user] a.md (2023-11-14T22:13:20.000Z): Fact\n- a.md (2023-11-14T22:13:20.000Z)"
        );
    }

    fn agent_context(h: &Harness, system: &str) -> MemoryAgentContext {
        std::fs::create_dir_all(&h.memory_root).unwrap();
        let mut session = h.session.try_lock().unwrap();
        session.runtime.system_blocks = Some((
            "m".into(),
            vec![SystemBlock {
                text: system.into(),
                cache: true,
            }],
        ));
        h.agent
            .capture_memory_context(&session, h.memory_root.clone())
            .unwrap()
    }

    #[tokio::test]
    async fn the_loop_stops_when_the_model_stops_calling_tools() {
        let h = harness(vec![text("Nothing to save.")]);
        let context = agent_context(&h, "system");
        let turns = run_memory_agent_loop(
            &context,
            "test",
            "prompt".into(),
            5,
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(turns, 1);
        let requests = h.client.requests.lock().await;
        assert_eq!(requests[0].system_blocks[0].text, "system");
        assert_eq!(requests[0].messages.last().unwrap().text(), "prompt");
        assert!(
            !requests[0].tools.is_empty(),
            "the tool catalog stays the main one"
        );
        assert_eq!(requests[0].max_tokens, 5_000);
    }

    #[tokio::test]
    async fn a_denied_call_is_answered_in_place_and_the_rest_still_run() {
        let h = harness(Vec::new());
        let target = h.memory_root.join("fact.md");
        h.client.replies.lock().await.extend([
            tool_calls(&[
                ("c1", "Bash", json!({"command": "touch /tmp/nope"})),
                (
                    "c2",
                    "Write",
                    json!({"file_path": path_text(&target), "content": "---\nname: a\n---\n"}),
                ),
                ("c3", "nonexistent", json!({})),
            ]),
            text("done"),
        ]);
        let context = agent_context(&h, "system");
        let mut seen = Vec::new();
        let turns = run_memory_agent_loop(
            &context,
            "test",
            "prompt".into(),
            5,
            &CancellationToken::new(),
            |call| {
                seen.push(call.name.clone());
            },
        )
        .await
        .unwrap();
        assert_eq!(turns, 2);
        assert_eq!(seen, ["Write"]);
        assert!(std::fs::read_to_string(&target)
            .unwrap()
            .contains("name: a"));

        let requests = h.client.requests.lock().await;
        let results: Vec<(String, bool)> = requests[1]
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } => Some((tool_use_id.clone(), *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(
            results,
            [
                ("c1".to_string(), true),
                ("c2".to_string(), false),
                ("c3".to_string(), true)
            ]
        );
    }

    #[tokio::test]
    async fn memory_files_outside_the_workspace_are_readable() {
        let h = harness(Vec::new());
        std::fs::create_dir_all(&h.memory_root).unwrap();
        let fact = h.memory_root.join("fact.md");
        std::fs::write(&fact, "remembered").unwrap();
        h.client.replies.lock().await.extend([
            tool_calls(&[("c1", "Read", json!({"file_path": path_text(&fact)}))]),
            text("done"),
        ]);
        let context = agent_context(&h, "system");
        run_memory_agent_loop(
            &context,
            "test",
            "prompt".into(),
            5,
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        let requests = h.client.requests.lock().await;
        let output = requests[1].messages.iter().find_map(|m| {
            m.content.iter().find_map(|block| match block {
                ContentBlock::ToolResult {
                    content,
                    is_error: false,
                    ..
                } => Some(content.clone()),
                _ => None,
            })
        });
        assert!(output.unwrap().contains("remembered"));
    }

    #[tokio::test]
    async fn the_loop_gives_up_after_the_turn_budget() {
        let call = |id: &str| tool_calls(&[(id, "Read", json!({"file_path": "missing.md"}))]);
        let h = harness(vec![call("c1"), call("c2"), call("c3")]);
        let context = agent_context(&h, "system");
        let turns = run_memory_agent_loop(
            &context,
            "test",
            "prompt".into(),
            2,
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(turns, 2);
        assert_eq!(h.request_count().await, 2);
    }

    #[tokio::test]
    async fn model_errors_and_cancellation_surface_as_errors() {
        let h = harness(vec![Vec::new()]);
        let context = agent_context(&h, "system");
        let error = run_memory_agent_loop(
            &context,
            "test",
            "prompt".into(),
            5,
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(error.contains("500"), "{error}");

        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = run_memory_agent_loop(&context, "test", "prompt".into(), 5, &cancel, |_| {})
            .await
            .unwrap_err();
        assert!(error.contains("aborted"), "{error}");
    }
}
