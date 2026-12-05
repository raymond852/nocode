//! 模型配置接口（`~/.nocode/config.toml`，与桌面共用同一份）。

use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;

use crate::AppState;

type ProviderEntry = nocode_providers::config::ProviderEntry;

/// `[providers.X]` 表；不存在时创建。中间键被写成非表值（手改的 config.toml，
/// 如 `providers = "x"`）时就地替换成表：请求路径上不 panic。
fn provider_entry_table<'a>(
    cfg: &'a mut toml::Value,
    provider: &str,
) -> &'a mut toml::map::Map<String, toml::Value> {
    let providers = coerce_table(
        cfg.as_table_mut()
            .expect("config is table")
            .entry("providers".to_string())
            .or_insert(toml::Value::Table(Default::default())),
    );
    let entry = coerce_table(
        providers
            .as_table_mut()
            .expect("providers coerced to table")
            .entry(provider.to_string())
            .or_insert(toml::Value::Table(Default::default())),
    );
    entry
        .as_table_mut()
        .expect("provider entry coerced to table")
}

/// 存量值不是表（手改的 config.toml）时就地替换成空表。
fn coerce_table(entry: &mut toml::Value) -> &mut toml::Value {
    if !entry.is_table() {
        *entry = toml::Value::Table(Default::default());
    }
    entry
}

/// 单个模型的展示/能力元数据：目录规则打底，`[providers.X.model_configs]` 覆盖。
fn model_meta_json(
    name: &str,
    model: &str,
    entry: Option<&ProviderEntry>,
    api_format: &str,
) -> serde_json::Value {
    let preset = nocode_providers::config::find_preset(name);
    let template_id = entry
        .and_then(|e| e.template.clone())
        .or_else(|| preset.and_then(|p| p.template_id.map(str::to_string)));
    let base_url = entry
        .and_then(|e| e.base_url.clone())
        .filter(|url| !url.trim().is_empty())
        .or_else(|| preset.map(|p| p.base_url.to_string()))
        .unwrap_or_default();
    let kind = nocode_providers::config::ProviderKind::parse(api_format);
    let catalog = nocode_providers::catalog::Catalog::global().resolve_model(
        &nocode_providers::catalog::ModelQuery {
            template_id: template_id.as_deref(),
            model_id: model,
            api_type: Some(kind.api_type()),
            base_url: (!base_url.is_empty()).then_some(base_url.as_str()),
        },
    );
    let overrides = entry.and_then(|e| e.model_configs.get(model));
    let default_context = catalog.properties.context_window.filter(|w| *w > 0);
    let default_vision = catalog.properties.input_format.supports_image;
    let context_window = overrides
        .and_then(|c| c.context_window)
        .filter(|w| *w > 0)
        .or(default_context);
    let vision = overrides
        .and_then(|c| c.supports_image)
        .unwrap_or(default_vision);
    serde_json::json!({
        "context_window": context_window,
        "vision": vision,
        "default_context_window": default_context,
        "default_vision": default_vision,
        "enabled": entry.is_none_or(|e| e.model_enabled(model)),
    })
}

fn model_meta_map(
    name: &str,
    models: &[String],
    entry: Option<&ProviderEntry>,
    api_format: &str,
) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for model in models {
        map.insert(
            model.clone(),
            model_meta_json(name, model, entry, api_format),
        );
    }
    serde_json::Value::Object(map)
}

/// 模型覆盖项（设置页编辑器回填用）。
fn model_configs_json(entry: Option<&ProviderEntry>) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    if let Some(entry) = entry {
        for (model, config) in &entry.model_configs {
            map.insert(
                model.clone(),
                serde_json::json!({
                    "context_window": config.context_window,
                    "supports_image": config.supports_image,
                }),
            );
        }
    }
    serde_json::Value::Object(map)
}

/// 预设/模板里的「获取 API Key」地址。
fn provider_api_key_url(name: &str, entry: Option<&ProviderEntry>) -> Option<String> {
    let template_id = entry
        .and_then(|e| e.template.as_deref())
        .or_else(|| nocode_providers::config::find_preset(name).and_then(|p| p.template_id));
    template_id
        .and_then(|id| nocode_providers::catalog::Catalog::global().template(id))
        .and_then(|template| template.api_key_url.clone())
}

/// 把 resolve 错误翻译成用户可执行的一句话。
pub(crate) fn friendly_resolve_error(e: &nocode_providers::ProviderError) -> String {
    match &e {
        nocode_providers::ProviderError::MissingApiKey(name) => {
            format!("provider `{name}` 缺少 API Key（在设置里填写）")
        }
        nocode_providers::ProviderError::UnknownProvider(name) => {
            format!("未知 provider `{name}`（自定义 provider 需要 base_url）")
        }
        other => other.to_string(),
    }
}

