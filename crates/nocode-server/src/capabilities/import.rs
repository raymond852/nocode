//! 从外部 Agent 导入技能和 MCP 服务器（原版 settingsSync 的 detect / importSelected）。
//! 来源、目标和跳过规则见 [`nocode_core::agent_import`]。技能清单每轮现扫，导入后下一轮
//! 就能用；写了 MCP 配置要让运行时重读。

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use nocode_core::agent_import::{self, ImportCategory, ImportPaths, ImportSelection};
use serde::Deserialize;
use serde_json::json;

use super::{err, json_response, workspace_root};
use crate::AppState;

/// GET /api/capabilities/import?category=skills|mcpServers&workspace= —— 各家 Agent 里能导入的条目。
/// 带工作区时连同工作区里的项目级目录一起扫。
pub(crate) async fn detect(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let raw = q.get("category").map(String::as_str).unwrap_or_default();
    let Some(category) = ImportCategory::parse(raw) else {
        return err(StatusCode::BAD_REQUEST, format!("unknown category: {raw}"));
    };
    let root = match workspace_root(&state, q.get("workspace").map(String::as_str)) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let discovery = tokio::task::spawn_blocking(move || {
        agent_import::detect(category, root.as_deref(), &ImportPaths::current())
    })
    .await;
    match discovery {
        Ok(discovery) => json_response(&json!(discovery)),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "import scan failed"),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ImportRequest {
    #[serde(default)]
    workspace: Option<String>,
    selections: Vec<ImportSelection>,
}

/// POST /api/capabilities/import {workspace?, selections:[{category, agent, sourceScope?,
/// targetScope?, importMode?, skillPaths?, mcpServerPaths?}]} —— 逐项的导入结果。
pub(crate) async fn import(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<ImportRequest>,
) -> Response {
    let root = match workspace_root(&state, body.workspace.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let selections = body.selections;
    let result = tokio::task::spawn_blocking(move || {
        agent_import::import(root.as_deref(), &ImportPaths::current(), &selections)
    })
    .await;
    let Ok(result) = result else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "import failed");
    };
    if result.imported_mcp() {
        state.hub.invalidate_mcp().await;
    }
    json_response(&json!(result))
}
