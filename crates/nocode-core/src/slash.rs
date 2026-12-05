//! Slash 命令路由，不依赖任何界面（对齐原版 `cli/src/command-center/` 和
//! `bootstrap/src/slash-command-surface.ts`）。
//!
//! 路由只解析和校验，不碰 agent 也不碰界面。调用方把当前能力填进 [`SlashEnv`]，
//! 调 [`route`] 拿到可序列化的 [`SlashAction`]：能就地回答的是文本，要改运行状态的是动作，
//! 需要回显时用这里的 `format_*`。字段留空就是「没有该能力」，提示文案和原版的缺依赖分支相同。
//!
//! 按桌面端的语义：不认识的 `/xxx`（路径、保留名、打错的名字）不算命令，
//! [`route`] 返回 `None`，原文当普通提示词发给模型。`/` 面板的目录是 [`app_commands`]。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use nocode_providers::ProviderRegistry;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::commands::{self, CustomCommand, ShellExpansionContext, MAX_COMMAND_BYTES};
use crate::config::{self, update_ui_locale, UiLocale};
use crate::extensions::ExtensionOptions;
use crate::locale::{effective_locale, CONFIGURABLE_LOCALES, DEFAULT_LOCALE};
use crate::mcp::{McpManager, McpServerStatus, McpStatusMap};
use crate::session::{self, Session, SessionMeta};
use crate::skills::{self, SkillEntry};

const MCP_USAGE: &str = "Usage: /mcp [list|status|connect <server>|disconnect <server>]";
const EFFORT_USAGE: &str = "Use /effort <level>, /variant <level>, or /effort list.";
const SWITCHABLE_MODES: [&str; 5] = ["plan", "build", "edit", "guarded", "yolo"];
const DEFAULT_MODE: &str = "build";
/// `provider/model$level` 里模型和推理强度的分隔符。
const MODEL_REASONING_SEPARATOR: char = '$';
/// 这些名字未移植或由前端处理，但不能被自定义命令接管。
const RESERVED_NAMES: [&str; 13] = [
    "login", "logout", "expert", "dwf", "fork", "plugins", "plugin", "rewind", "goal", "target",
    "workflow", "compress", "plan",
];
/// `/` 面板展示的内置命令，顺序即展示顺序（对齐原版
/// `APP_PROTOCOL_VISIBLE_BUILTIN_SLASH_COMMAND_NAMES`）。未移植的不在 [`HELP_ENTRIES`] 里，自然跳过。
const APP_VISIBLE_BUILTINS: [&str; 4] = ["goal", "workflow", "compact", "init"];
/// App 层把它当 `/compact` 消费，帮助里不列。
const COMPACT_HIDDEN_ALIAS: &str = "compress";
const RESUME_PICKER_MESSAGE: &str = "Select a session to resume.";

/// 一条内置命令的帮助。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashHelpEntry {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub usage: &'static str,
    pub summary: &'static str,
    pub details: &'static [&'static str],
}

/// 内置命令，顺序即 `/help` 的展示顺序。未移植的命令不列出。
pub const HELP_ENTRIES: &[SlashHelpEntry] = &[
    SlashHelpEntry {
        name: "help",
        aliases: &[],
        usage: "/help [command]",
        summary: "Show this slash command help.",
        details: &[
            "Shows command-center help locally without creating a session or sending a model prompt.",
            "Pass a command name with or without the leading slash for command-specific help.",
        ],
    },
    SlashHelpEntry {
        name: "compact",
        aliases: &[],
        usage: "/compact [instructions]",
        summary: "Compact the current conversation with optional instructions.",
        details: &["Runs the core manual compaction path and forwards optional summary instructions."],
    },
    SlashHelpEntry {
        name: "init",
        aliases: &[],
        usage: "/init [notes]",
        summary: "Create or update workspace AGENTS.md instructions.",
        details: &[
            "Runs a normal agent turn that inspects the current workspace and creates or updates AGENTS.md.",
            "Existing AGENTS.md files should be edited rather than overwritten.",
            "This command targets the workspace root, not the user default ~/.nocode/AGENTS.md.",
        ],
    },
    SlashHelpEntry {
        name: "effort",
        aliases: &["variant"],
        usage: "/effort [list|<level>]",
        summary: "Show or switch the current session reasoning effort.",
        details: &[
            "Submitting the empty command or list shows the current and selectable efforts as text.",
            "Use a listed level to switch the current session reasoning effort.",
        ],
    },
    SlashHelpEntry {
        name: "locale",
        aliases: &["language"],
        usage: "/locale [auto|en-US|zh-CN]",
        summary: "Show or switch the UI locale.",
        details: &[
            "Shows the current UI locale when called without arguments.",
            "Use auto, en-US, or zh-CN to switch and persist the UI locale.",
        ],
    },
    SlashHelpEntry {
        name: "mcp",
        aliases: &[],
        usage: "/mcp [list|status|connect <server>|disconnect <server>]",
        summary: "Show or manage configured MCP servers.",
        details: &[
            "Lists MCP server status by default.",
            "Use connect or disconnect with a configured server name to manage the session connection.",
        ],
    },
    SlashHelpEntry {
        name: "mode",
        aliases: &[],
        usage: "/mode [plan|build|edit|yolo|guarded]",
        summary: "Show or switch the current permission mode.",
        details: &[
            "Shows the current permission mode when submitted without arguments.",
            "Switchable modes are plan, build, edit, yolo, and guarded.",
            "Picker rows and explicit input submit /mode <mode> commands.",
        ],
    },
    SlashHelpEntry {
        name: "model",
        aliases: &[],
        usage: "/model [list|provider/model]",
        summary: "Show or switch the current session model.",
        details: &[
            "Shows the current and selectable models when called without arguments or with list.",
            "Use a provider/model id to select a model with its default reasoning effort; use /effort to change the effort.",
        ],
    },
    SlashHelpEntry {
        name: "new",
        aliases: &["clear"],
        usage: "/new",
        summary: "Start a fresh session.",
        details: &["Starts a fresh root session in the current workspace."],
    },
    SlashHelpEntry {
        name: "resume",
        aliases: &["continue"],
        usage: "/resume [sessionId]",
        summary: "Resume a saved session.",
        details: &[
            "Opens a session picker when called without arguments.",
            "Resumes a specific session id when provided.",
            "/continue resumes the latest root session for the current directory.",
        ],
    },
    SlashHelpEntry {
        name: "skill",
        aliases: &[],
        usage: "/skill [<skill-name> [task]]",
        summary: "List skills, or force the next prompt to load one.",
        details: &[
            "Without a name, lists discoverable skills for the current working directory.",
            "With a name, rewrites the next prompt so the Skill tool must load that skill first.",
        ],
    },
];

/// 解析后的 slash 输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommand {
    /// 小写的原始名字，别名不折叠。
    pub raw_name: String,
    /// 内置命令的规范名；`None` 时按自定义命令处理。
    pub name: Option<&'static str>,
    pub args: String,
}

/// 可恢复的会话。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlashSession {
    pub id: String,
    pub title: String,
    pub directory: String,
    /// ISO 8601 时间。
    pub updated_at: String,
    pub parent_id: Option<String>,
}

/// 可选模型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlashModelOption {
    pub provider: String,
    pub model: String,
    pub label: String,
    pub provider_label: String,
    pub disabled_reason: Option<String>,
    pub default_effort: Option<String>,
    pub efforts: Vec<String>,
}

/// 会话选择器（原版的 `TuiSelection`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPicker {
    pub empty_message: String,
    pub help: String,
    pub items: Vec<SessionPickerItem>,
    pub placement: String,
    pub prompt: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPickerItem {
    /// 选中后提交的命令。
    pub command: String,
    pub id: String,
    pub keywords: Vec<String>,
    pub meta: String,
    pub primary: String,
    pub secondary: String,
}

/// `/` 面板的一行（对齐原版 `ZCodeSlashCommand`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSlashCommand {
    pub description: String,
    pub input_hint: String,
    pub name: String,
    /// `builtin` 或 `custom`。
    pub source: &'static str,
}