/// 保存模型配置（写 `~/.nocode/config.toml`，与桌面共用同一份）。
/// Key 进加密凭据存储，`config.toml` 只留供应商字段。
/// body: {provider, api_key?, base_url?, model?, api_format?, headers?, set_default?（缺省 true）}
/// `set_default=false` 时只添加/更新 `[providers.X]` 条目，不动当前默认——
/// 用于在一个面板里配置多个模型；`[default]` 的切换走 `/api/settings/default`。
/// `headers` 为整表替换（空对象清除），写入 `[providers.X.headers]`。
/// 注意：toml 重写会丢失原文件的注释（字段顺序保留）。
///
/// 返回 `{ok, provider, model, resolved, warning?}`：写入成功但新配置无法
/// 解析出可用 provider（如缺 API Key）时 `resolved=false` 并给出原因，
/// 客户端据此提示而不刷新——避免「保存了却被回滚显示」的困惑。
pub(crate) async fn save_provider(axum::Json(body): axum::Json<serde_json::Value>) -> Response {
    let Some(provider) = body["provider"].as_str().map(|s| s.trim().to_string()) else {
        return (StatusCode::BAD_REQUEST, "provider required").into_response();
    };
    if provider.is_empty()
        || !provider
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return (StatusCode::BAD_REQUEST, "invalid provider name").into_response();
    }
    let api_key = body["api_key"].as_str().map(|s| s.trim().to_string());
    let base_url = body["base_url"].as_str().map(|s| s.trim().to_string());
    let model = body["model"].as_str().map(|s| s.trim().to_string());
    let set_default = body["set_default"].as_bool().unwrap_or(true);
    // API 格式（openai / anthropic）：与该 provider 的默认格式一致时不落盘，
    // 不同则写 [providers.X].kind；未传则不动原有 kind
    let api_format = body["api_format"].as_str().map(|s| s.trim().to_string());

    let path = nocode_providers::config::config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut cfg: toml::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or(toml::Value::Table(Default::default()));
    if !cfg.is_table() {
        cfg = toml::Value::Table(Default::default());
    }

    if set_default {
        set_table_str(&mut cfg, &["default", "provider"], &provider);
    }
    let prov_path = ["providers", provider.as_str()];
    // Key 只进加密存储；TOML 里已有的明文也顺手迁走，不再落盘
    let existing_key = cfg
        .get(prov_path[0])
        .and_then(|providers| providers.get(prov_path[1]))
        .and_then(|entry| entry.get("api_key"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string);
    let effective_key = api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .or(existing_key);
    if let Some(key) = effective_key.as_deref() {
        if let Err(e) = nocode_core::credentials::save_provider_key(&provider, key).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("credential: {e}"),
            )
                .into_response();
        }
        // Key 只进加密存储；即使这次没写其它字段，也要保证条目存在（删除入口依赖它）
        provider_entry_table(&mut cfg, &provider).remove("api_key");
    }
    if let Some(url) = &base_url {
        if !url.is_empty() {
            set_table_str(&mut cfg, &[prov_path[0], prov_path[1], "base_url"], url);
        }
    }
    if let Some(m) = &model {
        if !m.is_empty() {
            set_table_str(&mut cfg, &[prov_path[0], prov_path[1], "model"], m);
            if set_default {
                set_table_str(&mut cfg, &["default", "model"], m);
            }
        }
    }
    // 自定义请求头：整表替换（空 = 清除）；保证 [providers.X] 表已存在
    if let Some(headers) = body["headers"].as_object() {
        let entry_table = provider_entry_table(&mut cfg, &provider);
        if headers.is_empty() {
            entry_table.remove("headers");
        } else {
            let mut map = toml::map::Map::new();
            for (k, v) in headers {
                if let Some(vs) = v.as_str() {
                    map.insert(k.clone(), toml::Value::String(vs.to_string()));
                }
            }
            entry_table.insert("headers".to_string(), toml::Value::Table(map));
        }
    }
    // 模型列表：整表替换（空 = 清除 models，回落到 model/预设默认）
    if let Some(models) = body["models"].as_array() {
        let mut list: Vec<String> = Vec::new();
        for value in models {
            if let Some(m) = value.as_str().map(str::trim).filter(|m| !m.is_empty()) {
                if !list.iter().any(|existing| existing == m) {
                    list.push(m.to_string());
                }
            }
        }
        let entry_table = provider_entry_table(&mut cfg, &provider);
        if list.is_empty() {
            entry_table.remove("models");
        } else {
            entry_table.insert(
                "models".to_string(),
                toml::Value::Array(list.iter().cloned().map(toml::Value::String).collect()),
            );
        }
        // 已移除的模型不再保留停用标记/覆盖项，换名保存时旧键也一并清掉
        if let Some(disabled) = entry_table
            .get_mut("disabled_models")
            .and_then(toml::Value::as_array_mut)
        {
            disabled.retain(|v| {
                v.as_str()
                    .is_some_and(|m| list.iter().any(|keep| keep == m))
            });
        }
        if let Some(configs) = entry_table
            .get_mut("model_configs")
            .and_then(toml::Value::as_table_mut)
        {
            configs.retain(|model, _| list.iter().any(|keep| keep == model));
        }
    }
    // 供应商开关：true 是默认值，不落盘
    if let Some(enabled) = body["enabled"].as_bool() {
        let entry_table = provider_entry_table(&mut cfg, &provider);
        if enabled {
            entry_table.remove("enabled");
        } else {
            entry_table.insert("enabled".to_string(), toml::Value::Boolean(false));
        }
    }
    // 停用模型清单（仍留在 models 里，只是不参与模型选择）
    if let Some(disabled) = body["disabled_models"].as_array() {
        let mut list: Vec<String> = Vec::new();
        for value in disabled {
            if let Some(m) = value.as_str().map(str::trim).filter(|m| !m.is_empty()) {
                if !list.iter().any(|existing| existing == m) {
                    list.push(m.to_string());
                }
            }
        }
        let entry_table = provider_entry_table(&mut cfg, &provider);
        if list.is_empty() {
            entry_table.remove("disabled_models");
        } else {
            entry_table.insert(
                "disabled_models".to_string(),
                toml::Value::Array(list.into_iter().map(toml::Value::String).collect()),
            );
        }
    }
    // 模型覆盖项：整表替换；空对象清除
    if let Some(configs) = body["model_configs"].as_object() {
        let mut table = toml::map::Map::new();
        for (model, value) in configs {
            let model = model.trim();
            if model.is_empty() {
                continue;
            }
            let mut item = toml::map::Map::new();
            if let Some(window) = value["context_window"].as_u64().filter(|w| *w > 0) {
                item.insert(
                    "context_window".to_string(),
                    toml::Value::Integer(window.min(i64::MAX as u64) as i64),
                );
            }
            if let Some(vision) = value["supports_image"].as_bool() {
                item.insert("supports_image".to_string(), toml::Value::Boolean(vision));
            }
            if !item.is_empty() {
                table.insert(model.to_string(), toml::Value::Table(item));
            }
        }
        let entry_table = provider_entry_table(&mut cfg, &provider);
        if table.is_empty() {
            entry_table.remove("model_configs");
        } else {
            entry_table.insert("model_configs".to_string(), toml::Value::Table(table));
        }
    }
    // 自定义供应商显示名（不改 provider id）；空串清除
    if let Some(label) = body["label"].as_str() {
        let label = label.trim();
        let entry_table = provider_entry_table(&mut cfg, &provider);
        if label.is_empty() {
            entry_table.remove("label");
        } else {
            entry_table.insert("label".to_string(), toml::Value::String(label.to_string()));
        }
    }
    if let Some(fmt) = &api_format {
        let default_kind = if nocode_providers::config::find_preset(&provider)
            .is_some_and(|p| matches!(p.kind, nocode_providers::config::ProviderKind::Anthropic))
        {
            "anthropic"
        } else if nocode_providers::config::find_preset(&provider).is_some_and(|p| {
            matches!(
                p.kind,
                nocode_providers::config::ProviderKind::OpenAiResponses
            )
        }) {
            "openai-responses"
        } else {
            "openai"
        };
        let kind_table = cfg
            .get_mut("providers")
            .and_then(|p| p.get_mut(&provider))
            .and_then(|v| v.as_table_mut());
        if fmt == default_kind {
            // 与默认一致：清掉显式 kind，保持配置干净
            if let Some(t) = kind_table {
                t.remove("kind");
            }
        } else {
            let explicit = match fmt.as_str() {
                "anthropic" => "anthropic",
                "openai-responses" => "openai-responses",
                _ => "openai",
            };
            set_table_str(&mut cfg, &[prov_path[0], prov_path[1], "kind"], explicit);
        }
    }

    let serialized = match toml::to_string_pretty(&cfg) {
        Ok(s) => s,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("toml: {e}")).into_response(),
    };
    if let Err(e) = nocode_core::config::atomic_write_private(&path, serialized.as_bytes()) {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("write: {e}")).into_response();
    }

    // 立即解析一次以返回生效结果；解析失败不算保存失败（配置已在盘上），
    // 但要告知 UI 原因（最常见：换了 provider 却没配它的 key）
    let resolved = nocode_providers::ProviderRegistry::load()
        .resolve(Some(&provider), model.as_deref().filter(|m| !m.is_empty()))
        .ok();
    let result = match &resolved {
        Some(r) => serde_json::json!({
            "ok": true,
            "provider": r.name,
            "model": r.model,
            "resolved": true,
        }),
        None => {
            // 用与 reload 后一致的路径（default 解析）评估失败原因
            let warning = nocode_providers::ProviderRegistry::load()
                .resolve(Some(&provider), None)
                .err()
                .map(|e| friendly_resolve_error(&e))
                .unwrap_or_else(|| "已保存，但该配置暂不可用".to_string());
            serde_json::json!({
                "ok": true,
                "provider": provider,
                "model": model.unwrap_or_default(),
                "resolved": false,
                "warning": warning,
            })
        }
    };
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&result).unwrap(),
    )
        .into_response()
}

