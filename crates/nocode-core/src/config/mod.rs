//! JSON 配置读取：`~/.nocode/cli/config.json`、`nocode.json`、`.nocode/config.json`、
//! `.agents/mcp.json`（对齐原版 `adapters/src/config/*`）。
//!
//! 优先级（低 → 高）：内置默认 < 用户文件 < 项目文件（外到内，显式路径最后）
//! < 环境变量 < CLI 覆盖。MCP server 例外：内置 < 项目 < 用户 < 环境 < CLI，
//! 按名字逐个覆盖——用户声明不能被项目同名条目顶掉。
//!
//! `config.toml` 的 `[mcp]` 继续生效，排在项目之上、用户 JSON 之下：
//! 它同样是用户级文件，但 JSON 是原版格式，同名时以 JSON 为准。
//!
//! permission 只在这里解析与合并，语义归权限子系统：[`LoadedConfig::permission`]。
//! 原版的 `plugins` 段没有消费方（不移植插件子系统），读到时直接忽略，不校验也不报错。

mod mcp_files;
mod merge;
mod schema;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nocode_providers::config::{json_config_path, ConfigFile, McpConfig, McpServerEntry};
use serde_json::{json, Map, Value};

pub use schema::{
    AvailabilityOverride, BrowserConfig, FeaturesConfig, LogFormat, LogLevel, LoggingConfig,
    MemoryConfig, ModelAnomalyGuardConfig, ModelStreamConfig, NetworkConfig, NonEmptyString,
    PermissionConfig, PermissionModeConfig, PositiveNumber, SkillsConfig, StorageConfig,
    ToolConcurrencyConfig, UiConfig, UiLocale, UiTheme,
};

pub use mcp_files::{
    delete_mcp_file_server, list_mcp_file_servers, set_mcp_file_server_enabled,
    upsert_mcp_file_server, upsert_mcp_server_in_file, McpFileScope, McpFileServer, McpFileSource,
};

use merge::merge_sections;
use schema::{parse_config_value, parse_mcp_server, ParsedPatch};

pub const CODE_FILE_INVALID: &str = "config_file_invalid";
pub const CODE_MCP_SERVER_INVALID: &str = "config_mcp_server_invalid";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    pub code: &'static str,
    pub file_path: Option<PathBuf>,
    pub message: String,
    pub path: Option<String>,
    pub severity: DiagnosticSeverity,
}

impl ConfigDiagnostic {
    fn warning(code: &'static str, message: impl Into<String>, path: Option<String>) -> Self {
        Self {
            code,
            file_path: None,
            message: message.into(),
            path,
            severity: DiagnosticSeverity::Warning,
        }
    }