/// 调用方当前的状态和能力。`None` / `false` 表示没有这个能力。
#[derive(Clone, Default)]
pub struct SlashEnv {
    pub cwd: PathBuf,
    pub session_id: Option<String>,
    /// 这次输入是否带附件；带附件时只展开提示词命令，其余连附件一起按普通提示词发送。
    pub has_attachments: bool,
    pub mode: Option<String>,
    pub can_set_mode: bool,
    pub can_start_session: bool,
    /// 有值时 `/resume` 出选择器；没有时直接恢复最新会话。
    pub sessions: Option<Vec<SlashSession>>,
    /// 当前模型，`provider/model`。
    pub model: Option<String>,
    pub models: Option<Vec<SlashModelOption>>,
    pub effort: Option<String>,
    pub efforts: Option<Vec<String>>,
    pub locale: Option<String>,
    pub can_set_locale: bool,
    pub mcp: Option<Arc<McpManager>>,
    /// skill 发现参数；`None` 时读工作区配置。
    pub skills: Option<ExtensionOptions>,
    /// 自定义命令发现参数；`None` 时读工作区配置。
    pub commands: Option<ExtensionOptions>,
    /// 中止自定义命令的 shell 展开。
    pub cancel: Option<CancellationToken>,
}

impl SlashEnv {
    /// 填好只看工作区的部分：模型、会话、语言、发现参数。
    /// 运行中才知道的状态用 [`Self::with_session`] 补上。
    pub fn for_workspace(cwd: &Path, provider: &str, model: &str) -> Self {
        let registry = ProviderRegistry::load();
        let config = config::load_for_workspace(cwd);
        let efforts = registry
            .resolve(Some(provider), Some(model))
            .map(|resolved| resolved.model_config.option_specs.reasoning_level.values)
            .unwrap_or_default();
        Self {
            cwd: cwd.to_path_buf(),
            sessions: Some(session_options(cwd)),
            model: Some(format!("{provider}/{model}")),
            models: Some(model_options(&registry)),
            efforts: Some(efforts),
            locale: Some(effective_locale(&config).as_str().to_string()),
            skills: ExtensionOptions::for_skills(&config),
            commands: Some(ExtensionOptions::for_commands(&config)),
            ..Default::default()
        }
    }

    /// 补上运行中的状态，打开切模式、开新会话、切语言这些能力。
    /// 新对话还没有会话时 `session_id` 传 `None`。
    pub fn with_session(
        mut self,
        session_id: Option<&str>,
        mode: &str,
        effort: Option<String>,
        mcp: Arc<McpManager>,
    ) -> Self {
        self.session_id = session_id.map(str::to_string);
        self.mode = Some(mode.to_string());
        self.can_set_mode = true;
        self.can_start_session = true;
        self.can_set_locale = true;
        self.effort = effort;
        self.mcp = Some(mcp);
        self
    }
}

/// 路由结果。序列化成 `{"kind": "setModel", "provider": ..}`，交给界面执行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SlashAction {
    /// 当作用户消息提交（`/init`、`/skill name`、自定义命令）。
    Submit { prompt: String },
    /// 显示文本，不改任何状态。
    Reply { text: String },
    /// 命令失败（如自定义命令的 shell 展开出错），不提交。
    Failed { message: String },
    /// 调 `AgentHandle::compact`。
    Compact { instructions: Option<String> },
    /// 新建会话，回显 [`format_new_session`]。
    NewSession,
    /// 恢复会话，回显 [`ResumeSummary::message`]。
    ResumeSession { session_id: String },
    /// 显示 `message`，让用户从 `picker` 里选；选中项提交自己的 `command`。
    PickSession {
        message: String,
        picker: SessionPicker,
    },
    /// 切模式，回显 [`format_mode_switched`]。
    SetMode { mode: String },
    /// 切模型，回显 [`format_model_switched`]，失败用 [`format_model_error`]。
    SetModel {
        provider: String,
        model: String,
        effort: Option<String>,
    },
    /// 切推理强度，回显 [`format_effort_switched`]，失败用 [`format_effort_error`]。
    SetEffort { level: String },
    /// 切界面语言；调 [`apply_locale`] 落盘。
    SetLocale { locale: UiLocale },
    /// 连接或断开已完成，显示 `text`；agent 的工具集是组装时定下的，调用方要重建。
    McpChanged { text: String },
}

fn reply(text: impl Into<String>) -> SlashAction {
    SlashAction::Reply { text: text.into() }
}

/// 解析 slash 输入：去掉首尾空白后以 `/` 开头且紧跟名字，否则返回 `None`。
pub fn parse_slash_command(input: &str) -> Option<SlashCommand> {
    let body = input.trim().strip_prefix('/')?;
    let (head, args) = match body.find(char::is_whitespace) {
        Some(end) => (&body[..end], body[end..].trim()),
        None => (body, ""),
    };
    if head.is_empty() {
        return None;
    }
    let raw_name = head.to_lowercase();
    let lookup = if raw_name == COMPACT_HIDDEN_ALIAS {
        "compact"
    } else {
        raw_name.as_str()
    };
    let name = HELP_ENTRIES
        .iter()
        .find(|entry| entry.name == lookup || entry.aliases.contains(&lookup))
        .map(|entry| entry.name);
    Some(SlashCommand {
        raw_name,
        name,
        args: args.to_string(),
    })
}

/// 自定义命令不能占用的名字（比较时忽略前导 `/` 和大小写）。
pub fn is_reserved_name(name: &str) -> bool {
    let normalized = name.trim().trim_start_matches('/').to_lowercase();
    RESERVED_NAMES.contains(&normalized.as_str())
        || HELP_ENTRIES
            .iter()
            .any(|entry| entry.name == normalized || entry.aliases.contains(&normalized.as_str()))
}

/// 路由一条输入；不是命令时返回 `None`，调用方按普通提示词提交。
pub async fn route(input: &str, env: &SlashEnv) -> Option<SlashAction> {
    let command = parse_slash_command(input)?;
    if env.has_attachments && !matches!(command.name, None | Some("init")) {
        return None;
    }
    let args = command.args.as_str();
    Some(match command.name {
        Some("help") => reply(format_help(args, &custom_commands(env))),
        Some("compact") => SlashAction::Compact {
            instructions: (!args.is_empty()).then(|| args.to_string()),
        },
        Some("init") => SlashAction::Submit {
            prompt: build_init_prompt(&env.cwd, args),
        },
        Some("effort") => route_effort(args, env),
        Some("locale") => route_locale(args, env),
        Some("mcp") => route_mcp(args, env).await,
        Some("mode") => route_mode(args, env),
        Some("model") => route_model(args, env),
        Some("new") => route_new(args, env),
        Some("resume") => route_resume(&command, env),
        Some("skill") => route_skill(args, env),
        _ => return route_custom(&command, env).await,
    })
}

/// 工作区可用的自定义命令，保留名不算。
pub fn custom_commands(env: &SlashEnv) -> Vec<CustomCommand> {
    let options = env
        .commands
        .clone()
        .unwrap_or_else(|| ExtensionOptions::for_commands(&config::load_for_workspace(&env.cwd)));
    commands::discover_with(&env.cwd, &options)
        .commands
        .into_iter()
        .filter(|command| !is_reserved_name(&command.name))
        .collect()
}

/// `/` 面板的目录：内置在前，自定义在后（对齐原版 `listProtocolSlashCommands`）。
/// 其余内置命令照常可用，只是不进面板。`custom` 传 [`custom_commands`] 的结果。
pub fn app_commands(custom: &[CustomCommand]) -> Vec<AppSlashCommand> {
    let builtin = APP_VISIBLE_BUILTINS.iter().filter_map(|name| {
        let entry = HELP_ENTRIES.iter().find(|entry| entry.name == *name)?;
        Some(AppSlashCommand {
            description: entry.summary.to_string(),
            input_hint: entry.usage.to_string(),
            name: entry.name.to_string(),
            source: "builtin",
        })
    });
    let custom = custom
        .iter()
        .filter(|command| !command.disable_non_interactive)
        .map(|command| AppSlashCommand {
            description: command.description.clone(),
            input_hint: command_usage(command),
            name: command.name.clone(),
            source: "custom",
        });
    builtin.chain(custom).collect()
}

fn command_usage(command: &CustomCommand) -> String {
    match &command.argument_hint {
        Some(hint) => format!("/{} {hint}", command.name),
        None => format!("/{}", command.name),
    }
}