/// 连通性探测：与原版一致，固定最小 prompt、最低思考档位、最多 1 个输出 token，
/// 只要求流正常走到结束事件（不强求正文）。
const CONNECTIVITY_PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECTIVITY_PROBE_SYSTEM: &str = "You are NoCode connectivity probe.";

fn connectivity_error_code(error: &nocode_providers::ProviderError) -> &'static str {
    use nocode_providers::ProviderError as E;
    match error {
        E::MissingApiKey(_) => "auth",
        E::UnknownProvider(_) => "provider_unavailable",
        E::Network(_) | E::StreamStalled(_) | E::Stream(_) => "network",
        E::Http { status, body } | E::RetryableHttp { status, body, .. } => match *status {
            401 | 403 => "auth",
            404 => "model_not_found",
            429 => "rate_limit",
            500..=599 => "server",
            _ if body.to_lowercase().contains("model") => "model_not_found",
            _ => "unknown",
        },
        E::Provider { code, message } => {
            let text = format!("{} {}", code.as_deref().unwrap_or(""), message).to_lowercase();
            if text.contains("auth") || text.contains("401") || text.contains("403") {
                "auth"
            } else if text.contains("model")
                && (text.contains("not found") || text.contains("unavailable"))
            {
                "model_not_found"
            } else if text.contains("rate") {
                "rate_limit"
            } else {
                "unknown"
            }
        }
        E::InvalidOption(_) | E::InvalidToolInput(_) => "unknown",
    }
}

fn connectivity_reply(
    provider: &str,
    model: &str,
    ok: bool,
    code: &str,
    message: &str,
    latency_ms: Option<u128>,
) -> Response {
    let body = serde_json::json!({
        "ok": ok,
        "provider": provider,
        "model": model,
        "code": code,
        "message": message,
        "latency_ms": latency_ms,
    });
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&body).unwrap(),
    )
        .into_response()
}