    fn file_invalid(file_path: &Path, message: impl Into<String>) -> Self {
        Self {
            code: CODE_FILE_INVALID,
            file_path: Some(file_path.to_path_buf()),
            message: message.into(),
            path: None,
            severity: DiagnosticSeverity::Error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigScope {
    User,
    Project,
}

/// MCP server 声明的来源。`config.toml` 算 `User`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpServerSource {
    System,
    Project,
    User,
    Env,
}

#[derive(Debug, Clone, Default)]
pub struct ConfigLoadOptions {
    /// 项目配置从这里向上发现；`None` 时不读项目配置。
    pub working_directory: Option<PathBuf>,
    /// 用户配置路径；`None` 用 `<cli>/config.json`。
    pub user_config_path: Option<PathBuf>,
    /// 环境变量；`None` 读进程环境。
    pub env: Option<BTreeMap<String, String>>,
    /// `config.toml` 的 `[mcp]` 段。
    pub toml_mcp: Option<McpConfig>,
}

/// 合并后的配置。各段缺省值与原版 `DefaultRuntimeConfig` 一致。
#[derive(Debug, Clone, Default)]
pub struct LoadedConfig {
    pub model_stream: ModelStreamConfig,
    pub permission: PermissionConfig,
    pub storage: StorageConfig,
    pub network: NetworkConfig,
    pub features: FeaturesConfig,
    pub memory: MemoryConfig,
    pub skills: SkillsConfig,
    pub skill_overrides: BTreeMap<String, AvailabilityOverride>,
    pub command_overrides: BTreeMap<String, AvailabilityOverride>,
    pub logging: LoggingConfig,
    pub ui: UiConfig,
    pub tool_concurrency: ToolConcurrencyConfig,
    pub model_anomaly_guard: ModelAnomalyGuardConfig,
    pub mcp: McpConfig,
    pub mcp_sources: BTreeMap<String, McpServerSource>,
    /// 项目声明的来源文件，进入信任摘要。
    pub mcp_source_paths: BTreeMap<String, Vec<PathBuf>>,
    /// 合并后的各段原文（键名同配置文件；`skill` / `command` 分别在
    /// `skillOverrides` / `commandOverrides`）。
    pub raw: Map<String, Value>,
    pub user_config_path: PathBuf,
    pub user_config_loaded: bool,
    pub project_paths: Vec<PathBuf>,
    pub diagnostics: Vec<ConfigDiagnostic>,
}

impl LoadedConfig {
    /// 模型和工具的网络出口：分层配置优先，其次 `config.toml` 的 `[network]`。
    pub fn egress(
        &self,
        toml: &nocode_providers::NetworkConfig,
    ) -> nocode_providers::NetworkConfig {
        let layered = self.network.to_provider();
        nocode_providers::NetworkConfig {
            http_proxy: layered.http_proxy.or_else(|| toml.http_proxy.clone()),
            no_proxy: layered.no_proxy.or_else(|| toml.no_proxy.clone()),
            ca_cert_file: layered.ca_cert_file.or_else(|| toml.ca_cert_file.clone()),
        }
    }

    /// `skill.<path>.enable = false` 的路径集合。
    pub fn disabled_skill_paths(&self) -> BTreeSet<String> {
        disabled_paths(&self.skill_overrides)
    }

    /// `command.<path>.enable = false` 的路径集合。
    pub fn disabled_command_paths(&self) -> BTreeSet<String> {
        disabled_paths(&self.command_overrides)
    }

    /// `storage.sessionDbPath` 的实际路径：`~/` 展开，其余相对路径按进程 cwd 解析。
    /// 未配置时返回 None，调用方用默认库。
    /// `skills.metadataBudget`：技能清单的字符预算。
    pub fn skill_metadata_budget(&self) -> Option<usize> {
        self.skills.metadata_budget.map(|budget| budget.0 as usize)
    }

    pub fn session_db_path(&self) -> Option<PathBuf> {
        let configured = self.storage.session_db_path.as_ref()?.0.as_str();
        let path = if let Some(rest) = configured.strip_prefix("~/") {
            dirs::home_dir()?.join(rest)
        } else {
            std::path::absolute(configured).ok()?
        };
        Some(path)
    }

    /// skills 总开关（`Skills are disabled.` 分支）。
    pub fn skills_enabled(&self) -> bool {
        self.features.skill && self.skills.enabled
    }
}

fn disabled_paths(overrides: &BTreeMap<String, AvailabilityOverride>) -> BTreeSet<String> {
    overrides
        .iter()
        .filter(|(_, entry)| entry.enable == Some(false))
        .map(|(path, _)| path.clone())
        .collect()
}

/// 从 `start` 向上直到最近的 `.git`（文件或目录）的目录链，外到内；
/// 没有标记时只有 `start` 自身。
pub fn worktree_directories(start: &Path) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    let mut current = start.to_path_buf();
    loop {
        directories.push(current.clone());
        if has_worktree_marker(&current) {
            directories.reverse();
            return directories;
        }
        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => return vec![start.to_path_buf()],
        }
    }
}

fn has_worktree_marker(directory: &Path) -> bool {
    std::fs::metadata(directory.join(".git"))
        .map(|meta| meta.is_dir() || meta.is_file())
        .unwrap_or(false)
}

/// 读一个配置文件：缺失视为未加载；JSON 或结构错误记 `config_file_invalid`。
fn load_file(path: &Path, scope: ConfigScope) -> (Option<ParsedPatch>, Vec<ConfigDiagnostic>) {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (None, Vec::new()),
        Err(e) => {
            return (
                None,
                vec![ConfigDiagnostic::file_invalid(path, e.to_string())],
            );
        }
    };
    let parsed = serde_json::from_str::<Value>(&text)
        .map_err(|e| e.to_string())
        .and_then(|value| parse_config_value(&value, scope));
    match parsed {
        Ok(mut patch) => {
            for diagnostic in &mut patch.diagnostics {
                diagnostic.file_path = Some(path.to_path_buf());
            }
            let diagnostics = patch.diagnostics.clone();
            (Some(patch), diagnostics)
        }
        Err(message) => (None, vec![ConfigDiagnostic::file_invalid(path, message)]),
    }
}

fn project_base_dir(path: &Path) -> PathBuf {
    let directory = path.parent().unwrap_or(path);
    match directory.file_name() {
        Some(name) if name == ".nocode" => directory.parent().unwrap_or(directory).to_path_buf(),
        _ => directory.to_path_buf(),
    }
}

/// 项目 stdio server 的 cwd 固定到声明所在目录，不随启动目录漂移。
fn normalize_project_server(entry: &mut McpServerEntry, base_dir: &Path) {
    if entry.transport_type.as_deref() != Some("stdio") {
        return;
    }
    let cwd = entry.cwd.as_deref().unwrap_or(".");
    entry.cwd = Some(lexical_join(base_dir, cwd).to_string_lossy().into_owned());
}

