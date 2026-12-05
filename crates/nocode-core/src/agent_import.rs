//! 从外部 Agent 导入技能和 MCP 服务器（原版 `settingsSyncService` 的 skills / mcpServers 两类）。
//!
//! 来源是各家 Agent 在家目录下的全局目录，和当前工作区里的对应目录。
//! （`~/.nocode`，只有全局：工作区里的 `.nocode` 本来就是这边在用的目录）。技能导入到
//! `<data>/skills` 或 `<ws>/.nocode/skills`，默认建软链，也可整目录复制；MCP 写进
//! `<data>/cli/config.json` 或 `<ws>/.nocode/config.json` 的 `mcp.servers`。只补缺的：
//! 目标目录已存在、或目标里已有同名（不分大小写）的就跳过，从不覆盖。

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::upsert_mcp_server_in_file;
use crate::frontmatter;
use crate::skill_settings::{name_key, skill_files};

/// 两次导入不交错（同一批里的重名判断要看到前一项的结果）。
static IMPORT_LOCK: Mutex<()> = Mutex::new(());

/// 导入的类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImportCategory {
    #[serde(rename = "skills")]
    Skills,
    #[serde(rename = "mcpServers")]
    McpServers,
}

impl ImportCategory {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "skills" => Some(Self::Skills),
            "mcpServers" => Some(Self::McpServers),
            _ => None,
        }
    }
}

/// 来源或目标的范围：全局（家目录 / 用户级）或项目（工作区）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportScope {
    Global,
    Project,
}

/// 技能的导入方式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportMode {
    /// 建一个指向来源目录的软链，跟随来源后续的改动。
    #[default]
    Symlink,
    /// 整目录复制，之后与来源无关。
    Copy,
}

/// 不导入的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SkipReason {
    /// 目标位置已有同名目录（技能）。
    TargetExists,
    /// 目标里已有同名的技能或 server（不分大小写）。
    SameNameExists,
}

/// 来源所在的家目录和两级导入目标。
#[derive(Debug, Clone)]
pub struct ImportPaths {
    pub home: PathBuf,
    /// 用户级技能目录（`<data>/skills`）。
    pub user_skill_root: PathBuf,
    /// 用户级配置（`<data>/cli/config.json`）。
    pub user_config: PathBuf,
}

impl ImportPaths {
    pub fn current() -> Self {
        Self {
            home: dirs::home_dir().unwrap_or_default(),
            user_skill_root: nocode_providers::config::data_dir().join("skills"),
            user_config: nocode_providers::config::json_config_path(),
        }
    }

    /// 导入目标：技能是目录，MCP 是配置文件。项目级要有工作区。
    fn target(
        &self,
        category: ImportCategory,
        scope: ImportScope,
        workspace: Option<&Path>,
    ) -> Option<PathBuf> {
        match (category, scope) {
            (ImportCategory::Skills, ImportScope::Global) => Some(self.user_skill_root.clone()),
            (ImportCategory::McpServers, ImportScope::Global) => Some(self.user_config.clone()),
            (ImportCategory::Skills, ImportScope::Project) => {
                workspace.map(|root| root.join(".nocode").join("skills"))
            }
            (ImportCategory::McpServers, ImportScope::Project) => {
                workspace.map(|root| root.join(".nocode").join("config.json"))
            }
        }
    }
}

/// 一家 Agent 的技能目录（相对家目录 / 工作区；空表示没有这一级）。
struct SkillSource {
    agent: &'static str,
    global: &'static [&'static str],
    project: &'static [&'static str],
}

/// `SUPPORTED_SKILL_AGENT_SOURCES`。
#[rustfmt::skip]
const SKILL_SOURCES: [SkillSource; 16] = [
    SkillSource { agent: "claudeCode", global: &[".claude", "skills"], project: &[".claude", "skills"] },
    SkillSource { agent: "codexCli", global: &[".codex", "skills"], project: &[".codex", "skills"] },
    SkillSource { agent: "openCode", global: &[".config", "opencode", "skills"], project: &[".opencode", "skills"] },
    SkillSource { agent: "openClaw", global: &[".openclaw", "skills"], project: &["skills"] },
    SkillSource { agent: "augment", global: &[".augment", "skills"], project: &[".augment", "skills"] },
    SkillSource { agent: "continue", global: &[".continue", "skills"], project: &[".continue", "skills"] },
    SkillSource { agent: "goose", global: &[".config", "goose", "skills"], project: &[".goose", "skills"] },
    SkillSource { agent: "qwenCode", global: &[".qwen", "skills"], project: &[".qwen", "skills"] },
    SkillSource { agent: "qode", global: &[".qoder", "skills"], project: &[".qoder", "skills"] },
    SkillSource { agent: "qodeCn", global: &[".qoder-cn", "skills"], project: &[".qoder", "skills"] },
    SkillSource { agent: "windsurf", global: &[".codeium", "windsurf", "skills"], project: &[".windsurf", "skills"] },
    SkillSource { agent: "trae", global: &[".trae", "skills"], project: &[".trae", "skills"] },
    SkillSource { agent: "traeCn", global: &[".trae-cn", "skills"], project: &[".trae", "skills"] },
    SkillSource { agent: "kiroCli", global: &[".kiro", "skills"], project: &[".kiro", "skills"] },
    SkillSource { agent: "roo", global: &[".roo", "skills"], project: &[".roo", "skills"] },
    SkillSource { agent: "codeBuddy", global: &[".codebuddy", "skills"], project: &[".codebuddy", "skills"] },
];