/// POST /api/settings/provider/test —— 测试某个供应商/模型是否能正常连通。
/// body: {provider, model}
pub(crate) async fn test_provider_model(
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Some(provider) = body["provider"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return (StatusCode::BAD_REQUEST, "provider required").into_response();
    };
    let Some(model) = body["model"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return (StatusCode::BAD_REQUEST, "model required").into_response();
    };

    let registry = nocode_providers::ProviderRegistry::load();
    if !registry.provider_enabled(provider) {
        return connectivity_reply(
            provider,
            model,
            false,
            "provider_unavailable",
            "Provider is disabled",
            None,
        );
    }
    let resolved = match registry.resolve(Some(provider), Some(model)) {
        Ok(resolved) => resolved,
        Err(error) => {
            let code = if matches!(error, nocode_providers::ProviderError::MissingApiKey(_)) {
                "auth"
            } else if matches!(error, nocode_providers::ProviderError::UnknownProvider(_)) {
                "provider_unavailable"
            } else {
                "unknown"
            };
            return connectivity_reply(
                provider,
                model,
                false,
                code,
                &friendly_resolve_error(&error),
                None,
            );
        }
    };

    let client = nocode_providers::build_client(&resolved);
    let request = nocode_providers::CompletionRequest {
        model: resolved.model.clone(),
        system: Some(CONNECTIVITY_PROBE_SYSTEM.to_string()),
        messages: vec![nocode_providers::Message::user_text("hi")],
        max_tokens: 1,
        option_maps: resolved
            .model_config
            .option_maps()
            .ok()
            .map(std::sync::Arc::new),
        reasoning_level: resolved
            .model_config
            .option_specs
            .reasoning_level
            .values
            .first()
            .cloned(),
        // OpenCode Go 等网关要求每个请求带 x-opencode-session；设置页没有会话，
        // 用一次性的探测 id，避免连通性测试被 MissingSessionID 误判为失败。
        session_id: Some(format!("connectivity-{}", uuid::Uuid::new_v4())),
        ..Default::default()
    };

    let started = Instant::now();
    let probe = async {
        let mut stream = client.stream(&request).await?;
        while let Some(event) = stream.next().await {
            if matches!(event?, nocode_providers::StreamEvent::MessageStop { .. }) {
                return Ok::<(), nocode_providers::ProviderError>(());
            }
        }
        Err(nocode_providers::ProviderError::Stream(
            "connectivity probe ended before finish".to_string(),
        ))
    };
    match tokio::time::timeout(CONNECTIVITY_PROBE_TIMEOUT, probe).await {
        Ok(Ok(())) => connectivity_reply(
            &resolved.name,
            &resolved.model,
            true,
            "",
            "connected",
            Some(started.elapsed().as_millis()),
        ),
        Ok(Err(error)) => connectivity_reply(
            &resolved.name,
            &resolved.model,
            false,
            connectivity_error_code(&error),
            &error.to_string(),
            Some(started.elapsed().as_millis()),
        ),
        Err(_) => connectivity_reply(
            &resolved.name,
            &resolved.model,
            false,
            "network",
            "Connection timed out after 60 seconds",
            Some(started.elapsed().as_millis()),
        ),
    }
}

/// 供应商的有效模型列表：`entry.models`（顺序即展示/拖拽顺序），
/// `entry.model` 不在列表时补在末尾；都没配置时回落到预设默认模型。
fn provider_models(
    name: &str,
    entry: Option<&nocode_providers::config::ProviderEntry>,
) -> Vec<String> {
    let mut models: Vec<String> = Vec::new();
    if let Some(e) = entry {
        for m in &e.models {
            let m = m.trim();
            if !m.is_empty() && !models.iter().any(|existing| existing == m) {
                models.push(m.to_string());
            }
        }
        if let Some(m) = e.model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            if !models.iter().any(|existing| existing == m) {
                models.push(m.to_string());
            }
        }
    }
    if models.is_empty() {
        if let Some(preset) = nocode_providers::config::find_preset(name) {
            models.extend(preset.default_models.iter().map(|m| m.to_string()));
        }
    }
    models
}

/// GET /api/settings/presets —— 内置供应商模板（添加供应商面板用）。
pub(crate) async fn settings_presets() -> Response {
    let rows: Vec<serde_json::Value> = nocode_providers::config::presets()
        .iter()
        .map(|p| {
            let models: Vec<String> = p.default_models.iter().map(|m| (*m).to_string()).collect();
            serde_json::json!({
                "name": p.name,
                "kind": p.kind.as_str(),
                "base_url": p.base_url,
                "models": p.default_models,
                "model_meta": model_meta_map(p.name, &models, None, p.kind.as_str()),
                "api_key_url": provider_api_key_url(p.name, None),
            })
        })
        .collect();
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&rows).unwrap_or_default(),
    )
        .into_response()
}

