//! 记忆设置页：「工作区记忆」开关（`v2/setting.json` 的 `memoryEnabled`，新会话生效）
//! 和只读的记忆文件列表（原版 `listProjectMemories`）。文件由模型用 Write / Edit 维护，
//! 这里不新建也不删除，只交给编辑器打开。

use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{json, Value};

use super::{err, json_response};

/// GET /api/capabilities/memories → `{enabled, workspaces}`；开关关着时不扫描目录。
pub(crate) async fn list() -> Response {
    if !nocode_core::app_settings::memory_enabled() {
        return json_response(&json!({ "enabled": false, "workspaces": [] }));
    }
    match nocode_core::memories::list_project_memories() {
        Ok(workspaces) => json_response(&json!({ "enabled": true, "workspaces": workspaces })),
        Err(error) => err(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

/// PUT /api/capabilities/memories `{enabled}` —— 切换工作区记忆。
pub(crate) async fn set_enabled(axum::Json(body): axum::Json<Value>) -> Response {
    let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
        return err(StatusCode::BAD_REQUEST, "enabled must be a boolean");
    };
    match nocode_core::app_settings::set_memory_enabled(enabled) {
        Ok(()) => json_response(&json!({ "enabled": enabled })),
        Err(error) => err(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}
