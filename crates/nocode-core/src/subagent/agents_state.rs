//! `~/.nocode/v2/agents-state.json`：内置 agent 的模型覆盖与禁用列表。
//!
//! 对齐原版 `bootstrap/src/subagents.ts`。原版写的 provider id 在当前环境解析不到时
//! 只告警并跳过该覆盖，避免把子代理直接弄坏。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::profiles::{AgentProfile, ModelChoice, ProfileSource};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SelectionOptions {
    #[serde(default)]
    reasoning_level: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelSelection {
    provider_id: String,
    model_id: String,
    #[serde(default)]
    options: Option<SelectionOptions>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentsStateFile {
    #[serde(default)]
    built_in_model_selection_overrides: BTreeMap<String, ModelSelection>,
    #[serde(default)]
    disabled_agent_ids: Vec<String>,
    // 旧字段：模型是一个 "provider/model" 字符串，思考强度单独一张表。
    #[serde(default)]
    built_in_model_overrides: BTreeMap<String, String>,
    #[serde(default)]
    built_in_thought_level_overrides: BTreeMap<String, String>,
}

/// `<数据目录>/v2/agents-state.json`。
fn agents_state_path() -> PathBuf {
    nocode_providers::config::data_dir()
        .join("v2")
        .join("agents-state.json")
}

impl AgentsStateFile {
    fn load() -> Self {
        let path = agents_state_path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        match serde_json::from_str(&raw) {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(
                    "agents-state.json parse failed ({}): {error}",
                    path.display()
                );
                Self::default()
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.built_in_model_selection_overrides.is_empty()
            && self.disabled_agent_ids.is_empty()
            && self.built_in_model_overrides.is_empty()
            && self.built_in_thought_level_overrides.is_empty()
    }

    fn builtin_selection(&self, name: &str) -> Option<ModelChoice> {
        if let Some(selection) = self.built_in_model_selection_overrides.get(name) {
            return Some(ModelChoice {
                provider: selection.provider_id.clone(),
                model: selection.model_id.clone(),
                reasoning_level: selection
                    .options
                    .as_ref()
                    .and_then(|options| options.reasoning_level.clone()),
            });
        }
        let value = self.built_in_model_overrides.get(name)?;
        let (provider, model) = value.split_once('/')?;
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        Some(ModelChoice {
            provider: provider.to_string(),
            model: model.to_string(),
            reasoning_level: self.built_in_thought_level_overrides.get(name).cloned(),
        })
    }
}

/// 内置 agent 的模型覆盖（设置页显示用）。
pub fn builtin_model_override(name: &str) -> Option<ModelChoice> {
    AgentsStateFile::load().builtin_selection(name)
}

/// 用户级 agent 在禁用列表里的 id（原版 `user:user:<小写名字>`）。
fn user_agent_id(name: &str) -> String {
    format!("user:user:{}", name.trim().to_lowercase())
}

/// 用户级 agent 是否启用（不在 `disabledAgentIds` 里）。
pub fn user_agent_enabled(name: &str) -> bool {
    let id = user_agent_id(name);
    !AgentsStateFile::load()
        .disabled_agent_ids
        .iter()
        .any(|disabled| disabled.trim().to_lowercase() == id)
}

/// 改 agents-state.json：按 JSON 读进来改完写回，不认识的键原样保留。
fn edit_state(path: &Path, edit: impl FnOnce(&mut Map<String, Value>)) -> std::io::Result<()> {
    let mut root = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    edit(&mut root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(&Value::Object(root)).map_err(std::io::Error::other)?;
    std::fs::write(path, text)
}

/// `key` 下的对象；不是对象就换成空对象。
fn object_at<'a>(root: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let slot = root.entry(key).or_insert_with(|| json!({}));
    if !slot.is_object() {
        *slot = json!({});
    }
    slot.as_object_mut().expect("object")
}

/// 设置或清掉内置 agent 的模型覆盖（`builtInModelSelectionOverrides`）。旧格式里同名的覆盖一并删掉，
/// 不然清掉新格式后旧值又会生效。
pub fn set_builtin_model(name: &str, choice: Option<&ModelChoice>) -> std::io::Result<()> {
    write_builtin_model(&agents_state_path(), name, choice)
}

fn write_builtin_model(
    path: &Path,
    name: &str,
    choice: Option<&ModelChoice>,
) -> std::io::Result<()> {
    edit_state(path, |root| {
        for legacy in ["builtInModelOverrides", "builtInThoughtLevelOverrides"] {
            if let Some(Value::Object(map)) = root.get_mut(legacy) {
                map.remove(name);
            }
        }
        let overrides = object_at(root, "builtInModelSelectionOverrides");
        match choice {
            Some(choice) => {
                let mut selection = json!({"providerId": choice.provider, "modelId": choice.model});
                if let Some(level) = &choice.reasoning_level {
                    selection["options"] = json!({"reasoningLevel": level});
                }
                overrides.insert(name.to_string(), selection);
            }
            None => {
                overrides.remove(name);
            }
        }
    })
}

/// 启用或停用用户级 agent（`disabledAgentIds`）。
pub fn set_user_agent_enabled(name: &str, enabled: bool) -> std::io::Result<()> {
    write_user_agent_enabled(&agents_state_path(), name, enabled)
}

fn write_user_agent_enabled(path: &Path, name: &str, enabled: bool) -> std::io::Result<()> {
    let id = user_agent_id(name);
    edit_state(path, |root| {
        let slot = root.entry("disabledAgentIds").or_insert_with(|| json!([]));
        if !slot.is_array() {
            *slot = json!([]);
        }
        let ids = slot.as_array_mut().expect("array");
        ids.retain(|value| value.as_str().map(|v| v.trim().to_lowercase()) != Some(id.clone()));
        if !enabled {
            ids.push(json!(id));
        }
    })
}

/// 用户级 agent 改名、删除后，禁用记录跟着走：改名换成新 id，删除（`to` 为 None）就去掉。
pub fn move_user_agent_state(from: &str, to: Option<&str>) -> std::io::Result<()> {
    let path = agents_state_path();
    if user_agent_enabled(from) {
        return Ok(());
    }
    write_user_agent_enabled(&path, from, true)?;
    match to {
        Some(to) => write_user_agent_enabled(&path, to, false),
        None => Ok(()),
    }
}

/// 应用真实文件里的状态；解析不到 provider 时跳过对应覆盖。
pub fn apply(profiles: &mut Vec<AgentProfile>) {
    let state = AgentsStateFile::load();
    if state.is_empty() {
        return;
    }
    let registry = nocode_providers::ProviderRegistry::load();
    let available = registry.available();
    apply_state(profiles, &state, |name| {
        local_provider(&registry, name).is_some_and(|local| available.contains(&local))
    });
}

/// 子代理写的 provider id → 本地 provider 名。本地可用的名字原样用；否则当作原版的目录模板 id
/// （旧的 `builtin:*` 先按自动化迁移那张表换成模板 id），找套用这个模板的可用 provider；
/// 都找不到时原样返回，交给注册表报错。原版的账号连接（`account:*`）这边没有：返回 None。
pub fn local_provider(registry: &nocode_providers::ProviderRegistry, id: &str) -> Option<String> {
    map_provider_id(id, &registry.available(), |template| {
        registry.provider_for_template(template)
    })
}

fn map_provider_id(
    id: &str,
    available: &[String],
    for_template: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if available.iter().any(|name| name == id) {
        return Some(id.to_string());
    }
    let template = if id.starts_with("builtin:") {
        crate::automation::migrations::legacy_provider_name(id).unwrap_or(id)
    } else {
        id
    };
    if template.starts_with("account:") {
        return None;
    }
    Some(for_template(template).unwrap_or_else(|| id.to_string()))
}

fn apply_state(
    profiles: &mut Vec<AgentProfile>,
    state: &AgentsStateFile,
    available: impl Fn(&str) -> bool,
) {
    let disabled: std::collections::HashSet<String> = state
        .disabled_agent_ids
        .iter()
        .map(|id| id.trim().to_lowercase())
        .filter(|id| !id.is_empty())
        .collect();
    if !disabled.is_empty() {
        profiles.retain(|profile| {
            if profile.source != ProfileSource::User {
                return true;
            }
            !disabled.contains(&user_agent_id(&profile.name))
        });
    }
    for profile in profiles.iter_mut() {
        if profile.source != ProfileSource::BuiltIn || profile.model.is_some() {
            continue;
        }
        let Some(choice) = state.builtin_selection(&profile.name) else {
            continue;
        };
        if !available(&choice.provider) {
            tracing::warn!(
                "agents-state.json: provider `{}` for agent `{}` is not configured; override ignored",
                choice.provider,
                profile.name
            );
            continue;
        }
        profile.model = Some(choice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subagent::profiles::{builtin_profiles, EXPLORE, GENERAL_PURPOSE};

    fn state(raw: &str) -> AgentsStateFile {
        serde_json::from_str(raw).unwrap()
    }

    #[test]
    fn applies_builtin_model_override() {
        let mut profiles = builtin_profiles();
        let state = state(
            r#"{"builtInModelSelectionOverrides":{
                "Explore":{"providerId":"zai","modelId":"glm-4.6","options":{"reasoningLevel":"high"}}
            }}"#,
        );
        apply_state(&mut profiles, &state, |name| name == "zai");
        let explore = profiles.iter().find(|p| p.name == EXPLORE).unwrap();
        assert_eq!(
            explore.model,
            Some(ModelChoice {
                provider: "zai".into(),
                model: "glm-4.6".into(),
                reasoning_level: Some("high".into()),
            })
        );
        let general = profiles.iter().find(|p| p.name == GENERAL_PURPOSE).unwrap();
        assert!(general.model.is_none());
    }

    #[test]
    fn legacy_string_override_is_read() {
        let mut profiles = builtin_profiles();
        let state = state(
            r#"{"builtInModelOverrides":{"general-purpose":"zai/glm-4.5"},
                "builtInThoughtLevelOverrides":{"general-purpose":"low"}}"#,
        );
        apply_state(&mut profiles, &state, |_| true);
        let general = profiles.iter().find(|p| p.name == GENERAL_PURPOSE).unwrap();
        let model = general.model.as_ref().unwrap();
        assert_eq!(model.provider, "zai");
        assert_eq!(model.model, "glm-4.5");
        assert_eq!(model.reasoning_level.as_deref(), Some("low"));
    }

    #[test]
    fn unknown_provider_is_ignored() {
        let mut profiles = builtin_profiles();
        let state = state(
            r#"{"builtInModelSelectionOverrides":{
                "Explore":{"providerId":"builtin:bigmodel","modelId":"glm-4"}
            }}"#,
        );
        apply_state(&mut profiles, &state, |_| false);
        let explore = profiles.iter().find(|p| p.name == EXPLORE).unwrap();
        assert!(explore.model.is_none());
    }

    #[test]
    fn original_provider_ids_resolve_to_local_providers() {
        let available = vec!["my-zai".to_string()];
        let map = |id: &str| {
            map_provider_id(id, &available, |template| {
                (template == "zai-api").then(|| "my-zai".to_string())
            })
        };
        // 本地名字原样用
        assert_eq!(map("my-zai").as_deref(), Some("my-zai"));
        // 原版的目录模板 id，和旧的 builtin 写法
        assert_eq!(map("zai-api").as_deref(), Some("my-zai"));
        assert_eq!(map("builtin:zai").as_deref(), Some("my-zai"));
        // 账号连接解析不了；不认识的名字原样交给注册表报错
        assert_eq!(map("builtin:zai-coding-plan"), None);
        assert_eq!(map("account:zai-start-plan"), None);
        assert_eq!(map("nope").as_deref(), Some("nope"));
    }

    #[test]
    fn edits_keep_unknown_keys_and_replace_legacy_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2").join("agents-state.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"futureKey":{"a":1},"builtInModelOverrides":{"Explore":"zai/glm-4.5"},
                "builtInThoughtLevelOverrides":{"Explore":"low"}}"#,
        )
        .unwrap();
        let choice = ModelChoice {
            provider: "zai".into(),
            model: "glm-4.6".into(),
            reasoning_level: Some("high".into()),
        };
        write_builtin_model(&path, "Explore", Some(&choice)).unwrap();
        let read =
            || serde_json::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let state = read();
        assert_eq!(state["futureKey"]["a"], 1);
        assert_eq!(state["builtInModelOverrides"], json!({}));
        assert_eq!(
            state["builtInModelSelectionOverrides"]["Explore"],
            json!({"providerId": "zai", "modelId": "glm-4.6", "options": {"reasoningLevel": "high"}})
        );
        let parsed: AgentsStateFile = serde_json::from_value(state).unwrap();
        assert_eq!(parsed.builtin_selection("Explore"), Some(choice));

        // 清掉覆盖后回到继承：旧格式也不会再生效
        write_builtin_model(&path, "Explore", None).unwrap();
        let parsed: AgentsStateFile = serde_json::from_value(read()).unwrap();
        assert_eq!(parsed.builtin_selection("Explore"), None);

        write_user_agent_enabled(&path, "Helper", false).unwrap();
        write_user_agent_enabled(&path, "Helper", false).unwrap();
        assert_eq!(read()["disabledAgentIds"], json!(["user:user:helper"]));
        write_user_agent_enabled(&path, "helper", true).unwrap();
        assert_eq!(read()["disabledAgentIds"], json!([]));
        assert_eq!(read()["futureKey"]["a"], 1);
    }

    #[test]
    fn disables_only_user_profiles() {
        let mut profiles = builtin_profiles();
        let mut user = profiles[0].clone();
        user.name = "Helper".into();
        user.source = ProfileSource::User;
        let mut project = user.clone();
        project.name = "Other".into();
        project.source = ProfileSource::Project;
        profiles.push(user);
        profiles.push(project);
        let state = state(r#"{"disabledAgentIds":["user:user:helper"]}"#);
        apply_state(&mut profiles, &state, |_| true);
        assert!(profiles.iter().all(|p| p.name != "Helper"));
        assert!(profiles.iter().any(|p| p.name == "Other"));
        assert!(profiles.iter().any(|p| p.name == EXPLORE));
    }
}
