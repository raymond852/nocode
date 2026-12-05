//! 技能设置页（原版 SkillsSection 的 skills.list / setEnabled / deleteSkill）。
//! 发现规则见 [`nocode_core::skill_settings`]。清单每轮现扫，开关和删除下一轮就生效，
//! 不用作废 agent。

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use nocode_core::skill_settings::{self, SkillActionError, SkillPaths, SkillScope};
use serde::Deserialize;
use serde_json::json;

use super::{err, json_response, workspace_root};
use crate::AppState;

/// GET /api/capabilities/skills?workspace=&scope=user|workspace —— 技能和扫描诊断。
/// 不带 `scope` 时两级都列（输入框 `$` 补全用）。
pub(crate) async fn list(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let root = match workspace_root(&state, q.get("workspace").map(String::as_str)) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let scope = match q.get("scope").map(String::as_str).filter(|s| !s.is_empty()) {
        None => None,
        Some(value) => match SkillScope::parse(value) {
            Some(scope) => Some(scope),
            None => return err(StatusCode::BAD_REQUEST, format!("unknown scope: {value}")),
        },
    };
    if scope == Some(SkillScope::Workspace) && root.is_none() {
        return err(StatusCode::BAD_REQUEST, "workspace required");
    }
    let listed = tokio::task::spawn_blocking(move || {
        skill_settings::list(root.as_deref(), &SkillPaths::current())
    })
    .await;
    let Ok(mut listed) = listed else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "skill discovery failed");
    };
    if let Some(scope) = scope {
        listed.skills.retain(|skill| skill.scope == scope);
    }
    json_response(&json!(listed))
}

#[derive(Debug, Deserialize)]
pub(crate) struct SkillChange {
    action: String,
    id: String,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
}

/// POST /api/capabilities/skills {action:"set-enabled"|"delete", id, workspace?, enabled?}
/// `id` 来自同一工作区的清单；找技能时按原样重新扫描。
pub(crate) async fn change(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<SkillChange>,
) -> Response {
    let root = match workspace_root(&state, body.workspace.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let paths = SkillPaths::current();
    let id = body.id;
    let result = match (body.action.as_str(), body.enabled) {
        ("set-enabled", Some(enabled)) => {
            tokio::task::spawn_blocking(move || {
                skill_settings::set_enabled(root.as_deref(), &paths, &id, enabled)
            })
            .await
        }
        ("set-enabled", None) => return err(StatusCode::BAD_REQUEST, "enabled required"),
        ("delete", _) => {
            tokio::task::spawn_blocking(move || {
                skill_settings::delete(root.as_deref(), &paths, &id)
            })
            .await
        }
        (action, _) => return err(StatusCode::BAD_REQUEST, format!("unknown action: {action}")),
    };
    match result {
        Ok(Ok(())) => json_response(&json!({ "ok": true })),
        Ok(Err(error)) => {
            let status = match error {
                SkillActionError::NotFound(_) => StatusCode::NOT_FOUND,
                SkillActionError::Denied(_) => StatusCode::FORBIDDEN,
                SkillActionError::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            err(status, error)
        }
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "skill change failed"),
    }
}