fn available_command_names(custom: &[CustomCommand]) -> String {
    HELP_ENTRIES
        .iter()
        .map(|entry| format!("/{}", entry.name))
        .chain(custom.iter().map(|command| format!("/{}", command.name)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// 按空白切参数，只把第一个转小写。
fn split_args(args: &str) -> Vec<String> {
    args.split_whitespace()
        .enumerate()
        .map(|(index, part)| {
            if index == 0 {
                part.to_lowercase()
            } else {
                part.to_string()
            }
        })
        .collect()
}

/// `/help [command]` 的文本。
pub fn format_help(args: &str, custom: &[CustomCommand]) -> String {
    let target = split_args(args)
        .first()
        .map(|target| target.trim_start_matches('/').to_lowercase())
        .filter(|target| !target.is_empty());
    if let Some(target) = target {
        if let Some(entry) = HELP_ENTRIES
            .iter()
            .find(|entry| entry.name == target || entry.aliases.contains(&target.as_str()))
        {
            return format_help_entry(entry);
        }
        if let Some(command) = custom.iter().find(|command| command.name == target) {
            return format_custom_help(command);
        }
        return format!(
            "Unknown slash command: /{target}. Available commands: {}.",
            available_command_names(custom)
        );
    }

    let mut lines = vec!["Slash commands:".to_string()];
    lines.extend(
        HELP_ENTRIES
            .iter()
            .map(|entry| format!("- {}: {}", entry.usage, entry.summary)),
    );
    if !custom.is_empty() {
        lines.push(String::new());
        lines.push("Custom commands:".to_string());
        lines.extend(
            custom
                .iter()
                .map(|command| format!("- {}: {}", command_usage(command), command.description)),
        );
    }
    lines.push(String::new());
    lines.push("Use /help <command> for details.".to_string());
    lines.join("\n")
}

fn format_help_entry(entry: &SlashHelpEntry) -> String {
    let mut lines = vec![entry.usage.to_string(), entry.summary.to_string()];
    if !entry.aliases.is_empty() {
        let aliases = entry
            .aliases
            .iter()
            .map(|alias| format!("/{alias}"))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Aliases: {aliases}"));
    }
    lines.extend(entry.details.iter().map(|line| line.to_string()));
    lines.join("\n")
}

fn format_custom_help(command: &CustomCommand) -> String {
    [
        command_usage(command),
        command.description.clone(),
        format!(
            "Source: {}/{}",
            command.scope.as_str(),
            command.source.as_str()
        ),
        format!("Path: {}", command.path.display()),
    ]
    .join("\n")
}

/// `/init` 交给模型的提示词。
pub fn build_init_prompt(working_directory: &Path, args: &str) -> String {
    let directory = working_directory.display();
    let additional = if args.is_empty() {
        String::new()
    } else {
        [
            "",
            "Additional user instructions supplied with /init:",
            "```text",
            args,
            "```",
        ]
        .join("\n")
    };
    [
        "You are running NoCode's built-in /init command.",
        "",
        "Your task is to create or update a concise workspace instruction file for future NoCode agents.",
        "",
        "Target:",
        &format!("- Workspace directory: {directory}"),
        &format!("- Instruction file: {}", working_directory.join("AGENTS.md").display()),
        &format!(
            "- Existing hidden instruction candidates: {} and {}",
            working_directory.join(".nocode").join("AGENTS.md").display(),
            working_directory.join(".agents").join("AGENTS.md").display()
        ),
        "- File name must be exactly AGENTS.md.",
        "- This command targets the current workspace only. Do not write ~/.nocode/AGENTS.md.",
        &additional,
        "",
        "Process:",
        "1. First check whether .nocode/AGENTS.md or .agents/AGENTS.md exists in the workspace. If either exists, tell the user they already have an instructions file, mention the path found, and stop without creating a new AGENTS.md.",
        "2. Inspect the repository before writing. Prefer Read, Glob, Grep, and safe Bash commands such as ls, find, git status, and package-manager script inspection.",
        "3. If AGENTS.md already exists, read it first and update it with Edit instead of replacing it wholesale.",
        "4. If AGENTS.md does not exist, create it at the workspace root.",
        "5. Keep the file practical and short enough for future agents to read quickly.",
        "6. Include only project-specific facts future NoCode agents would otherwise miss.",
        "7. Ask the user only if a repository-specific decision cannot be inferred and would materially change the file.",
        "",
        "Recommended AGENTS.md content:",
        "- Repository purpose and major directories.",
        "- Build, typecheck, lint, and focused test commands discovered from the repo.",
        "- Architecture boundaries and layer rules that matter for edits.",
        "- Coding conventions, import/path rules, logging rules, UI/design rules, and platform compatibility constraints if present.",
        "- Known gotchas for desktop app, web, remote, stdio, protocols, or agent runtime if this repo has them.",
        "- Any documentation files that agents should read before changing sensitive areas.",
        "",
        "After creating or editing AGENTS.md, summarize the main sections you wrote and mention the file path.",
    ]
    .join("\n")
}

/// `/skill name task` 改写成的提示词。
pub fn build_manual_skill_prompt(skill_name: &str, task: &str) -> String {
    let task = task.trim();
    let task_block = if task.is_empty() {
        "No additional user request was provided. Load the skill and respond according to its instructions.".to_string()
    } else {
        format!("User request:\n{task}")
    };
    [
        format!("Use the skill named `{skill_name}` for this turn."),
        format!("First call the `Skill` tool with name `{skill_name}` before doing the task."),
        "After the skill content is loaded, follow its instructions and continue.".to_string(),
        String::new(),
        task_block,
    ]
    .join("\n")
}

fn route_skill(args: &str, env: &SlashEnv) -> SlashAction {
    let args = args.trim();
    if args.is_empty() {
        let options = match &env.skills {
            Some(options) => Some(options.clone()),
            None => ExtensionOptions::for_skills(&config::load_for_workspace(&env.cwd)),
        };
        let skills = options
            .map(|options| skills::discover_with(&env.cwd, &options).skills)
            .unwrap_or_default();
        return reply(format_skill_list(&skills));
    }
    let (name, task) = match args.find(char::is_whitespace) {
        Some(end) => (&args[..end], args[end..].trim()),
        None => (args, ""),
    };
    SlashAction::Submit {
        prompt: build_manual_skill_prompt(name, task),
    }
}

/// `/skill` 的清单文本。
pub fn format_skill_list(skills: &[SkillEntry]) -> String {
    if skills.is_empty() {
        return "No skills found.".to_string();
    }
    let mut lines = vec![format!("Available skills ({})", skills.len())];
    for skill in skills {
        let alias = match &skill.qualified_name {
            Some(_) => format!("; alias {}", skill.name),
            None => String::new(),
        };
        lines.push(format!(
            "- {} ({}/{}{alias})",
            skill.qualified_name.as_deref().unwrap_or(&skill.name),
            skill.scope.as_str(),
            skill.source.as_str()
        ));
        lines.push(match &skill.when_to_use {
            Some(when) => format!("  {} {when}", skill.description),
            None => format!("  {}", skill.description),
        });
        lines.push(format!("  {}", skill.path.display()));
    }
    lines.push(String::new());
    lines.push("Use /skill <name> [task] to load one.".to_string());
    lines.join("\n")
}

fn route_effort(args: &str, env: &SlashEnv) -> SlashAction {
    let Some(levels) = &env.efforts else {
        return reply("Reasoning effort selection is not available in this client.");
    };
    if levels.is_empty() {
        return reply("Reasoning effort selection is not available for the current model.");
    }
    let requested = args.trim();
    if requested.is_empty() || requested.eq_ignore_ascii_case("list") {
        return reply(format_effort_list(env.effort.as_deref(), levels));
    }
    match levels
        .iter()
        .find(|level| level.to_lowercase() == requested.to_lowercase())
    {
        Some(level) => SlashAction::SetEffort {
            level: level.clone(),
        },
        None => reply(format_effort_error(
            &format!("Unsupported reasoning effort: {requested}"),
            levels,
        )),
    }
}

fn format_effort_list(current: Option<&str>, levels: &[String]) -> String {
    let mut lines = vec![
        format!(
            "Current reasoning effort: {}.",
            current.unwrap_or("not selected")
        ),
        "Available reasoning efforts:".to_string(),
    ];
    lines.extend(levels.iter().map(|level| {
        let marker = if Some(level.as_str()) == current {
            " (current)"
        } else {
            ""
        };
        format!("- {level}{marker}")
    }));
    lines.push(EFFORT_USAGE.to_string());
    lines.join("\n")
}

pub fn format_effort_error(message: &str, levels: &[String]) -> String {
    format!(
        "Unable to switch reasoning effort: {message}. Available efforts: {}.",
        levels.join(", ")
    )
}

fn available_modes() -> String {
    // 菜单不再推荐 edit，显式输入仍然接受
    SWITCHABLE_MODES
        .iter()
        .filter(|mode| **mode != "edit")
        .copied()
        .collect::<Vec<_>>()
        .join(", ")
}

fn route_mode(args: &str, env: &SlashEnv) -> SlashAction {
    let current = env.mode.as_deref().unwrap_or(DEFAULT_MODE);
    if args.is_empty() {
        return reply(format!(
            "Current mode: {current}. Available modes: {}.",
            available_modes()
        ));
    }
    let requested = args.to_lowercase();
    if !SWITCHABLE_MODES.contains(&requested.as_str()) {
        return reply(format!(
            "Unsupported mode: {args}. Available modes: {}.",
            available_modes()
        ));
    }
    if !env.can_set_mode {
        return reply("Mode switching is not available in this client.");
    }
    SlashAction::SetMode { mode: requested }
}

fn route_model(args: &str, env: &SlashEnv) -> SlashAction {
    let Some(options) = &env.models else {
        return reply("Model selection is not available in this client.");
    };
    if args.is_empty() || args == "list" {
        return reply(format_model_list(env.model.as_deref(), options));
    }
    match resolve_model_selection(args, options) {
        Ok((provider, model, effort)) => SlashAction::SetModel {
            provider,
            model,
            effort,
        },
        Err(message) => reply(format_model_error(&message)),
    }
}

/// 解析 `provider/model[$level]`。先按目录精确匹配，模型 id 里的 `/` 和 `$` 才不会被切开。
///
/// 原版的每个可选模型都有推理档位；这边自定义模型可能一档都没有，这时不要求档位。
fn resolve_model_selection(
    args: &str,
    options: &[SlashModelOption],
) -> Result<(String, String, Option<String>), String> {
    let exact = options
        .iter()
        .find(|option| format!("{}/{}", option.provider, option.model) == args);
    let (provider, model, requested_level) = match exact {
        Some(option) => (option.provider.clone(), option.model.clone(), None),
        None => parse_model_picker_value(args)?,
    };
    let option = options
        .iter()
        .find(|option| option.provider == provider && option.model == model)
        .ok_or_else(|| format!("Model is not available: {args}"))?;
    if let Some(reason) = &option.disabled_reason {
        return Err(reason.clone());
    }
    let level = requested_level.or_else(|| option.default_effort.clone());
    match level {
        Some(level) if option.efforts.contains(&level) => Ok((provider, model, Some(level))),
        None if option.efforts.is_empty() => Ok((provider, model, None)),
        _ => {
            let levels = if option.efforts.is_empty() {
                "none available".to_string()
            } else {
                option.efforts.join(", ")
            };
            Err(format!("Select a supported reasoning effort: {levels}"))
        }
    }
}

fn parse_model_picker_value(value: &str) -> Result<(String, String, Option<String>), String> {
    let normalized = value.trim();
    let Some((provider, raw_model)) = normalized.split_once('/').filter(|(p, _)| !p.is_empty())
    else {
        return Err(format!("模型选择缺少 Provider: {normalized}"));
    };
    match raw_model.find(MODEL_REASONING_SEPARATOR) {
        Some(index) if index > 0 && index < raw_model.len() - 1 => Ok((
            provider.to_string(),
            raw_model[..index].to_string(),
            Some(raw_model[index + 1..].to_string()),
        )),
        _ => Ok((provider.to_string(), raw_model.to_string(), None)),
    }
}

fn format_model_list(current: Option<&str>, options: &[SlashModelOption]) -> String {
    let current = format!(
        "Current model: {}.",
        current
            .filter(|model| !model.is_empty())
            .unwrap_or("not selected")
    );
    if options.is_empty() {
        return format!("{current}\nNo selectable models are configured.");
    }
    let mut lines = vec![current, "Available models:".to_string()];
    lines.extend(options.iter().map(|option| {
        let disabled = option
            .disabled_reason
            .as_ref()
            .map(|reason| format!(" — {reason}"))
            .unwrap_or_default();
        format!(
            "- {}/{} ({}; {}){disabled}",
            option.provider, option.model, option.label, option.provider_label
        )
    }));
    lines.push(
        "Use /model <provider/model> to select a model, then /effort <level> to change reasoning effort."
            .to_string(),
    );
    lines.join("\n")
}

pub fn format_model_error(message: &str) -> String {
    format!("Unable to switch model: {message}")
}

/// 注册表里的可选模型。档位取自模型目录，默认档取最高一档。
pub fn model_options(registry: &ProviderRegistry) -> Vec<SlashModelOption> {
    registry
        .list_models()
        .into_iter()
        .map(|(provider, model)| {
            let mut option = SlashModelOption {
                label: model.clone(),
                provider_label: provider.clone(),
                provider,
                model,
                ..Default::default()
            };
            match registry.resolve(Some(&option.provider), Some(&option.model)) {
                Ok(resolved) => {
                    let config = &resolved.model_config;
                    option.efforts = config.option_specs.reasoning_level.values.clone();
                    option.default_effort = config.default_reasoning_level().map(str::to_string);
                }
                Err(error) => option.disabled_reason = Some(error.to_string()),
            }
            option
        })
        .collect()
}

fn route_new(args: &str, env: &SlashEnv) -> SlashAction {
    if !args.is_empty() {
        return reply("Usage: /new");
    }
    if !env.can_start_session {
        return reply("Creating a new session is not available in this client.");
    }
    SlashAction::NewSession
}

fn route_resume(command: &SlashCommand, env: &SlashEnv) -> SlashAction {
    if !command.args.is_empty() {
        return SlashAction::ResumeSession {
            session_id: command.args.clone(),
        };
    }
    if command.raw_name == "resume" {
        if let Some(sessions) = &env.sessions {
            return SlashAction::PickSession {
                message: RESUME_PICKER_MESSAGE.to_string(),
                picker: build_session_picker(sessions),
            };
        }
    }
    // /continue，或没有选择器的前端：恢复当前目录最新的根会话
    let owned;
    let sessions = match &env.sessions {
        Some(sessions) => sessions,
        None => {
            owned = session_options(&env.cwd);
            &owned
        }
    };
    match latest_root_session(sessions, env.session_id.as_deref()) {
        Some(session_id) => SlashAction::ResumeSession { session_id },
        None => reply(no_resumable_session(&env.cwd)),
    }
}

fn latest_root_session(sessions: &[SlashSession], current: Option<&str>) -> Option<String> {
    sessions
        .iter()
        .find(|session| session.parent_id.is_none() && current != Some(session.id.as_str()))
        .map(|session| session.id.clone())
}

pub fn no_resumable_session(cwd: &Path) -> String {
    format!("No resumable session found for {}", cwd.display())
}

/// 建选择器。
pub fn build_session_picker(sessions: &[SlashSession]) -> SessionPicker {
    SessionPicker {
        empty_message: "No saved sessions found for this directory.".to_string(),
        help: "Type to filter, Up/Down choose, Enter resumes, Esc cancels".to_string(),
        items: sessions.iter().map(session_picker_item).collect(),
        placement: "composer".to_string(),
        prompt: "Choose a session to resume.".to_string(),
        title: "Resume Session".to_string(),
    }
}

fn session_picker_item(session: &SlashSession) -> SessionPickerItem {
    let fork = match &session.parent_id {
        Some(parent) => format!("fork of {}", short_id(parent)),
        None => "root".to_string(),
    };
    SessionPickerItem {
        command: format!("/resume {}", session.id),
        id: session.id.clone(),
        keywords: vec![
            session.directory.clone(),
            session.title.clone(),
            session.parent_id.clone().unwrap_or_default(),
        ],
        meta: format!("{} | {fork}", format_time(&session.updated_at)),
        primary: if session.title.is_empty() {
            session.id.clone()
        } else {
            session.title.clone()
        },
        secondary: format!("{} | {}", short_id(&session.id), session.directory),
    }
}

fn short_id(id: &str) -> String {
    if id.chars().count() <= 18 {
        id.to_string()
    } else {
        format!("{}...", id.chars().take(15).collect::<String>())
    }
}

/// ISO 时间转成 `2026-01-02 03:04`（UTC）；解析不了时原样返回。
fn format_time(value: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|time| {
            time.with_timezone(&chrono::Utc)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| value.to_string())
}

/// 当前目录可恢复的会话（新→旧）。
pub fn session_options(cwd: &Path) -> Vec<SlashSession> {
    sessions_in(Session::list_meta(), &session::sessions_dir(), cwd)
}

/// 只留这个目录的非空会话：会话建好就落盘 meta，一条消息都没有的恢复了也没用。
fn sessions_in(metas: Vec<SessionMeta>, dir: &Path, cwd: &Path) -> Vec<SlashSession> {
    let directory = cwd.to_string_lossy();
    metas
        .into_iter()
        .filter(|meta| meta.workspace.as_deref() == Some(directory.as_ref()))
        .filter_map(|meta| {
            let file = dir.join(format!("{}.jsonl", meta.id));
            if !has_records_after_meta(&file) {
                return None;
            }
            let updated_at = std::fs::metadata(&file)
                .and_then(|metadata| metadata.modified())
                .map(|time| chrono::DateTime::<chrono::Utc>::from(time).to_rfc3339())
                .unwrap_or_default();
            Some(SlashSession {
                id: meta.id,
                directory: directory.to_string(),
                updated_at,
                ..Default::default()
            })
        })
        .collect()
}

fn has_records_after_meta(file: &Path) -> bool {
    use std::io::BufRead;
    std::fs::File::open(file)
        .map(|file| {
            std::io::BufReader::new(file)
                .lines()
                .map_while(Result::ok)
                .filter(|line| !line.trim().is_empty())
                .nth(1)
                .is_some()
        })
        .unwrap_or(false)
}

fn configurable_locales() -> String {
    CONFIGURABLE_LOCALES
        .iter()
        .map(|locale| locale.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn route_locale(args: &str, env: &SlashEnv) -> SlashAction {
    let current = env.locale.as_deref().unwrap_or(DEFAULT_LOCALE.as_str());
    if args.is_empty() || args == "status" || args == "list" {
        return reply(format!(
            "Current locale: {current}.\nAvailable locales: {}.\nUse /locale <locale> to switch and persist the UI locale.",
            configurable_locales()
        ));
    }
    let Some(locale) = UiLocale::parse(args.trim()) else {
        return reply(format!(
            "Unsupported locale: {args}. Available locales: {}.",
            configurable_locales()
        ));
    };
    if !env.can_set_locale {
        return reply("Locale switching is not available in this client.");
    }
    SlashAction::SetLocale { locale }
}

/// 把 `ui.locale` 写进用户配置。
pub fn apply_locale(requested: UiLocale, config_path: &Path) -> Result<(), String> {
    update_ui_locale(config_path, requested)
}

async fn route_mcp(args: &str, env: &SlashEnv) -> SlashAction {
    let tokens = split_args(args);
    let action = tokens.first().map_or("list", String::as_str);
    let server = tokens.get(1);
    match (action, server) {
        ("list" | "status", _) => match &env.mcp {
            Some(mcp) => reply(format_mcp_list(&mcp.status())),
            None => reply("MCP is not available in this client."),
        },
        ("connect" | "disconnect", None) => reply(MCP_USAGE),
        ("connect", Some(server)) => {
            let Some(mcp) = &env.mcp else {
                return reply("MCP connection management is not available in this client.");
            };
            match mcp.connect_server(server).await {
                Ok(status) => SlashAction::McpChanged {
                    text: format!("MCP server {}.", format_mcp_line(server, &status)),
                },
                Err(message) => reply(format!("Unable to connect MCP server {server}: {message}")),
            }
        }
        ("disconnect", Some(server)) => {
            let Some(mcp) = &env.mcp else {
                return reply("MCP connection management is not available in this client.");
            };
            match mcp.disconnect_server(server).await {
                Some(status) => SlashAction::McpChanged {
                    text: format!("MCP server {}.", format_mcp_line(server, &status)),
                },
                None => reply(format!("MCP server is not connected: {server}")),
            }
        }
        _ => reply(MCP_USAGE),
    }
}

fn format_mcp_list(statuses: &McpStatusMap) -> String {
    if statuses.is_empty() {
        return "No MCP servers configured.".to_string();
    }
    let mut lines = vec!["MCP servers:".to_string()];
    lines.extend(
        statuses
            .iter()
            .map(|(name, status)| format!("- {}", format_mcp_line(name, status))),
    );
    lines.join("\n")
}

fn format_mcp_line(name: &str, status: &McpServerStatus) -> String {
    let tools = if status.tool_count == 1 {
        "1 tool".to_string()
    } else {
        format!("{} tools", status.tool_count)
    };
    let error = status
        .error
        .as_ref()
        .map(|error| format!(" ({error})"))
        .unwrap_or_default();
    let authorization = status
        .authorization
        .as_ref()
        .map(|pending| {
            format!(
                "\n  Open in your browser to authorize: {}",
                pending.authorization_url
            )
        })
        .unwrap_or_default();
    format!(
        "{name}: {} via {}; {tools}{error}{authorization}",
        status.status.as_str(),
        status.transport
    )
}

/// 自定义命令。保留名和不存在的名字都不算命令，与原版的展开入口同样放行给模型。
async fn route_custom(command: &SlashCommand, env: &SlashEnv) -> Option<SlashAction> {
    if is_reserved_name(&command.raw_name) {
        return None;
    }
    let custom = custom_commands(env);
    custom.iter().find(|item| item.name == command.raw_name)?;
    let context = ShellExpansionContext {
        working_directory: env.cwd.clone(),
        session_id: env.session_id.clone(),
        cancel: env.cancel.clone(),
    };
    let expanded = match commands::load_named(&custom, &command.raw_name, MAX_COMMAND_BYTES) {
        Ok(loaded) => commands::expand_with_shell(&loaded, &command.args, &context).await,
        Err(message) => Err(message),
    };
    Some(match expanded {
        Ok(prompt) => SlashAction::Submit { prompt },
        Err(message) => SlashAction::Failed { message },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::ExtensionSource;
    use crate::mcp::{McpConnectionState, McpManagerOptions};
    use nocode_providers::Message;

    /// 隔离真实用户目录的环境。
    fn env_in(dir: &Path) -> SlashEnv {
        let options = ExtensionOptions {
            home: Some(dir.join("home")),
            ..Default::default()
        };
        SlashEnv {
            cwd: dir.to_path_buf(),
            skills: Some(options.clone()),
            commands: Some(options),
            ..Default::default()
        }
    }

    fn write_command(dir: &Path, name: &str, text: &str) {
        let root = dir.join(".nocode/commands");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(format!("{name}.md")), text).unwrap();
    }

    fn model_option(provider: &str, model: &str, efforts: &[&str]) -> SlashModelOption {
        SlashModelOption {
            provider: provider.to_string(),
            model: model.to_string(),
            label: model.to_string(),
            provider_label: provider.to_string(),
            disabled_reason: None,
            default_effort: efforts.last().map(|level| level.to_string()),
            efforts: efforts.iter().map(|level| level.to_string()).collect(),
        }
    }

    async fn text(input: &str, env: &SlashEnv) -> String {
        match route(input, env).await {
            Some(SlashAction::Reply { text }) => text,
            other => panic!("expected a reply for {input}, got {other:?}"),
        }
    }

    #[test]
    fn parsing_folds_the_name_and_keeps_the_args() {
        let command = parse_slash_command("/Compact  keep the plan \n").unwrap();
        assert_eq!(command.raw_name, "compact");
        assert_eq!(command.name, Some("compact"));
        assert_eq!(command.args, "keep the plan");

        let alias = parse_slash_command("/CONTINUE").unwrap();
        assert_eq!(alias.raw_name, "continue");
        assert_eq!(alias.name, Some("resume"));

        let custom = parse_slash_command("/deploy\tprod").unwrap();
        assert_eq!(custom.name, None);
        assert_eq!(custom.args, "prod");

        let padded = parse_slash_command("  /help\n").unwrap();
        assert_eq!(
            padded.name,
            Some("help"),
            "首尾空白和原版的 trim 一样不算数"
        );
        assert_eq!(parse_slash_command("hello /help"), None);
        assert_eq!(parse_slash_command("/"), None, "没有名字不是命令");
        assert_eq!(parse_slash_command("/ help"), None);

        let hidden = parse_slash_command("/Compress keep it").unwrap();
        assert_eq!(hidden.raw_name, "compress");
        assert_eq!(hidden.name, Some("compact"));
        assert_eq!(hidden.args, "keep it");
    }

    #[test]
    fn reserved_names_cover_builtins_aliases_and_unported_commands() {
        for name in [
            "/Help", "variant", "language", "login", "goal", "plan", "compress",
        ] {
            assert!(is_reserved_name(name), "{name}");
        }
        assert!(!is_reserved_name("deploy"));
    }

    #[tokio::test]
    async fn with_attachments_only_prompt_commands_are_expanded() {
        let dir = tempfile::tempdir().unwrap();
        write_command(dir.path(), "deploy", "Ship $ARGUMENTS");
        let mut env = env_in(dir.path());
        assert_eq!(route("fix the bug", &env).await, None);

        env.has_attachments = true;
        assert_eq!(route("fix the bug", &env).await, None);
        assert_eq!(route("/help", &env).await, None, "连附件一起发给模型");
        assert_eq!(route("/compact", &env).await, None);
        assert!(matches!(
            route("/init", &env).await,
            Some(SlashAction::Submit { .. })
        ));
        let Some(SlashAction::Submit { prompt }) = route("/deploy prod", &env).await else {
            panic!("custom commands keep expanding");
        };
        assert!(prompt.contains("Ship prod"), "{prompt}");
    }

    #[tokio::test]
    async fn help_lists_builtins_then_custom_commands() {
        let dir = tempfile::tempdir().unwrap();
        write_command(
            dir.path(),
            "deploy",
            "---\ndescription: Ship it\nargument-hint: <env>\n---\nDeploy $1",
        );
        let help = text("/help", &env_in(dir.path())).await;
        assert!(
            help.starts_with("Slash commands:\n- /help [command]: Show this slash command help.\n")
        );
        assert!(help.contains("- /resume [sessionId]: Resume a saved session."));
        assert!(!help.contains("/login"), "未移植的命令不列出");
        assert!(help.ends_with(
            "\n\nCustom commands:\n- /deploy <env>: Ship it\n\nUse /help <command> for details."
        ));
    }

    #[tokio::test]
    async fn help_with_a_target_shows_details() {
        let dir = tempfile::tempdir().unwrap();
        write_command(dir.path(), "deploy", "---\ndescription: Ship it\n---\nbody");
        let env = env_in(dir.path());

        let effort = text("/help /Variant", &env).await;
        assert!(effort.starts_with(
            "/effort [list|<level>]\nShow or switch the current session reasoning effort.\nAliases: /variant\n"
        ));

        let custom = text("/help deploy", &env).await;
        assert!(custom.starts_with("/deploy\nShip it\nSource: project/nocode\nPath: "));

        let unknown = text("/help nope", &env).await;
        assert!(unknown
            .starts_with("Unknown slash command: /nope. Available commands: /help, /compact,"));
        assert!(unknown.ends_with(", /skill, /deploy."));
    }

    #[tokio::test]
    async fn unknown_names_go_to_the_model_as_plain_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_in(dir.path());
        assert_eq!(route("/Nope x", &env).await, None);
        assert_eq!(route("/usr/local/bin/foo fails, why?", &env).await, None);
        assert_eq!(route("/", &env).await, None);
    }

    #[tokio::test]
    async fn compress_compacts_but_stays_out_of_the_help() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_in(dir.path());
        assert_eq!(
            route("/compress keep the plan", &env).await,
            Some(SlashAction::Compact {
                instructions: Some("keep the plan".to_string())
            })
        );
        assert!(!text("/help", &env).await.contains("compress"));
    }

    #[tokio::test]
    async fn custom_commands_cannot_take_reserved_names() {
        let dir = tempfile::tempdir().unwrap();
        write_command(dir.path(), "goal", "---\ndescription: Mine\n---\nhijack");
        write_command(dir.path(), "model", "---\ndescription: Mine\n---\nhijack");
        let env = env_in(dir.path());

        assert_eq!(
            route("/goal ship", &env).await,
            None,
            "保留名不展开，原文发给模型"
        );
        assert!(!text("/help", &env).await.contains("Custom commands:"));
        assert_eq!(
            text("/model", &env).await,
            "Model selection is not available in this client."
        );
    }

    #[tokio::test]
    async fn custom_commands_expand_arguments_and_shell() {
        let dir = tempfile::tempdir().unwrap();
        write_command(
            dir.path(),
            "greet",
            "---\ndescription: Say hi\n---\nHello $1, today is !`echo sunny`.",
        );
        let action = route("/greet Ada", &env_in(dir.path())).await.unwrap();
        let SlashAction::Submit { prompt } = action else {
            panic!("expected a prompt");
        };
        assert_eq!(
            prompt,
            "Run custom command /greet.\nCommand source: project/nocode.\n\nHello Ada, today is sunny."
        );
    }

    #[tokio::test]
    async fn a_failing_shell_expansion_is_not_submitted() {
        let dir = tempfile::tempdir().unwrap();
        write_command(dir.path(), "broken", "---\ndescription: x\n---\n!`exit 3`");
        let action = route("/broken", &env_in(dir.path())).await.unwrap();
        assert!(matches!(action, SlashAction::Failed { .. }), "{action:?}");
    }

    #[tokio::test]
    async fn compact_forwards_optional_instructions() {
        let env = SlashEnv::default();
        assert_eq!(
            route("/compact", &env).await,
            Some(SlashAction::Compact { instructions: None })
        );
        assert_eq!(
            route("/compact  keep tests ", &env).await,
            Some(SlashAction::Compact {
                instructions: Some("keep tests".to_string())
            })
        );
    }

    #[tokio::test]
    async fn init_targets_the_workspace_and_carries_notes() {
        let env = SlashEnv {
            cwd: PathBuf::from("/w"),
            ..Default::default()
        };
        let Some(SlashAction::Submit { prompt }) = route("/init", &env).await else {
            panic!("expected a prompt");
        };
        assert!(prompt.starts_with("You are running NoCode's built-in /init command.\n"));
        assert!(prompt.contains("- Instruction file: /w/AGENTS.md\n"));
        assert!(prompt.contains(
            "- Existing hidden instruction candidates: /w/.nocode/AGENTS.md and /w/.agents/AGENTS.md\n"
        ));
        assert!(!prompt.contains("Additional user instructions"));
        assert!(prompt.contains("Do not write ~/.nocode/AGENTS.md.\n\n\nProcess:\n"));

        let Some(SlashAction::Submit { prompt }) = route("/init use pnpm", &env).await else {
            panic!("expected a prompt");
        };
        assert!(prompt.contains(
            "\n\nAdditional user instructions supplied with /init:\n```text\nuse pnpm\n```\n\nProcess:\n"
        ));
    }

    #[tokio::test]
    async fn skill_lists_or_rewrites_the_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_in(dir.path());
        assert_eq!(text("/skill", &env).await, "No skills found.");

        let root = dir.path().join(".nocode/skills/review");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("SKILL.md"),
            "---\nname: review\ndescription: Review code\nwhen_to_use: After edits\n---\nBody",
        )
        .unwrap();
        let list = text("/skill", &env).await;
        assert!(
            list.starts_with(
                "Available skills (1)\n- review (project/nocode)\n  Review code After edits\n  "
            ),
            "{list}"
        );
        assert!(list.ends_with("\n\nUse /skill <name> [task] to load one."));

        let Some(SlashAction::Submit { prompt }) = route("/skill Review the  diff", &env).await
        else {
            panic!("expected a prompt");
        };
        assert_eq!(
            prompt,
            "Use the skill named `Review` for this turn.\nFirst call the `Skill` tool with name `Review` before doing the task.\nAfter the skill content is loaded, follow its instructions and continue.\n\nUser request:\nthe  diff"
        );

        let Some(SlashAction::Submit { prompt }) = route("/skill review", &env).await else {
            panic!("expected a prompt");
        };
        assert!(prompt.ends_with(
            "\n\nNo additional user request was provided. Load the skill and respond according to its instructions."
        ));
    }

    #[test]
    fn qualified_skills_show_their_alias() {
        let skill = SkillEntry {
            name: "lint".to_string(),
            description: "Lint".to_string(),
            qualified_name: Some("other/lint".to_string()),
            source: ExtensionSource::Agents,
            path: PathBuf::from("/p/SKILL.md"),
            ..Default::default()
        };
        assert!(format_skill_list(&[skill])
            .contains("- other/lint (project/agents; alias lint)\n  Lint\n  /p/SKILL.md"));
    }

    #[tokio::test]
    async fn effort_lists_switches_and_refuses() {
        let mut env = SlashEnv::default();
        assert_eq!(
            text("/effort", &env).await,
            "Reasoning effort selection is not available in this client."
        );

        env.efforts = Some(Vec::new());
        assert_eq!(
            text("/variant high", &env).await,
            "Reasoning effort selection is not available for the current model."
        );

        env.efforts = Some(vec!["low".to_string(), "high".to_string()]);
        env.effort = Some("high".to_string());
        let list = "Current reasoning effort: high.\nAvailable reasoning efforts:\n- low\n- high (current)\nUse /effort <level>, /variant <level>, or /effort list.";
        assert_eq!(text("/effort", &env).await, list);
        assert_eq!(text("/effort LIST", &env).await, list);

        assert_eq!(
            route("/variant LOW", &env).await,
            Some(SlashAction::SetEffort {
                level: "low".to_string()
            })
        );
        assert_eq!(
            text("/effort max", &env).await,
            "Unable to switch reasoning effort: Unsupported reasoning effort: max. Available efforts: low, high."
        );
    }

    #[tokio::test]
    async fn mode_shows_validates_and_switches() {
        let mut env = SlashEnv::default();
        assert_eq!(
            text("/mode", &env).await,
            "Current mode: build. Available modes: plan, build, guarded, yolo."
        );
        assert_eq!(
            text("/mode Nope", &env).await,
            "Unsupported mode: Nope. Available modes: plan, build, guarded, yolo."
        );
        assert_eq!(
            text("/mode plan", &env).await,
            "Mode switching is not available in this client."
        );

        env.can_set_mode = true;
        assert_eq!(
            route("/mode EDIT", &env).await,
            Some(SlashAction::SetMode {
                mode: "edit".to_string()
            }),
            "edit 不在菜单里但仍可显式切换"
        );
    }

    #[tokio::test]
    async fn model_lists_available_options() {
        let mut env = SlashEnv::default();
        assert_eq!(
            text("/model", &env).await,
            "Model selection is not available in this client."
        );

        env.models = Some(Vec::new());
        assert_eq!(
            text("/model", &env).await,
            "Current model: not selected.\nNo selectable models are configured."
        );

        let mut disabled = model_option("zai", "glm", &[]);
        disabled.disabled_reason = Some("missing key".to_string());
        env.models = Some(vec![model_option("a", "m1", &["low"]), disabled]);
        env.model = Some("a/m1".to_string());
        assert_eq!(
            text("/model list", &env).await,
            "Current model: a/m1.\nAvailable models:\n- a/m1 (m1; a)\n- zai/glm (glm; zai) — missing key\nUse /model <provider/model> to select a model, then /effort <level> to change reasoning effort."
        );
    }

    #[tokio::test]
    async fn model_selection_uses_the_default_effort_or_an_explicit_one() {
        let env = SlashEnv {
            models: Some(vec![
                model_option("a", "m1", &["low", "high"]),
                model_option("a", "weird$id/x", &["low"]),
                model_option("custom", "plain", &[]),
            ]),
            ..Default::default()
        };
        let set = |provider: &str, model: &str, effort: Option<&str>| {
            Some(SlashAction::SetModel {
                provider: provider.to_string(),
                model: model.to_string(),
                effort: effort.map(str::to_string),
            })
        };
        assert_eq!(
            route("/model a/m1", &env).await,
            set("a", "m1", Some("high"))
        );
        assert_eq!(
            route("/model a/m1$low", &env).await,
            set("a", "m1", Some("low"))
        );
        assert_eq!(
            route("/model a/weird$id/x", &env).await,
            set("a", "weird$id/x", Some("low")),
            "精确匹配不切开 id 里的分隔符"
        );
        assert_eq!(
            route("/model custom/plain", &env).await,
            set("custom", "plain", None)
        );
    }

    #[tokio::test]
    async fn model_selection_failures_keep_the_original_text() {
        let mut disabled = model_option("a", "off", &["low"]);
        disabled.disabled_reason = Some("Needs a key".to_string());
        let env = SlashEnv {
            models: Some(vec![
                model_option("a", "m1", &["low", "high"]),
                model_option("custom", "plain", &[]),
                disabled,
            ]),
            ..Default::default()
        };
        assert_eq!(
            text("/model a/nope", &env).await,
            "Unable to switch model: Model is not available: a/nope"
        );
        assert_eq!(
            text("/model bare", &env).await,
            "Unable to switch model: 模型选择缺少 Provider: bare"
        );
        assert_eq!(
            text("/model a/off", &env).await,
            "Unable to switch model: Needs a key"
        );
        assert_eq!(
            text("/model a/m1$max", &env).await,
            "Unable to switch model: Select a supported reasoning effort: low, high"
        );
        assert_eq!(
            text("/model custom/plain$max", &env).await,
            "Unable to switch model: Select a supported reasoning effort: none available"
        );
    }

    #[tokio::test]
    async fn new_needs_a_capable_client_and_no_arguments() {
        let mut env = SlashEnv::default();
        assert_eq!(text("/new now", &env).await, "Usage: /new");
        assert_eq!(
            text("/clear", &env).await,
            "Creating a new session is not available in this client."
        );
        env.can_start_session = true;
        assert_eq!(route("/clear", &env).await, Some(SlashAction::NewSession));
    }

    fn session(id: &str, parent: Option<&str>) -> SlashSession {
        SlashSession {
            id: id.to_string(),
            title: String::new(),
            directory: "/w".to_string(),
            updated_at: "2026-01-02T03:04:05.000Z".to_string(),
            parent_id: parent.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn resume_without_arguments_opens_the_picker() {
        let env = SlashEnv {
            sessions: Some(vec![
                session("aaaaaaaaaaaaaaaaaaaaaaaaaa", None),
                session("short", Some("bbbbbbbbbbbbbbbbbbbbbbbbbb")),
            ]),
            ..Default::default()
        };
        let Some(SlashAction::PickSession { message, picker }) = route("/resume", &env).await
        else {
            panic!("expected a picker");
        };
        assert_eq!(message, "Select a session to resume.");
        assert_eq!(picker.title, "Resume Session");
        assert_eq!(picker.placement, "composer");
        assert_eq!(
            picker.items[0].command,
            "/resume aaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        assert_eq!(picker.items[0].meta, "2026-01-02 03:04 | root");
        assert_eq!(picker.items[0].secondary, "aaaaaaaaaaaaaaa... | /w");
        assert_eq!(picker.items[1].primary, "short");
        assert_eq!(
            picker.items[1].meta,
            "2026-01-02 03:04 | fork of bbbbbbbbbbbbbbb..."
        );
    }

    #[tokio::test]
    async fn continue_takes_the_latest_root_session_but_not_the_current_one() {
        let mut env = SlashEnv {
            cwd: PathBuf::from("/w"),
            session_id: Some("current".to_string()),
            sessions: Some(vec![
                session("current", None),
                session("fork", Some("root")),
                session("root", None),
            ]),
            ..Default::default()
        };
        assert_eq!(
            route("/continue", &env).await,
            Some(SlashAction::ResumeSession {
                session_id: "root".to_string()
            })
        );
        assert_eq!(
            route("/resume abc", &env).await,
            Some(SlashAction::ResumeSession {
                session_id: "abc".to_string()
            })
        );

        env.sessions = Some(vec![session("current", None)]);
        assert_eq!(
            text("/continue", &env).await,
            "No resumable session found for /w"
        );
    }

    #[test]
    fn session_listing_keeps_this_directory_and_drops_empty_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().to_path_buf();
        let mut used = Session::create_in(
            store.clone(),
            Some("/w".to_string()),
            "p".to_string(),
            "m".to_string(),
        );
        used.push(Message::user_text("hi"));
        let empty = Session::create_in(
            store.clone(),
            Some("/w".to_string()),
            "p".to_string(),
            "m".to_string(),
        );
        let meta = |id: &str, workspace: &str| SessionMeta {
            id: id.to_string(),
            workspace: Some(workspace.to_string()),
            created_at: None,
            title: None,
            title_source: None,
            parent_id: None,
            task_type: None,
            last_outcome: None,
        };
        let listed = sessions_in(
            vec![
                meta(&used.id, "/w"),
                meta(&empty.id, "/w"),
                meta(&used.id, "/other"),
                meta("missing", "/w"),
            ],
            &store,
            Path::new("/w"),
        );
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, used.id);
        assert_eq!(listed[0].directory, "/w");
        assert!(listed[0].updated_at.contains('T'));
    }

    #[tokio::test]
    async fn locale_shows_validates_and_needs_a_capable_client() {
        let mut env = SlashEnv::default();
        assert_eq!(
            text("/locale", &env).await,
            "Current locale: en-US.\nAvailable locales: auto, en-US, zh-CN.\nUse /locale <locale> to switch and persist the UI locale."
        );
        env.locale = Some("zh-CN".to_string());
        assert!(text("/language status", &env)
            .await
            .starts_with("Current locale: zh-CN.\n"));
        assert_eq!(
            text("/locale fr", &env).await,
            "Unsupported locale: fr. Available locales: auto, en-US, zh-CN."
        );
        assert_eq!(
            text("/locale zh-CN", &env).await,
            "Locale switching is not available in this client."
        );
        env.can_set_locale = true;
        assert_eq!(
            route("/language auto", &env).await,
            Some(SlashAction::SetLocale {
                locale: UiLocale::Auto
            })
        );
    }

    #[test]
    fn applying_a_locale_persists_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cli/config.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"keep":1}"#).unwrap();

        apply_locale(UiLocale::ZhCn, &path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["ui"]["locale"], "zh-CN");
        assert_eq!(saved["keep"], 1);
    }

    #[tokio::test]
    async fn mcp_reports_status_and_failures() {
        let mut env = SlashEnv::default();
        assert_eq!(
            text("/mcp", &env).await,
            "MCP is not available in this client."
        );
        assert_eq!(
            text("/mcp connect a", &env).await,
            "MCP connection management is not available in this client."
        );

        env.mcp = Some(McpManager::new(McpManagerOptions::default()));
        assert_eq!(
            text("/mcp status", &env).await,
            "No MCP servers configured."
        );
        assert_eq!(text("/mcp connect", &env).await, MCP_USAGE);
        assert_eq!(text("/mcp reboot a", &env).await, MCP_USAGE);
        assert_eq!(
            text("/mcp connect a", &env).await,
            "Unable to connect MCP server a: MCP server is not configured: a"
        );
        assert_eq!(
            text("/mcp DISCONNECT a", &env).await,
            "MCP server is not connected: a"
        );
    }

    #[test]
    fn mcp_status_lines_match_the_original() {
        let mut one = McpServerStatus::new(McpConnectionState::Connected, "stdio");
        one.tool_count = 1;
        let mut failed = McpServerStatus::new(McpConnectionState::Failed, "http");
        failed.error = Some("refused".to_string());
        let statuses: McpStatusMap = [("b".to_string(), failed), ("a".to_string(), one)]
            .into_iter()
            .collect();
        assert_eq!(
            format_mcp_list(&statuses),
            "MCP servers:\n- a: connected via stdio; 1 tool\n- b: failed via http; 0 tools (refused)"
        );
    }

    #[test]
    fn mcp_status_shows_the_pending_authorization_url() {
        let mut pending = McpServerStatus::new(McpConnectionState::Connecting, "http");
        pending.authorization = Some(crate::mcp::connection::McpAuthorizationStatus {
            kind: "oauth_authorization_code".to_string(),
            authorization_url: "https://as.example/authorize?x=1".to_string(),
            started_at: String::new(),
        });
        assert_eq!(
            format_mcp_line("linear", &pending),
            "linear: connecting via http; 0 tools\n  Open in your browser to authorize: https://as.example/authorize?x=1"
        );
    }

    #[test]
    fn the_app_panel_lists_its_builtins_then_interactive_custom_commands() {
        let custom = |name: &str, hidden: bool| CustomCommand {
            name: name.to_string(),
            description: "Ship".to_string(),
            argument_hint: Some("<env>".to_string()),
            disable_non_interactive: hidden,
            ..Default::default()
        };
        let list = app_commands(&[custom("deploy", false), custom("internal", true)]);
        let names: Vec<&str> = list.iter().map(|command| command.name.as_str()).collect();
        assert_eq!(
            names,
            ["compact", "init", "deploy"],
            "goal/workflow 未移植，自动跳过"
        );
        assert_eq!(
            serde_json::to_value(&list[2]).unwrap(),
            serde_json::json!({
                "description": "Ship",
                "inputHint": "/deploy <env>",
                "name": "deploy",
                "source": "custom",
            })
        );
        assert_eq!(list[0].source, "builtin");
        assert_eq!(list[0].input_hint, "/compact [instructions]");
        assert_eq!(
            list[0].description,
            "Compact the current conversation with optional instructions."
        );
    }

    #[tokio::test]
    async fn a_custom_command_hidden_from_the_panel_still_expands_when_typed() {
        let dir = tempfile::tempdir().unwrap();
        write_command(
            dir.path(),
            "deploy",
            "---\ndisable-noninteractive: true\n---\nShip it",
        );
        let env = env_in(dir.path());
        let panel = app_commands(&custom_commands(&env));
        assert!(panel.iter().all(|command| command.name != "deploy"));
        assert!(matches!(
            route("/deploy", &env).await,
            Some(SlashAction::Submit { .. })
        ));
    }

    #[tokio::test]
    async fn with_session_turns_on_what_a_running_session_can_do() {
        let dir = tempfile::tempdir().unwrap();
        let manager = McpManager::new(McpManagerOptions::default());
        let bare = env_in(dir.path());
        assert_eq!(
            text("/new", &bare).await,
            "Creating a new session is not available in this client."
        );

        let env = bare.with_session(Some("s1"), "plan", Some("high".to_string()), manager);
        assert_eq!(env.session_id.as_deref(), Some("s1"));
        assert_eq!(route("/new", &env).await, Some(SlashAction::NewSession));
        assert_eq!(
            route("/mode build", &env).await,
            Some(SlashAction::SetMode {
                mode: "build".to_string()
            })
        );
        assert_eq!(
            route("/locale zh-CN", &env).await,
            Some(SlashAction::SetLocale {
                locale: UiLocale::ZhCn
            })
        );
        assert!(text("/mode", &env).await.contains("plan"));
        assert_eq!(
            text("/mcp", &env).await,
            "No MCP servers configured.",
            "manager 接上了"
        );
    }

    #[test]
    fn actions_serialize_for_the_web_client() {
        let json = |action: SlashAction| serde_json::to_value(action).unwrap();
        assert_eq!(
            json(SlashAction::NewSession),
            serde_json::json!({"kind": "newSession"})
        );
        assert_eq!(
            json(SlashAction::ResumeSession {
                session_id: "s1".to_string()
            }),
            serde_json::json!({"kind": "resumeSession", "sessionId": "s1"})
        );
        assert_eq!(
            json(SlashAction::SetModel {
                provider: "zai".to_string(),
                model: "glm".to_string(),
                effort: None,
            }),
            serde_json::json!({"kind": "setModel", "provider": "zai", "model": "glm", "effort": null})
        );
        assert_eq!(
            json(SlashAction::SetLocale {
                locale: UiLocale::EnUs
            }),
            serde_json::json!({"kind": "setLocale", "locale": "en-US"})
        );
    }
}
