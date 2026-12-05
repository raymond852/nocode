//! 提供商配置与注册表：预设 + `config.toml` + 加密凭据。
//!
//! **无 OAuth**：模型接入只有 API Key（`config.toml` 里手写的优先，其次是设置页存进
//! 加密凭据的；不读环境变量。数据目录由 `NOCODE_DATA_DIR` 覆盖，默认 `~/.nocode`）。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

use crate::catalog::{ApiType, Catalog, ModelConfig, ModelQuery, ProviderTemplate};
use crate::error::ProviderError;
use crate::network::NetworkConfig;

/// 已知提供商预设。
#[derive(Debug, Clone)]
pub struct ProviderPreset {
    pub name: &'static str,
    pub kind: ProviderKind,
    pub base_url: &'static str,
    /// 常用模型（`config.toml` 未指定 model 时用第一个）。
    pub default_models: &'static [&'static str],
    /// 是否需要 API Key：本地服务（ollama）不需要。
    pub requires_api_key: bool,
    /// 目录模板；模型规则按它命中。
    pub template_id: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    OpenAiCompatible,
    OpenAiResponses,
}

impl ProviderKind {
    pub fn from_api_type(api_type: ApiType) -> Self {
        match api_type {
            ApiType::AnthropicMessages => Self::Anthropic,
            ApiType::OpenAiChatCompletions => Self::OpenAiCompatible,
            ApiType::OpenAiResponses => Self::OpenAiResponses,
        }
    }

    pub fn api_type(self) -> ApiType {
        match self {
            Self::Anthropic => ApiType::AnthropicMessages,
            Self::OpenAiCompatible => ApiType::OpenAiChatCompletions,
            Self::OpenAiResponses => ApiType::OpenAiResponses,
        }
    }

    /// `config.toml` 的 `kind` 字段；未知值按 OpenAI 兼容处理。
    pub fn parse(value: &str) -> Self {
        match value {
            "anthropic" | "anthropic-messages" => Self::Anthropic,
            "openai-responses" => Self::OpenAiResponses,
            _ => Self::OpenAiCompatible,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiCompatible => "openai",
            Self::OpenAiResponses => "openai-responses",
        }
    }
}

/// 旧配置里的 provider 名 → 目录模板。
const NAMED_PRESETS: &[(&str, &str)] = &[
    ("anthropic", "anthropic"),
    ("openai", "openai"),
    // GLM Coding Plan（原 Z.ai OAuth 通道的 API Key 等价替代）
    ("zai", "zai-standard-api"),
    ("bigmodel", "bigmodel-standard-api"),
    ("deepseek", "deepseek"),
];

fn leak(s: impl Into<String>) -> &'static str {
    Box::leak(s.into().into_boxed_str())
}

fn preset_from_template(name: &str, template: &ProviderTemplate) -> ProviderPreset {
    let models: Vec<&'static str> = template
        .builtin_model_ids
        .iter()
        .map(|m| leak(m.as_str()))
        .collect();
    ProviderPreset {
        name: leak(name),
        kind: ProviderKind::from_api_type(template.api_type),
        base_url: leak(template.base_url.as_str()),
        default_models: Box::leak(models.into_boxed_slice()),
        requires_api_key: true,
        template_id: Some(leak(template.id.as_str())),
    }
}

/// 全部预设：沿用的命名预设 + ollama + 目录里其余模板。进程内只构建一次。
pub fn presets() -> &'static [ProviderPreset] {
    static PRESETS: OnceLock<Vec<ProviderPreset>> = OnceLock::new();
    PRESETS.get_or_init(|| {
        let catalog = Catalog::global();
        let mut out: Vec<ProviderPreset> = NAMED_PRESETS
            .iter()
            .filter_map(|(name, template_id)| {
                catalog
                    .template(template_id)
                    .map(|t| preset_from_template(name, t))
            })
            .collect();
        out.push(ProviderPreset {
            name: "ollama",
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://localhost:11434/v1",
            default_models: &["qwen3-coder"],
            requires_api_key: false,
            template_id: None,
        });
        for template in catalog.templates() {
            if !out
                .iter()
                .any(|p| p.template_id == Some(template.id.as_str()))
            {
                out.push(preset_from_template(&template.id, template));
            }
        }
        out
    })
}

pub fn find_preset(name: &str) -> Option<&'static ProviderPreset> {
    presets().iter().find(|p| p.name == name)
}

/// `config.toml` 结构。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ConfigFile {
    #[serde(default)]
    pub default: Option<DefaultConfig>,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderEntry>,
    /// MCP 服务器声明（`[mcp.servers.<name>]`）。
    #[serde(default)]
    pub mcp: Option<McpConfig>,
    /// 模型请求的出口（`[network]`）。
    #[serde(default)]
    pub network: Option<NetworkEntry>,
}