/// 读取当前生效的模型配置（供设置对话框回填；不含 API Key 明文）。
/// resolve 失败时退回 config.toml 的原始值——配置在盘上就该能被看见。
pub(crate) async fn settings_provider(State(state): State<AppState>) -> Response {
    let registry = nocode_providers::ProviderRegistry::load();
    let resolved = registry
        .resolve(
            state.agent_opts.provider.as_deref(),
            state.agent_opts.model.as_deref(),
        )
        .ok();
    let kind_str = |k: &nocode_providers::config::ProviderKind| k.as_str();
    // base_url 字段语义 = 显式覆盖值（entry.base_url），不含预设默认——
    // 对话框只应回填用户写过的覆盖，避免把预设端点误存为覆盖。
    // 按实际解析出的 provider 取（CLI `-p` 可能与 [default] 不同）。
    let override_base_url = |name: &str| {
        let cfg = nocode_providers::config::ConfigFile::load();
        cfg.providers.get(name).and_then(|e| e.base_url.clone())
    };
    let entry_headers = |name: &str| {
        let cfg = nocode_providers::config::ConfigFile::load();
        cfg.providers
            .get(name)
            .map(|e| serde_json::to_value(&e.headers).unwrap_or(serde_json::Value::Null))
            .unwrap_or(serde_json::json!({}))
    };
    let result = match resolved {
        Some(r) => {
            let cfg = nocode_providers::config::ConfigFile::load();
            let entry = cfg.providers.get(&r.name);
            let models = provider_models(&r.name, entry);
            serde_json::json!({
                "provider": r.name,
                "model": r.model,
                "models": models,
                "model_meta": model_meta_map(&r.name, &models, entry, kind_str(&r.kind)),
                "model_configs": model_configs_json(entry),
                "api_key_url": provider_api_key_url(&r.name, entry),
                "enabled": entry.is_none_or(ProviderEntry::is_enabled),
                "base_url": override_base_url(&r.name),
                "has_api_key": registry.has_configured_key(&r.name),
                "api_format": kind_str(&r.kind),
                "headers": entry_headers(&r.name),
            })
        }
        None => {
            // 未生效（如缺 key）：仍回填盘上已保存的值，避免「填过的东西不见了」
            let cfg = nocode_providers::config::ConfigFile::load();
            let default_provider = cfg.default.as_ref().and_then(|d| d.provider.clone());
            let entry = default_provider
                .as_ref()
                .and_then(|name| cfg.providers.get(name));
            let fallback_kind = default_provider
                .as_deref()
                .and_then(nocode_providers::config::find_preset)
                .map(|p| p.kind)
                .unwrap_or(nocode_providers::config::ProviderKind::OpenAiCompatible);
            let api_format = entry
                .and_then(|e| e.kind.as_deref())
                .map(|k| nocode_providers::config::ProviderKind::parse(k).as_str())
                .unwrap_or_else(|| fallback_kind.as_str());
            let name = default_provider.as_deref().unwrap_or("");
            let models = provider_models(name, entry);
            serde_json::json!({
                "provider": default_provider,
                "model": cfg.default.as_ref().and_then(|d| d.model.clone()),
                "models": models,
                "model_meta": model_meta_map(name, &models, entry, api_format),
                "model_configs": model_configs_json(entry),
                "api_key_url": provider_api_key_url(name, entry),
                "enabled": entry.is_none_or(ProviderEntry::is_enabled),
                "base_url": entry.and_then(|e| e.base_url.clone()),
                "has_api_key": default_provider
                    .as_deref()
                    .is_some_and(|name| registry.has_configured_key(name)),
                "api_format": api_format,
                "headers": entry
                    .map(|e| serde_json::to_value(&e.headers).unwrap_or_else(|_| serde_json::json!({})))
                    .unwrap_or_else(|| serde_json::json!({})),
            })
        }
    };
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&result).unwrap(),
    )
        .into_response()
}

/// 已配置的模型清单（设置面板「已配置的模型」列表；不含 key 明文）。
/// 数据源：config.toml `[providers.*]` 全部条目（设置页存 Key 时必定写条目）。
pub(crate) async fn settings_providers() -> Response {
    let cfg = nocode_providers::config::ConfigFile::load();
    // Key 存在加密凭据里，config.toml 的 api_key 字段早就清空了；
    // 这里必须走 registry，否则重启后「已配置」状态会丢。
    let registry = nocode_providers::ProviderRegistry::load();
    let default_provider = cfg
        .default
        .as_ref()
        .and_then(|d| d.provider.clone())
        .unwrap_or_default();
    let mut rows: Vec<serde_json::Value> = Vec::new();
    let mut push_row = |name: &str,
                        model: Option<String>,
                        base_url: Option<String>,
                        has_api_key: bool,
                        is_default: bool,
                        api_format: &str,
                        headers: &std::collections::BTreeMap<String, String>,
                        models: &[String],
                        enabled: bool,
                        label: Option<String>,
                        model_meta: &serde_json::Value,
                        model_configs: &serde_json::Value,
                        api_key_url: Option<String>| {
        rows.push(serde_json::json!({
            "name": name,
            "label": label,
            "model": model,
            "models": models,
            "base_url": base_url,
            "has_api_key": has_api_key,
            "is_default": is_default,
            "enabled": enabled,
            "api_format": api_format,
            "headers": headers,
            "model_meta": model_meta,
            "model_configs": model_configs,
            "api_key_url": api_key_url,
        }));
    };
    let preset_kind_str = |name: &str| match nocode_providers::config::find_preset(name) {
        Some(p) => p.kind.as_str(),
        None => "openai",
    };
    // config.toml 显式条目（即便没 key 也展示，便于补齐）
    for (name, entry) in &cfg.providers {
        let model = if name == &default_provider {
            cfg.default
                .as_ref()
                .and_then(|d| d.model.clone())
                .or_else(|| entry.model.clone())
        } else {
            entry.model.clone()
        }
        .or_else(|| {
            nocode_providers::config::find_preset(name)
                .and_then(|p| p.default_models.first().map(|m| m.to_string()))
        });
        let api_format = entry
            .kind
            .as_deref()
            .map(|k| nocode_providers::config::ProviderKind::parse(k).as_str())
            .unwrap_or_else(|| preset_kind_str(name));
        let models = provider_models(name, Some(entry));
        let meta = model_meta_map(name, &models, Some(entry), api_format);
        push_row(
            name,
            model,
            entry.base_url.clone(),
            registry.has_configured_key(name),
            name == &default_provider,
            api_format,
            &entry.headers,
            &models,
            entry.is_enabled(),
            entry.label.clone(),
            &meta,
            &model_configs_json(Some(entry)),
            provider_api_key_url(name, Some(entry)),
        );
    }
    rows.sort_by_key(|r| {
        let def = r["is_default"].as_bool() == Some(true);
        (!def, r["name"].as_str().unwrap_or_default().to_string())
    });
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&rows).unwrap(),
    )
        .into_response()
}

