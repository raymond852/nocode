//! MCP 设置页（原版 McpSettingsSection）：用户级 `<cli>/config.json`、工作区
//! `<ws>/.nocode/config.json` 的 `mcp.servers`，某一级没有 server 时列出 `.agents/mcp.json`
//! （只能开关）。写完作废缓存的连接和空闲 agent，新会话、下一轮就用上新配置。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use nocode_core::config::{self, McpFileScope, McpFileSource};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{err, json_response};
use crate::workspace_fs::resolve_allowed;
use crate::AppState;

/// 状态查询最多等这么久；还在连的（比如等浏览器授权）先回 `pending`，连接在后台继续。
const STATUS_WAIT: Duration = Duration::from_millis(2500);

/// 缺省或空串是用户级；其余必须是打开着的工作区。
fn scope_root(state: &AppState, workspace: Option<&str>) -> Result<Option<PathBuf>, Response> {
    match workspace.filter(|workspace| !workspace.is_empty()) {
        None => Ok(None),
        Some(workspace) => resolve_allowed(state, workspace)
            .map(Some)
            .ok_or_else(|| err(StatusCode::BAD_REQUEST, "workspace not allowed")),
    }
}

fn file_scope(root: &Option<PathBuf>) -> McpFileScope<'_> {
    match root {
        Some(root) => McpFileScope::Workspace(root),
        None => McpFileScope::User,
    }
}