/// `[network]`：显式代理、例外与自定义根证书。缺省时读 `NOCODE_*` 环境变量。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct NetworkEntry {
    #[serde(default)]
    pub http_proxy: Option<String>,
    #[serde(default)]
    pub no_proxy: Option<String>,
    #[serde(default)]
    pub ca_cert_file: Option<PathBuf>,
}

/// MCP 服务器配置。
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerEntry>,
}

/// MCP 传输类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransportKind {
    Stdio,
    Http,
    Sse,
}

impl McpTransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
            Self::Sse => "sse",
        }
    }
}

/// MCP 第三方 OAuth（对齐原版 `mcpOAuthSchema`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpOauthConfig {
    #[serde(rename_all = "camelCase")]
    ClientCredentials {
        client_id: String,
        client_secret: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    AuthorizationCode {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_secret: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        redirect_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
    },
}

/// 一个 MCP 服务器声明。
///
/// `config.toml` 与 JSON 配置共用这一结构：JSON 入口先经
/// `nocode_core::config` 规范化（`environment`、`enable`、`http_headers` 等旧字段）。
/// stdio 需要 `command`，http/sse 需要 `url`；两者都缺时连接报错。
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct McpServerEntry {
    /// `stdio` / `http` / `sse`；缺省时由 `command` / `url` 推断。
    #[serde(default, rename = "type")]
    pub transport_type: Option<String>,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    /// stdio 工作目录，相对路径按工作区解析。
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default, rename = "timeoutMs", alias = "timeout_ms")]
    pub timeout_ms: Option<u64>,
    #[serde(default, rename = "alwaysLoad", alias = "always_load")]
    pub always_load: Option<bool>,
    /// `session` / `workspace`（连接池隔离粒度）。
    #[serde(default)]
    pub isolation: Option<String>,
    /// `auto` / `legacy` / `2026-07-28`。
    #[serde(default, rename = "protocolVersion", alias = "protocol_version")]
    pub protocol_version: Option<String>,
    #[serde(default)]
    pub oauth: Option<McpOauthConfig>,
}