/// 切换默认模型（`[default]`），不动任何 provider 条目。
/// body: {provider, model?}
pub(crate) async fn set_default_provider(
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Some(provider) = body["provider"].as_str().map(|s| s.trim().to_string()) else {
        return (StatusCode::BAD_REQUEST, "provider required").into_response();
    };
    let model = body["model"]
        .as_str()
        .map(|s| s.trim().to_string())
        .filter(|m| !m.is_empty());

    // 先解析校验（不可用也允许保存，但告知原因——与 save_provider 一致）
    let resolved =
        nocode_providers::ProviderRegistry::load().resolve(Some(&provider), model.as_deref());

    let path = nocode_providers::config::config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut cfg: toml::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or(toml::Value::Table(Default::default()));
    if !cfg.is_table() {
        cfg = toml::Value::Table(Default::default());
    }
    set_table_str(&mut cfg, &["default", "provider"], &provider);
    if let Some(m) = &model {
        set_table_str(&mut cfg, &["default", "model"], m);
    }
    let serialized = match toml::to_string_pretty(&cfg) {
        Ok(s) => s,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("toml: {e}")).into_response(),
    };
    if let Err(e) = nocode_core::config::atomic_write_private(&path, serialized.as_bytes()) {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("write: {e}")).into_response();
    }

    let result = match resolved {
        Ok(r) => serde_json::json!({
            "ok": true,
            "provider": r.name,
            "model": r.model,
            "resolved": true,
        }),
        Err(e) => serde_json::json!({
            "ok": true,
            "provider": provider,
            "model": model.unwrap_or_default(),
            "resolved": false,
            "warning": friendly_resolve_error(&e),
        }),
    };
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&result).unwrap(),
    )
        .into_response()
}

/// 删除一个已配置的 provider 条目（`[providers.X]`）。
/// 若它是当前默认，自动挑一个剩余可用供应商接管 `[default]`；没有可用的就
/// 清空 `[default]`（下次解析回退到首个可用的供应商）。
pub(crate) async fn delete_provider(
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Response {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return (StatusCode::BAD_REQUEST, "invalid provider name").into_response();
    }
    let path = nocode_providers::config::config_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (StatusCode::NOT_FOUND, "no config").into_response();
    };
    let mut cfg: toml::Value = match toml::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "config parse failed").into_response()
        }
    };
    let is_default = cfg
        .get("default")
        .and_then(|d| d.get("provider"))
        .and_then(|p| p.as_str())
        .is_some_and(|provider| provider == name);
    let replacement = {
        let Some(providers) = cfg.get_mut("providers").and_then(|p| p.as_table_mut()) else {
            return (StatusCode::NOT_FOUND, "no providers configured").into_response();
        };
        if providers.remove(&name).is_none() {
            return (StatusCode::NOT_FOUND, "provider not found").into_response();
        }
        if is_default {
            pick_replacement_default(providers, &name)
        } else {
            None
        }
    };
    if is_default {
        match &replacement {
            Some((provider, model)) => {
                set_table_str(&mut cfg, &["default", "provider"], provider);
                match model.as_deref().filter(|model| !model.is_empty()) {
                    Some(model) => set_table_str(&mut cfg, &["default", "model"], model),
                    None => {
                        if let Some(default) = cfg.get_mut("default").and_then(|d| d.as_table_mut())
                        {
                            default.remove("model");
                        }
                    }
                }
            }
            // 没有可接管的供应商：把 [default] 整段去掉，避免指向已删除的条目
            None => {
                if let Some(root) = cfg.as_table_mut() {
                    root.remove("default");
                }
            }
        }
    }
    let serialized = match toml::to_string_pretty(&cfg) {
        Ok(s) => s,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("toml: {e}")).into_response(),
    };
    if let Err(e) = nocode_core::config::atomic_write_private(&path, serialized.as_bytes()) {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("write: {e}")).into_response();
    }
    if let Err(error) = nocode_core::credentials::delete_provider_key(&name).await {
        tracing::warn!("delete stored key for provider `{name}` failed: {error}");
    }
    let mut result = serde_json::json!({ "ok": true });
    if let Some((provider, model)) = replacement {
        result["default_provider"] = serde_json::json!(provider);
        result["default_model"] = serde_json::json!(model);
    }
    (
        [(header::CONTENT_TYPE, "application/json")],
        result.to_string(),
    )
        .into_response()
}

/// 默认供应商被删后的替代：优先选启用且可用的配置条目（有 Key、本地预设，
/// 或带 base_url 的自定义端点），否则退回有凭据 Key 的内置预设。
fn pick_replacement_default(
    providers: &toml::map::Map<String, toml::Value>,
    removed: &str,
) -> Option<(String, Option<String>)> {
    let registry = nocode_providers::ProviderRegistry::load();
    for (name, value) in providers {
        let Ok(entry): Result<ProviderEntry, _> = value.clone().try_into() else {
            continue;
        };
        if !entry.is_enabled() {
            continue;
        }
        let preset = nocode_providers::config::find_preset(name);
        let usable = registry.has_configured_key(name)
            || preset.is_some_and(|p| !p.requires_api_key)
            || (preset.is_none()
                && entry
                    .base_url
                    .as_deref()
                    .is_some_and(|url| !url.trim().is_empty()));
        if usable {
            return Some((name.clone(), default_model_for(name, &entry)));
        }
    }
    nocode_providers::config::presets()
        .iter()
        .find(|preset| preset.name != removed && registry.has_configured_key(preset.name))
        .map(|preset| {
            (
                preset.name.to_string(),
                preset.default_models.first().map(|m| m.to_string()),
            )
        })
}

/// 条目的首选模型：`model` → `models` 里第一个启用的 → 预设默认模型。
fn default_model_for(name: &str, entry: &ProviderEntry) -> Option<String> {
    let enabled = |model: &str| entry.model_enabled(model);
    entry
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty() && enabled(model))
        .map(str::to_string)
        .or_else(|| {
            entry
                .models
                .iter()
                .map(|model| model.trim())
                .find(|model| !model.is_empty() && enabled(model))
                .map(str::to_string)
        })
        .or_else(|| {
            nocode_providers::config::find_preset(name).and_then(|preset| {
                preset
                    .default_models
                    .iter()
                    .find(|model| enabled(model))
                    .map(|model| (*model).to_string())
            })
        })
}