/// `path.resolve` 的字面语义：处理 `.` / `..`，不访问文件系统。
pub(crate) fn lexical_join(base: &Path, relative: &str) -> PathBuf {
    use std::path::Component;
    let joined = base.join(relative);
    let mut out = PathBuf::new();
    for component in joined.components() {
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

struct ProjectConfigs {
    patches: Vec<(PathBuf, ParsedPatch)>,
    diagnostics: Vec<ConfigDiagnostic>,
}

fn discover_project_paths(working_directory: &Path) -> Vec<PathBuf> {
    worktree_directories(working_directory)
        .into_iter()
        .flat_map(|dir| {
            [
                dir.join("nocode.json"),
                dir.join(".nocode").join("config.json"),
            ]
        })
        .filter(|path| path.exists())
        .collect()
}

fn load_project_configs(working_directory: &Path) -> ProjectConfigs {
    let mut out = ProjectConfigs {
        patches: Vec::new(),
        diagnostics: Vec::new(),
    };
    for path in discover_project_paths(working_directory) {
        let (patch, diagnostics) = load_file(&path, ConfigScope::Project);
        out.diagnostics.extend(diagnostics);
        let Some(mut patch) = patch else { continue };
        let base_dir = project_base_dir(&path);
        if let Some(servers) = &mut patch.mcp_servers {
            for entry in servers.values_mut() {
                normalize_project_server(entry, &base_dir);
            }
        }
        out.patches.push((path, patch));
    }
    out
}

/// `NOCODE_*` 环境变量的配置面（对齐 `env-config.adapter.ts`）。
fn parse_env_config(env: &BTreeMap<String, String>) -> Map<String, Value> {
    let mut sections = Map::new();
    let mut set = |section: &str, key: &str, value: Value| {
        let entry = sections
            .entry(section.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        entry[key] = value;
    };
    let number = |value: &str| json!(value.trim().parse::<f64>().unwrap_or(0.0));
    for (key, value) in env {
        let Some(name) = key.strip_prefix("NOCODE_") else {
            continue;
        };
        match name {
            "STORAGE_DIR" => set("storage", "dir", json!(value)),
            "SESSION_DB_PATH" | "SESSION_DB" => set("storage", "sessionDbPath", json!(value)),
            "HTTP_PROXY" => set("network", "httpProxy", json!(value)),
            "NO_PROXY" => set("network", "noProxy", json!(value)),
            "AGENT_CA_CERT" => set("network", "caCertFile", json!(value)),
            "HTTP_TIMEOUT" | "TIMEOUT" => set("network", "timeout", number(value)),
            "LOG_FORMAT" => {
                let format = value.to_lowercase();
                let format = if format == "json" { "json" } else { "text" };
                set("logging", "format", json!(format));
            }
            "MAX_TOOL_CONCURRENCY" => set("toolConcurrency", "maxConcurrency", number(value)),
            _ => {}
        }
    }
    sections
}

/// `.agents/mcp.json` 回退：项目文件没有声明任何 server、且没有校验失败时才看它，
/// 不能用它替换写坏的项目条目。
fn load_agents_mcp(
    working_directory: &Path,
    servers: &mut BTreeMap<String, McpServerEntry>,
    sources: &mut BTreeMap<String, McpServerSource>,
    source_paths: &mut BTreeMap<String, Vec<PathBuf>>,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    let path = working_directory.join(".agents").join("mcp.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            diagnostics.push(ConfigDiagnostic::file_invalid(&path, e.to_string()));
            return;
        }
    };
    let root = match serde_json::from_str::<Value>(&text) {
        Ok(root) => root,
        Err(e) => {
            diagnostics.push(ConfigDiagnostic::file_invalid(&path, e.to_string()));
            return;
        }
    };
    let entries = match root.get("mcpServers") {
        None | Some(Value::Null) => return,
        Some(Value::Object(map)) if root.is_object() => map,
        _ => {
            diagnostics.push(ConfigDiagnostic::file_invalid(
                &path,
                "mcpServers must be a JSON object",
            ));
            return;
        }
    };
    for (name, value) in entries {
        if sources
            .get(name)
            .is_some_and(|source| *source != McpServerSource::Project)
        {
            continue;
        }
        match parse_mcp_server(value) {
            Ok(entry) => {
                servers.insert(name.clone(), entry);
                sources.insert(name.clone(), McpServerSource::Project);
                source_paths.insert(name.clone(), vec![path.clone()]);
            }
            Err(message) => diagnostics.push(ConfigDiagnostic {
                code: CODE_MCP_SERVER_INVALID,
                file_path: Some(path.clone()),
                message,
                path: Some(format!("mcpServers.{name}")),
                severity: DiagnosticSeverity::Warning,
            }),
        }
    }
}

struct McpResolution {
    servers: BTreeMap<String, McpServerEntry>,
    sources: BTreeMap<String, McpServerSource>,
}

/// MCP 的优先级与全局相反：用户声明遮蔽项目声明。
fn resolve_mcp_servers(
    project: &[(PathBuf, ParsedPatch)],
    toml: Option<&McpConfig>,
    user: Option<&ParsedPatch>,
) -> McpResolution {
    let mut out = McpResolution {
        servers: BTreeMap::new(),
        sources: BTreeMap::new(),
    };
    let mut apply = |source: McpServerSource, servers: &BTreeMap<String, McpServerEntry>| {
        for (name, entry) in servers {
            out.servers.insert(name.clone(), entry.clone());
            out.sources.insert(name.clone(), source);
        }
    };
    for (_, patch) in project {
        if let Some(servers) = &patch.mcp_servers {
            apply(McpServerSource::Project, servers);
        }
    }
    if let Some(toml) = toml {
        apply(McpServerSource::User, &toml.servers);
    }
    if let Some(servers) = user.and_then(|patch| patch.mcp_servers.as_ref()) {
        apply(McpServerSource::User, servers);
    }
    out
}

fn section<T: serde::de::DeserializeOwned + Default>(
    sections: &Map<String, Value>,
    key: &str,
) -> T {
    sections
        .get(key)
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

/// 读取并合并全部配置来源。不会失败：不可用的文件记诊断后跳过。
pub fn load(options: &ConfigLoadOptions) -> LoadedConfig {
    let mut loaded = LoadedConfig {
        user_config_path: options
            .user_config_path
            .clone()
            .unwrap_or_else(json_config_path),
        ..Default::default()
    };
    let mut sections = Map::new();

    // 单元测试不读真实用户配置：要用户配置就显式给路径
    let skip_user = cfg!(test) && options.user_config_path.is_none();
    let user = if skip_user {
        None
    } else {
        let (patch, diagnostics) = load_file(&loaded.user_config_path, ConfigScope::User);
        loaded.diagnostics.extend(diagnostics);
        patch
    };
    loaded.user_config_loaded = user.is_some();
    if let Some(patch) = &user {
        merge_sections(&mut sections, &patch.sections);
    }

    let working_directory = options.working_directory.as_deref();
    let project = working_directory
        .map(load_project_configs)
        .unwrap_or(ProjectConfigs {
            patches: Vec::new(),
            diagnostics: Vec::new(),
        });
    loaded.diagnostics.extend(project.diagnostics);
    for (path, patch) in &project.patches {
        merge_sections(&mut sections, &patch.sections);
        loaded.project_paths.push(path.clone());
    }

    let process_env;
    let env = match &options.env {
        Some(env) => env,
        None => {
            process_env = std::env::vars().collect();
            &process_env
        }
    };
    merge_sections(&mut sections, &parse_env_config(env));

    let project_servers_declared = project
        .patches
        .iter()
        .any(|(_, patch)| patch.mcp_servers.as_ref().is_some_and(|s| !s.is_empty()));
    let project_server_invalid = loaded.diagnostics.iter().any(|d| {
        d.code == CODE_MCP_SERVER_INVALID && d.file_path.as_ref() != Some(&loaded.user_config_path)
    });
    let McpResolution {
        mut servers,
        mut sources,
    } = resolve_mcp_servers(&project.patches, options.toml_mcp.as_ref(), user.as_ref());
    for (name, source) in &sources {
        if *source == McpServerSource::Project {
            loaded
                .mcp_source_paths
                .insert(name.clone(), loaded.project_paths.clone());
        }
    }
    if let Some(dir) = working_directory {
        if !project_servers_declared && !project_server_invalid {
            load_agents_mcp(
                dir,
                &mut servers,
                &mut sources,
                &mut loaded.mcp_source_paths,
                &mut loaded.diagnostics,
            );
        }
    }
    loaded.mcp = McpConfig { servers };
    loaded.mcp_sources = sources;

    loaded.model_stream = section(&sections, "modelStream");
    loaded.permission = section(&sections, "permission");
    loaded.storage = section(&sections, "storage");
    loaded.network = section(&sections, "network");
    loaded.features = section(&sections, "features");
    loaded.memory = section(&sections, "memory");
    loaded.skills = section(&sections, "skills");
    loaded.skill_overrides = section(&sections, "skillOverrides");
    loaded.command_overrides = section(&sections, "commandOverrides");
    loaded.logging = section(&sections, "logging");
    loaded.ui = section(&sections, "ui");
    loaded.tool_concurrency = section(&sections, "toolConcurrency");
    loaded.model_anomaly_guard = section(&sections, "modelAnomalyGuard");
    loaded.raw = sections;

    for diagnostic in &loaded.diagnostics {
        tracing::warn!(
            code = diagnostic.code,
            path = diagnostic.path.as_deref().unwrap_or(""),
            file = %diagnostic.file_path.as_deref().unwrap_or(Path::new("")).display(),
            "{}",
            diagnostic.message
        );
    }
    loaded
}

/// 按工作区读取：用户 JSON + 项目 JSON + 进程环境 + `config.toml` 的 `[mcp]`。
pub fn load_for_workspace(working_directory: &Path) -> LoadedConfig {
    // 单元测试不碰用户的 config.toml，和 `load` 对用户 JSON 配置的处理一致
    let toml_mcp = if cfg!(test) {
        None
    } else {
        ConfigFile::load().mcp
    };
    load(&ConfigLoadOptions {
        working_directory: Some(working_directory.to_path_buf()),
        toml_mcp,
        ..Default::default()
    })
}

/// `config.toml` 的 `[browser]` 段（设置页写 toml，这里直接读，与 `[network]` 同一套来源）。
/// 文件缺失、解析失败或段不合法都回退默认值；`cfg!(test)` 下跳过用户文件。
pub fn browser_config() -> BrowserConfig {
    if cfg!(test) {
        return BrowserConfig::default();
    }
    let path = nocode_providers::config::config_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return BrowserConfig::default();
    };
    let Ok(value) = toml::from_str::<toml::Value>(&text) else {
        return BrowserConfig::default();
    };
    let Some(section) = value.get("browser") else {
        return BrowserConfig::default();
    };
    serde_json::from_value(serde_json::to_value(section).unwrap_or_default()).unwrap_or_default()
}

/// 改写用户配置的一处字段并原子落盘，其余内容保持原样。
pub(crate) fn patch_config_file(
    path: &Path,
    patch: impl FnOnce(&mut Map<String, Value>),
) -> Result<(), String> {
    let mut root = match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return Err(format!(
                    "Config file must contain a JSON object: {}",
                    path.display()
                ))
            }
            Err(e) => {
                return Err(format!(
                    "Unable to parse config file: {}: {e}",
                    path.display()
                ))
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(e) => {
            return Err(format!(
                "Unable to read config file: {}: {e}",
                path.display()
            ))
        }
    };
    patch(&mut root);
    atomic_write_json(path, &Value::Object(root))
}

/// 临时文件 + rename，权限 0600：配置里可能有 MCP 凭据。
fn atomic_write_json(path: &Path, value: &Value) -> Result<(), String> {
    let write_failed = || format!("Unable to write config file: {}", path.display());
    let directory = path.parent().ok_or_else(write_failed)?;
    std::fs::create_dir_all(directory).map_err(|_| write_failed())?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temp = directory.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let mut content = serde_json::to_string_pretty(value).map_err(|_| write_failed())?;
    content.push('\n');
    let result =
        write_private_file(&temp, content.as_bytes()).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
        return Err(write_failed());
    }
    Ok(())
}