/// MCP 配置文件的写法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpFormat {
    /// 顶层 `mcpServers`（Claude Code 等多数家）。
    McpServers,
    /// OpenCode 的 `mcp`：命令写成数组，type 用 local / remote。
    OpenCode,
    /// Codex 的 TOML `mcp_servers`。
    CodexToml,
}

/// 一家 Agent 的 MCP 配置文件（相对家目录 / 工作区）。
struct McpSource {
    agent: &'static str,
    global: &'static [&'static [&'static str]],
    project: &'static [&'static [&'static str]],
    format: McpFormat,
}

/// `SUPPORTED_MCP_AGENT_SOURCES`。
#[rustfmt::skip]
const MCP_SOURCES: [McpSource; 12] = [
    McpSource {
        agent: "claudeCode",
        global: &[&[".claude", "settings.json"]],
        project: &[&[".claude", "settings.json"], &[".mcp.json"]],
        format: McpFormat::McpServers,
    },
    McpSource { agent: "codexCli", global: &[&[".codex", "config.toml"]], project: &[&[".codex", "config.toml"]], format: McpFormat::CodexToml },
    McpSource {
        agent: "openCode",
        global: &[&[".config", "opencode", "opencode.json"]],
        project: &[&[".opencode", "opencode.json"]],
        format: McpFormat::OpenCode,
    },
    McpSource { agent: "openClaw", global: &[&[".openclaw", "settings.json"]], project: &[&["settings.json"]], format: McpFormat::McpServers },
    McpSource { agent: "qwenCode", global: &[&[".qwen", "settings.json"]], project: &[&[".qwen", "settings.json"]], format: McpFormat::McpServers },
    McpSource { agent: "qode", global: &[&[".qoder", "settings.json"]], project: &[&[".qoder", "settings.json"]], format: McpFormat::McpServers },
    McpSource { agent: "qodeCn", global: &[&[".qoder-cn", "settings.json"]], project: &[&[".qoder", "settings.json"]], format: McpFormat::McpServers },
    McpSource { agent: "trae", global: &[&[".trae", "settings.json"]], project: &[&[".trae", "settings.json"]], format: McpFormat::McpServers },
    McpSource { agent: "kiroCli", global: &[&[".kiro", "settings.json"]], project: &[&[".kiro", "settings.json"]], format: McpFormat::McpServers },
    McpSource { agent: "roo", global: &[&[".roo", "settings.json"]], project: &[&[".roo", "settings.json"]], format: McpFormat::McpServers },
    McpSource { agent: "codeBuddy", global: &[&[".codebuddy", "settings.json"]], project: &[&[".codebuddy", "settings.json"]], format: McpFormat::McpServers },
    McpSource { agent: "agents", global: &[&[".agents", "mcp.json"]], project: &[&[".agents", "mcp.json"]], format: McpFormat::McpServers },
];

/// 扫描结果：发现了东西的 Agent，顺序同来源表。
#[derive(Debug, Serialize)]
pub struct Discovery {
    pub agents: Vec<AgentSummary>,
}

#[derive(Debug, Serialize)]
pub struct AgentSummary {
    pub agent: &'static str,
    pub discovered: bool,
    pub categories: Vec<CategorySummary>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CategorySummary {
    pub category: ImportCategory,
    pub discovered_count: usize,
    pub importable_count: usize,
    pub skipped_count: usize,
    pub source_paths: Vec<String>,
    pub source_roots: Vec<SourceRootSummary>,
    /// 首启引导里默认勾选（技能有可导入的才勾，MCP 从不默认勾）。
    pub selected_by_default: bool,
}

/// 一个来源目录（技能）或配置文件（MCP）。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceRootSummary {
    pub scope: ImportScope,
    pub path: String,
    pub discovered_count: usize,
    pub importable_count: usize,
    pub skipped_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<ItemSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<ItemSummary>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemSummary {
    pub name: String,
    /// 技能是来源目录，MCP 是 `<文件>#<名字>`；导入时按它挑选。
    pub path: String,
    pub importable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<SkipReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// 导入一家 Agent 的一部分条目（同一 Agent、类别和来源范围）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSelection {
    pub category: ImportCategory,
    pub agent: String,
    #[serde(default)]
    pub source_scope: Option<ImportScope>,
    /// 缺省导入到来源的同级。
    #[serde(default)]
    pub target_scope: Option<ImportScope>,
    #[serde(default)]
    pub import_mode: ImportMode,
    /// 缺省导入这个来源下全部。
    #[serde(default)]
    pub skill_paths: Option<Vec<String>>,
    #[serde(default)]
    pub mcp_server_paths: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub success_count: usize,
    pub skipped_count: usize,
    pub failed_count: usize,
    pub task_results: Vec<TaskResult>,
}

impl ImportResult {
    /// 这次有没有写进 MCP 配置（写了要让运行时重读）。
    pub fn imported_mcp(&self) -> bool {
        self.task_results
            .iter()
            .any(|task| task.category == ImportCategory::McpServers && task.imported_count > 0)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskResult {
    pub agent: String,
    pub category: ImportCategory,
    pub status: TaskStatus,
    pub imported_count: usize,
    pub skipped_count: usize,
    pub failed_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_results: Option<Vec<ItemResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_server_results: Option<Vec<ItemResult>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Success,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemStatus {
    Imported,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemResult {
    pub name: String,
    pub path: String,
    pub source_scope: ImportScope,
    pub status: ItemStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<SkipReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// 扫一类可导入的条目，并标出哪些会被跳过。
pub fn detect(
    category: ImportCategory,
    workspace: Option<&Path>,
    paths: &ImportPaths,
) -> Discovery {
    let mut existing = Existing::default();
    let rows: Vec<(Candidate, Option<SkipReason>)> = candidates(category, workspace, paths)
        .into_iter()
        .map(|candidate| {
            let reason = match paths.target(category, candidate.scope, workspace) {
                Some(target) => skip_reason(&candidate, &target, &mut existing),
                None => Some(SkipReason::TargetExists),
            };
            (candidate, reason)
        })
        .collect();
    let agents = agent_order(category)
        .filter_map(|agent| {
            let mine: Vec<&(Candidate, Option<SkipReason>)> = rows
                .iter()
                .filter(|(candidate, _)| candidate.agent == agent)
                .collect();
            (!mine.is_empty()).then(|| summarize(agent, category, &mine))
        })
        .collect();
    Discovery { agents }
}

/// 按选择导入，逐项返回结果。
pub fn import(
    workspace: Option<&Path>,
    paths: &ImportPaths,
    selections: &[ImportSelection],
) -> ImportResult {
    let _guard = IMPORT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut existing = Existing::default();
    let task_results: Vec<TaskResult> = selections
        .iter()
        .map(|selection| import_selection(workspace, paths, selection, &mut existing))
        .collect();
    ImportResult {
        success_count: task_results.iter().map(|task| task.imported_count).sum(),
        skipped_count: task_results.iter().map(|task| task.skipped_count).sum(),
        failed_count: task_results.iter().map(|task| task.failed_count).sum(),
        task_results,
    }
}

/// 一个可导入的条目。
struct Candidate {
    agent: &'static str,
    name: String,
    /// 判重用：去空白转小写的名字。
    key: String,
    version: Option<String>,
    scope: ImportScope,
    /// 来源目录（技能）或配置文件（MCP）。
    root: PathBuf,
    /// 见 [`ItemSummary::path`]。
    path: String,
    payload: Payload,
}

enum Payload {
    /// 技能目录。
    Skill(PathBuf),
    /// 去掉超时字段、换成 NoCode 写法的 server 声明。
    Mcp(Value),
}

/// 目标里已有的名字，按目标目录 / 文件缓存；导入一项就补进去，同一批里重名的后者跳过。
#[derive(Default)]
struct Existing {
    skills: HashMap<PathBuf, HashSet<String>>,
    mcp: HashMap<PathBuf, HashSet<String>>,
}

impl Existing {
    fn names(&mut self, category: ImportCategory, target: &Path) -> &mut HashSet<String> {
        match category {
            ImportCategory::Skills => self
                .skills
                .entry(target.to_path_buf())
                .or_insert_with(|| existing_skill_names(target)),
            ImportCategory::McpServers => self
                .mcp
                .entry(target.to_path_buf())
                .or_insert_with(|| existing_mcp_names(target)),
        }
    }
}

fn agent_order(category: ImportCategory) -> impl Iterator<Item = &'static str> {
    let agents: Vec<&'static str> = match category {
        ImportCategory::Skills => SKILL_SOURCES.iter().map(|source| source.agent).collect(),
        ImportCategory::McpServers => MCP_SOURCES.iter().map(|source| source.agent).collect(),
    };
    agents.into_iter()
}

fn candidates(
    category: ImportCategory,
    workspace: Option<&Path>,
    paths: &ImportPaths,
) -> Vec<Candidate> {
    match category {
        ImportCategory::Skills => skill_candidates(workspace, paths),
        ImportCategory::McpServers => mcp_candidates(workspace, paths),
    }
}

fn join(base: &Path, parts: &[&str]) -> PathBuf {
    parts
        .iter()
        .fold(base.to_path_buf(), |path, part| path.join(part))
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// 两个路径指向同一处（来源就是导入目标时，比如数据目录指到了 `~/.nocode`）。
fn same_path(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// 先全部全局目录，再全部项目目录；同一个 `SKILL.md` 只算第一家（Qoder / Qoder CN 的项目目录相同）。
fn skill_candidates(workspace: Option<&Path>, paths: &ImportPaths) -> Vec<Candidate> {
    let mut roots: Vec<(&'static str, ImportScope, PathBuf)> = SKILL_SOURCES
        .iter()
        .map(|source| {
            (
                source.agent,
                ImportScope::Global,
                join(&paths.home, source.global),
            )
        })
        .collect();
    if let Some(workspace) = workspace {
        roots.extend(
            SKILL_SOURCES
                .iter()
                .filter(|source| !source.project.is_empty())
                .map(|source| {
                    (
                        source.agent,
                        ImportScope::Project,
                        join(workspace, source.project),
                    )
                }),
        );
    }
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for (agent, scope, root) in roots {
        if std::fs::read_dir(&root).is_err() {
            continue;
        }
        let Some(target) = paths.target(ImportCategory::Skills, scope, workspace) else {
            continue;
        };
        if same_path(&root, &target) {
            continue;
        }
        for file in skill_files(&root) {
            if !seen.insert(file.clone()) {
                continue;
            }
            let Some(directory) = file.parent() else {
                continue;
            };
            let (name, version) = skill_metadata(&file);
            found.push(Candidate {
                agent,
                key: name.trim().to_lowercase(),
                name,
                version,
                scope,
                root: root.clone(),
                path: display(directory),
                payload: Payload::Skill(directory.to_path_buf()),
            });
        }
    }
    found
}

/// 技能名和版本（`readSkillMetadataFromMarkdown`）：frontmatter 的 name / version，name 缺了用目录名。
fn skill_metadata(file: &Path) -> (String, Option<String>) {
    let folder = file
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Ok(bytes) = std::fs::read(file) else {
        return (folder, None);
    };
    let text = String::from_utf8_lossy(&bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let Some(fence) = frontmatter::extract(&text) else {
        return (folder, None);
    };
    let flat = frontmatter::parse_flat(&fence, true);
    let field = |key: &str| {
        flat.scalar(key)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    (field("name").unwrap_or(folder), field("version"))
}

fn existing_skill_names(root: &Path) -> HashSet<String> {
    if std::fs::read_dir(root).is_err() {
        return HashSet::new();
    }
    skill_files(root)
        .iter()
        .map(|file| name_key(file))
        .collect()
}

/// 先全部全局文件，再全部项目文件；同一家同一文件里的同名只算一次。
fn mcp_candidates(workspace: Option<&Path>, paths: &ImportPaths) -> Vec<Candidate> {
    let mut files: Vec<(&'static str, ImportScope, PathBuf, McpFormat)> = MCP_SOURCES
        .iter()
        .flat_map(|source| {
            source.global.iter().map(move |file| {
                (
                    source.agent,
                    ImportScope::Global,
                    join(&paths.home, file),
                    source.format,
                )
            })
        })
        .collect();
    if let Some(workspace) = workspace {
        files.extend(MCP_SOURCES.iter().flat_map(|source| {
            source.project.iter().map(move |file| {
                (
                    source.agent,
                    ImportScope::Project,
                    join(workspace, file),
                    source.format,
                )
            })
        }));
    }
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for (agent, scope, file, format) in files {
        if std::fs::symlink_metadata(&file).is_err() {
            continue;
        }
        if paths
            .target(ImportCategory::McpServers, scope, workspace)
            .is_some_and(|target| same_path(&file, &target))
        {
            continue;
        }
        for (name, config) in read_mcp_servers(&file, format) {
            let path = format!("{}#{name}", display(&file));
            if !seen.insert(format!("{agent}:{path}")) {
                continue;
            }
            found.push(Candidate {
                agent,
                key: name.trim().to_lowercase(),
                name,
                version: None,
                scope,
                root: file.clone(),
                path,
                payload: Payload::Mcp(config),
            });
        }
    }
    found
}

/// 读一个来源文件里的 server（读不了、格式不对都当没有）。名字为空或声明不是对象的跳过；
/// 外部的 `timeout` / `startup_timeout_sec` 去掉（`stripExternalMcpTimeoutFields`）。
fn read_mcp_servers(file: &Path, format: McpFormat) -> Vec<(String, Value)> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    let parsed = match format {
        McpFormat::CodexToml => toml::from_str::<toml::Value>(&text)
            .ok()
            .and_then(|value| serde_json::to_value(value).ok()),
        _ => serde_json::from_str::<Value>(&text).ok(),
    };
    let Some(Value::Object(root)) = parsed else {
        return Vec::new();
    };
    let servers = match format {
        McpFormat::McpServers => root.get("mcpServers"),
        McpFormat::OpenCode => root.get("mcp"),
        McpFormat::CodexToml => root.get("mcp_servers").or_else(|| root.get("mcpServers")),
    };
    let Some(Value::Object(servers)) = servers else {
        return Vec::new();
    };
    servers
        .iter()
        .filter_map(|(name, config)| {
            let Value::Object(config) = config else {
                return None;
            };
            if name.trim().is_empty() {
                return None;
            }
            let mut config = if format == McpFormat::OpenCode {
                normalize_open_code(config.clone())
            } else {
                config.clone()
            };
            config.shift_remove("timeout");
            config.shift_remove("startup_timeout_sec");
            Some((name.clone(), Value::Object(config)))
        })
        .collect()
}

/// OpenCode 的写法换成 NoCode 的（`normalizeOpenCodeMcpConfig`）：数组命令拆成 command + args，
/// type 的 local / remote 换成 stdio / http。
fn normalize_open_code(mut config: Map<String, Value>) -> Map<String, Value> {
    let parts: Option<Vec<String>> = config
        .get("command")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        });
    if let Some((command, args)) = parts
        .as_deref()
        .and_then(<[String]>::split_first)
        .filter(|(command, _)| !command.is_empty())
    {
        let kind = config
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string);
        config.shift_remove("command");
        config.shift_remove("type");
        config.insert("command".to_string(), Value::String(command.clone()));
        config.insert(
            "args".to_string(),
            Value::Array(args.iter().cloned().map(Value::String).collect()),
        );
        match kind.as_deref() {
            Some("local") => {
                config.insert("type".to_string(), Value::String("stdio".to_string()));
            }
            Some("remote") => {
                config.insert("type".to_string(), Value::String("http".to_string()));
            }
            _ => {}
        }
        return config;
    }
    let command = config
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .map(str::to_string);
    if let Some(command) = command {
        if config.get("type").and_then(Value::as_str) == Some("local") {
            config.insert("type".to_string(), Value::String("stdio".to_string()));
            config.insert("command".to_string(), Value::String(command));
        }
    }
    config
}

/// 目标配置里已有的 server 名（`mcp.servers`，读不了当空）。
fn existing_mcp_names(file: &Path) -> HashSet<String> {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|root| {
            let servers = root.get("mcp")?.get("servers")?.as_object()?;
            Some(
                servers
                    .keys()
                    .map(|name| name.trim().to_lowercase())
                    .collect(),
            )
        })
        .unwrap_or_default()
}

/// `target` 是目标技能目录或配置文件。
fn skip_reason(
    candidate: &Candidate,
    target: &Path,
    existing: &mut Existing,
) -> Option<SkipReason> {
    match &candidate.payload {
        Payload::Skill(directory) => {
            let Some(folder) = directory.file_name() else {
                return Some(SkipReason::TargetExists);
            };
            if std::fs::read_dir(target.join(folder)).is_ok() {
                return Some(SkipReason::TargetExists);
            }
            existing
                .names(ImportCategory::Skills, target)
                .contains(&candidate.key)
                .then_some(SkipReason::SameNameExists)
        }
        Payload::Mcp(_) => existing
            .names(ImportCategory::McpServers, target)
            .contains(&candidate.key)
            .then_some(SkipReason::SameNameExists),
    }
}

/// 名字的排序（近似 `localeCompare`：先不分大小写，再原样）。
fn locale_cmp(left: &str, right: &str) -> Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| left.cmp(right))
}

fn summarize(
    agent: &'static str,
    category: ImportCategory,
    rows: &[&(Candidate, Option<SkipReason>)],
) -> AgentSummary {
    let mut roots: Vec<(ImportScope, &Path, Vec<ItemSummary>)> = Vec::new();
    for (candidate, reason) in rows.iter().copied() {
        let item = ItemSummary {
            name: candidate.name.clone(),
            path: candidate.path.clone(),
            importable: reason.is_none(),
            skip_reason: *reason,
            version: candidate.version.clone(),
        };
        match roots
            .iter_mut()
            .find(|(scope, root, _)| *scope == candidate.scope && *root == candidate.root)
        {
            Some((_, _, items)) => items.push(item),
            None => roots.push((candidate.scope, candidate.root.as_path(), vec![item])),
        }
    }
    let mut source_roots: Vec<SourceRootSummary> = roots
        .into_iter()
        .map(|(scope, root, mut items)| {
            items.sort_by(|left, right| locale_cmp(&left.name, &right.name));
            let importable = items.iter().filter(|item| item.importable).count();
            let discovered = items.len();
            let (skills, mcp_servers) = match category {
                ImportCategory::Skills => (Some(items), None),
                ImportCategory::McpServers => (None, Some(items)),
            };
            SourceRootSummary {
                scope,
                path: display(root),
                discovered_count: discovered,
                importable_count: importable,
                skipped_count: discovered - importable,
                skills,
                mcp_servers,
            }
        })
        .collect();
    source_roots.sort_by(|left, right| {
        left.scope
            .cmp(&right.scope)
            .then_with(|| locale_cmp(&left.path, &right.path))
    });
    let mut source_paths: Vec<String> = rows
        .iter()
        .map(|(candidate, _)| display(&candidate.root))
        .collect();
    source_paths.sort_by(|left, right| locale_cmp(left, right));
    source_paths.dedup();
    let discovered = rows.len();
    let importable = rows.iter().filter(|(_, reason)| reason.is_none()).count();
    AgentSummary {
        agent,
        discovered: true,
        categories: vec![CategorySummary {
            category,
            discovered_count: discovered,
            importable_count: importable,
            skipped_count: discovered - importable,
            source_paths,
            source_roots,
            selected_by_default: category == ImportCategory::Skills && importable > 0,
        }],
    }
}

fn import_selection(
    workspace: Option<&Path>,
    paths: &ImportPaths,
    selection: &ImportSelection,
    existing: &mut Existing,
) -> TaskResult {
    let category = selection.category;
    let wanted: Option<HashSet<&str>> = match category {
        ImportCategory::Skills => selection.skill_paths.as_ref(),
        ImportCategory::McpServers => selection.mcp_server_paths.as_ref(),
    }
    .map(|list| list.iter().map(String::as_str).collect());
    let mut results = Vec::new();
    for candidate in candidates(category, workspace, paths) {
        if candidate.agent != selection.agent
            || selection
                .source_scope
                .is_some_and(|scope| scope != candidate.scope)
            || wanted
                .as_ref()
                .is_some_and(|wanted| !wanted.contains(candidate.path.as_str()))
        {
            continue;
        }
        let result = |status, skip_reason| ItemResult {
            name: candidate.name.clone(),
            path: candidate.path.clone(),
            source_scope: candidate.scope,
            status,
            skip_reason,
            version: candidate.version.clone(),
        };
        let scope = selection.target_scope.unwrap_or(candidate.scope);
        let Some(target) = paths.target(category, scope, workspace) else {
            // 要导入到项目却没有工作区（原版也记成跳过）
            let reason = match category {
                ImportCategory::Skills => SkipReason::TargetExists,
                ImportCategory::McpServers => SkipReason::SameNameExists,
            };
            results.push(result(ItemStatus::Skipped, Some(reason)));
            continue;
        };
        if let Some(reason) = skip_reason(&candidate, &target, existing) {
            results.push(result(ItemStatus::Skipped, Some(reason)));
            continue;
        }
        match install(&candidate, &target, selection.import_mode) {
            Ok(()) => {
                existing
                    .names(category, &target)
                    .insert(candidate.key.clone());
                results.push(result(ItemStatus::Imported, None));
            }
            Err(error) => {
                tracing::warn!(
                    "agent import: cannot import {} from {}: {error}",
                    candidate.name,
                    candidate.path
                );
                results.push(result(ItemStatus::Failed, None));
            }
        }
    }
    let count = |status| {
        results
            .iter()
            .filter(|result| result.status == status)
            .count()
    };
    let (imported, skipped, failed) = (
        count(ItemStatus::Imported),
        count(ItemStatus::Skipped),
        count(ItemStatus::Failed),
    );
    let status = if failed > 0 {
        TaskStatus::Failed
    } else if imported > 0 {
        TaskStatus::Success
    } else {
        TaskStatus::Skipped
    };
    let (skill_results, mcp_server_results) = match category {
        ImportCategory::Skills => (Some(results), None),
        ImportCategory::McpServers => (None, Some(results)),
    };
    TaskResult {
        agent: selection.agent.clone(),
        category,
        status,
        imported_count: imported,
        skipped_count: skipped,
        failed_count: failed,
        skill_results,
        mcp_server_results,
    }
}

fn install(candidate: &Candidate, target: &Path, mode: ImportMode) -> Result<(), String> {
    match &candidate.payload {
        Payload::Skill(directory) => {
            let folder = directory
                .file_name()
                .ok_or_else(|| format!("no folder name: {}", directory.display()))?;
            install_skill(directory, &target.join(folder), mode).map_err(|error| error.to_string())
        }
        Payload::Mcp(config) => upsert_mcp_server_in_file(target, &candidate.name, config.clone()),
    }
}

/// 软链指向来源的绝对路径；复制是整目录（来源本身是软链时复制它指向的目录），
/// 中途失败就删掉复制了一半的目录，免得下次被当成「目录已存在」。
fn install_skill(source: &Path, target: &Path, mode: ImportMode) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match mode {
        ImportMode::Symlink => link(&std::path::absolute(source)?, target),
        ImportMode::Copy => {
            std::fs::create_dir(target)?;
            copy_contents(source, target).inspect_err(|_| {
                let _ = std::fs::remove_dir_all(target);
            })
        }
    }
}

/// 递归复制目录内容（同 Node `fs.cp` 的 recursive）：里面的软链照样建成软链，
/// 相对的目标按来源位置换成绝对路径，换了位置也不断。
fn copy_contents(source: &Path, target: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = target.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            link(&source.join(std::fs::read_link(&from)?), &to)?;
        } else if kind.is_dir() {
            std::fs::create_dir(&to)?;
            copy_contents(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn link(source: &Path, target: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, target)
}

#[cfg(windows)]
fn link(source: &Path, target: &Path) -> std::io::Result<()> {
    if source.is_dir() {
        std::os::windows::fs::symlink_dir(source, target)
    } else {
        std::os::windows::fs::symlink_file(source, target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixture {
        _dir: tempfile::TempDir,
        paths: ImportPaths,
        workspace: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = ImportPaths {
            home: root.join("home"),
            user_skill_root: root.join("data/skills"),
            user_config: root.join("data/cli/config.json"),
        };
        Fixture {
            _dir: dir,
            paths,
            workspace,
        }
    }

    fn skill(directory: &Path, frontmatter: &str) {
        std::fs::create_dir_all(directory).unwrap();
        std::fs::write(
            directory.join("SKILL.md"),
            format!("---\n{frontmatter}\n---\nbody\n"),
        )
        .unwrap();
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn json_of<T: Serialize>(value: &T) -> Value {
        serde_json::to_value(value).unwrap()
    }

    fn items(discovery: &Value, agent: &str, key: &str) -> Vec<(String, String, Value)> {
        let agent = discovery["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["agent"] == agent)
            .unwrap_or_else(|| panic!("no {agent} in {discovery}"));
        agent["categories"][0]["sourceRoots"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|root| {
                let scope = root["scope"].as_str().unwrap().to_string();
                root[key].as_array().unwrap().iter().map(move |item| {
                    (
                        scope.clone(),
                        item["name"].as_str().unwrap().to_string(),
                        item.clone(),
                    )
                })
            })
            .collect()
    }

    #[test]
    fn skills_are_listed_per_agent_and_scope_with_skip_reasons() {
        let f = fixture();
        let home = &f.paths.home;
        skill(
            &home.join(".claude/skills/alpha"),
            "name: Alpha\nversion: 1.2",
        );
        skill(
            &home.join(".claude/skills/group/beta"),
            "description: no name",
        );
        skill(&home.join(".codex/skills/gamma"), "name: Taken");
        skill(&f.paths.user_skill_root.join("existing"), "name: taken");
        std::fs::create_dir_all(f.paths.user_skill_root.join("alpha")).unwrap();
        skill(&f.workspace.join(".claude/skills/delta"), "name: delta");
        skill(&f.workspace.join(".qoder/skills/shared"), "name: shared");

        let without = json_of(&detect(ImportCategory::Skills, None, &f.paths));
        let agents: Vec<&str> = without["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["agent"].as_str().unwrap())
            .collect();
        assert_eq!(agents, ["claudeCode", "codexCli"]);

        let discovery = json_of(&detect(
            ImportCategory::Skills,
            Some(&f.workspace),
            &f.paths,
        ));
        let agents: Vec<&str> = discovery["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["agent"].as_str().unwrap())
            .collect();
        // Qoder CN 和 Qoder 的项目目录相同，只算在 Qoder 名下
        assert_eq!(agents, ["claudeCode", "codexCli", "qode"]);

        let claude = items(&discovery, "claudeCode", "skills");
        let names: Vec<(&str, &str)> = claude
            .iter()
            .map(|(scope, name, _)| (scope.as_str(), name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("global", "Alpha"),
                ("global", "beta"),
                ("project", "delta")
            ]
        );
        assert_eq!(claude[0].2["skipReason"], "targetExists");
        assert_eq!(claude[0].2["version"], "1.2");
        assert_eq!(claude[1].2["importable"], true);
        assert_eq!(
            claude[1].2["path"],
            display(&home.join(".claude/skills/group/beta"))
        );
        assert!(claude[1].2.get("skipReason").is_none());

        let codex = items(&discovery, "codexCli", "skills");
        assert_eq!(codex[0].2["skipReason"], "sameNameExists");

        let category = &discovery["agents"][0]["categories"][0];
        assert_eq!(category["discoveredCount"], 3);
        assert_eq!(category["importableCount"], 2);
        assert_eq!(category["skippedCount"], 1);
        assert_eq!(category["selectedByDefault"], true);
        assert_eq!(
            category["sourceRoots"][0]["path"],
            display(&home.join(".claude/skills"))
        );
        assert_eq!(category["sourceRoots"][1]["scope"], "project");
        let codex_category = &discovery["agents"][1]["categories"][0];
        assert_eq!(codex_category["selectedByDefault"], false);
    }

    #[cfg(unix)]
    #[test]
    fn skills_are_linked_or_copied_and_never_overwritten() {
        let f = fixture();
        let home = &f.paths.home;
        skill(&home.join(".claude/skills/alpha"), "name: alpha");
        skill(&home.join(".claude/skills/beta"), "name: beta");
        let delta = f.workspace.join(".claude/skills/delta");
        skill(&delta, "name: delta");
        write(&delta.join("scripts/run.sh"), "echo hi\n");
        std::os::unix::fs::symlink("run.sh", delta.join("scripts/again.sh")).unwrap();
        std::os::unix::fs::symlink("SKILL.md", delta.join("README.md")).unwrap();
        // 另一家的同名技能：同一批里排在后面，导入前一个之后就重名了
        skill(&home.join(".codex/skills/alpha-copy"), "name: ALPHA");

        let alpha = display(&home.join(".claude/skills/alpha"));
        let selection =
            |agent: &str, scope, target, mode, skill_paths: Option<Vec<String>>| ImportSelection {
                category: ImportCategory::Skills,
                agent: agent.to_string(),
                source_scope: scope,
                target_scope: target,
                import_mode: mode,
                skill_paths,
                mcp_server_paths: None,
            };
        let result = import(
            Some(&f.workspace),
            &f.paths,
            &[
                selection(
                    "claudeCode",
                    Some(ImportScope::Global),
                    None,
                    ImportMode::Symlink,
                    Some(vec![alpha.clone()]),
                ),
                selection(
                    "claudeCode",
                    Some(ImportScope::Project),
                    None,
                    ImportMode::Copy,
                    None,
                ),
                selection("codexCli", None, None, ImportMode::Symlink, None),
            ],
        );
        let value = json_of(&result);
        assert_eq!(value["successCount"], 2, "{value}");
        assert_eq!(value["skippedCount"], 1, "{value}");
        assert_eq!(value["failedCount"], 0, "{value}");
        assert_eq!(value["taskResults"][0]["status"], "success");
        assert_eq!(
            value["taskResults"][0]["skillResults"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "only the selected path"
        );
        assert_eq!(value["taskResults"][2]["status"], "skipped");
        assert_eq!(
            value["taskResults"][2]["skillResults"][0]["skipReason"],
            "sameNameExists"
        );
        assert!(value["taskResults"][0].get("mcpServerResults").is_none());

        let linked = f.paths.user_skill_root.join("alpha");
        assert!(std::fs::symlink_metadata(&linked)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_link(&linked).unwrap(),
            home.join(".claude/skills/alpha")
        );

        let copied = f.workspace.join(".nocode/skills/delta");
        assert!(!std::fs::symlink_metadata(&copied)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(copied.join("scripts/run.sh")).unwrap(),
            "echo hi\n"
        );
        // 目录里的软链照样是软链，相对目标换成了来源处的绝对路径
        assert_eq!(
            std::fs::read_link(copied.join("README.md")).unwrap(),
            delta.join("SKILL.md")
        );
        assert_eq!(
            std::fs::read_link(copied.join("scripts/again.sh")).unwrap(),
            delta.join("scripts/run.sh")
        );

        // 再导入一次：目标都在，全部跳过
        let again = import(
            Some(&f.workspace),
            &f.paths,
            &[selection(
                "claudeCode",
                None,
                None,
                ImportMode::Symlink,
                None,
            )],
        );
        let reasons: Vec<Value> = json_of(&again)["taskResults"][0]["skillResults"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| json!([row["name"], row["status"], row.get("skipReason")]))
            .collect();
        assert_eq!(
            reasons,
            [
                json!(["alpha", "skipped", "targetExists"]),
                json!(["beta", "imported", null]),
                json!(["delta", "skipped", "targetExists"]),
            ]
        );

        // 指定导入到全局：项目来源也进用户目录
        let to_global = import(
            Some(&f.workspace),
            &f.paths,
            &[selection(
                "claudeCode",
                Some(ImportScope::Project),
                Some(ImportScope::Global),
                ImportMode::Symlink,
                None,
            )],
        );
        assert_eq!(to_global.success_count, 1);
        assert!(f.paths.user_skill_root.join("delta").exists());

        // 没有工作区时导入到项目只能跳过
        let nowhere = import(
            None,
            &f.paths,
            &[selection(
                "codexCli",
                None,
                Some(ImportScope::Project),
                ImportMode::Copy,
                None,
            )],
        );
        assert_eq!(nowhere.skipped_count, 1);
        assert_eq!(
            json_of(&nowhere)["taskResults"][0]["skillResults"][0]["skipReason"],
            "targetExists"
        );
    }

    #[test]
    fn mcp_servers_are_read_from_every_format() {
        let f = fixture();
        let home = &f.paths.home;
        write(
            &home.join(".claude/settings.json"),
            r#"{"mcpServers":{"a":{"command":"npx","timeout":5},"":{"command":"x"},"bad":"nope"},"other":1}"#,
        );
        write(
            &f.workspace.join(".mcp.json"),
            r#"{"mcpServers":{"b":{"type":"http","url":"https://b"}}}"#,
        );
        write(
            &home.join(".codex/config.toml"),
            "model = \"x\"\n[mcp_servers.c]\ncommand = \"npx\"\nargs = [\"-y\", \"c\"]\nstartup_timeout_sec = 10\n",
        );
        write(
            &home.join(".config/opencode/opencode.json"),
            r#"{"mcp":{"d":{"type":"local","command":["npx","-y","d"],"environment":{"K":"V"}},"e":{"type":"remote","url":"https://e"},"f":{"type":"local","command":" run "}}}"#,
        );
        write(&home.join(".qwen/settings.json"), "{broken");
        write(
            &f.paths.user_config,
            r#"{"mcp":{"servers":{"A":{"command":"mine"}}}}"#,
        );

        let discovery = json_of(&detect(
            ImportCategory::McpServers,
            Some(&f.workspace),
            &f.paths,
        ));
        let agents: Vec<&str> = discovery["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["agent"].as_str().unwrap())
            .collect();
        assert_eq!(agents, ["claudeCode", "codexCli", "openCode"]);

        let claude = items(&discovery, "claudeCode", "mcpServers");
        let names: Vec<(&str, &str)> = claude
            .iter()
            .map(|(scope, name, _)| (scope.as_str(), name.as_str()))
            .collect();
        assert_eq!(names, [("global", "a"), ("project", "b")]);
        assert_eq!(
            claude[0].2["skipReason"], "sameNameExists",
            "case-insensitive against the target"
        );
        assert_eq!(
            claude[0].2["path"],
            format!("{}#a", display(&home.join(".claude/settings.json")))
        );
        assert_eq!(
            claude[1].2["importable"], true,
            "the project target is empty"
        );
        assert_eq!(
            discovery["agents"][0]["categories"][0]["selectedByDefault"],
            false
        );

        let read = |file: &str, format, name: &str| {
            read_mcp_servers(&home.join(file), format)
                .into_iter()
                .find(|(server, _)| server == name)
                .map(|(_, config)| config)
                .unwrap()
        };
        assert_eq!(
            read(".claude/settings.json", McpFormat::McpServers, "a"),
            json!({"command":"npx"})
        );
        // 键按文件里的顺序；Map 相等不看顺序，所以比字符串
        assert_eq!(
            read(".codex/config.toml", McpFormat::CodexToml, "c").to_string(),
            r#"{"command":"npx","args":["-y","c"]}"#
        );
        assert_eq!(
            read(".config/opencode/opencode.json", McpFormat::OpenCode, "d"),
            json!({"environment":{"K":"V"},"command":"npx","args":["-y","d"],"type":"stdio"})
        );
        // 没有命令的 remote 原样保留（读配置时再换成 http，同原版）
        assert_eq!(
            read(".config/opencode/opencode.json", McpFormat::OpenCode, "e"),
            json!({"type":"remote","url":"https://e"})
        );
        assert_eq!(
            read(".config/opencode/opencode.json", McpFormat::OpenCode, "f"),
            json!({"type":"stdio","command":"run"})
        );
    }

    #[test]
    fn mcp_servers_are_written_without_touching_the_rest() {
        let f = fixture();
        let home = &f.paths.home;
        write(
            &home.join(".claude/settings.json"),
            r#"{"mcpServers":{"a":{"command":"a"},"b":{"command":"b"}}}"#,
        );
        write(
            &home.join(".agents/mcp.json"),
            r#"{"mcpServers":{"A":{"command":"other"}}}"#,
        );
        write(
            &f.paths.user_config,
            "{\"keep\":true,\"mcp\":{\"servers\":{\"old\":{\"command\":\"old\"}}}}",
        );
        let selection = |agent: &str, target, servers: Option<Vec<String>>| ImportSelection {
            category: ImportCategory::McpServers,
            agent: agent.to_string(),
            source_scope: None,
            target_scope: target,
            import_mode: ImportMode::Copy,
            skill_paths: None,
            mcp_server_paths: servers,
        };
        let a = format!("{}#a", display(&home.join(".claude/settings.json")));
        let result = import(
            Some(&f.workspace),
            &f.paths,
            &[
                selection("claudeCode", None, Some(vec![a])),
                selection("agents", None, None),
            ],
        );
        assert_eq!(
            (
                result.success_count,
                result.skipped_count,
                result.failed_count
            ),
            (1, 1, 0)
        );
        assert!(result.imported_mcp());
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&f.paths.user_config).unwrap()).unwrap();
        assert_eq!(
            written,
            json!({"keep":true,"mcp":{"servers":{"old":{"command":"old"},"a":{"command":"a"}}}})
        );
        let keys: Vec<&String> = written["mcp"]["servers"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(keys, ["old", "a"], "appended after the existing servers");

        let project = import(
            Some(&f.workspace),
            &f.paths,
            &[selection("claudeCode", Some(ImportScope::Project), None)],
        );
        assert_eq!(project.success_count, 2);
        let written: Value = serde_json::from_str(
            &std::fs::read_to_string(f.workspace.join(".nocode/config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            written["mcp"]["servers"],
            json!({"a":{"command":"a"},"b":{"command":"b"}})
        );

        // 坏掉的目标文件：记失败，原样不动
        write(&f.paths.user_config, "{broken");
        let broken = import(None, &f.paths, &[selection("claudeCode", None, None)]);
        assert_eq!((broken.success_count, broken.failed_count), (0, 2));
        assert_eq!(json_of(&broken)["taskResults"][0]["status"], "failed");
        assert!(!broken.imported_mcp());
        assert_eq!(
            std::fs::read_to_string(&f.paths.user_config).unwrap(),
            "{broken"
        );
    }
}
