//! 内置 Provider 模板与模型规则目录。
//!
//! 对应原 `config/provider/nocode-builtin.json` + `packages/provider/src/config/`。
//! 规则按 `modelRules → modelApiRules → providerSiteRules → templateModelRules`
//! 逐层覆盖，后写者优先；嵌套对象递归合并，其余字段整体替换。
//! 随包文件已去掉 `account:*`（OAuth 账号）规则，模型接入只走 API Key。

use std::sync::OnceLock;

use fancy_regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::option_map::{CompiledOptionMaps, OptionMapError};

const BUILTIN_JSON: &str = include_str!("../assets/nocode-builtin.json");

/// 没有模型规则命中时的上下文窗口回退值。
pub const FALLBACK_CONTEXT_WINDOW: u64 = 200_000;
/// 原版默认最大输出（`model-token-limits.ts`）。
pub const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 32_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApiType {
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
    #[serde(rename = "openai-chat-completions")]
    OpenAiChatCompletions,
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
}

impl ApiType {
    pub fn as_str(self) -> &'static str {
        match self {
            ApiType::AnthropicMessages => "anthropic-messages",
            ApiType::OpenAiChatCompletions => "openai-chat-completions",
            ApiType::OpenAiResponses => "openai-responses",
        }
    }
}