/// 往嵌套表写字符串（路径中的表不存在时创建；中间键被写成非表值时替换成表，
/// 手改的 config.toml 如 `default = "x"` 不再在请求路径上 panic）。
fn set_table_str(cfg: &mut toml::Value, path: &[&str], value: &str) {
    let mut cur = cfg;
    for key in &path[..path.len() - 1] {
        let entry = coerce_table(
            cur.as_table_mut()
                .expect("config is table")
                .entry((*key).to_string())
                .or_insert(toml::Value::Table(Default::default())),
        );
        cur = entry;
    }
    cur.as_table_mut()
        .expect("walked path coerced to table")
        .insert(
            path[path.len() - 1].to_string(),
            toml::Value::String(value.to_string()),
        );
}

/// 工具搜索模式（`v2/setting.json` 的 `toolSearchMode`，原版默认 off）。
pub(crate) async fn settings_tool_search() -> Response {
    let mode = nocode_core::app_settings::tool_search_mode();
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "mode": mode.as_str() }).to_string(),
    )
        .into_response()
}

/// 保存工具搜索模式。`off` / `auto` / `local`；新会话或重建 agent 后生效。
pub(crate) async fn save_tool_search(axum::Json(body): axum::Json<serde_json::Value>) -> Response {
    let Some(mode) = body["mode"]
        .as_str()
        .and_then(nocode_core::tool_search::ToolSearchMode::parse)
    else {
        return (StatusCode::BAD_REQUEST, "invalid tool search mode").into_response();
    };
    match nocode_core::app_settings::set_tool_search_mode(mode) {
        Ok(()) => (
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "ok": true, "mode": mode.as_str() }).to_string(),
        )
            .into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
    }
}

/// 提问自动继续（`v2/setting.json` 的 `askUserQuestionAutoResolutionEnabled`，原版默认开）。
pub(crate) async fn settings_question_auto_continue() -> Response {
    let enabled = nocode_core::app_settings::question_auto_continue();
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "enabled": enabled }).to_string(),
    )
        .into_response()
}

/// 保存提问自动继续。关掉时正在倒计时的提问立刻停表；打开只对之后的提问生效。
pub(crate) async fn save_question_auto_continue(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Some(enabled) = body["enabled"].as_bool() else {
        return (StatusCode::BAD_REQUEST, "enabled must be a boolean").into_response();
    };
    if let Err(error) = nocode_core::app_settings::set_question_auto_continue(enabled) {
        return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response();
    }
    let snoozed = state.hub.set_question_auto_continue(enabled);
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "ok": true, "enabled": enabled, "snoozed": snoozed }).to_string(),
    )
        .into_response()
}

fn terminal_settings_json() -> serde_json::Value {
    serde_json::json!({
        "font_family": nocode_core::app_settings::terminal_font_family(),
        "inherit_system_profile": nocode_core::app_settings::terminal_inherit_system_profile(),
    })
}

/// 内置终端：终端字体（`terminalFontFamily`，空表示自动继承）和继承系统终端 Profile
/// （`terminalInheritSystemProfile`，原版默认开）。之后新开的终端生效。
pub(crate) async fn settings_terminal() -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        terminal_settings_json().to_string(),
    )
        .into_response()
}

/// 保存内置终端设置：只改请求里带的字段；`font_family` 为空或 null 时删掉这一项。
pub(crate) async fn save_terminal(axum::Json(body): axum::Json<serde_json::Value>) -> Response {
    let font = match body.get("font_family") {
        None => None,
        Some(serde_json::Value::Null) => Some(""),
        Some(serde_json::Value::String(font)) => Some(font.as_str()),
        Some(_) => {
            return (StatusCode::BAD_REQUEST, "font_family must be a string").into_response()
        }
    };
    let inherit = match body.get("inherit_system_profile") {
        None => None,
        Some(serde_json::Value::Bool(inherit)) => Some(*inherit),
        Some(_) => {
            return (
                StatusCode::BAD_REQUEST,
                "inherit_system_profile must be a boolean",
            )
                .into_response()
        }
    };
    let saved = font
        .map_or(Ok(()), nocode_core::app_settings::set_terminal_font_family)
        .and_then(|()| {
            inherit.map_or(
                Ok(()),
                nocode_core::app_settings::set_terminal_inherit_system_profile,
            )
        });
    match saved {
        Ok(()) => (
            [(header::CONTENT_TYPE, "application/json")],
            terminal_settings_json().to_string(),
        )
            .into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
    }
}

/// 网络出口设置（`[network]`）：HTTP 代理、不走代理的地址、自定义根证书。
/// 返回配置文件里写的值，不叠加 `NOCODE_*` 环境变量。
pub(crate) async fn settings_network() -> Response {
    let entry = nocode_providers::config::ConfigFile::load()
        .network
        .unwrap_or_default();
    let result = serde_json::json!({
        "http_proxy": entry.http_proxy.unwrap_or_default(),
        "no_proxy": entry.no_proxy.unwrap_or_default(),
        "ca_cert_file": entry.ca_cert_file.map(|p| p.display().to_string()).unwrap_or_default(),
    });
    (
        [(header::CONTENT_TYPE, "application/json")],
        result.to_string(),
    )
        .into_response()
}

