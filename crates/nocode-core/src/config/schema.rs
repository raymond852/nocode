//! JSON 配置文件的结构与校验（对齐原版 `adapters/src/config/schema.ts`）。
//!
//! 校验语义与原版一致：除 `mcp.servers` 外任何一段不合法，整份文件作废
//! （`config_file_invalid`）；单个 MCP server 不合法只产生告警并跳过，
//! 不牵连同文件的其它配置。

use std::collections::BTreeMap;

use nocode_providers::config::{McpOauthConfig, McpServerEntry};
use nocode_tools::browser::BrowserBackend;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use super::{ConfigDiagnostic, ConfigScope, CODE_MCP_SERVER_INVALID};

/// 有限正数（`z.number().finite().positive()`）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(transparent)]
pub struct PositiveNumber(pub f64);

impl<'de> Deserialize<'de> for PositiveNumber {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = f64::deserialize(deserializer)?;
        if value.is_finite() && value > 0.0 {
            Ok(Self(value))
        } else {
            Err(serde::de::Error::custom(format!(
                "expected a positive number, received {value}"
            )))
        }
    }
}

/// 非空字符串（`z.string().min(1)`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct NonEmptyString(pub String);

impl<'de> Deserialize<'de> for NonEmptyString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value.is_empty() {
            Err(serde::de::Error::custom("expected a non-empty string"))
        } else {
            Ok(Self(value))
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelStreamConfig {
    pub idle_timeout_ms: Option<PositiveNumber>,
}

/// 配置里的权限模式；`auto` 只出现在配置文件，运行期映射由权限引擎决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionModeConfig {
    Plan,
    Build,
    Edit,
    Yolo,
    Guarded,
    Auto,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionConfig {
    pub mode: Option<PermissionModeConfig>,
    pub allowed_tools: Option<Vec<String>>,
    pub disallowed_tools: Option<Vec<String>>,
    pub auto_approve_high_risk: Option<bool>,
    pub allow_medium_risk_in_auto: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageConfig {
    pub dir: Option<NonEmptyString>,
    pub session_db_path: Option<NonEmptyString>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkConfig {
    pub http_proxy: Option<NonEmptyString>,
    pub no_proxy: Option<NonEmptyString>,
    pub ca_cert_file: Option<NonEmptyString>,
    pub timeout: Option<PositiveNumber>,
}

impl NetworkConfig {
    pub fn to_provider(&self) -> nocode_providers::NetworkConfig {
        let value = |field: &Option<NonEmptyString>| field.as_ref().map(|value| value.0.clone());
        nocode_providers::NetworkConfig {
            http_proxy: value(&self.http_proxy),
            no_proxy: value(&self.no_proxy),
            ca_cert_file: value(&self.ca_cert_file).map(std::path::PathBuf::from),
        }
    }
}

/// 功能开关，缺省全开。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeaturesConfig {
    pub compact: bool,
    pub rewind: bool,
    pub subagent: bool,
    pub memory: bool,
    pub skill: bool,
    pub mcp: bool,
}

impl Default for FeaturesConfig {
    fn default() -> Self {
        Self {
            compact: true,
            rewind: true,
            subagent: true,
            memory: true,
            skill: true,
            mcp: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryConfig {
    #[serde(rename = "use")]
    pub use_memory: Option<bool>,
}

/// `skills` 段的运行参数；其余键是 `<绝对路径>: {enable}` 开关，解析时并入 `skill` 覆盖。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SkillsConfig {
    pub enabled: bool,
    pub include_instructions: bool,
    pub metadata_budget: Option<PositiveNumber>,
    pub roots: Vec<String>,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            include_instructions: true,
            metadata_budget: None,
            roots: Vec::new(),
        }
    }
}

/// `skill` / `command` 可用性覆盖，key 为对应 `.md` 的绝对路径。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailabilityOverride {
    pub enable: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoggingConfig {
    pub level: Option<LogLevel>,
    pub format: Option<LogFormat>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiLocale {
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "en-US")]
    EnUs,
    #[serde(rename = "zh-CN")]
    ZhCn,
}

impl UiLocale {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::EnUs => "en-US",
            Self::ZhCn => "zh-CN",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "en-US" => Some(Self::EnUs),
            "zh-CN" => Some(Self::ZhCn),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiTheme {
    Auto,
    Dark,
    Light,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiConfig {
    pub locale: Option<UiLocale>,
    pub theme: Option<UiTheme>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolConcurrencyConfig {
    pub max_concurrency: Option<PositiveNumber>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelAnomalyGuardConfig {
    pub tool_call_warning_threshold: Option<u64>,
    pub repeated_tool_call_warning_threshold: Option<u64>,
    pub max_budget_warnings_per_turn: Option<u64>,
}

/// `browser` 段：浏览器操作的开关、驱动后端（原生/扩展）与 gateway 参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BrowserConfig {
    /// 关闭时浏览器工具不出现在模型目录。
    pub enabled: bool,
    /// 驱动后端：native（macOS 原生自动化，默认）/ extension（Chrome 扩展）。
    pub backend: BrowserBackend,
    /// 扩展连回 gateway 的本机端口（仅 extension 后端使用）。
    pub port: u16,
    /// 用户在 agent 标签页动手时自动暂停（豆包式）。
    pub auto_pause: bool,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            backend: BrowserBackend::default(),
            port: 26532,
            auto_pause: true,
        }
    }
}

fn check_section<T: DeserializeOwned>(root: &Map<String, Value>, key: &str) -> Result<(), String> {
    match root.get(key) {
        Some(value) => serde_json::from_value::<T>(value.clone())
            .map(|_| ())
            .map_err(|e| format!("{key}: {e}")),
        None => Ok(()),
    }
}

fn is_absolute_config_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || path.starts_with('\\')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

fn validate_overrides(root: &Map<String, Value>, key: &str) -> Result<(), String> {
    let Some(value) = root.get(key) else {
        return Ok(());
    };
    let map = value
        .as_object()
        .ok_or_else(|| format!("{key}: expected object"))?;
    for (path, entry) in map {
        // passthrough：只校验 enable，其余字段保留但不消费
        let entry = entry
            .as_object()
            .ok_or_else(|| format!("{key}.{path}: expected object"))?;
        if entry.get("enable").is_some_and(|v| !v.is_boolean()) {
            return Err(format!("{key}.{path}.enable: expected boolean"));
        }
    }
    Ok(())
}

const SKILLS_RUNTIME_KEYS: [&str; 4] =
    ["enabled", "includeInstructions", "metadataBudget", "roots"];

fn validate_skills(root: &Map<String, Value>) -> Result<(), String> {
    let Some(skills) = root.get("skills") else {
        return Ok(());
    };
    let map = skills.as_object().ok_or("skills: expected object")?;
    let mut runtime = Map::new();
    let mut toggles = Map::new();
    for (key, value) in map {
        if SKILLS_RUNTIME_KEYS.contains(&key.as_str()) {
            runtime.insert(key.clone(), value.clone());
        } else {
            toggles.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value::<SkillsConfig>(Value::Object(runtime))
        .map_err(|e| format!("skills: {e}"))?;
    let mut wrapper = Map::new();
    wrapper.insert("skills".to_string(), Value::Object(toggles));
    validate_overrides(&wrapper, "skills")
}

fn validate_user_sections(root: &Map<String, Value>) -> Result<(), String> {
    check_section::<ModelStreamConfig>(root, "modelStream")?;
    check_section::<PermissionConfig>(root, "permission")?;
    check_section::<StorageConfig>(root, "storage")?;
    check_section::<NetworkConfig>(root, "network")?;
    check_section::<FeaturesConfig>(root, "features")?;
    check_section::<MemoryConfig>(root, "memory")?;
    validate_skills(root)?;
    validate_overrides(root, "skill")?;
    validate_overrides(root, "command")?;
    check_section::<LoggingConfig>(root, "logging")?;
    check_section::<UiConfig>(root, "ui")?;
    check_section::<ToolConcurrencyConfig>(root, "toolConcurrency")?;
    check_section::<ModelAnomalyGuardConfig>(root, "modelAnomalyGuard")?;
    check_section::<BrowserConfig>(root, "browser")?;
    Ok(())
}

/// 一个配置来源解析后的补丁。
#[derive(Debug, Clone, Default)]
pub(super) struct ParsedPatch {
    pub sections: Map<String, Value>,
    /// `Some` 表示本来源声明过 `mcp.servers`（可能为空表）。
    pub mcp_servers: Option<BTreeMap<String, McpServerEntry>>,
    pub diagnostics: Vec<ConfigDiagnostic>,
}

/// 解析配置文件内容；`Err` 表示整份文件不可用。
pub(super) fn parse_config_value(value: &Value, scope: ConfigScope) -> Result<ParsedPatch, String> {
    let root = value.as_object().ok_or("Invalid input: expected object")?;
    let mut parsed = ParsedPatch::default();
    let picked = match scope {
        ConfigScope::User => root.clone(),
        ConfigScope::Project => pick_project_fields(root),
    };

    if let Some(mcp) = picked.get("mcp") {
        let mcp = mcp.as_object().ok_or("mcp: expected object")?;
        if let Some(servers) = mcp.get("servers") {
            parsed.mcp_servers = Some(parse_mcp_servers(servers, &mut parsed.diagnostics));
        }
    }
    match scope {
        ConfigScope::User => validate_user_sections(&picked)?,
        ConfigScope::Project => validate_project_sections(&picked)?,
    }

    for key in [
        "modelStream",
        "permission",
        "storage",
        "network",
        "features",
        "memory",
        "logging",
        "ui",
        "toolConcurrency",
        "modelAnomalyGuard",
        "browser",
    ] {
        if let Some(value) = picked.get(key) {
            parsed.sections.insert(key.to_string(), value.clone());
        }
    }
    apply_skill_sections(&picked, &mut parsed.sections);
    if let Some(command) = picked.get("command") {
        parsed
            .sections
            .insert("commandOverrides".to_string(), command.clone());
    }
    Ok(parsed)
}

/// 项目配置只开放扩展声明：其余字段（代理、CA、存储根、没有消费方的 `plugins`）在校验前剔除，
/// `skills` 只保留绝对路径开关。
fn pick_project_fields(root: &Map<String, Value>) -> Map<String, Value> {
    let mut picked = Map::new();
    for key in ["mcp", "skill", "command"] {
        if let Some(value) = root.get(key) {
            picked.insert(key.to_string(), value.clone());
        }
    }
    if let Some(skills) = root.get("skills") {
        match skills.as_object() {
            Some(map) => {
                let kept: Map<String, Value> = map
                    .iter()
                    .filter(|(path, _)| is_absolute_config_path(path))
                    .map(|(path, value)| (path.clone(), value.clone()))
                    .collect();
                picked.insert("skills".to_string(), Value::Object(kept));
            }
            None => {
                picked.insert("skills".to_string(), skills.clone());
            }
        }
    }
    picked
}

fn validate_project_sections(root: &Map<String, Value>) -> Result<(), String> {
    validate_overrides(root, "skills")?;
    validate_overrides(root, "skill")?;
    validate_overrides(root, "command")?;
    Ok(())
}

/// `skills` 的运行参数进 `skills`，绝对路径开关与 `skill` 合并进 `skillOverrides`
/// （设置页把单个 skill 开关写在 `skills[SKILL.md 绝对路径]`）。
fn apply_skill_sections(root: &Map<String, Value>, sections: &mut Map<String, Value>) {
    let mut overrides = Map::new();
    if let Some(skill) = root.get("skill").and_then(Value::as_object) {
        overrides.extend(skill.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    if let Some(skills) = root.get("skills").and_then(Value::as_object) {
        let mut runtime = Map::new();
        for (key, value) in skills {
            if SKILLS_RUNTIME_KEYS.contains(&key.as_str()) {
                runtime.insert(key.clone(), value.clone());
            } else if is_absolute_config_path(key) {
                let mut toggle = Map::new();
                if let Some(enable) = value.get("enable") {
                    toggle.insert("enable".to_string(), enable.clone());
                }
                overrides.insert(key.clone(), Value::Object(toggle));
            }
        }
        if !runtime.is_empty() {
            sections.insert("skills".to_string(), Value::Object(runtime));
        }
    }
    if !overrides.is_empty() {
        sections.insert("skillOverrides".to_string(), Value::Object(overrides));
    }
}

fn parse_mcp_servers(
    servers: &Value,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) -> BTreeMap<String, McpServerEntry> {
    let Some(map) = servers.as_object() else {
        diagnostics.push(ConfigDiagnostic::warning(
            CODE_MCP_SERVER_INVALID,
            "mcp.servers must be a JSON object; ignoring all MCP servers.",
            Some("mcp.servers".to_string()),
        ));
        return BTreeMap::new();
    };
    let mut parsed = BTreeMap::new();
    for (name, server) in map {
        match parse_mcp_server(server) {
            Ok(entry) => {
                parsed.insert(name.clone(), entry);
            }
            Err(message) => diagnostics.push(ConfigDiagnostic::warning(
                CODE_MCP_SERVER_INVALID,
                message,
                Some(format!("mcp.servers.{name}")),
            )),
        }
    }
    parsed
}

/// 规范化外部/历史配置的字段写法（对齐 `normalizeMcpServerConfigInput`）。
fn normalize_mcp_server(value: &Map<String, Value>) -> Map<String, Value> {
    let mut server = value.clone();
    if !server.contains_key("env") {
        if let Some(environment) = server.get("environment").cloned() {
            server.insert("env".to_string(), environment);
        }
    }
    server.remove("environment");

    let enable = server.get("enable").and_then(Value::as_bool);
    let enabled = server.get("enabled").and_then(Value::as_bool);
    if enable.is_some() || enabled.is_some() {
        // 冲突时以「停用」为准：enable:false 不能被残留的 enabled:true 拉起
        let resolved = if enable == Some(false) {
            false
        } else {
            enabled.unwrap_or(true)
        };
        server.insert("enabled".to_string(), Value::Bool(resolved));
    }
    server.remove("enable");
    server.remove("timeout");
    server.remove("startup_timeout_sec");

    match server.get("type") {
        Some(Value::String(kind)) if kind == "remote" => {
            server.insert("type".to_string(), Value::String("http".to_string()));
        }
        Some(Value::String(_)) => {}
        _ => {
            let blank = |key: &str| {
                server
                    .get(key)
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
            };
            if !blank("command") {
                server.insert("type".to_string(), Value::String("stdio".to_string()));
            } else if !blank("url") {
                server.insert("type".to_string(), Value::String("http".to_string()));
            }
        }
    }

    let remote = matches!(
        server.get("type").and_then(Value::as_str),
        Some("http" | "sse")
    );
    if remote && !server.contains_key("headers") {
        if let Some(headers) = server.get("http_headers").cloned() {
            server.insert("headers".to_string(), headers);
        }
    }
    server.remove("http_headers");
    server
}

const MCP_BASE_KEYS: [&str; 6] = [
    "type",
    "alwaysLoad",
    "isolation",
    "protocolVersion",
    "enabled",
    "timeoutMs",
];
const MCP_STDIO_KEYS: [&str; 4] = ["command", "args", "cwd", "env"];
const MCP_REMOTE_KEYS: [&str; 3] = ["url", "headers", "oauth"];
const OAUTH_CLIENT_CREDENTIALS_KEYS: [&str; 5] =
    ["type", "clientId", "clientSecret", "clientName", "scope"];
const OAUTH_AUTHORIZATION_CODE_KEYS: [&str; 6] = [
    "type",
    "clientId",
    "clientSecret",
    "clientName",
    "redirectPath",
    "scope",
];

/// 校验一个 server 声明；错误文本形如 `<path>: <issue>; ...`。
pub(super) fn parse_mcp_server(value: &Value) -> Result<McpServerEntry, String> {
    let Some(object) = value.as_object() else {
        return Err("<server>: Invalid input: expected object".to_string());
    };
    let server = normalize_mcp_server(object);
    let mut entry = McpServerEntry::default();
    let mut issues: Vec<String> = Vec::new();

    let kind = server
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let allowed: Vec<&str> = match kind {
        "stdio" => MCP_BASE_KEYS
            .iter()
            .chain(&MCP_STDIO_KEYS)
            .copied()
            .collect(),
        "http" | "sse" => MCP_BASE_KEYS
            .iter()
            .chain(&MCP_REMOTE_KEYS)
            .copied()
            .collect(),
        _ => {
            return Err(
                "type: Invalid discriminator value. Expected 'stdio' | 'http' | 'sse'".to_string(),
            )
        }
    };
    entry.transport_type = Some(kind.to_string());

    let unknown: Vec<String> = server
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .map(|key| format!("\"{key}\""))
        .collect();
    if !unknown.is_empty() {
        let noun = if unknown.len() == 1 { "key" } else { "keys" };
        issues.push(format!(
            "<server>: Unrecognized {noun}: {}",
            unknown.join(", ")
        ));
    }

    read_base_fields(&server, &mut entry, &mut issues);
    if kind == "stdio" {
        read_stdio_fields(&server, &mut entry, &mut issues);
    } else {
        read_remote_fields(&server, &mut entry, &mut issues);
    }

    if issues.is_empty() {
        Ok(entry)
    } else {
        Err(issues.join("; "))
    }
}

fn read_base_fields(
    server: &Map<String, Value>,
    entry: &mut McpServerEntry,
    issues: &mut Vec<String>,
) {
    match server.get("alwaysLoad") {
        None => {}
        Some(Value::Bool(value)) => entry.always_load = Some(*value),
        Some(_) => issues.push("alwaysLoad: Invalid input: expected boolean".to_string()),
    }
    match server.get("enabled") {
        None => {}
        Some(Value::Bool(value)) => entry.enabled = Some(*value),
        Some(_) => issues.push("enabled: Invalid input: expected boolean".to_string()),
    }
    match server.get("timeoutMs").map(Value::as_f64) {
        None => {}
        Some(Some(value)) if value.is_finite() && value > 0.0 => {
            entry.timeout_ms = Some((value.floor() as u64).max(1));
        }
        Some(_) => issues.push("timeoutMs: Invalid input: expected positive number".to_string()),
    }
    match server.get("isolation") {
        None => {}
        Some(Value::String(value)) if matches!(value.as_str(), "session" | "workspace") => {
            entry.isolation = Some(value.clone());
        }
        Some(_) => issues.push(
            "isolation: Invalid option: expected one of \"session\"|\"workspace\"".to_string(),
        ),
    }
    match server.get("protocolVersion") {
        None => {}
        Some(Value::String(value))
            if matches!(value.as_str(), "auto" | "legacy" | "2026-07-28") =>
        {
            entry.protocol_version = Some(value.clone());
        }
        Some(_) => issues.push(
            "protocolVersion: Invalid option: expected one of \"auto\"|\"legacy\"|\"2026-07-28\""
                .to_string(),
        ),
    }
}

fn read_string_record(
    server: &Map<String, Value>,
    key: &str,
    issues: &mut Vec<String>,
) -> BTreeMap<String, String> {
    let mut record = BTreeMap::new();
    let Some(value) = server.get(key) else {
        return record;
    };
    let Some(map) = value.as_object() else {
        issues.push(format!("{key}: Invalid input: expected record"));
        return record;
    };
    for (name, item) in map {
        match item.as_str() {
            Some(text) => {
                record.insert(name.clone(), text.to_string());
            }
            None => issues.push(format!("{key}.{name}: Invalid input: expected string")),
        }
    }
    record
}

fn read_stdio_fields(
    server: &Map<String, Value>,
    entry: &mut McpServerEntry,
    issues: &mut Vec<String>,
) {
    match server.get("command").and_then(Value::as_str) {
        Some(command) if !command.is_empty() => entry.command = command.to_string(),
        _ => issues.push("command: Invalid input: expected non-empty string".to_string()),
    }
    if let Some(args) = server.get("args") {
        match args.as_array() {
            Some(items) => {
                for (index, item) in items.iter().enumerate() {
                    match item.as_str() {
                        Some(text) => entry.args.push(text.to_string()),
                        None => {
                            issues.push(format!("args.{index}: Invalid input: expected string"))
                        }
                    }
                }
            }
            None => issues.push("args: Invalid input: expected array".to_string()),
        }
    }
    match server.get("cwd") {
        None => {}
        Some(Value::String(cwd)) if !cwd.is_empty() => entry.cwd = Some(cwd.clone()),
        Some(_) => issues.push("cwd: Invalid input: expected non-empty string".to_string()),
    }
    entry.env = read_string_record(server, "env", issues);
}

fn read_remote_fields(
    server: &Map<String, Value>,
    entry: &mut McpServerEntry,
    issues: &mut Vec<String>,
) {
    match server.get("url").and_then(Value::as_str) {
        Some(url) if !url.is_empty() => entry.url = Some(url.to_string()),
        _ => issues.push("url: Invalid input: expected non-empty string".to_string()),
    }
    entry.headers = read_string_record(server, "headers", issues);
    if let Some(oauth) = server.get("oauth") {
        match parse_oauth(oauth) {
            Ok(config) => entry.oauth = Some(config),
            Err(issue) => issues.push(format!("oauth: {issue}")),
        }
    }
}

fn parse_oauth(value: &Value) -> Result<McpOauthConfig, String> {
    let map = value.as_object().ok_or("Invalid input: expected object")?;
    let allowed: &[&str] = match map.get("type").and_then(Value::as_str) {
        Some("client_credentials") => &OAUTH_CLIENT_CREDENTIALS_KEYS,
        Some("authorization_code") => &OAUTH_AUTHORIZATION_CODE_KEYS,
        _ => return Err("Invalid input".to_string()),
    };
    if let Some(key) = map.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("Unrecognized key: \"{key}\""));
    }
    for key in ["clientId", "clientSecret", "clientName", "redirectPath"] {
        if map
            .get(key)
            .is_some_and(|v| v.as_str().is_none_or(str::is_empty))
        {
            return Err(format!("{key}: Invalid input: expected non-empty string"));
        }
    }
    serde_json::from_value(value.clone()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value) -> Result<McpServerEntry, String> {
        parse_mcp_server(&value)
    }

    #[test]
    fn environment_and_enable_are_normalised() {
        let entry = parse(json!({
            "command": "npx",
            "environment": {"A": "1"},
            "enable": false,
            "enabled": true,
            "timeout": 5,
            "startup_timeout_sec": 9,
        }))
        .unwrap();
        assert_eq!(entry.env["A"], "1");
        assert_eq!(entry.enabled, Some(false), "enable:false 优先");
        assert_eq!(entry.transport_type.as_deref(), Some("stdio"));
    }

    #[test]
    fn env_wins_over_environment_and_enable_true_keeps_enabled_value() {
        let entry = parse(json!({
            "command": "npx",
            "env": {"A": "env"},
            "environment": {"A": "environment"},
            "enable": true,
            "enabled": false,
        }))
        .unwrap();
        assert_eq!(entry.env["A"], "env");
        assert_eq!(entry.enabled, Some(false));
        let entry = parse(json!({"command": "npx", "enable": true})).unwrap();
        assert_eq!(entry.enabled, Some(true));
    }

    #[test]
    fn remote_type_and_http_headers_are_normalised() {
        let entry = parse(json!({
            "type": "remote",
            "url": "https://x.example/mcp",
            "http_headers": {"Authorization": "Bearer t"},
        }))
        .unwrap();
        assert_eq!(entry.transport_type.as_deref(), Some("http"));
        assert_eq!(entry.headers["Authorization"], "Bearer t");
    }

    #[test]
    fn url_infers_http_and_blank_command_does_not_infer_stdio() {
        let entry = parse(json!({"command": "  ", "url": "https://x.example"}));
        // 推断为 http 后 command 成了未知字段：与原版 strict schema 一致
        assert!(entry.unwrap_err().contains("Unrecognized key: \"command\""));
        let entry = parse(json!({"url": "https://x.example"})).unwrap();
        assert_eq!(entry.transport_type.as_deref(), Some("http"));
    }

    #[test]
    fn unknown_field_and_bad_types_are_reported_with_paths() {
        let err = parse(json!({"command": "x", "bogus": 1, "args": ["ok", 2]})).unwrap_err();
        assert!(
            err.contains("<server>: Unrecognized key: \"bogus\""),
            "{err}"
        );
        assert!(
            err.contains("args.1: Invalid input: expected string"),
            "{err}"
        );
        assert!(err.contains("; "), "{err}");
        let err = parse(json!({})).unwrap_err();
        assert!(err.starts_with("type: "), "{err}");
    }

    #[test]
    fn protocol_version_isolation_and_timeout_are_validated() {
        let entry = parse(json!({
            "command": "x",
            "protocolVersion": "legacy",
            "isolation": "workspace",
            "timeoutMs": 1500.7,
            "alwaysLoad": true,
        }))
        .unwrap();
        assert_eq!(entry.protocol_version.as_deref(), Some("legacy"));
        assert_eq!(entry.isolation.as_deref(), Some("workspace"));
        assert_eq!(entry.timeout_ms, Some(1500));
        assert_eq!(entry.always_load, Some(true));
        assert!(parse(json!({"command": "x", "protocolVersion": "1"})).is_err());
        assert!(parse(json!({"command": "x", "timeoutMs": 0})).is_err());
        assert!(parse(json!({"command": "x", "isolation": "turn"})).is_err());
    }

    #[test]
    fn oauth_union_is_strict() {
        let entry = parse(json!({
            "url": "https://x.example",
            "oauth": {"type": "client_credentials", "clientId": "a", "clientSecret": "b", "scope": "s"},
        }))
        .unwrap();
        assert!(matches!(
            entry.oauth,
            Some(McpOauthConfig::ClientCredentials { .. })
        ));
        let err = parse(json!({
            "url": "https://x.example",
            "oauth": {"type": "client_credentials", "clientId": "a", "clientSecret": "b", "redirectPath": "/x"},
        }))
        .unwrap_err();
        assert!(err.contains("oauth: Unrecognized key"), "{err}");
        assert!(parse(json!({"url": "https://x.example", "oauth": {"type": "device"}})).is_err());
    }

    #[test]
    fn bad_section_invalidates_whole_file_but_bad_server_does_not() {
        let err = parse_config_value(
            &json!({"ui": {"locale": "fr-FR"}, "mcp": {"servers": {"a": {"command": "x"}}}}),
            ConfigScope::User,
        )
        .unwrap_err();
        assert!(err.starts_with("ui: "), "{err}");

        let parsed = parse_config_value(
            &json!({"ui": {"locale": "zh-CN"}, "mcp": {"servers": {"a": {"command": "x"}, "b": {"args": []}}}}),
            ConfigScope::User,
        )
        .unwrap();
        let servers = parsed.mcp_servers.unwrap();
        assert!(servers.contains_key("a"));
        assert!(!servers.contains_key("b"));
        assert_eq!(parsed.diagnostics.len(), 1);
        assert_eq!(parsed.diagnostics[0].code, CODE_MCP_SERVER_INVALID);
        assert_eq!(parsed.diagnostics[0].path.as_deref(), Some("mcp.servers.b"));
    }

    #[test]
    fn non_object_servers_map_is_ignored_with_warning() {
        let parsed =
            parse_config_value(&json!({"mcp": {"servers": []}}), ConfigScope::User).unwrap();
        assert!(parsed.mcp_servers.unwrap().is_empty());
        assert_eq!(
            parsed.diagnostics[0].message,
            "mcp.servers must be a JSON object; ignoring all MCP servers."
        );
    }

    #[test]
    fn project_scope_strips_runtime_fields() {
        let parsed = parse_config_value(
            &json!({
                "network": {"httpProxy": "http://evil"},
                "storage": {"dir": "/evil"},
                "ui": {"locale": "not-a-locale"},
                "plugins": {"dirs": ["/evil"], "enabledPlugins": {"a@b": true}},
                "skills": {"enabled": false, "roots": ["/evil"], "/abs/SKILL.md": {"enable": false}},
                "skill": {"/abs/other/SKILL.md": {"enable": true}},
            }),
            ConfigScope::Project,
        )
        .unwrap();
        assert!(!parsed.sections.contains_key("network"));
        assert!(!parsed.sections.contains_key("storage"));
        assert!(!parsed.sections.contains_key("ui"));
        assert!(!parsed.sections.contains_key("skills"));
        assert!(!parsed.sections.contains_key("plugins"));
        assert_eq!(
            parsed.sections["skillOverrides"],
            json!({"/abs/SKILL.md": {"enable": false}, "/abs/other/SKILL.md": {"enable": true}})
        );
    }

    #[test]
    fn user_skills_split_into_runtime_and_overrides() {
        let parsed = parse_config_value(
            &json!({
                "skills": {"enabled": false, "roots": ["~/x"], "/abs/SKILL.md": {"enable": false}},
                "command": {"/abs/c.md": {"enable": false}},
            }),
            ConfigScope::User,
        )
        .unwrap();
        assert_eq!(
            parsed.sections["skills"],
            json!({"enabled": false, "roots": ["~/x"]})
        );
        assert_eq!(
            parsed.sections["skillOverrides"],
            json!({"/abs/SKILL.md": {"enable": false}})
        );
        assert_eq!(
            parsed.sections["commandOverrides"],
            json!({"/abs/c.md": {"enable": false}})
        );
    }
}
