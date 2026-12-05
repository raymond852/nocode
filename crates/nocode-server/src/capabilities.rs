//! 能力配置 API：MCP 服务器（[`mcp`]）/ 技能（[`skills`]）/ 记忆（[`memories`]），
//! 以及从外部 Agent 导入（[`import`]）。
//!
//! 所有 workspace 参数经 [`workspace_fs::resolve_allowed`] 白名单校验。

use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use std::path::PathBuf;

use crate::workspace_fs::resolve_allowed;
use crate::AppState;

pub(crate) mod import;
pub(crate) mod mcp;
pub(crate) mod memories;
pub(crate) mod skills;

/// 缺省或空串表示不带工作区（只看用户级）；其余必须是打开着的工作区。
fn workspace_root(state: &AppState, workspace: Option<&str>) -> Result<Option<PathBuf>, Response> {
    match workspace.filter(|workspace| !workspace.is_empty()) {
        None => Ok(None),
        Some(workspace) => resolve_allowed(state, workspace)
            .map(Some)
            .ok_or_else(|| err(StatusCode::BAD_REQUEST, "workspace not allowed")),
    }
}

fn json_response(v: &serde_json::Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(v).unwrap(),
    )
        .into_response()
}

fn err(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, msg.to_string()).into_response()
}
