//! 交互视图（Gen UI）接口：拼好的沙箱文档、widget 状态。
//! 路径防护、状态边界和文档拼装都在 `nocode_core::gen_ui`，这里只做 HTTP 适配。
//! 错误用纯文本，页面直接显示。

use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use nocode_core::gen_ui::{self, files, frame, state, GenUiError};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::session_meta;
use crate::AppState;

type ApiError = (StatusCode, String);
type ApiResult = Result<Json<Value>, ApiError>;

fn failure(error: GenUiError) -> ApiError {
    let status = match &error {
        GenUiError::Invalid(_) => StatusCode::BAD_REQUEST,
        GenUiError::NotFound(_) => StatusCode::NOT_FOUND,
        GenUiError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, error.to_string())
}

fn check_session_id(id: &str) -> Result<(), ApiError> {
    if session_meta::valid_session_id(id) && gen_ui::valid_session_segment(id) {
        Ok(())
    } else {
        Err((StatusCode::BAD_REQUEST, "invalid session id".to_string()))
    }
}

/// 写状态要求会话存在：不给不存在的会话建状态目录。
fn check_session_exists(id: &str) -> Result<(), ApiError> {
    let file = nocode_core::session::sessions_dir().join(format!("{id}.jsonl"));
    if file.exists() || session_meta::get(id).is_some() {
        Ok(())
    } else {
        Err((StatusCode::NOT_FOUND, "session not found".to_string()))
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, GenUiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(failure)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameRequest {
    path: String,
    theme: String,
    #[serde(default)]
    tokens: Value,
}

/// POST /api/sessions/{id}/gen-ui/frame `{path, theme, tokens}` → `{path, html}`。
/// `path` 是规范化后的位置：页面之后读写状态都用它。
async fn frame_document(Path(id): Path<String>, Json(request): Json<FrameRequest>) -> ApiResult {
    check_session_id(&id)?;
    let theme = frame::Theme::parse(&request.theme).map_err(failure)?;
    let tokens = frame::validate_tokens(&request.tokens).map_err(failure)?;
    let data_dir = nocode_providers::config::data_dir();
    let path = request.path;
    let body = blocking(move || {
        let document = files::read_document(&data_dir, &path)?;
        let saved = state::get_state(&data_dir, &id, &document.path)?;
        let html = frame::compose_frame(
            &document.html,
            saved.as_ref(),
            &frame::FrameOptions { theme, tokens },
        );
        Ok(json!({ "path": document.path, "html": html }))
    })
    .await?;
    Ok(Json(body))
}

#[derive(Deserialize)]
struct StateQuery {
    path: String,
}

/// GET /api/sessions/{id}/gen-ui/state?path= → `{state}`（没存过为 null）。
async fn get_state(Path(id): Path<String>, Query(query): Query<StateQuery>) -> ApiResult {
    check_session_id(&id)?;
    files::validate_reference_path(&query.path).map_err(failure)?;
    let data_dir = nocode_providers::config::data_dir();
    let saved = blocking(move || state::get_state(&data_dir, &id, &query.path)).await?;
    Ok(Json(json!({ "state": saved })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StateWrite {
    path: String,
    state: Value,
}

/// PUT /api/sessions/{id}/gen-ui/state `{path, state}` → `{state, updatedAt}`。
async fn put_state(Path(id): Path<String>, Json(request): Json<StateWrite>) -> ApiResult {
    check_session_id(&id)?;
    files::validate_reference_path(&request.path).map_err(failure)?;
    let parsed = state::parse_state(&request.state).map_err(failure)?;
    check_session_exists(&id)?;
    let data_dir = nocode_providers::config::data_dir();
    let record = blocking(move || state::set_state(&data_dir, &id, &request.path, &parsed)).await?;
    Ok(Json(
        json!({ "state": record.state, "updatedAt": record.updated_at }),
    ))
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/sessions/{id}/gen-ui/frame", post(frame_document))
        .route(
            "/api/sessions/{id}/gen-ui/state",
            get(get_state).put(put_state),
        )
}