/// 可选模板（设置页「添加供应商」的数据源）。
#[derive(Debug, Clone)]
pub struct ProviderTemplate {
    pub id: String,
    pub name: String,
    pub name_zh: String,
    pub api_type: ApiType,
    pub base_url: String,
    pub api_key_url: Option<String>,
    pub builtin_model_ids: Vec<String>,
    pub logo: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InputFormat {
    pub supports_text: bool,
    pub supports_image: bool,
    pub supports_video: bool,
    pub supports_audio: bool,
    pub supports_pdf: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelProperties {
    pub context_window: Option<u64>,
    pub input_format: InputFormat,
    pub supports_tool_call: Option<bool>,
    pub supports_json_schema_output: bool,
    pub supports_native_web_search: bool,
    pub supports_mid_conversation_system: bool,
    pub requires_mfjs_tool_schema: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnumOptionSpec {
    /// 按语义强度从低到高排列。
    pub values: Vec<String>,
    pub map: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LimitOptionSpec {
    pub max: Option<u64>,
    pub map: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelOptionSpecs {
    pub reasoning_level: EnumOptionSpec,
    pub max_output_tokens: LimitOptionSpec,
}

/// 逐层覆盖后的模型事实。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelConfig {
    pub enabled: Option<bool>,
    pub properties: ModelProperties,
    pub option_specs: ModelOptionSpecs,
}

impl ModelConfig {
    pub fn context_window(&self) -> u64 {
        self.properties
            .context_window
            .filter(|w| *w > 0)
            .unwrap_or(FALLBACK_CONTEXT_WINDOW)
    }

    /// 本模型的默认最大输出：模型声明了上限就原样用，没声明（或 ≤ 0）才用 32K。
    /// 32K 不是全局上限（原版 `resolveNormalRequestMaxOutputTokens`）。
    pub fn default_max_output_tokens(&self) -> u64 {
        self.option_specs
            .max_output_tokens
            .max
            .filter(|max| *max > 0)
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS)
    }

    /// 原版 `completeNewModelSelection`：新选择默认最高档。
    pub fn default_reasoning_level(&self) -> Option<&str> {
        self.option_specs
            .reasoning_level
            .values
            .last()
            .map(String::as_str)
    }

    pub fn supports_reasoning_level(&self, level: &str) -> bool {
        self.option_specs
            .reasoning_level
            .values
            .iter()
            .any(|v| v == level)
    }

    pub fn option_maps(&self) -> Result<CompiledOptionMaps, OptionMapError> {
        CompiledOptionMaps::compile(
            self.option_specs.reasoning_level.map.as_deref(),
            self.option_specs.max_output_tokens.map.as_deref(),
        )
    }
}

/// 解析一个模型所需的身份。
#[derive(Debug, Clone, Default)]
pub struct ModelQuery<'a> {
    pub template_id: Option<&'a str>,
    pub model_id: &'a str,
    pub api_type: Option<ApiType>,
    pub base_url: Option<&'a str>,
}

#[derive(Debug)]
enum Matcher {
    Pattern {
        model: Regex,
        api_type: Option<Regex>,
        base_url: Option<Regex>,
    },
    TemplateModel {
        template_id: String,
        model_id: String,
    },
}

#[derive(Debug)]
struct Rule {
    matcher: Matcher,
    config: Value,
}

#[derive(Debug)]
pub struct Catalog {
    templates: Vec<ProviderTemplate>,
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
struct CatalogFile {
    config: CatalogConfig,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogConfig {
    provider_config_rules: ProviderConfigRules,
    model_config_rules: ModelConfigRules,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderConfigRules {
    template_rules: Vec<RawTemplate>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTemplate {
    template_id: String,
    #[serde(default)]
    template_name_map: Map<String, Value>,
    config: RawTemplateConfig,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTemplateConfig {
    access: RawAccess,
    api: RawApi,
    #[serde(default)]
    builtin_model_ids: Vec<String>,
    logo: Option<RawLogo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAccess {
    api_key_management_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawApi {
    #[serde(rename = "type")]
    api_type: ApiType,
    base_url: String,
}

#[derive(Deserialize)]
struct RawLogo {
    key: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelConfigRules {
    model_rules: Vec<RawPatternRule>,
    model_api_rules: Vec<RawPatternRule>,
    provider_site_rules: Vec<RawPatternRule>,
    template_model_rules: Vec<RawTemplateModelRule>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPatternRule {
    model_match: String,
    api_type_match: Option<String>,
    base_url_match: Option<String>,
    config: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTemplateModelRule {
    template_id: String,
    model_id: String,
    config: Value,
}

/// 与原版 `new RegExp(`^(?:${pattern})$`)` 相同的全量匹配。
fn compile_pattern(pattern: &str, ignore_case: bool) -> Result<Regex, fancy_regex::Error> {
    let flags = if ignore_case { "(?i)" } else { "" };
    Regex::new(&format!("{flags}^(?:{pattern})$"))
}

fn matches(regex: &Regex, value: &str) -> bool {
    regex.is_match(value).unwrap_or(false)
}

/// host 大小写、默认端口和尾部斜杠不改变规则命中；path/query 大小写保留。
pub fn normalize_base_url(value: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(value.trim()).ok()?;
    let mut suffix = String::new();
    if let Some(query) = parsed.query() {
        suffix.push('?');
        suffix.push_str(query);
    }
    if let Some(fragment) = parsed.fragment() {
        suffix.push('#');
        suffix.push_str(fragment);
    }
    let serialized = parsed.to_string();
    let endpoint = &serialized[..serialized.len() - suffix.len()];
    Some(format!("{}{suffix}", endpoint.trim_end_matches('/')))
}

/// 稀疏配置覆盖：缺省继承，对象递归，其余整体替换（含 `null`）。
fn overlay(base: &mut Value, next: &Value) {
    match (base, next) {
        (Value::Object(base), Value::Object(next)) => {
            for (key, value) in next {
                match base.get_mut(key) {
                    Some(existing) => overlay(existing, value),
                    None => {
                        base.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base, next) => *base = next.clone(),
    }
}

impl Catalog {
    /// 随包目录。文件是构建时固定的，解析失败属于发版缺陷。
    pub fn global() -> &'static Catalog {
        static CATALOG: OnceLock<Catalog> = OnceLock::new();
        CATALOG.get_or_init(|| {
            Catalog::parse(BUILTIN_JSON).expect("bundled provider catalog must be valid")
        })
    }

    fn parse(text: &str) -> Result<Catalog, String> {
        let file: CatalogFile = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let config = file.config;
        let templates = config
            .provider_config_rules
            .template_rules
            .into_iter()
            .map(|t| {
                let name = |key: &str| {
                    t.template_name_map
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::to_string)
                };
                ProviderTemplate {
                    name: name("en-US").unwrap_or_else(|| t.template_id.clone()),
                    name_zh: name("zh-CN").unwrap_or_else(|| t.template_id.clone()),
                    id: t.template_id,
                    api_type: t.config.api.api_type,
                    base_url: t.config.api.base_url,
                    api_key_url: t.config.access.api_key_management_url,
                    builtin_model_ids: t.config.builtin_model_ids,
                    logo: t.config.logo.and_then(|l| l.key),
                }
            })
            .collect();

        let mut rules = Vec::new();
        let groups = config.model_config_rules;
        for rule in groups
            .model_rules
            .into_iter()
            .chain(groups.model_api_rules)
            .chain(groups.provider_site_rules)
        {
            let compile = |p: &str, ignore_case| {
                compile_pattern(p, ignore_case).map_err(|e| format!("pattern `{p}`: {e}"))
            };
            rules.push(Rule {
                matcher: Matcher::Pattern {
                    // 只放宽模型规则匹配的大小写，不改真实请求里的模型 ID。
                    model: compile(&rule.model_match, true)?,
                    api_type: rule
                        .api_type_match
                        .as_deref()
                        .map(|p| compile(p, false))
                        .transpose()?,
                    base_url: rule
                        .base_url_match
                        .as_deref()
                        .map(|p| compile(p, false))
                        .transpose()?,
                },
                config: rule.config,
            });
        }
        for rule in groups.template_model_rules {
            rules.push(Rule {
                matcher: Matcher::TemplateModel {
                    template_id: rule.template_id,
                    model_id: rule.model_id,
                },
                config: rule.config,
            });
        }
        Ok(Catalog { templates, rules })
    }

    pub fn templates(&self) -> &[ProviderTemplate] {
        &self.templates
    }

    pub fn template(&self, id: &str) -> Option<&ProviderTemplate> {
        self.templates.iter().find(|t| t.id == id)
    }

    /// 依序叠加全部命中的规则。
    pub fn resolve_model(&self, query: &ModelQuery<'_>) -> ModelConfig {
        let base_url = query.base_url.and_then(normalize_base_url);
        let mut merged = Value::Object(Map::new());
        for rule in &self.rules {
            let hit = match &rule.matcher {
                Matcher::TemplateModel {
                    template_id,
                    model_id,
                } => query.template_id == Some(template_id.as_str()) && query.model_id == model_id,
                Matcher::Pattern {
                    model,
                    api_type,
                    base_url: site,
                } => {
                    matches(model, query.model_id)
                        && api_type.as_ref().is_none_or(|re| {
                            query.api_type.is_some_and(|t| matches(re, t.as_str()))
                        })
                        && site.as_ref().is_none_or(|re| {
                            base_url.as_deref().is_some_and(|url| matches(re, url))
                        })
                }
            };
            if hit {
                overlay(&mut merged, &rule.config);
            }
        }
        serde_json::from_value(merged).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(template: &str, model: &str) -> ModelConfig {
        let catalog = Catalog::global();
        let t = catalog.template(template).expect("template");
        catalog.resolve_model(&ModelQuery {
            template_id: Some(template),
            model_id: model,
            api_type: Some(t.api_type),
            base_url: Some(&t.base_url),
        })
    }

    #[test]
    fn bundled_catalog_parses_without_account_rules() {
        let catalog = Catalog::global();
        assert_eq!(catalog.templates().len(), 34);
        assert!(!BUILTIN_JSON.contains("\"account:"));
    }

    #[test]
    fn every_builtin_model_has_usable_option_maps() {
        let catalog = Catalog::global();
        for template in catalog.templates() {
            for model in &template.builtin_model_ids {
                let config = resolve(&template.id, model);
                assert!(
                    config.properties.context_window.is_some(),
                    "{}/{model} has no context window",
                    template.id
                );
                let maps = config
                    .option_maps()
                    .unwrap_or_else(|e| panic!("{}/{model}: {e}", template.id));
                let mut body = serde_json::json!({});
                let level = config.default_reasoning_level().map(str::to_string);
                maps.apply(
                    &mut body,
                    level.as_deref(),
                    Some(config.default_max_output_tokens()),
                )
                .unwrap_or_else(|e| panic!("{}/{model}: {e}", template.id));
            }
        }
    }

    #[test]
    fn later_layers_override_earlier_ones() {
        let catalog = Catalog::global();
        let plain = catalog.resolve_model(&ModelQuery {
            model_id: "some-unknown-model",
            ..Default::default()
        });
        assert_eq!(plain.properties.context_window, Some(1_000_000));
        assert_eq!(plain.option_specs.max_output_tokens.max, Some(128_000));
        assert!(!plain.properties.input_format.supports_image);
    }

    #[test]
    fn model_match_ignores_case_but_api_match_does_not() {
        let catalog = Catalog::global();
        let lower = catalog.resolve_model(&ModelQuery {
            model_id: "claude-opus-4-8",
            api_type: Some(ApiType::AnthropicMessages),
            ..Default::default()
        });
        let upper = catalog.resolve_model(&ModelQuery {
            model_id: "CLAUDE-OPUS-4-8",
            api_type: Some(ApiType::AnthropicMessages),
            ..Default::default()
        });
        assert_eq!(lower, upper);
        assert!(lower.properties.supports_mid_conversation_system);
        let no_api = catalog.resolve_model(&ModelQuery {
            model_id: "claude-opus-4-8",
            ..Default::default()
        });
        assert!(!no_api.properties.supports_mid_conversation_system);
    }

    #[test]
    fn lookahead_rule_compiles_and_excludes_vision_variant() {
        let re = compile_pattern(".*glm-4\\.6(?!v).*", true).unwrap();
        assert!(matches(&re, "GLM-4.6"));
        assert!(!matches(&re, "glm-4.6v"));
    }

    #[test]
    fn base_url_normalization_matches_original() {
        assert_eq!(
            normalize_base_url("HTTPS://Api.Example.com:443/v1/").as_deref(),
            Some("https://api.example.com/v1")
        );
        assert_eq!(
            normalize_base_url("https://api.example.com/V1/?a=B").as_deref(),
            Some("https://api.example.com/V1?a=B")
        );
        assert_eq!(normalize_base_url("not a url"), None);
    }

    #[test]
    fn overlay_replaces_arrays_and_recurses_into_objects() {
        let mut base = serde_json::json!({"a":{"x":1,"y":[1,2]},"b":1});
        overlay(&mut base, &serde_json::json!({"a":{"y":[3]},"b":null}));
        assert_eq!(base, serde_json::json!({"a":{"x":1,"y":[3]},"b":null}));
    }

    #[test]
    fn defaults_follow_original_selection_rules() {
        let config = ModelConfig {
            option_specs: ModelOptionSpecs {
                reasoning_level: EnumOptionSpec {
                    values: vec!["low".into(), "high".into()],
                    map: None,
                },
                max_output_tokens: LimitOptionSpec {
                    max: Some(8192),
                    map: None,
                },
            },
            ..Default::default()
        };
        assert_eq!(config.default_reasoning_level(), Some("high"));
        assert_eq!(config.default_max_output_tokens(), 8192);
        assert_eq!(ModelConfig::default().default_max_output_tokens(), 32_000);
        assert_eq!(ModelConfig::default().context_window(), 200_000);
    }

    /// 原版 `compact-policy.test.ts`：声明的上限原样用，32K 只是没声明时的兜底。
    #[test]
    fn declared_max_output_is_used_as_is() {
        let with_max = |max| ModelConfig {
            option_specs: ModelOptionSpecs {
                max_output_tokens: LimitOptionSpec { max, map: None },
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(with_max(Some(64_000)).default_max_output_tokens(), 64_000);
        assert_eq!(with_max(Some(16_000)).default_max_output_tokens(), 16_000);
        assert_eq!(with_max(Some(0)).default_max_output_tokens(), 32_000);
        assert_eq!(with_max(None).default_max_output_tokens(), 32_000);
    }
}