/// 保存 `[network]`。body: {http_proxy, no_proxy, ca_cert_file}，空串删掉对应项。
/// 已建好的连接不受影响，重启应用后全部生效。
pub(crate) async fn save_network(axum::Json(body): axum::Json<serde_json::Value>) -> Response {
    let field = |key: &str| {
        body[key]
            .as_str()
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    let values = [
        ("http_proxy", field("http_proxy")),
        ("no_proxy", field("no_proxy")),
        ("ca_cert_file", field("ca_cert_file")),
    ];
    let [(_, proxy), _, (_, ca)] = &values;
    if !proxy.is_empty() && !nocode_providers::network::is_valid_proxy(proxy) {
        return (StatusCode::BAD_REQUEST, "invalid proxy address").into_response();
    }
    if !ca.is_empty() && !std::path::Path::new(ca).is_file() {
        return (StatusCode::BAD_REQUEST, "certificate file not found").into_response();
    }
    let path = nocode_providers::config::config_path();
    // 读不懂的配置文件不能覆盖掉，里面还有用户的模型和 key
    let mut cfg: toml::Value = match std::fs::read_to_string(&path) {
        Ok(text) => match toml::from_str(&text) {
            Ok(value) => value,
            Err(_) => {
                return (StatusCode::CONFLICT, "config.toml could not be parsed").into_response()
            }
        },
        Err(_) => toml::Value::Table(Default::default()),
    };
    let Some(root) = cfg.as_table_mut() else {
        return (StatusCode::CONFLICT, "config.toml could not be parsed").into_response();
    };
    let network = root
        .entry("network")
        .or_insert_with(|| toml::Value::Table(Default::default()));
    let Some(table) = network.as_table_mut() else {
        return (StatusCode::CONFLICT, "[network] is not a table").into_response();
    };
    for (key, value) in values {
        if value.is_empty() {
            table.remove(key);
        } else {
            table.insert(key.to_string(), toml::Value::String(value));
        }
    }
    if table.is_empty() {
        root.remove("network");
    }
    let serialized = match toml::to_string_pretty(&cfg) {
        Ok(s) => s,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("toml: {e}")).into_response(),
    };
    if let Err(e) = nocode_core::config::atomic_write_private(&path, serialized.as_bytes()) {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("write: {e}")).into_response();
    }
    (
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"ok":true}"#,
    )
        .into_response()
}

/// 浏览器设置（`[browser]`）：开关、驱动后端、gateway 端口、自动暂停。
/// 读不到段时返回默认值（启用 / native / 26532 / 开）。
pub(crate) async fn settings_browser() -> Response {
    let entry = crate::browser_gateway::browser_settings();
    let body = serde_json::json!({
        "enabled": entry.enabled,
        "backend": entry.backend,
        "port": entry.port,
        "auto_pause": entry.auto_pause,
    });
    (
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// 保存 `[browser]`。body: {enabled, backend, port, auto_pause}。端口/后端改后重启应用生效。
pub(crate) async fn save_browser(axum::Json(body): axum::Json<serde_json::Value>) -> Response {
    let enabled = body["enabled"].as_bool();
    let auto_pause = body["auto_pause"].as_bool();
    let port = match body["port"].as_u64() {
        Some(port) if (1..=65535).contains(&port) => port as u16,
        _ => return (StatusCode::BAD_REQUEST, "invalid port").into_response(),
    };
    let backend = match body["backend"].as_str() {
        Some("native") => "native",
        Some("extension") => "extension",
        _ => return (StatusCode::BAD_REQUEST, "invalid backend").into_response(),
    };
    let (Some(enabled), Some(auto_pause)) = (enabled, auto_pause) else {
        return (StatusCode::BAD_REQUEST, "enabled/auto_pause required").into_response();
    };
    let path = nocode_providers::config::config_path();
    // 读不懂的配置文件不能覆盖掉，里面还有用户的模型和 key
    let mut cfg: toml::Value = match std::fs::read_to_string(&path) {
        Ok(text) => match toml::from_str(&text) {
            Ok(value) => value,
            Err(_) => {
                return (StatusCode::CONFLICT, "config.toml could not be parsed").into_response()
            }
        },
        Err(_) => toml::Value::Table(Default::default()),
    };
    let Some(root) = cfg.as_table_mut() else {
        return (StatusCode::CONFLICT, "config.toml could not be parsed").into_response();
    };
    let browser = coerce_table(
        root.entry("browser".to_string())
            .or_insert(toml::Value::Table(Default::default())),
    );
    let Some(table) = browser.as_table_mut() else {
        return (StatusCode::CONFLICT, "[browser] is not a table").into_response();
    };
    table.insert("enabled".to_string(), toml::Value::Boolean(enabled));
    table.insert("backend".to_string(), toml::Value::String(backend.to_string()));
    table.insert("port".to_string(), toml::Value::Integer(port as i64));
    table.insert("autoPause".to_string(), toml::Value::Boolean(auto_pause));
    let serialized = match toml::to_string_pretty(&cfg) {
        Ok(s) => s,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("toml: {e}")).into_response(),
    };
    if let Err(e) = nocode_core::config::atomic_write_private(&path, serialized.as_bytes()) {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("write: {e}")).into_response();
    }
    (
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"ok":true}"#,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 手改的 config.toml 把中间键写成标量（`default = "x"`、`providers = "y"`）
    /// 时，写配置接口应把它替换成表而不是 panic。
    #[test]
    fn malformed_config_intermediates_are_coerced_instead_of_panicking() {
        let mut cfg: toml::Value = toml::from_str("default = \"x\"\nproviders = \"y\"").unwrap();
        set_table_str(&mut cfg, &["default", "provider"], "custom");
        provider_entry_table(&mut cfg, "custom").insert(
            "base_url".to_string(),
            toml::Value::String("https://example.com".to_string()),
        );
        assert_eq!(cfg["default"]["provider"].as_str(), Some("custom"));
        assert_eq!(
            cfg["providers"]["custom"]["base_url"].as_str(),
            Some("https://example.com")
        );
    }
}