/// GET /api/capabilities/mcp?workspace= —— 这一级的 server 声明（缺省用户级），文件里的顺序。
pub(crate) async fn list(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let root = match scope_root(&state, q.get("workspace").map(String::as_str)) {
        Ok(root) => root,
        Err(response) => return response,
    };
    if root.is_none() {
        match migrate_toml_servers() {
            Ok(true) => state.hub.invalidate_mcp().await,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!("mcp: cannot move config.toml servers into config.json: {error}")
            }
        }
    }
    let scope = file_scope(&root);
    match config::list_mcp_file_servers(scope) {
        Ok(servers) => json_response(&json!({
            "scope": if root.is_some() { "project" } else { "user" },
            "filePath": scope.file(McpFileSource::Nocode),
            "servers": servers,
        })),
        Err(error) => err(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct McpChange {
    action: String,
    name: String,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    config: Option<Value>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    source: Option<String>,
}

/// POST /api/capabilities/mcp —— `upsert` / `delete` / `set-enabled`（原版 saveMcpToUserDirectory）。
/// 新增和改写整条替换、同名覆盖；开关写回条目所在的文件（`source`）。
pub(crate) async fn change(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<McpChange>,
) -> Response {
    let root = match scope_root(&state, body.workspace.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let scope = file_scope(&root);
    let name = body.name.as_str();
    if name.trim().is_empty() || name.chars().any(char::is_control) {
        return err(StatusCode::BAD_REQUEST, "invalid MCP server name");
    }
    let result = match body.action.as_str() {
        "upsert" => {
            let Some(server) = body.config else {
                return err(
                    StatusCode::BAD_REQUEST,
                    "Missing MCP config for upsert action",
                );
            };
            if let Err(issue) = config::validate_mcp_server(&server) {
                return err(StatusCode::BAD_REQUEST, issue);
            }
            config::upsert_mcp_file_server(scope, name, server).map(|()| true)
        }
        "delete" => config::delete_mcp_file_server(scope, name),
        "set-enabled" => {
            let Some(enabled) = body.enabled else {
                return err(
                    StatusCode::BAD_REQUEST,
                    "Missing enabled value for MCP set-enabled action",
                );
            };
            let source = match body.source.as_deref() {
                None => McpFileSource::Nocode,
                Some(raw) => match McpFileSource::parse(raw) {
                    Some(source) => source,
                    None => return err(StatusCode::BAD_REQUEST, format!("unknown source: {raw}")),
                },
            };
            config::set_mcp_file_server_enabled(scope, source, name, enabled)
        }
        other => return err(StatusCode::BAD_REQUEST, format!("unknown action: {other}")),
    };
    match result {
        Ok(true) => {
            state.hub.invalidate_mcp().await;
            json_response(&json!({ "ok": true }))
        }
        Ok(false) => err(
            StatusCode::NOT_FOUND,
            format!("MCP server not found: {name}"),
        ),
        Err(error) => err(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

/// GET /api/capabilities/mcp/status?workspace=&refresh=1 —— 工作区里每个 server 的实时状态。
/// 第一次查询会建立连接；`refresh` 现读配置、重连已断开的。
pub(crate) async fn status(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(workspace) = q
        .get("workspace")
        .filter(|workspace| !workspace.is_empty())
        .and_then(|workspace| resolve_allowed(&state, workspace))
    else {
        return err(StatusCode::BAD_REQUEST, "workspace not allowed");
    };
    let refresh = q
        .get("refresh")
        .is_some_and(|value| value == "1" || value == "true");
    let hub = state.hub.clone();
    let task = tokio::spawn(async move {
        if refresh {
            hub.mcp_refresh(&workspace).await
        } else {
            hub.mcp_status(&workspace).await
        }
    });
    match tokio::time::timeout(STATUS_WAIT, task).await {
        Ok(Ok(servers)) => json_response(&json!({ "pending": false, "servers": servers })),
        Ok(Err(error)) => err(StatusCode::INTERNAL_SERVER_ERROR, error),
        Err(_) => json_response(&json!({ "pending": true, "servers": {} })),
    }
}

/// POST /api/capabilities/mcp/trust —— 批准或撤销项目声明的 MCP server。
/// body: {workspace, name, digest, trusted}；`digest` 取自状态里的 `workspaceTrust.declarationDigest`。
pub(crate) async fn trust(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let Some(workspace) = body["workspace"]
        .as_str()
        .and_then(|workspace| resolve_allowed(&state, workspace))
    else {
        return err(StatusCode::BAD_REQUEST, "workspace not allowed");
    };
    let (Some(name), Some(digest)) = (body["name"].as_str(), body["digest"].as_str()) else {
        return err(StatusCode::BAD_REQUEST, "name and digest required");
    };
    let trusted = body["trusted"].as_bool().unwrap_or(true);
    match state
        .hub
        .mcp_decide_trust(&workspace, name, digest, trusted)
        .await
    {
        Ok(()) => json_response(&json!({ "ok": true })),
        // 原版的 reasonCode：声明变了或信任文件不可用
        Err(code) => err(StatusCode::CONFLICT, code),
    }
}

/// 上一版把用户级 MCP 写在 `config.toml [mcp.servers.*]`：打开列表时搬进 `config.json`
/// （同名以 JSON 为准），再从 `config.toml` 去掉，之后只有原版的那一个位置。返回是否搬过。
fn migrate_toml_servers() -> Result<bool, String> {
    let path = nocode_providers::config::config_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(false);
    };
    // 写坏的 config.toml 留给加载时报错，这里不碰
    let Ok(mut doc) = toml::from_str::<toml::Table>(&text) else {
        return Ok(false);
    };
    let Some(servers) = doc
        .get("mcp")
        .and_then(|mcp| mcp.get("servers"))
        .and_then(toml::Value::as_table)
        .filter(|servers| !servers.is_empty())
        .cloned()
    else {
        return Ok(false);
    };
    let existing: HashSet<String> = config::list_mcp_file_servers(McpFileScope::User)?
        .into_iter()
        .filter(|server| server.source == McpFileSource::Nocode)
        .map(|server| server.name)
        .collect();
    for (name, value) in &servers {
        if existing.contains(name) {
            continue;
        }
        let entry: nocode_providers::config::McpServerEntry = value
            .clone()
            .try_into()
            .map_err(|error| format!("config.toml mcp.servers.{name}: {error}"))?;
        config::upsert_mcp_file_server(
            McpFileScope::User,
            name,
            config::mcp_server_to_json(&entry),
        )?;
    }
    if let Some(toml::Value::Table(mcp)) = doc.get_mut("mcp") {
        mcp.remove("servers");
        if mcp.is_empty() {
            doc.remove("mcp");
        }
    }
    let text = toml::to_string_pretty(&doc).map_err(|error| error.to_string())?;
    config::atomic_write_private(&path, text.as_bytes()).map_err(|error| error.to_string())?;
    Ok(true)
}