impl McpServerEntry {
    /// 传输类型：显式 `type` 优先（`remote` 等同 http），否则按 command / url 推断。
    pub fn transport(&self) -> Option<McpTransportKind> {
        match self.transport_type.as_deref() {
            Some("stdio") => Some(McpTransportKind::Stdio),
            Some("http" | "remote") => Some(McpTransportKind::Http),
            Some("sse") => Some(McpTransportKind::Sse),
            Some(_) => None,
            None if !self.command.trim().is_empty() => Some(McpTransportKind::Stdio),
            None if self.url.as_deref().is_some_and(|u| !u.trim().is_empty()) => {
                Some(McpTransportKind::Http)
            }
            None => None,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled != Some(false)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DefaultConfig {
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// 单个模型的覆盖项（设置页模型编辑器写入）。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProviderModelConfig {
    /// 覆盖目录里的上下文窗口；缺省沿用目录规则。
    pub context_window: Option<u64>,
    /// 覆盖目录里的视觉能力；缺省沿用目录规则。
    pub supports_image: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProviderEntry {
    /// 覆盖预设 base_url（自定义兼容端点）。
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    /// 当前/默认模型（兼容旧配置；同时会并入 models 列表）。
    pub model: Option<String>,
    /// 该供应商配置的模型列表（顺序即展示顺序）。
    #[serde(default)]
    pub models: Vec<String>,
    /// 自定义 provider 的显示名；缺省用 provider id（预设始终用内置名称）。
    pub label: Option<String>,
    /// 未知 provider 名时必须提供。
    pub kind: Option<String>,
    /// 目录模板 ID：为自定义名称的条目套用模板端点与模型规则。
    pub template: Option<String>,
    /// 每请求附加的自定义头（网关会话标识等）。
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    /// 供应商开关；缺省（或 true）为启用。
    #[serde(default)]
    pub enabled: Option<bool>,
    /// 在模型列表中停用的模型（仍保留配置，不参与模型选择）。
    #[serde(default)]
    pub disabled_models: Vec<String>,
    /// 每个模型的显示/能力覆盖（键为模型 ID）。
    #[serde(default)]
    pub model_configs: std::collections::BTreeMap<String, ProviderModelConfig>,
}

impl ProviderEntry {
    pub fn is_enabled(&self) -> bool {
        self.enabled != Some(false)
    }

    pub fn model_enabled(&self, model: &str) -> bool {
        !self.disabled_models.iter().any(|m| m == model)
    }
}

/// 数据根在数据存储路径下的目录名。
pub const DATA_DIR_NAME: &str = ".nocode";

/// 数据目录：`NOCODE_DATA_DIR` 覆盖；否则引导设置里 `dataBaseDir` 下的 `.nocode`；否则 `~/.nocode`。
/// 环境变量的值就是数据根本身（不再拼一层 `.nocode`）。`dataBaseDir` 在进程里第一次用到时读一次，
/// 改了要重启才生效（原版也是启动早期读一次）。
pub fn data_dir() -> PathBuf {
    if let Some(dir) = env_data_dir() {
        return dir;
    }
    static BASE: OnceLock<Option<PathBuf>> = OnceLock::new();
    BASE.get_or_init(data_base_dir_setting)
        .clone()
        .unwrap_or_else(default_base_dir)
        .join(DATA_DIR_NAME)
}

/// `NOCODE_DATA_DIR`：去掉首尾空白，空值不算。
pub fn env_data_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("NOCODE_DATA_DIR")?;
    let text = dir.to_string_lossy();
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// 数据存储路径的缺省值：用户主目录。
pub fn default_base_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// 数据根的默认位置：`NOCODE_DATA_DIR`，否则 `~/.nocode`。
/// 应用设置 `v2/setting.json` 一直在这里（原版 `~/.zcode/v2/setting.json`），不随数据目录搬走。
pub fn home_data_dir() -> PathBuf {
    env_data_dir().unwrap_or_else(|| default_base_dir().join(DATA_DIR_NAME))
}

/// 引导设置文件 `<默认数据根>/v2/setting.json`。
pub fn bootstrap_setting_path() -> PathBuf {
    home_data_dir().join("v2").join("setting.json")
}

/// 引导设置里的 `dataBaseDir`（设置页的「数据存储路径」），每次现读。
pub fn data_base_dir_setting() -> Option<PathBuf> {
    read_data_base_dir(&bootstrap_setting_path())
}

/// 去掉首尾空白；空的、不是绝对路径的、文件缺失或坏了都按没设。
fn read_data_base_dir(setting_file: &std::path::Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(setting_file).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let dir = PathBuf::from(value.get("dataBaseDir")?.as_str()?.trim());
    dir.is_absolute().then_some(dir)
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.toml")
}

/// CLI 数据根：`<data>/cli`；数据目录本身已叫 `cli` 时不再追加（对齐原版存储解析）。
pub fn cli_data_dir() -> PathBuf {
    let root = data_dir();
    if root.file_name().is_some_and(|name| name == "cli") {
        root
    } else {
        root.join("cli")
    }
}

/// 用户级 JSON 配置：`<cli>/config.json`（默认 `~/.nocode/cli/config.json`）。
pub fn json_config_path() -> PathBuf {
    cli_data_dir().join("config.json")
}

impl ConfigFile {
    pub fn load() -> Self {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => match toml::from_str(&text) {
                Ok(cfg) => cfg,
                Err(e) => {
                    tracing::warn!("config.toml parse failed ({e}), using defaults");
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }
}

/// 解析结果：可实例化的提供商配置。
#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    pub name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// 每请求附加的自定义头（来自条目 headers，非法名值已过滤）。
    pub headers: std::collections::BTreeMap<String, String>,
    pub template_id: Option<String>,
    /// 目录规则逐层覆盖后的模型事实（上下文窗口、输入格式、选项映射）。
    pub model_config: ModelConfig,
    /// 代理与根证书。
    pub network: NetworkConfig,
}

/// 加密凭据的解析器：键名如 `provider/<name>`，由上层（nocode-core 的 CredentialStore）提供。
pub type SecretResolver = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// 进程级解析器。核心 crate 在启动时装一次，`ProviderRegistry::load()` 自动带上。
static GLOBAL_SECRET_RESOLVER: OnceLock<SecretResolver> = OnceLock::new();

/// 安装加密凭据解析器；重复安装保留第一次。
pub fn install_secret_resolver(resolver: SecretResolver) {
    let _ = GLOBAL_SECRET_RESOLVER.set(resolver);
}

/// 注册表：合并预设 / env / config.toml / 原版配置导出。
pub struct ProviderRegistry {
    config: ConfigFile,
    secrets: Option<SecretResolver>,
}

impl ProviderRegistry {
    /// MCP 服务器配置（供 mcp::connect_all）。
    pub fn mcp_config(&self) -> Option<&McpConfig> {
        self.config.mcp.as_ref()
    }

    pub fn load() -> Self {
        Self {
            config: ConfigFile::load(),
            secrets: GLOBAL_SECRET_RESOLVER.get().cloned(),
        }
    }

    fn stored_key(&self, provider: &str) -> Option<String> {
        self.secrets.as_ref().and_then(|resolve| {
            resolve(&format!("provider/{provider}")).filter(|key| !key.trim().is_empty())
        })
    }

    /// 该 provider 是否已经配置了 Key（`config.toml` 里手写的，或加密存储里的）。
    pub fn has_configured_key(&self, provider: &str) -> bool {
        self.config
            .providers
            .get(provider)
            .and_then(|entry| entry.api_key.as_deref())
            .is_some_and(|key| !key.trim().is_empty())
            || self.stored_key(provider).is_some()
    }

    #[cfg(test)]
    pub fn from_config(config: ConfigFile) -> Self {
        Self {
            config,
            secrets: None,
        }
    }

    /// provider 是否启用（缺省启用；`[providers.X].enabled = false` 关闭）。
    pub fn provider_enabled(&self, name: &str) -> bool {
        self.config
            .providers
            .get(name)
            .is_none_or(ProviderEntry::is_enabled)
    }

    pub fn available(&self) -> Vec<String> {
        let mut names: Vec<String> = presets()
            .iter()
            .filter(|p| self.provider_enabled(p.name) && self.has_configured_key(p.name))
            .map(|p| p.name.to_string())
            .collect();
        // config.toml 里的自定义 provider
        for name in self.config.providers.keys() {
            if self.provider_enabled(name)
                && find_preset(name).is_none()
                && !names.iter().any(|n| n == name)
            {
                names.push(name.clone());
            }
        }
        names
    }

    /// 套用目录模板 `template_id` 的第一个可用 provider：条目写的 `template`，或预设自带的模板。
    /// 原版按模板 id 记 provider，本地的名字可以不同。
    pub fn provider_for_template(&self, template_id: &str) -> Option<String> {
        self.available().into_iter().find(|name| {
            let entry_template = self
                .config
                .providers
                .get(name)
                .and_then(|entry| entry.template.as_deref());
            entry_template.or_else(|| find_preset(name).and_then(|preset| preset.template_id))
                == Some(template_id)
        })
    }

    /// 可用 (provider, model) 清单（`models.list` 数据源）：
    /// config.toml `[providers.*]` 的 entry.model + 内置预设各自的 default_models，
    /// 按 provider 分组、去重保序；entry.model 排在该 provider 首位。
    /// 被停用的供应商/模型不参与选择。
    pub fn list_models(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for name in self.available() {
            let entry = self.config.providers.get(&name);
            let model_enabled = |model: &str| entry.is_none_or(|e| e.model_enabled(model));
            if let Some(entry) = entry {
                if let Some(m) = entry.model.as_deref().filter(|m| !m.trim().is_empty()) {
                    if model_enabled(m) {
                        out.push((name.clone(), m.to_string()));
                    }
                }
                for m in &entry.models {
                    if !m.trim().is_empty()
                        && model_enabled(m)
                        && !out.iter().any(|(pn, mn)| pn == &name && mn == m)
                    {
                        out.push((name.clone(), m.clone()));
                    }
                }
            }
            if let Some(preset) = find_preset(&name) {
                for m in preset.default_models {
                    if model_enabled(m) && !out.iter().any(|(pn, mn)| pn == &name && mn == m) {
                        out.push((name.clone(), m.to_string()));
                    }
                }
            }
        }
        out
    }

    /// 解析指定 provider（None → default → 第一个可用）。
    pub fn resolve(
        &self,
        name: Option<&str>,
        model: Option<&str>,
    ) -> Result<ResolvedProvider, ProviderError> {
        let default_provider = self
            .config
            .default
            .as_ref()
            .and_then(|d| d.provider.clone());
        let chosen = name
            .map(|s| s.to_string())
            .or(default_provider)
            .unwrap_or_default();
        let chosen = if chosen.is_empty() {
            self.available()
                .into_iter()
                .next()
                .ok_or_else(|| ProviderError::MissingApiKey("any".to_string()))?
        } else {
            chosen
        };

        let preset = find_preset(&chosen);
        let entry = self.config.providers.get(&chosen);
        let template = entry
            .and_then(|e| e.template.as_deref())
            .or_else(|| preset.and_then(|p| p.template_id))
            .and_then(|id| Catalog::global().template(id));
        // kind 解析：条目 kind 可覆盖预设默认（如 zai 走 Anthropic 兼容端点）；
        // 非预设条目缺省沿用模板，再缺省 OpenAI 兼容。
        let parse_kind = ProviderKind::parse;
        let (kind, base_url) = match (preset, entry) {
            (Some(p), _) => {
                let base = entry
                    .and_then(|e| e.base_url.clone())
                    .unwrap_or_else(|| p.base_url.to_string());
                let kind = entry
                    .and_then(|e| e.kind.as_deref())
                    .map(parse_kind)
                    .unwrap_or(p.kind);
                (kind, base)
            }
            (None, Some(e)) => {
                let kind = e
                    .kind
                    .as_deref()
                    .map(parse_kind)
                    .or_else(|| template.map(|t| ProviderKind::from_api_type(t.api_type)))
                    .unwrap_or(ProviderKind::OpenAiCompatible);
                let base = e
                    .base_url
                    .clone()
                    .or_else(|| template.map(|t| t.base_url.clone()))
                    .ok_or_else(|| {
                        ProviderError::UnknownProvider(format!(
                            "{chosen}: custom provider needs base_url in config.toml"
                        ))
                    })?;
                (kind, base)
            }
            (None, None) => return Err(ProviderError::UnknownProvider(chosen)),
        };

        let api_key = entry
            .and_then(|e| e.api_key.as_deref())
            .filter(|k| !k.trim().is_empty())
            .map(str::to_string)
            .or_else(|| self.stored_key(&chosen))
            // 本地服务（ollama）和自定义端点可以不带 key
            .or_else(|| preset.is_none_or(|p| !p.requires_api_key).then(String::new))
            .ok_or_else(|| ProviderError::MissingApiKey(chosen.clone()))?;

        // 默认模型只对 [default].provider 生效；显式参数 > 默认模型 >
        // 条目 model > 条目 models 第一项 > 预设默认。
        let default_cfg = self.config.default.as_ref();
        let chosen_is_default = default_cfg
            .and_then(|d| d.provider.as_deref())
            .is_some_and(|p| p == chosen);
        let model = model
            .map(|s| s.to_string())
            .filter(|m| !m.trim().is_empty())
            .or_else(|| {
                chosen_is_default
                    .then(|| default_cfg.and_then(|d| d.model.clone()))
                    .flatten()
                    .filter(|m| !m.trim().is_empty())
            })
            .or_else(|| {
                entry
                    .and_then(|e| e.model.clone())
                    .filter(|m| !m.trim().is_empty())
            })
            .or_else(|| {
                entry.and_then(|e| {
                    e.models
                        .iter()
                        .find(|m| !m.trim().is_empty())
                        .map(|m| m.to_string())
                })
            })
            .or_else(|| preset.and_then(|p| p.default_models.first().map(|m| m.to_string())))
            .or_else(|| template.and_then(|t| t.builtin_model_ids.first().cloned()))
            .unwrap_or_default();

        // 自定义头：过滤非法名/值，避免客户端构建时静默丢弃
        let headers: std::collections::BTreeMap<String, String> = entry
            .and_then(|e| {
                let h: &std::collections::BTreeMap<String, String> = &e.headers;
                (!h.is_empty()).then(|| h.clone())
            })
            .unwrap_or_default()
            .into_iter()
            .filter(|(k, v)| {
                let ok = reqwest::header::HeaderName::try_from(k.as_str()).is_ok()
                    && reqwest::header::HeaderValue::try_from(v.as_str()).is_ok();
                if !ok {
                    tracing::warn!("忽略非法请求头 `{k}`（名称或值不符合 HTTP 头规范）");
                }
                ok
            })
            .collect();

        let template_id = template.map(|t| t.id.clone());
        let mut model_config = Catalog::global().resolve_model(&ModelQuery {
            template_id: template_id.as_deref(),
            model_id: &model,
            api_type: Some(kind.api_type()),
            base_url: Some(&base_url),
        });
        // 设置页的模型覆盖项：目录规则之上再叠一层
        if let Some(overrides) = entry.and_then(|e| e.model_configs.get(&model)) {
            if let Some(window) = overrides.context_window.filter(|w| *w > 0) {
                model_config.properties.context_window = Some(window);
            }
            if let Some(supports_image) = overrides.supports_image {
                model_config.properties.input_format.supports_image = supports_image;
            }
        }

        Ok(ResolvedProvider {
            name: chosen,
            kind,
            base_url,
            api_key,
            model,
            headers,
            template_id,
            model_config,
            network: self.network(),
        })
    }

    /// 配置文件的 `[network]` 叠加 `NOCODE_*` 环境变量。
    pub fn network(&self) -> NetworkConfig {
        let entry = self.config.network.clone().unwrap_or_default();
        NetworkConfig::resolve(&NetworkConfig {
            http_proxy: entry.http_proxy,
            no_proxy: entry.no_proxy,
            ca_cert_file: entry.ca_cert_file,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_mcp_stdio_entry_keeps_working() {
        let cfg: ConfigFile = toml::from_str(
            r#"
            [mcp.servers.fs]
            command = "npx"
            args = ["-y", "server-fs"]
            enabled = false
            [mcp.servers.fs.env]
            KEY = "v"
            "#,
        )
        .unwrap();
        let entry = &cfg.mcp.unwrap().servers["fs"];
        assert_eq!(entry.command, "npx");
        assert_eq!(entry.args, vec!["-y", "server-fs"]);
        assert_eq!(entry.env["KEY"], "v");
        assert!(!entry.is_enabled());
        assert_eq!(entry.transport(), Some(McpTransportKind::Stdio));
    }

    #[test]
    fn toml_mcp_remote_entry_infers_http() {
        let cfg: ConfigFile = toml::from_str(
            r#"
            [mcp.servers.remote]
            url = "https://mcp.example/api"
            timeoutMs = 1500
            [mcp.servers.remote.headers]
            Authorization = "Bearer x"
            [mcp.servers.legacy]
            type = "sse"
            url = "https://mcp.example/sse"
            [mcp.servers.empty]
            "#,
        )
        .unwrap();
        let servers = cfg.mcp.unwrap().servers;
        assert_eq!(servers["remote"].transport(), Some(McpTransportKind::Http));
        assert_eq!(servers["remote"].timeout_ms, Some(1500));
        assert_eq!(servers["legacy"].transport(), Some(McpTransportKind::Sse));
        assert_eq!(servers["empty"].transport(), None);
    }

    fn write_config(content: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), content).unwrap();
        dir
    }

    #[test]
    fn parse_config_toml() {
        let cfg: ConfigFile = toml::from_str(
            r#"
[default]
provider = "zai"
model = "glm-4.7"

[providers.zai]
api_key = "k-123"
base_url = "https://api.z.ai/api/paas/v4"

[providers.local]
kind = "openai-compatible"
base_url = "http://localhost:11434/v1"
model = "qwen3-coder"
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.default.as_ref().unwrap().provider.as_deref(),
            Some("zai")
        );
        assert_eq!(cfg.providers["zai"].api_key.as_deref(), Some("k-123"));
    }

    #[test]
    fn resolve_preset_from_entry() {
        let dir = write_config("[providers.zai]\napi_key = \"k-abc\"\nmodel = \"glm-4.7\"\n");
        let _ = dir;
        let registry = ProviderRegistry::from_config(
            toml::from_str("[providers.zai]\napi_key = \"k-abc\"\nmodel = \"glm-4.7\"\n").unwrap(),
        );
        let resolved = registry.resolve(Some("zai"), None).unwrap();
        assert_eq!(resolved.api_key, "k-abc");
        assert_eq!(resolved.model, "glm-4.7");
        assert_eq!(resolved.base_url, "https://api.z.ai/api/paas/v4");
        assert_eq!(resolved.kind, ProviderKind::OpenAiCompatible);
    }

    #[test]
    fn providers_are_found_by_the_template_they_use() {
        let registry = ProviderRegistry::from_config(
            toml::from_str(
                "[providers.zai]\napi_key = \"k\"\n\n[providers.my-zai]\napi_key = \"k\"\nbase_url = \"https://example.invalid\"\ntemplate = \"zai-api\"\n",
            )
            .unwrap(),
        );
        // 自定义条目写的模板
        assert_eq!(
            registry.provider_for_template("zai-api").as_deref(),
            Some("my-zai")
        );
        // 预设自带的模板
        assert_eq!(
            registry.provider_for_template("zai-standard-api").as_deref(),
            Some("zai")
        );
        assert_eq!(registry.provider_for_template("bigmodel-api"), None);
    }

    #[test]
    fn resolve_collects_headers_and_filters_invalid() {
        let registry = ProviderRegistry::from_config(
            toml::from_str(
                "[providers.custom]\napi_key = \"k\"\nbase_url = \"http://127.0.0.1:9/v1\"\n\n[providers.custom.headers]\n\"x-opencode-session\" = \"sess-1\"\n\"bad header!!\" = \"x\"\n",
            )
            .unwrap(),
        );
        let r = registry.resolve(Some("custom"), None).unwrap();
        assert_eq!(
            r.headers.get("x-opencode-session").map(String::as_str),
            Some("sess-1")
        );
        assert_eq!(r.headers.len(), 1, "invalid header name filtered");

        // 无 headers 的条目 → 空
        let registry = ProviderRegistry::from_config(
            toml::from_str(
                "[providers.custom]\napi_key = \"k\"\nbase_url = \"http://127.0.0.1:9/v1\"\n",
            )
            .unwrap(),
        );
        let r = registry.resolve(Some("custom"), None).unwrap();
        assert!(r.headers.is_empty());
    }

    #[test]
    fn entry_kind_overrides_preset() {
        // 预设 zai 默认 OpenAI 兼容；条目 kind=anthropic 覆盖之
        let registry = ProviderRegistry::from_config(
            toml::from_str(
                "[providers.zai]\napi_key = \"k\"\nbase_url = \"https://api.z.ai/api/anthropic\"\nkind = \"anthropic\"\n",
            )
            .unwrap(),
        );
        let r = registry.resolve(Some("zai"), None).unwrap();
        assert_eq!(r.kind, ProviderKind::Anthropic);
        assert_eq!(r.base_url, "https://api.z.ai/api/anthropic");

        // 无 kind 的预设保持默认
        let registry = ProviderRegistry::from_config(
            toml::from_str("[providers.zai]\napi_key = \"k\"\n").unwrap(),
        );
        let r = registry.resolve(Some("zai"), None).unwrap();
        assert_eq!(r.kind, ProviderKind::OpenAiCompatible);
    }

    #[test]
    fn resolve_model_override_wins() {
        let registry = ProviderRegistry::from_config(
            toml::from_str("[providers.zai]\napi_key = \"k\"\nmodel = \"glm-4.6\"\n").unwrap(),
        );
        let resolved = registry.resolve(Some("zai"), Some("glm-4.7")).unwrap();
        assert_eq!(resolved.model, "glm-4.7");
    }

    #[test]
    fn model_config_overrides_apply_to_resolved_provider() {
        let registry = ProviderRegistry::from_config(
            toml::from_str(
                "[providers.custom]\napi_key = \"k\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\n[providers.custom.model_configs.m]\ncontext_window = 262144\nsupports_image = true\n",
            )
            .unwrap(),
        );
        let resolved = registry.resolve(Some("custom"), Some("m")).unwrap();
        assert_eq!(
            resolved.model_config.properties.context_window,
            Some(262_144)
        );
        assert!(resolved.model_config.properties.input_format.supports_image);
    }

    #[test]
    fn default_model_wins_only_for_default_provider() {
        let registry = ProviderRegistry::from_config(
            toml::from_str(
                "[default]\nprovider = \"custom\"\nmodel = \"m-default\"\n\n\
                 [providers.custom]\napi_key = \"k\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m-entry\"\n\n\
                 [providers.other]\napi_key = \"k\"\nbase_url = \"http://127.0.0.1:9/v2\"\nmodel = \"m-other\"\n",
            )
            .unwrap(),
        );
        // 默认 provider：以 [default].model 为准
        assert_eq!(registry.resolve(None, None).unwrap().model, "m-default");
        assert_eq!(
            registry.resolve(Some("custom"), None).unwrap().model,
            "m-default"
        );
        // 非默认 provider：不吃 [default].model
        assert_eq!(
            registry.resolve(Some("other"), None).unwrap().model,
            "m-other"
        );
        // 显式参数仍最高优先
        assert_eq!(
            registry
                .resolve(Some("custom"), Some("m-explicit"))
                .unwrap()
                .model,
            "m-explicit"
        );
    }

    /// Key 只来自 config.toml 和加密存储：进程里有没有 `ANTHROPIC_API_KEY` 都一样。
    #[test]
    fn missing_key_is_error() {
        let registry = ProviderRegistry::from_config(ConfigFile::default());
        let err = registry.resolve(Some("anthropic"), None).unwrap_err();
        assert!(matches!(err, ProviderError::MissingApiKey(_)));
        assert!(registry.available().is_empty());
        let err = registry.resolve(None, None).unwrap_err();
        assert!(matches!(err, ProviderError::MissingApiKey(_)));
    }

    /// 本地 ollama 和带 base_url 的自定义端点不需要 Key。
    #[test]
    fn keyless_providers_resolve_with_an_empty_key() {
        let registry = ProviderRegistry::from_config(
            toml::from_str("[providers.local]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n")
                .unwrap(),
        );
        assert_eq!(registry.resolve(Some("ollama"), None).unwrap().api_key, "");
        assert_eq!(registry.resolve(Some("local"), None).unwrap().api_key, "");
    }

    #[test]
    fn data_dir_override() {
        // 不实际改 env（并行测试不安全），只验证函数存在且返回路径
        let _ = data_dir();
    }

    #[test]
    fn list_models_entry_first_then_preset_defaults() {
        let registry = ProviderRegistry::from_config(
            toml::from_str("[providers.zai]\napi_key = \"k\"\nmodel = \"glm-4.6\"\n").unwrap(),
        );
        let models = registry.list_models();
        let zai: Vec<&str> = models
            .iter()
            .filter(|(p, _)| p == "zai")
            .map(|(_, m)| m.as_str())
            .collect();
        // entry.model 在前，预设 default_models 去重追加
        assert_eq!(zai.first(), Some(&"glm-4.6"));
        assert!(zai.len() > 1, "catalog models follow the entry model");
        assert_eq!(zai.iter().filter(|m| **m == "glm-4.6").count(), 1);
    }

    #[test]
    fn templates_are_selectable_presets() {
        assert!(presets().len() >= 34);
        let kimi = find_preset("moonshot-kimi").expect("catalog template exposed as preset");
        assert_eq!(kimi.kind, ProviderKind::Anthropic);
        assert!(kimi.requires_api_key);
        assert!(!find_preset("ollama").unwrap().requires_api_key);
        // 命名预设不重复出现模板 ID
        assert!(find_preset("zai-standard-api").is_none());
        assert_eq!(
            find_preset("zai").unwrap().template_id,
            Some("zai-standard-api")
        );
        assert_eq!(
            find_preset("openai").unwrap().kind,
            ProviderKind::OpenAiResponses
        );
    }

    #[test]
    fn resolved_provider_carries_model_config() {
        let registry = ProviderRegistry::from_config(
            toml::from_str("[providers.zai]\napi_key = \"k\"\n").unwrap(),
        );
        let r = registry.resolve(Some("zai"), None).unwrap();
        assert_eq!(r.template_id.as_deref(), Some("zai-standard-api"));
        assert!(r.model_config.properties.context_window.is_some());
        assert!(r.model_config.default_reasoning_level().is_some());
    }

    #[test]
    fn custom_entry_can_use_template() {
        let registry = ProviderRegistry::from_config(
            toml::from_str("[providers.work]\napi_key = \"k\"\ntemplate = \"moonshot-kimi\"\n")
                .unwrap(),
        );
        let r = registry.resolve(Some("work"), None).unwrap();
        assert_eq!(r.kind, ProviderKind::Anthropic);
        assert_eq!(r.base_url, "https://api.moonshot.cn/anthropic");
        assert!(!r.model.is_empty());
    }

    #[test]
    fn resolve_and_list_configured_models() {
        let registry = ProviderRegistry::from_config(
            toml::from_str(
                "[providers.custom]\napi_key = \"k\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"m1\", \"m2\"]\n",
            )
            .unwrap(),
        );
        // 未显式指定模型 → 列表第一项
        assert_eq!(registry.resolve(Some("custom"), None).unwrap().model, "m1");
        // 显式模型仍可覆盖列表
        assert_eq!(
            registry.resolve(Some("custom"), Some("m2")).unwrap().model,
            "m2"
        );
        let models: Vec<String> = registry
            .list_models()
            .into_iter()
            .filter(|(p, _)| p == "custom")
            .map(|(_, m)| m)
            .collect();
        assert_eq!(models, vec!["m1".to_string(), "m2".to_string()]);
    }

    #[test]
    fn list_models_dedups_entry_model_and_models() {
        let registry = ProviderRegistry::from_config(
            toml::from_str(
                "[providers.custom]\napi_key = \"k\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m1\"\nmodels = [\"m1\", \"m2\"]\n",
            )
            .unwrap(),
        );
        let models: Vec<String> = registry
            .list_models()
            .into_iter()
            .filter(|(p, _)| p == "custom")
            .map(|(_, m)| m)
            .collect();
        assert_eq!(models, vec!["m1".to_string(), "m2".to_string()]);
    }

    #[test]
    fn disabled_provider_and_models_are_hidden_from_selection() {
        let registry = ProviderRegistry::from_config(
            toml::from_str(
                "[providers.custom]\napi_key = \"k\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"m1\", \"m2\", \"m3\"]\nmodel = \"m1\"\ndisabled_models = [\"m2\"]\n",
            )
            .unwrap(),
        );
        let models: Vec<String> = registry
            .list_models()
            .into_iter()
            .filter(|(p, _)| p == "custom")
            .map(|(_, m)| m)
            .collect();
        assert_eq!(models, vec!["m1".to_string(), "m3".to_string()]);

        let registry = ProviderRegistry::from_config(
            toml::from_str(
                "[providers.custom]\napi_key = \"k\"\nbase_url = \"http://127.0.0.1:9/v1\"\nenabled = false\n",
            )
            .unwrap(),
        );
        assert!(!registry.available().contains(&"custom".to_string()));
        assert!(registry
            .list_models()
            .iter()
            .all(|(provider, _)| provider != "custom"));
    }

    /// 数据存储路径：引导设置里的 `dataBaseDir`，坏文件、非字符串、空白、相对路径都按没设。
    #[test]
    fn data_base_dir_is_read_from_the_bootstrap_setting() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("setting.json");
        assert_eq!(read_data_base_dir(&file), None);
        for raw in [
            ":wq",
            "[]",
            r#"{"dataBaseDir": 3}"#,
            r#"{"dataBaseDir": "  "}"#,
            r#"{"dataBaseDir": "relative/dir"}"#,
        ] {
            std::fs::write(&file, raw).unwrap();
            assert_eq!(read_data_base_dir(&file), None, "{raw}");
        }
        std::fs::write(
            &file,
            r#"{"dataBaseDir": " /custom/base ", "locale": "en-US"}"#,
        )
        .unwrap();
        assert_eq!(
            read_data_base_dir(&file),
            Some(PathBuf::from("/custom/base"))
        );
    }
}
