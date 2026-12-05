//! SQLite 行 ↔ 领域类型。
//!
//! 读取是宽松的：历史版本和外部写入留下的脏数据不能拖垮列表或调度器，能按缺失读就按缺失读，
//! 整行解码不了的跳过并记日志。写入是严格的：仓库是绕过 RPC 时的最终持久化边界。

use rusqlite::Row;

use crate::automation::types::{
    is_valid_task_mode, Automation, AutomationError, AutomationRun, DispatchStatus,
    LifecycleStatus, LocationKind, ModelSelection, RunDispatchStatus, RunOutcome, RunTrigger,
    ScheduleRule,
};

const MAX_ADDITIONAL_DIRECTORIES: usize = 256;

pub(super) fn assert_valid_mode(mode: Option<&str>) -> Result<(), AutomationError> {
    match mode {
        Some(mode) if !is_valid_task_mode(mode) => {
            // 读取兼容历史脏数据不代表允许继续写脏数据。
            Err(AutomationError::InvalidMode(mode.to_string()))
        }
        _ => Ok(()),
    }
}

/// 旧字段只能经过独立 importer；新字段损坏或明确清空时不能复活旧选择。
pub(super) fn read_selection(value: Option<&str>) -> Option<ModelSelection> {
    let value = value.filter(|value| !value.is_empty())?;
    serde_json::from_str::<ModelSelection>(value)
        .ok()?
        .normalized()
}

pub(super) fn serialize_selection(
    selection: Option<&ModelSelection>,
) -> Result<Option<String>, AutomationError> {
    let Some(selection) = selection else {
        return Ok(None);
    };
    let normalized = selection
        .normalized()
        .ok_or(AutomationError::InvalidModelSelection)?;
    serde_json::to_string(&normalized)
        .map(Some)
        .map_err(|_| AutomationError::InvalidModelSelection)
}

fn valid_directories(directories: &[String]) -> bool {
    directories.len() <= MAX_ADDITIONAL_DIRECTORIES
        && directories.iter().all(|directory| !directory.is_empty())
}

pub(super) fn serialize_directories(
    directories: Option<&[String]>,
) -> Result<Option<String>, AutomationError> {
    let Some(directories) = directories else {
        return Ok(None);
    };
    if !valid_directories(directories) {
        return Err(AutomationError::InvalidAdditionalDirectories);
    }
    serde_json::to_string(directories)
        .map(Some)
        .map_err(|_| AutomationError::InvalidAdditionalDirectories)
}

pub(super) fn serialize_rule(
    rule: Option<&ScheduleRule>,
) -> Result<Option<String>, AutomationError> {
    rule.map(|rule| {
        serde_json::to_string(rule)
            .map_err(|error| AutomationError::InvalidScheduleRule(error.to_string()))
    })
    .transpose()
}

fn read_directories(automation_id: &str, raw: Option<String>) -> Option<Vec<String>> {
    let raw = raw?;
    let parsed = serde_json::from_str::<Vec<String>>(&raw)
        .ok()
        .filter(|directories| valid_directories(directories));
    if parsed.is_none() {
        tracing::warn!(automation_id, "ignoring corrupt additional_directories");
    }
    parsed
}

fn read_rule(automation_id: &str, raw: Option<String>) -> Option<ScheduleRule> {
    let raw = raw.filter(|raw| !raw.is_empty())?;
    let parsed = serde_json::from_str::<ScheduleRule>(&raw).ok();
    if parsed.is_none() {
        tracing::warn!(automation_id, "ignoring corrupt schedule_rule");
    }
    parsed
}

/// 对应 `rowToAutomation`。
pub(super) fn read_automation(row: &Row<'_>) -> rusqlite::Result<Automation> {
    let automation_id: String = row.get("automation_id")?;
    let selection: Option<String> = row.get("model_selection")?;
    // 历史版本曾把空字符串写进 mode；非法值按未设置兼容。
    let mode = row
        .get::<_, Option<String>>("mode")?
        .filter(|mode| is_valid_task_mode(mode));
    let additional_directories =
        read_directories(&automation_id, row.get("additional_directories")?);
    let schedule_rule = read_rule(&automation_id, row.get("schedule_rule")?);
    let location_kind = match row.get::<_, String>("location_kind")?.as_str() {
        "remote" => LocationKind::Remote,
        _ => LocationKind::Local,
    };
    Ok(Automation {
        project_id: row.get("project_id")?,
        host_id: row.get("host_id")?,
        additional_directories,
        title: row.get("title")?,
        cron_expr: row.get("cron_expr")?,
        prompt: row.get("prompt")?,
        model_selection: read_selection(selection.as_deref()),
        mode,
        workspace_key: row.get("workspace_key")?,
        workspace_path: row.get("workspace_path")?,
        workspace_identity: row.get("workspace_identity")?,
        target_task_id: row.get("target_task_id")?,
        location_kind,
        recurring: row.get::<_, i64>("recurring")? == 1,
        max_runs: row.get("max_runs")?,
        end_at: row.get("end_at")?,
        schedule_rule,
        schedule_edited_by_user: (row.get::<_, i64>("schedule_edited_by_user")? == 1)
            .then_some(true),
        run_count: row.get("run_count")?,
        enabled: row.get::<_, i64>("enabled")? == 1,
        lifecycle_status: LifecycleStatus::parse(&row.get::<_, String>("lifecycle_status")?),
        next_run_at: row.get("next_run_at")?,
        last_run_at: row.get("last_run_at")?,
        dispatch_status: DispatchStatus::parse(&row.get::<_, String>("dispatch_status")?),
        dispatch_attempts: row.get("dispatch_attempts")?,
        retry_at: row.get("retry_at")?,
        last_error: row.get("last_error")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        automation_id,
    })
}

/// 对应 `rowToRun`。
pub(super) fn read_run(row: &Row<'_>) -> rusqlite::Result<AutomationRun> {
    let selection: Option<String> = row.get("model_selection")?;
    Ok(AutomationRun {
        run_id: row.get("run_id")?,
        automation_id: row.get("automation_id")?,
        workspace_key: row.get("workspace_key")?,
        scheduled_at: row.get("scheduled_at")?,
        trigger: RunTrigger::parse(&row.get::<_, String>("trigger")?),
        model_selection: read_selection(selection.as_deref()),
        dispatch_status: RunDispatchStatus::parse(&row.get::<_, String>("dispatch_status")?),
        outcome: row
            .get::<_, Option<String>>("outcome")?
            .and_then(|outcome| RunOutcome::parse(&outcome)),
        session_id: row.get("session_id")?,
        error: row.get("error")?,
        attempts: row.get("attempts")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

/// 收集查询结果，跳过解码不了的行；SQLite 本身的错误照常返回。
pub(super) fn collect_decodable<T>(
    rows: impl Iterator<Item = rusqlite::Result<T>>,
) -> rusqlite::Result<Vec<T>> {
    let mut decoded = Vec::new();
    for row in rows {
        match row {
            Ok(row) => decoded.push(row),
            Err(
                error @ (rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::IntegralValueOutOfRange(..)
                | rusqlite::Error::Utf8Error(..)),
            ) => tracing::warn!(%error, "skipping undecodable automation row"),
            Err(error) => return Err(error),
        }
    }
    Ok(decoded)
}
