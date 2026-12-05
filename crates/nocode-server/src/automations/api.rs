//! 定时任务 REST 接口。错误用纯文本：页面按错误码匹配，其余直接显示给用户。

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use nocode_core::automation::service::{AutomationService, RunNowStatus};
use nocode_core::automation::{
    Automation, AutomationCreateParams, AutomationError, AutomationUpdateParams,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::Automations;
use crate::workspace_fs::resolve_allowed;
use crate::AppState;

type ApiError = (StatusCode, String);
type ApiResult<T> = Result<Json<T>, ApiError>;

/// 页面靠这个文本区分「已经在跑」和其他失败。
const ALREADY_RUNNING: &str = "AUTOMATION_ALREADY_RUNNING";

fn failure(error: AutomationError) -> ApiError {
    let status = match &error {
        AutomationError::CreateLimit => StatusCode::CONFLICT,
        AutomationError::NotInWorkspace => StatusCode::NOT_FOUND,
        AutomationError::DispatcherUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        AutomationError::Store(_)
        | AutomationError::Io(_)
        | AutomationError::Join(_)
        | AutomationError::RunSelectionUnavailable(_) => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    };
    (status, error.to_string())
}

fn not_found() -> ApiError {
    failure(AutomationError::NotInWorkspace)
}

/// 任务库打不开时整个接口不可用，但不影响服务端其余部分。
fn automations(state: &AppState) -> Result<&Automations, ApiError> {
    state.automations.as_deref().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "scheduled tasks are unavailable".to_string(),
        )
    })
}

fn service(state: &AppState) -> Result<&AutomationService, ApiError> {
    automations(state).map(|automations| &automations.service)
}

async fn find(service: &AutomationService, id: &str) -> Result<Automation, ApiError> {
    service
        .get(id, None)
        .await
        .map_err(failure)?
        .ok_or_else(not_found)
}

async fn list(State(state): State<AppState>) -> ApiResult<Value> {
    let automations = service(&state)?.list(None).await.map_err(failure)?;
    Ok(Json(json!({ "automations": automations })))
}

async fn create(
    State(state): State<AppState>,
    Json(mut params): Json<AutomationCreateParams>,
) -> ApiResult<Automation> {
    let automations = automations(&state)?;
    let requested = params.workspace_path.clone();
    let workspace = resolve_allowed(&state, &requested).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            format!("workspace not allowed: {requested}"),
        )
    })?;
    params.workspace_path = workspace.to_string_lossy().into_owned();
    let automation = automations.service.create(params).await.map_err(failure)?;
    automations.scheduler.wake();
    Ok(Json(automation))
}

async fn get_one(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Automation> {
    find(service(&state)?, &id).await.map(Json)
}

async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(params): Json<AutomationUpdateParams>,
) -> ApiResult<Automation> {
    let automations = automations(&state)?;
    let automation = automations
        .service
        .update(&id, params, None)
        .await
        .map_err(failure)?;
    automations.scheduler.wake();
    automation.map(Json).ok_or_else(not_found)
}

async fn remove(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    match service(&state)?.delete(&id, None).await.map_err(failure)? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(not_found()),
    }
}

#[derive(Deserialize)]
struct EnabledParams {
    enabled: bool,
}

async fn set_enabled(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(params): Json<EnabledParams>,
) -> ApiResult<Automation> {
    let automations = automations(&state)?;
    find(&automations.service, &id).await?;
    automations
        .service
        .set_enabled(&id, params.enabled, None)
        .await
        .map_err(failure)?;
    automations.scheduler.wake();
    find(&automations.service, &id).await.map(Json)
}

/// 只有失败态的任务会重排，其余原样返回。
async fn restart(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Automation> {
    let automations = automations(&state)?;
    find(&automations.service, &id).await?;
    automations
        .service
        .restart(&id, None)
        .await
        .map_err(failure)?;
    automations.scheduler.wake();
    find(&automations.service, &id).await.map(Json)
}

/// 立即运行不动原计划；同一任务还有一次手动运行没结束时拒绝。
async fn run_now(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let service = service(&state)?;
    find(service, &id).await?;
    match service.run_now(&id, None).await.map_err(failure)?.status {
        RunNowStatus::Queued => Ok((StatusCode::ACCEPTED, Json(json!({ "status": "queued" })))),
        RunNowStatus::Duplicate => Err((StatusCode::CONFLICT, ALREADY_RUNNING.to_string())),
    }
}

async fn runs(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Value> {
    let service = service(&state)?;
    find(service, &id).await?;
    let runs = service.list_runs(&id, None).await.map_err(failure)?;
    Ok(Json(json!({ "runs": runs })))
}

async fn delete_run(
    State(state): State<AppState>,
    Path((id, run_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let service = service(&state)?;
    let runs = service.list_runs(&id, None).await.map_err(failure)?;
    if !runs.iter().any(|run| run.run_id == run_id) {
        return Err(not_found());
    }
    service.delete_run(&run_id, None).await.map_err(failure)?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/automations", get(list).post(create))
        .route(
            "/api/automations/{id}",
            get(get_one).patch(update).delete(remove),
        )
        .route("/api/automations/{id}/enabled", post(set_enabled))
        .route("/api/automations/{id}/restart", post(restart))
        .route("/api/automations/{id}/run", post(run_now))
        .route("/api/automations/{id}/runs", get(runs))
        .route("/api/automations/{id}/runs/{run_id}", delete(delete_run))
}