/// 新建 0600 文件并写入。
pub(crate) fn write_private_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(content)
}

/// 原子写私有文件：同目录临时文件（0600）+ rename，替换后权限仍是 0600。
/// `path` 是符号链接（dotfiles 仓库管理的 config.toml 之类）时写到它指向的
/// 文件，不把链接本身换成普通文件；悬空链接按原路径写。
pub fn atomic_write_private(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let resolved = std::fs::symlink_metadata(path)
        .ok()
        .filter(|metadata| metadata.file_type().is_symlink())
        .and_then(|_| std::fs::canonicalize(path).ok());
    let path = resolved.as_deref().unwrap_or(path);
    let directory = path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent"))?;
    std::fs::create_dir_all(directory)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temp = directory.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let result = write_private_file(&temp, content).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// 把已有文件的权限收紧到 0600（unix）。文件不存在或收紧失败都不报错。
pub fn tighten_private_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::metadata(path) {
            let mode = metadata.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// 持久化 UI 语言到用户配置（`/locale`）。
pub fn update_ui_locale(path: &Path, locale: UiLocale) -> Result<(), String> {
    patch_config_file(path, |root| {
        object_at(root, &["ui"]).insert("locale".to_string(), json!(locale.as_str()));
    })
}

/// `root` 下按 `keys` 逐级取对象；缺了或不是对象就换成空对象。
fn object_at<'a>(root: &'a mut Map<String, Value>, keys: &[&str]) -> &'a mut Map<String, Value> {
    let mut current = root;
    for key in keys {
        let slot = current
            .entry((*key).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !slot.is_object() {
            *slot = Value::Object(Map::new());
        }
        current = slot.as_object_mut().expect("slot was just made an object");
    }
    current
}

/// 按读配置时的同一套规则校验一条 MCP server 声明。
pub fn validate_mcp_server(value: &Value) -> Result<McpServerEntry, String> {
    parse_mcp_server(value)
}

/// 解析后的声明还原成原版 JSON 写法（把 `config.toml` 里的条目搬进 `config.json` 用）。
pub fn mcp_server_to_json(entry: &McpServerEntry) -> Value {
    let mut out = Map::new();
    let kind = entry
        .transport()
        .map(|kind| kind.as_str())
        .unwrap_or("stdio");
    out.insert("type".to_string(), json!(kind));
    if kind == "stdio" {
        out.insert("command".to_string(), json!(entry.command));
        if !entry.args.is_empty() {
            out.insert("args".to_string(), json!(entry.args));
        }
        if let Some(cwd) = &entry.cwd {
            out.insert("cwd".to_string(), json!(cwd));
        }
        if !entry.env.is_empty() {
            out.insert("env".to_string(), json!(entry.env));
        }
    } else {
        out.insert(
            "url".to_string(),
            json!(entry.url.clone().unwrap_or_default()),
        );
        if !entry.headers.is_empty() {
            out.insert("headers".to_string(), json!(entry.headers));
        }
        if let Some(oauth) = &entry.oauth {
            out.insert(
                "oauth".to_string(),
                serde_json::to_value(oauth).unwrap_or(Value::Null),
            );
        }
    }
    if let Some(enabled) = entry.enabled {
        out.insert("enabled".to_string(), json!(enabled));
    }
    if let Some(timeout) = entry.timeout_ms {
        out.insert("timeoutMs".to_string(), json!(timeout));
    }
    if let Some(always_load) = entry.always_load {
        out.insert("alwaysLoad".to_string(), json!(always_load));
    }
    if let Some(isolation) = &entry.isolation {
        out.insert("isolation".to_string(), json!(isolation));
    }
    if let Some(version) = &entry.protocol_version {
        out.insert("protocolVersion".to_string(), json!(version));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn options(home: &Path, cwd: &Path) -> ConfigLoadOptions {
        ConfigLoadOptions {
            working_directory: Some(cwd.to_path_buf()),
            user_config_path: Some(home.join("cli/config.json")),
            env: Some(BTreeMap::new()),
            ..Default::default()
        }
    }

    /// 符号链接管理的配置文件：写穿到目标，链接本身保留。
    #[cfg(unix)]
    #[test]
    fn atomic_write_private_writes_through_a_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("dotfiles/config.toml");
        write(&target, "old");
        let link = tmp.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        atomic_write_private(&link, b"new").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
    }

    #[test]
    fn missing_files_give_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let loaded = load(&options(tmp.path(), tmp.path()));
        assert!(!loaded.user_config_loaded);
        assert!(loaded.features.mcp && loaded.features.skill);
        assert!(loaded.skills.enabled && loaded.skills.include_instructions);
        assert!(loaded.mcp.servers.is_empty());
        assert!(loaded.diagnostics.is_empty());
    }

    #[test]
    fn invalid_json_is_a_file_diagnostic_not_a_failure() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp.path().join("cli/config.json"), "{not json");
        let loaded = load(&options(tmp.path(), tmp.path()));
        assert!(!loaded.user_config_loaded);
        assert_eq!(loaded.diagnostics.len(), 1);
        assert_eq!(loaded.diagnostics[0].code, CODE_FILE_INVALID);
        assert_eq!(loaded.diagnostics[0].severity, DiagnosticSeverity::Error);
        assert_eq!(
            loaded.diagnostics[0].file_path.as_deref(),
            Some(tmp.path().join("cli/config.json").as_path())
        );
    }

    #[test]
    fn project_config_walks_up_to_git_root_outermost_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let inner = root.join("a/b");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(&inner).unwrap();
        // git 根之外的文件不读
        write(
            &tmp.path().join("nocode.json"),
            r#"{"mcp":{"servers":{"outside":{"command":"o"}}}}"#,
        );
        write(
            &root.join("nocode.json"),
            r#"{"mcp":{"servers":{"s":{"command":"root"},"rootonly":{"command":"r"}}}}"#,
        );
        write(
            &root.join(".nocode/config.json"),
            r#"{"mcp":{"servers":{"s":{"command":"root-dot"}}}}"#,
        );
        write(
            &inner.join("nocode.json"),
            r#"{"mcp":{"servers":{"s":{"command":"inner"}}}}"#,
        );

        let home = tempfile::tempdir().unwrap();
        let loaded = load(&options(home.path(), &inner));
        assert_eq!(loaded.mcp.servers["s"].command, "inner");
        assert!(loaded.mcp.servers.contains_key("rootonly"));
        assert!(!loaded.mcp.servers.contains_key("outside"));
        assert_eq!(
            loaded.project_paths,
            vec![
                root.join("nocode.json"),
                root.join(".nocode/config.json"),
                inner.join("nocode.json"),
            ]
        );
    }

    #[test]
    fn git_file_marker_counts_and_no_marker_means_cwd_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("wt");
        let inner = root.join("x");
        fs::create_dir_all(&inner).unwrap();
        fs::write(root.join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert_eq!(
            worktree_directories(&inner),
            vec![root.clone(), inner.clone()]
        );

        let lone = tmp.path().join("lone/deep");
        fs::create_dir_all(&lone).unwrap();
        // tmp 上方没有 .git 的前提：系统临时目录不在仓库内
        if !worktree_directories(&lone)
            .iter()
            .any(|d| d.join(".git").exists())
        {
            assert_eq!(worktree_directories(&lone), vec![lone.clone()]);
        }
    }

    #[test]
    fn user_mcp_shadows_project_and_project_cannot_touch_permission() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(cwd.join(".git")).unwrap();
        let home = tmp.path().join("home");
        write(
            &home.join("cli/config.json"),
            r#"{
                "mcp": {"servers": {"same": {"command": "user"}, "useronly": {"command": "u"}}},
                "skill": {"/a/SKILL.md": {"enable": false}},
                "permission": {"mode": "plan", "allowedTools": ["Read"]}
            }"#,
        );
        write(
            &cwd.join("nocode.json"),
            r#"{
                "mcp": {"servers": {"same": {"command": "project"}, "projonly": {"command": "p"}}},
                "skill": {"/a/SKILL.md": {"enable": true}, "/b/SKILL.md": {"enable": false}},
                "permission": {"mode": "yolo"}
            }"#,
        );
        let loaded = load(&options(&home, &cwd));
        assert_eq!(loaded.mcp.servers["same"].command, "user");
        assert_eq!(loaded.mcp_sources["same"], McpServerSource::User);
        assert_eq!(loaded.mcp_sources["projonly"], McpServerSource::Project);
        assert_eq!(loaded.mcp_sources["useronly"], McpServerSource::User);
        // 项目 schema 不含 permission：项目文件不能放宽权限
        assert_eq!(loaded.permission.mode, Some(PermissionModeConfig::Plan));
        assert_eq!(
            loaded.permission.allowed_tools,
            Some(vec!["Read".to_string()])
        );
        // skill 覆盖逐键合并，项目在后
        assert_eq!(
            loaded
                .disabled_skill_paths()
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["/b/SKILL.md"]
        );
        assert_eq!(
            loaded.mcp_source_paths["projonly"],
            vec![cwd.join("nocode.json")]
        );
    }

    #[test]
    fn project_stdio_cwd_is_absolute_against_config_base_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(cwd.join(".git")).unwrap();
        write(
            &cwd.join(".nocode/config.json"),
            r#"{"mcp":{"servers":{
                "a":{"command":"x"},
                "b":{"command":"x","cwd":"tools/../srv"},
                "c":{"command":"x","cwd":"/abs"},
                "d":{"url":"https://x.example"}
            }}}"#,
        );
        let home = tempfile::tempdir().unwrap();
        let loaded = load(&options(home.path(), &cwd));
        let servers = &loaded.mcp.servers;
        assert_eq!(servers["a"].cwd.as_deref(), Some(cwd.to_str().unwrap()));
        assert_eq!(
            servers["b"].cwd.as_deref(),
            Some(cwd.join("srv").to_str().unwrap())
        );
        assert_eq!(servers["c"].cwd.as_deref(), Some("/abs"));
        assert_eq!(servers["d"].cwd, None);
    }

    #[test]
    fn agents_mcp_applies_only_without_project_servers() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(cwd.join(".git")).unwrap();
        let agents = cwd.join(".agents/mcp.json");
        write(
            &agents,
            r#"{"mcpServers":{
                "fallback":{"command":"f"},
                "shadowed":{"command":"agents"},
                "broken":{"args":[]}
            }}"#,
        );
        let home = tmp.path().join("home");
        write(
            &home.join("cli/config.json"),
            r#"{"mcp":{"servers":{"shadowed":{"command":"user"}}}}"#,
        );

        let loaded = load(&options(&home, &cwd));
        assert_eq!(loaded.mcp.servers["fallback"].command, "f");
        assert_eq!(loaded.mcp_sources["fallback"], McpServerSource::Project);
        assert_eq!(loaded.mcp_source_paths["fallback"], vec![agents.clone()]);
        // 用户声明不被回退文件替换
        assert_eq!(loaded.mcp.servers["shadowed"].command, "user");
        assert!(!loaded.mcp.servers.contains_key("broken"));
        assert!(loaded
            .diagnostics
            .iter()
            .any(|d| d.path.as_deref() == Some("mcpServers.broken")));

        // 项目文件声明了 server：回退不生效
        write(
            &cwd.join("nocode.json"),
            r#"{"mcp":{"servers":{"proj":{"command":"p"}}}}"#,
        );
        let loaded = load(&options(&home, &cwd));
        assert!(loaded.mcp.servers.contains_key("proj"));
        assert!(!loaded.mcp.servers.contains_key("fallback"));

        // 项目条目写坏：回退同样不生效
        write(
            &cwd.join("nocode.json"),
            r#"{"mcp":{"servers":{"proj":{"args":[]}}}}"#,
        );
        let loaded = load(&options(&home, &cwd));
        assert!(!loaded.mcp.servers.contains_key("fallback"));
    }

    #[test]
    fn toml_servers_sit_between_project_and_user_json() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(cwd.join(".git")).unwrap();
        write(
            &cwd.join("nocode.json"),
            r#"{"mcp":{"servers":{"a":{"command":"project"},"b":{"command":"project"}}}}"#,
        );
        let home = tmp.path().join("home");
        write(
            &home.join("cli/config.json"),
            r#"{"mcp":{"servers":{"b":{"command":"json"}}}}"#,
        );
        let toml_entry = |command: &str| McpServerEntry {
            command: command.to_string(),
            ..Default::default()
        };
        let toml = McpConfig {
            servers: BTreeMap::from([
                ("a".to_string(), toml_entry("toml")),
                ("b".to_string(), toml_entry("toml")),
                ("c".to_string(), toml_entry("toml")),
            ]),
        };
        let mut opts = options(&home, &cwd);
        opts.toml_mcp = Some(toml);
        let loaded = load(&opts);
        assert_eq!(loaded.mcp.servers["a"].command, "toml");
        assert_eq!(loaded.mcp.servers["b"].command, "json");
        assert_eq!(loaded.mcp.servers["c"].command, "toml");
    }

    #[test]
    fn env_layer_wins_for_regular_sections() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(
            &home.join("cli/config.json"),
            r#"{"network":{"httpProxy":"http://user","noProxy":"keep"},"toolConcurrency":{"maxConcurrency":2}}"#,
        );
        let mut opts = options(home, home);
        opts.env = Some(BTreeMap::from([
            ("NOCODE_HTTP_PROXY".to_string(), "http://env".to_string()),
            ("NOCODE_TIMEOUT".to_string(), "12".to_string()),
            ("NOCODE_MAX_TOOL_CONCURRENCY".to_string(), "7".to_string()),
            ("NOCODE_LOG_FORMAT".to_string(), "JSON".to_string()),
            ("NOCODE_STORAGE_DIR".to_string(), "/data".to_string()),
            ("OTHER_HTTP_PROXY".to_string(), "http://no".to_string()),
        ]));
        let loaded = load(&opts);
        assert_eq!(
            loaded.network.http_proxy,
            Some(NonEmptyString("http://env".to_string()))
        );
        assert_eq!(
            loaded.network.no_proxy,
            Some(NonEmptyString("keep".to_string()))
        );
        assert_eq!(loaded.network.timeout, Some(PositiveNumber(12.0)));
        assert_eq!(
            loaded.tool_concurrency.max_concurrency,
            Some(PositiveNumber(7.0))
        );
        assert_eq!(loaded.logging.format, Some(LogFormat::Json));
        assert_eq!(
            loaded.storage.dir,
            Some(NonEmptyString("/data".to_string()))
        );
    }

    #[test]
    fn plugins_sections_are_ignored_without_failing_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(cwd.join(".git")).unwrap();
        let home = tmp.path().join("home");
        write(
            &home.join("cli/config.json"),
            r#"{"plugins":{"dirs":"not-a-list","enabledPlugins":{"a@m":"yes"}},"memory":{"use":false}}"#,
        );
        write(
            &cwd.join("nocode.json"),
            r#"{"plugins":42,"skill":{"/abs/SKILL.md":{"enable":false}}}"#,
        );
        let loaded = load(&options(&home, &cwd));
        assert_eq!(loaded.memory.use_memory, Some(false));
        assert!(loaded.skill_overrides.contains_key("/abs/SKILL.md"));
        assert!(
            loaded
                .diagnostics
                .iter()
                .all(|d| !d.message.contains("plugins")),
            "{:?}",
            loaded.diagnostics
        );
    }

    #[test]
    fn invalid_project_file_only_skips_that_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(cwd.join(".git")).unwrap();
        write(&cwd.join("nocode.json"), "[]");
        write(
            &cwd.join(".nocode/config.json"),
            r#"{"mcp":{"servers":{"ok":{"command":"x"}}}}"#,
        );
        let home = tempfile::tempdir().unwrap();
        let loaded = load(&options(home.path(), &cwd));
        assert!(loaded.mcp.servers.contains_key("ok"));
        assert_eq!(loaded.project_paths, vec![cwd.join(".nocode/config.json")]);
        assert_eq!(loaded.diagnostics[0].code, CODE_FILE_INVALID);
        assert_eq!(
            loaded.diagnostics[0].file_path,
            Some(cwd.join("nocode.json"))
        );
    }

    #[test]
    fn locale_patch_keeps_other_fields_and_is_private() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cli/config.json");
        update_ui_locale(&path, UiLocale::ZhCn).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&fs::read_to_string(&path).unwrap()).unwrap(),
            json!({"ui": {"locale": "zh-CN"}})
        );

        write(&path, r#"{"custom":{"keep":1},"ui":{"theme":"dark"}}"#);
        update_ui_locale(&path, UiLocale::Auto).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({"custom": {"keep": 1}, "ui": {"theme": "dark", "locale": "auto"}})
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn locale_patch_refuses_unparseable_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        write(&path, "{broken");
        assert!(update_ui_locale(&path, UiLocale::EnUs).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{broken");
    }
}
