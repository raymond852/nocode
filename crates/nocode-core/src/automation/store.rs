//! automations / automation_runs 的存储，对应 `automationRepo.ts`，和原版共用
//! `tasks-index.sqlite`（WAL、多进程安全）。
//!
//! 仓库只做存储与原子状态迁移，不感知 cron 语义：next_run_at 由调用方算好传入。方法都是同步的，
//! 异步调用方走 `spawn_blocking`（见 [`super::service`]、[`super::scheduler`]）。

mod claims;
mod rows;
mod runs;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::types::Value as SqlValue;
use rusqlite::{
    named_params, params_from_iter, Connection, OptionalExtension, TransactionBehavior,
};

use super::migrations;
use super::types::{
    resolve_workspace_key, system_clock, Automation, AutomationCreateParams, AutomationError,
    AutomationUpdateParams, Clock, LifecycleStatus, ModelSelection, WorkspaceScope,
    AUTOMATION_CREATE_LIMIT,
};
use rows::{
    assert_valid_mode, collect_decodable, read_automation, read_selection, serialize_directories,
    serialize_rule, serialize_selection,
};

pub use claims::{
    ClaimedManualRun, DispatchFailure, DispatchFailureKind, SkipRun, CLAIM_STALE_MS,
    DISPATCH_MAX_ATTEMPTS, DISPATCH_RETRY_BASE_MS, DISPATCH_RETRY_CAP_MS,
};
pub use runs::RunClaim;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// 进程环境下的默认库路径 `<数据根>/v2/tasks-index.sqlite`（数据存储路径由 `data_dir` 统一解析）。
pub fn tasks_index_path() -> PathBuf {
    if cfg!(test) {
        // 测试绝不碰用户的真实任务库
        return std::env::temp_dir().join("nocode-core-tests/v2/tasks-index.sqlite");
    }
    nocode_providers::config::data_dir()
        .join("v2")
        .join("tasks-index.sqlite")
}

/// `create` 的调度入参。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CreateOptions {
    pub next_run_at: Option<i64>,
    pub lifecycle_status: Option<LifecycleStatus>,
}

/// `update` 的调度入参。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct UpdateOptions {
    /// `None`=不修改；`Some(None)`=清空。
    pub next_run_at: Option<Option<i64>>,
    pub lifecycle_status: Option<LifecycleStatus>,
    pub reset_retry: bool,
}

/// 定时任务仓库。连接由互斥锁串行，单条操作不跨 await。
pub struct AutomationStore {
    conn: Mutex<Connection>,
    clock: Clock,
}

impl AutomationStore {
    /// 打开默认位置的库。
    pub fn open_default() -> Result<Self, AutomationError> {
        Self::open(&tasks_index_path())
    }

    pub fn open(path: &Path) -> Result<Self, AutomationError> {
        Self::open_with_clock(path, system_clock())
    }

    /// 注入时钟，供测试拨动时间。
    pub fn open_with_clock(path: &Path, clock: Clock) -> Result<Self, AutomationError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        migrations::migrate(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            clock,
        })
    }

    pub(crate) fn now(&self) -> i64 {
        (self.clock)()
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // 锁内 panic 时 SQLite 事务随 Transaction drop 回滚，连接本身可继续用。
        self.conn.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn find_row(
        conn: &Connection,
        automation_id: &str,
        workspace_key: Option<&str>,
    ) -> rusqlite::Result<Option<Automation>> {
        conn.query_row(
            "SELECT * FROM automations
             WHERE automation_id = @id
               AND (@workspace_key IS NULL OR workspace_key = @workspace_key)",
            named_params! {"@id": automation_id, "@workspace_key": workspace_key},
            read_automation,
        )
        .optional()
    }

    // ---- 管理 CRUD ----

    pub(crate) fn create(
        &self,
        params: &AutomationCreateParams,
        options: CreateOptions,
    ) -> Result<Automation, AutomationError> {
        assert_valid_mode(params.mode.as_deref())?;
        // 任务配置的显式空值与尚未迁移的 SQL NULL 分开；run 的 SQL NULL 冻结语义不变。
        let model_selection = serialize_selection(params.model_selection.as_ref())?
            .unwrap_or_else(|| "null".to_string());
        let additional_directories =
            serialize_directories(params.additional_directories.as_deref())?;
        let schedule_rule = serialize_rule(params.schedule_rule.as_ref())?;
        let now = self.now();
        let automation_id = format!("automation-{}", uuid::Uuid::new_v4());
        let workspace_key =
            resolve_workspace_key(&params.workspace_path, params.workspace_identity.as_deref());
        let lifecycle_status = options.lifecycle_status.unwrap_or(LifecycleStatus::Active);
        let enabled = i64::from(options.lifecycle_status != Some(LifecycleStatus::Completed));

        let mut conn = self.lock();
        // 仅在 UI 或事务外先 list 再 create，会让多窗口/CronCreate 并发请求同时通过旧计数。
        // BEGIN IMMEDIATE 串行化「全状态总数检查 + 插入」，确保本地任务索引不会突破 20 条。
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count: i64 = tx.query_row("SELECT COUNT(*) AS count FROM automations", [], |row| {
            row.get(0)
        })?;
        if count >= AUTOMATION_CREATE_LIMIT {
            return Err(AutomationError::CreateLimit);
        }
        tx.execute(
            "INSERT INTO automations (
               automation_id, title, cron_expr, prompt, model, provider, model_selection,
               workspace_key, workspace_path, workspace_identity, project_id, host_id,
               additional_directories, target_task_id, bot_delivery_target, location_kind,
               recurring, max_runs, end_at, schedule_rule, schedule_edited_by_user,
               run_count, enabled, lifecycle_status,
               next_run_at, last_run_at, running, claimed_at,
               dispatch_status, dispatch_attempts, retry_at, last_error,
               mode, thought_level,
               created_at, updated_at
             ) VALUES (
               @automation_id, @title, @cron_expr, @prompt, NULL, NULL, @model_selection,
               @workspace_key, @workspace_path, @workspace_identity, @project_id, @host_id,
               @additional_directories, @target_task_id, NULL, 'local',
               @recurring, @max_runs, @end_at, @schedule_rule, 0,
               0, @enabled, @lifecycle_status,
               @next_run_at, NULL, 0, NULL,
               'idle', 0, NULL, NULL,
               @mode, NULL,
               @created_at, @updated_at
             )",
            named_params! {
                "@automation_id": automation_id,
                "@title": params.title,
                "@cron_expr": params.cron_expr,
                "@prompt": params.prompt,
                "@model_selection": model_selection,
                "@workspace_key": workspace_key,
                "@workspace_path": params.workspace_path,
                "@workspace_identity": params.workspace_identity,
                "@project_id": params.project_id,
                "@host_id": params.host_id,
                "@additional_directories": additional_directories,
                "@target_task_id": params.target_task_id,
                "@recurring": i64::from(params.recurring),
                "@max_runs": params.max_runs,
                "@end_at": params.end_at,
                "@schedule_rule": schedule_rule,
                "@enabled": enabled,
                "@lifecycle_status": lifecycle_status.as_str(),
                "@next_run_at": options.next_run_at,
                "@mode": params.mode,
                "@created_at": now,
                "@updated_at": now,
            },
        )?;
        let created = Self::find_row(&tx, &automation_id, None)?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        tx.commit()?;
        Ok(created)
    }

    /// 省略 workspaceKey 时返回所有 workspace 的定时任务。解码不了的行跳过，不拖垮列表。
    pub(crate) fn list(
        &self,
        workspace_key: Option<&str>,
    ) -> Result<Vec<Automation>, AutomationError> {
        let conn = self.lock();
        let mut statement = conn.prepare(
            "SELECT * FROM automations
             WHERE (@workspace_key IS NULL OR workspace_key = @workspace_key)
             ORDER BY created_at DESC",
        )?;
        let rows = statement.query_map(
            named_params! {"@workspace_key": workspace_key},
            read_automation,
        )?;
        Ok(collect_decodable(rows)?)
    }

    /// 首次派发专用读取：列表可以展示未绑定任务，但派发不能把损坏值当成跟随默认。
    pub(crate) fn model_selection_for_dispatch(
        &self,
        automation_id: &str,
        workspace_key: &str,
    ) -> Result<Option<ModelSelection>, AutomationError> {
        let raw: Option<Option<String>> = self
            .lock()
            .query_row(
                "SELECT model_selection FROM automations
                 WHERE automation_id = @id AND workspace_key = @workspace_key",
                named_params! {"@id": automation_id, "@workspace_key": workspace_key},
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Err(AutomationError::NotInWorkspace);
        };
        if let Some(selection) = read_selection(raw.as_deref()) {
            return Ok(Some(selection));
        }
        // 迁移已把旧默认写为 JSON null。SQL NULL 是缺配置，不能借旧列决定执行默认值。
        if raw.as_deref() == Some("null") {
            Ok(None)
        } else {
            Err(AutomationError::ModelSelectionUnavailable)
        }
    }

    /// 只查授权判据本身，并严格限定 workspaceKey：无关展示字段损坏不能让安全查询失败。
    pub(crate) fn has_task_binding(
        &self,
        scope: &WorkspaceScope,
        target_task_id: &str,
    ) -> Result<bool, AutomationError> {
        let found: Option<i64> = self
            .lock()
            .query_row(
                "SELECT 1 AS bound FROM automations
                 WHERE workspace_key = @workspace_key AND target_task_id = @target_task_id
                 LIMIT 1",
                named_params! {
                    "@workspace_key": scope.key(),
                    "@target_task_id": target_task_id,
                },
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub(crate) fn get(
        &self,
        automation_id: &str,
        workspace_key: Option<&str>,
    ) -> Result<Option<Automation>, AutomationError> {
        Ok(Self::find_row(&self.lock(), automation_id, workspace_key)?)
    }

    /// maxRuns 的生命周期口径只统计定时派发；manual run 仅属于 Card 累计展示。
    pub(crate) fn scheduled_run_count(
        &self,
        automation_id: &str,
        workspace_key: Option<&str>,
    ) -> Result<Option<i64>, AutomationError> {
        Ok(self
            .lock()
            .query_row(
                "SELECT scheduled_run_count FROM automations
                 WHERE automation_id = @id
                   AND (@workspace_key IS NULL OR workspace_key = @workspace_key)",
                named_params! {"@id": automation_id, "@workspace_key": workspace_key},
                |row| row.get(0),
            )
            .optional()?)
    }

    /// 编辑定义字段。调用方按需传入重算后的 nextRunAt 与新的 lifecycleStatus。
    ///
    /// 只写本次改动的列（原版是读-改-写整行）：其他连接刚写下的调度状态不会被旧值盖回去，
    /// 编辑标题也不会动到别的列里的脏数据。
    pub(crate) fn update(
        &self,
        automation_id: &str,
        params: &AutomationUpdateParams,
        options: UpdateOptions,
        workspace_key: Option<&str>,
    ) -> Result<Option<Automation>, AutomationError> {
        assert_valid_mode(params.mode.as_ref().and_then(|mode| mode.as_deref()))?;
        let mut sets: Vec<(&str, SqlValue)> = vec![("updated_at", self.now().into())];
        if let Some(title) = &params.title {
            sets.push(("title", title.clone().into()));
        }
        if let Some(cron_expr) = &params.cron_expr {
            sets.push(("cron_expr", cron_expr.clone().into()));
        }
        if let Some(prompt) = &params.prompt {
            sets.push(("prompt", prompt.clone().into()));
        }
        if let Some(selection) = &params.model_selection {
            // 旧三列只供回滚保留；编辑不清除尚未迁入的旧选择，也不参与新版运行读取。
            let encoded =
                serialize_selection(selection.as_ref())?.unwrap_or_else(|| "null".to_string());
            sets.push(("model_selection", encoded.into()));
        }
        if let Some(mode) = &params.mode {
            sets.push(("mode", mode.clone().into()));
        }
        if let Some(recurring) = params.recurring {
            sets.push(("recurring", i64::from(recurring).into()));
        }
        if let Some(max_runs) = params.max_runs {
            sets.push(("max_runs", max_runs.into()));
        }
        if let Some(end_at) = params.end_at {
            sets.push(("end_at", end_at.into()));
        }
        if let Some(rule) = &params.schedule_rule {
            sets.push(("schedule_rule", serialize_rule(rule.as_ref())?.into()));
        }
        if let Some(edited) = params.schedule_edited_by_user {
            sets.push(("schedule_edited_by_user", i64::from(edited).into()));
        }
        if let Some(next_run_at) = options.next_run_at {
            sets.push(("next_run_at", next_run_at.into()));
        }
        if let Some(lifecycle) = options.lifecycle_status {
            sets.push(("lifecycle_status", lifecycle.as_str().to_string().into()));
            // enabled 完整由 lifecycleStatus 推导：仅当调用方显式改了生命周期时才动它
            // （active→入调度=1；completed/failed/paused→出调度=0），否则保持原值。
            let enabled = i64::from(lifecycle == LifecycleStatus::Active);
            sets.push(("enabled", enabled.into()));
        }
        if options.reset_retry {
            sets.push(("dispatch_attempts", 0_i64.into()));
            sets.push(("retry_at", SqlValue::Null));
            sets.push(("dispatch_status", "idle".to_string().into()));
        }

        let assignments = sets
            .iter()
            .enumerate()
            .map(|(index, (column, _))| format!("{column} = ?{}", index + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let id_slot = sets.len() + 1;
        let workspace_slot = sets.len() + 2;
        let sql = format!(
            "UPDATE automations SET {assignments}
             WHERE automation_id = ?{id_slot}
               AND (?{workspace_slot} IS NULL OR workspace_key = ?{workspace_slot})"
        );
        let mut values: Vec<SqlValue> = sets.into_iter().map(|(_, value)| value).collect();
        values.push(automation_id.to_string().into());
        values.push(workspace_key.map(str::to_string).into());

        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(&sql, params_from_iter(values))? == 0 {
            return Ok(None);
        }
        let updated = Self::find_row(&tx, automation_id, None)?;
        tx.commit()?;
        Ok(updated)
    }

    pub(crate) fn delete(
        &self,
        automation_id: &str,
        workspace_key: Option<&str>,
    ) -> Result<bool, AutomationError> {
        let changes = self.lock().execute(
            "DELETE FROM automations
             WHERE automation_id = @id
               AND (@workspace_key IS NULL OR workspace_key = @workspace_key)",
            named_params! {"@id": automation_id, "@workspace_key": workspace_key},
        )?;
        Ok(changes > 0)
    }

    /// 暂停 / 恢复。paused ↔ active，保留 next_run_at / run_count。
    pub(crate) fn set_enabled(
        &self,
        automation_id: &str,
        enabled: bool,
        workspace_key: Option<&str>,
    ) -> Result<(), AutomationError> {
        let lifecycle = if enabled {
            LifecycleStatus::Active
        } else {
            LifecycleStatus::Paused
        };
        self.lock().execute(
            "UPDATE automations
             SET enabled = @enabled,
                 lifecycle_status = @lifecycle_status,
                 updated_at = @now
             WHERE automation_id = @id
               AND (@workspace_key IS NULL OR workspace_key = @workspace_key)",
            named_params! {
                "@id": automation_id,
                "@enabled": i64::from(enabled),
                "@lifecycle_status": lifecycle.as_str(),
                "@now": self.now(),
                "@workspace_key": workspace_key,
            },
        )?;
        Ok(())
    }

    /// 执行轮自暂停（CronPauseSelf）：只有 active 且 enabled 的任务才转 paused，返回是否真的改了
    /// 状态。paused / completed / failed / 已删除都返回 false，避免把终态任务改写成 paused。
    /// 保留 next_run_at / run_count，恢复仍走 `set_enabled(true)`。
    pub(crate) fn pause(
        &self,
        automation_id: &str,
        workspace_key: Option<&str>,
    ) -> Result<bool, AutomationError> {
        let changes = self.lock().execute(
            "UPDATE automations
             SET enabled = 0,
                 lifecycle_status = 'paused',
                 updated_at = @now
             WHERE automation_id = @id
               AND (@workspace_key IS NULL OR workspace_key = @workspace_key)
               AND lifecycle_status = 'active'
               AND enabled = 1",
            named_params! {
                "@id": automation_id,
                "@now": self.now(),
                "@workspace_key": workspace_key,
            },
        )?;
        Ok(changes > 0)
    }

    /// 终态任务手动重跑：回 active、清计数与重试态，nextRunAt 由调用方重算传入。
    pub(crate) fn restart(
        &self,
        automation_id: &str,
        next_run_at: Option<i64>,
        workspace_key: Option<&str>,
    ) -> Result<(), AutomationError> {
        self.lock().execute(
            "UPDATE automations
             SET lifecycle_status = 'active',
                 enabled = 1,
                 run_count = 0,
                 scheduled_run_count = 0,
                 dispatch_attempts = 0,
                 retry_at = NULL,
                 dispatch_status = 'idle',
                 running = 0,
                 claimed_at = NULL,
                 next_run_at = @next_run_at,
                 last_error = NULL,
                 updated_at = @now
             WHERE automation_id = @id
               AND (@workspace_key IS NULL OR workspace_key = @workspace_key)",
            named_params! {
                "@id": automation_id,
                "@next_run_at": next_run_at,
                "@now": self.now(),
                "@workspace_key": workspace_key,
            },
        )?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Arc;

    use tempfile::TempDir;

    use super::*;

    /// 可拨动的时钟。
    #[derive(Clone)]
    pub(crate) struct TestClock(Arc<AtomicI64>);

    impl TestClock {
        pub(crate) fn new(now: i64) -> Self {
            Self(Arc::new(AtomicI64::new(now)))
        }

        pub(crate) fn set(&self, now: i64) {
            self.0.store(now, Ordering::SeqCst);
        }

        pub(crate) fn advance(&self, delta: i64) {
            self.0.fetch_add(delta, Ordering::SeqCst);
        }

        pub(crate) fn now(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }

        pub(crate) fn as_clock(&self) -> Clock {
            let inner = self.0.clone();
            Arc::new(move || inner.load(Ordering::SeqCst))
        }
    }

    /// 临时目录里的库。TempDir 必须活到测试结束。
    pub(crate) fn temp_store(now: i64) -> (TempDir, Arc<AutomationStore>, TestClock) {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(now);
        let store = AutomationStore::open_with_clock(
            &dir.path().join("tasks-index.sqlite"),
            clock.as_clock(),
        )
        .unwrap();
        (dir, Arc::new(store), clock)
    }

    pub(crate) fn params(title: &str) -> AutomationCreateParams {
        AutomationCreateParams {
            title: title.into(),
            cron_expr: "0 9 * * *".into(),
            prompt: "do it".into(),
            workspace_path: "/w".into(),
            recurring: true,
            ..Default::default()
        }
    }

    /// 绕过仓库改一列，模拟外部写入的脏数据。
    pub(crate) fn poke(store: &AutomationStore, sql: &str) {
        store.lock().execute_batch(sql).unwrap();
    }

    pub(crate) fn column_i64(store: &AutomationStore, id: &str, column: &str) -> Option<i64> {
        store
            .lock()
            .query_row(
                &format!("SELECT {column} FROM automations WHERE automation_id = ?1"),
                [id],
                |row| row.get(0),
            )
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::automation::types::{ModelSelectionOptions, ScheduleRule, ScheduleUnit};

    #[test]
    fn default_path_stays_out_of_the_real_home_in_tests() {
        let path = tasks_index_path();
        assert!(path.starts_with(std::env::temp_dir()), "{path:?}");
        assert!(path.ends_with("v2/tasks-index.sqlite"));
    }

    #[test]
    fn opening_creates_parents_and_is_repeatable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/tasks-index.sqlite");
        let store = AutomationStore::open(&path).unwrap();
        let created = store
            .create(&params("t"), CreateOptions::default())
            .unwrap();
        drop(store);
        let reopened = AutomationStore::open(&path).unwrap();
        assert_eq!(
            reopened.get(&created.automation_id, None).unwrap(),
            Some(created)
        );
        let journal: String = reopened
            .lock()
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal, "wal");
    }

    #[test]
    fn create_round_trips_every_field() {
        let (_dir, store, clock) = temp_store(1_000);
        let rule = ScheduleRule {
            unit: ScheduleUnit::Weekly,
            interval: 2,
            hour: 9,
            minute: 30,
            anchor_at: 5,
            weekdays: Some(vec![1, 3]),
            month_days: None,
            months: None,
            monthly_mode: None,
        };
        let input = AutomationCreateParams {
            project_id: Some("project".into()),
            host_id: Some("host".into()),
            additional_directories: Some(vec!["/extra".into()]),
            model_selection: Some(ModelSelection::new("p", "m").with_reasoning_level("high")),
            mode: Some("build".into()),
            workspace_identity: Some(" identity ".into()),
            target_task_id: Some("session".into()),
            recurring: false,
            max_runs: Some(3),
            end_at: Some(9_000),
            schedule_rule: Some(rule.clone()),
            ..params("title")
        };
        let created = store
            .create(
                &input,
                CreateOptions {
                    next_run_at: Some(2_000),
                    lifecycle_status: None,
                },
            )
            .unwrap();
        assert!(created.automation_id.starts_with("automation-"));
        assert_eq!(created.title, "title");
        assert_eq!(created.project_id.as_deref(), Some("project"));
        assert_eq!(created.host_id.as_deref(), Some("host"));
        assert_eq!(
            created.additional_directories,
            Some(vec!["/extra".to_string()])
        );
        assert_eq!(created.model_selection, input.model_selection);
        assert_eq!(created.mode.as_deref(), Some("build"));
        assert_eq!(created.workspace_key, "identity");
        assert_eq!(created.workspace_identity.as_deref(), Some(" identity "));
        assert_eq!(created.target_task_id.as_deref(), Some("session"));
        assert!(!created.recurring);
        assert_eq!(created.max_runs, Some(3));
        assert_eq!(created.end_at, Some(9_000));
        assert_eq!(created.schedule_rule, Some(rule));
        assert_eq!(created.schedule_edited_by_user, None);
        assert_eq!(created.next_run_at, Some(2_000));
        assert_eq!(created.lifecycle_status, LifecycleStatus::Active);
        assert!(created.enabled);
        assert_eq!(created.created_at, clock.now());
        assert_eq!(created.updated_at, clock.now());
    }

    #[test]
    fn create_writes_the_legacy_columns_as_null_and_follows_workspace_as_json_null() {
        let (_dir, store, _clock) = temp_store(1_000);
        let created = store
            .create(&params("t"), CreateOptions::default())
            .unwrap();
        let (model, provider, selection): (Option<String>, Option<String>, Option<String>) = store
            .lock()
            .query_row(
                "SELECT model, provider, model_selection FROM automations",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((model, provider), (None, None));
        assert_eq!(selection.as_deref(), Some("null"));
        assert_eq!(
            store
                .model_selection_for_dispatch(&created.automation_id, "/w")
                .unwrap(),
            None
        );
    }

    #[test]
    fn completed_on_create_is_disabled() {
        let (_dir, store, _clock) = temp_store(1_000);
        let created = store
            .create(
                &params("t"),
                CreateOptions {
                    next_run_at: None,
                    lifecycle_status: Some(LifecycleStatus::Completed),
                },
            )
            .unwrap();
        assert!(!created.enabled);
        assert_eq!(created.lifecycle_status, LifecycleStatus::Completed);
    }

    #[test]
    fn the_twenty_first_automation_is_rejected_in_every_lifecycle() {
        let (_dir, store, _clock) = temp_store(1_000);
        for index in 0..20 {
            let lifecycle = (index % 2 == 0).then_some(LifecycleStatus::Completed);
            store
                .create(
                    &params(&format!("t{index}")),
                    CreateOptions {
                        next_run_at: None,
                        lifecycle_status: lifecycle,
                    },
                )
                .unwrap();
        }
        let error = store
            .create(&params("over"), CreateOptions::default())
            .unwrap_err();
        assert!(error.is_create_limit(), "{error}");
        assert_eq!(store.list(None).unwrap().len(), 20);

        // 删除一条后名额释放：拒绝路径没有把事务留在打开状态。
        let first = store.list(None).unwrap().remove(0);
        assert!(store.delete(&first.automation_id, None).unwrap());
        store
            .create(&params("again"), CreateOptions::default())
            .unwrap();
    }

    #[test]
    fn concurrent_creates_cannot_pass_the_limit() {
        let (_dir, store, _clock) = temp_store(1_000);
        let handles: Vec<_> = (0..40)
            .map(|index| {
                let store = store.clone();
                std::thread::spawn(move || {
                    store
                        .create(&params(&format!("t{index}")), CreateOptions::default())
                        .is_ok()
                })
            })
            .collect();
        let created = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|ok| *ok)
            .count();
        assert_eq!(created, 20);
        assert_eq!(store.list(None).unwrap().len(), 20);
    }

    #[test]
    fn invalid_values_are_refused_at_the_persistence_boundary() {
        let (_dir, store, _clock) = temp_store(1_000);
        let bad_mode = AutomationCreateParams {
            mode: Some("sudo".into()),
            ..params("t")
        };
        assert_eq!(
            store
                .create(&bad_mode, CreateOptions::default())
                .unwrap_err()
                .to_string(),
            "Invalid automation mode: sudo"
        );
        let bad_selection = AutomationCreateParams {
            model_selection: Some(ModelSelection::new(" ", "m")),
            ..params("t")
        };
        assert!(matches!(
            store.create(&bad_selection, CreateOptions::default()),
            Err(AutomationError::InvalidModelSelection)
        ));
        for directories in [vec![String::new()], vec!["x".to_string(); 257]] {
            let bad_directories = AutomationCreateParams {
                additional_directories: Some(directories),
                ..params("t")
            };
            assert!(matches!(
                store.create(&bad_directories, CreateOptions::default()),
                Err(AutomationError::InvalidAdditionalDirectories)
            ));
        }
        assert!(store.list(None).unwrap().is_empty());
    }

    #[test]
    fn list_scopes_by_workspace_and_sorts_newest_first() {
        let (_dir, store, clock) = temp_store(1_000);
        let older = store
            .create(&params("older"), CreateOptions::default())
            .unwrap();
        clock.advance(10);
        let newer = store
            .create(&params("newer"), CreateOptions::default())
            .unwrap();
        clock.advance(10);
        let other = store
            .create(
                &AutomationCreateParams {
                    workspace_path: "/other".into(),
                    ..params("other")
                },
                CreateOptions::default(),
            )
            .unwrap();
        let ids = |list: Vec<Automation>| {
            list.into_iter()
                .map(|automation| automation.automation_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(store.list(Some("/w")).unwrap()),
            vec![newer.automation_id.clone(), older.automation_id.clone()]
        );
        assert_eq!(
            ids(store.list(None).unwrap()),
            vec![
                other.automation_id,
                newer.automation_id,
                older.automation_id
            ]
        );
    }

    #[test]
    fn writes_are_confined_to_the_given_workspace() {
        let (_dir, store, _clock) = temp_store(1_000);
        let id = store
            .create(&params("t"), CreateOptions::default())
            .unwrap()
            .automation_id;
        let foreign = Some("/other");
        assert_eq!(store.get(&id, foreign).unwrap(), None);
        assert_eq!(store.scheduled_run_count(&id, foreign).unwrap(), None);
        assert!(!store.delete(&id, foreign).unwrap());
        assert!(!store.pause(&id, foreign).unwrap());
        store.set_enabled(&id, false, foreign).unwrap();
        store.restart(&id, Some(1), foreign).unwrap();
        assert_eq!(
            store
                .update(
                    &id,
                    &AutomationUpdateParams {
                        title: Some("x".into()),
                        ..Default::default()
                    },
                    UpdateOptions::default(),
                    foreign,
                )
                .unwrap(),
            None
        );
        assert!(matches!(
            store.model_selection_for_dispatch(&id, "/other"),
            Err(AutomationError::NotInWorkspace)
        ));
        let unchanged = store.get(&id, Some("/w")).unwrap().unwrap();
        assert_eq!(unchanged.title, "t");
        assert_eq!(unchanged.lifecycle_status, LifecycleStatus::Active);
        assert_eq!(unchanged.next_run_at, None);
    }

    #[test]
    fn task_binding_only_looks_at_the_binding_columns() {
        let (_dir, store, _clock) = temp_store(1_000);
        store
            .create(
                &AutomationCreateParams {
                    target_task_id: Some("session".into()),
                    ..params("t")
                },
                CreateOptions::default(),
            )
            .unwrap();
        // 无关字段损坏不影响判定（CronCreate 的安全查询）。
        poke(
            &store,
            "UPDATE automations SET schedule_rule = '{', additional_directories = '{'",
        );
        let here = WorkspaceScope::new("/w");
        assert!(store.has_task_binding(&here, "session").unwrap());
        assert!(!store.has_task_binding(&here, "other").unwrap());
        assert!(!store
            .has_task_binding(&WorkspaceScope::new("/other"), "session")
            .unwrap());
    }

    #[test]
    fn update_only_touches_what_was_given() {
        let (_dir, store, clock) = temp_store(1_000);
        let created = store
            .create(
                &AutomationCreateParams {
                    max_runs: Some(4),
                    end_at: Some(50),
                    mode: Some("plan".into()),
                    model_selection: Some(ModelSelection::new("p", "m")),
                    ..params("t")
                },
                CreateOptions {
                    next_run_at: Some(2_000),
                    lifecycle_status: None,
                },
            )
            .unwrap();
        clock.advance(5);
        let id = &created.automation_id;
        let updated = store
            .update(
                id,
                &AutomationUpdateParams {
                    title: Some("new".into()),
                    ..Default::default()
                },
                UpdateOptions::default(),
                Some("/w"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            updated,
            Automation {
                title: "new".into(),
                updated_at: clock.now(),
                ..created.clone()
            }
        );

        let cleared = store
            .update(
                id,
                &AutomationUpdateParams {
                    model_selection: Some(None),
                    mode: Some(None),
                    max_runs: Some(None),
                    end_at: Some(None),
                    schedule_edited_by_user: Some(true),
                    ..Default::default()
                },
                UpdateOptions {
                    next_run_at: Some(None),
                    ..Default::default()
                },
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(cleared.model_selection, None);
        assert_eq!(cleared.mode, None);
        assert_eq!(cleared.max_runs, None);
        assert_eq!(cleared.end_at, None);
        assert_eq!(cleared.next_run_at, None);
        assert_eq!(cleared.schedule_edited_by_user, Some(true));
        // 清空模型后是 JSON null（跟随首选），不是 SQL NULL（缺配置）。
        assert_eq!(store.model_selection_for_dispatch(id, "/w").unwrap(), None);
    }

    #[test]
    fn lifecycle_drives_enabled_and_reset_retry_clears_the_backoff() {
        let (_dir, store, _clock) = temp_store(1_000);
        let id = store
            .create(&params("t"), CreateOptions::default())
            .unwrap()
            .automation_id;
        poke(
            &store,
            "UPDATE automations SET dispatch_attempts = 3, retry_at = 7,
             dispatch_status = 'failed_to_dispatch'",
        );
        let completed = store
            .update(
                &id,
                &AutomationUpdateParams::default(),
                UpdateOptions {
                    lifecycle_status: Some(LifecycleStatus::Completed),
                    ..Default::default()
                },
                None,
            )
            .unwrap()
            .unwrap();
        assert!(!completed.enabled);
        assert_eq!(completed.dispatch_attempts, 3);

        let reset = store
            .update(
                &id,
                &AutomationUpdateParams::default(),
                UpdateOptions {
                    lifecycle_status: Some(LifecycleStatus::Active),
                    reset_retry: true,
                    ..Default::default()
                },
                None,
            )
            .unwrap()
            .unwrap();
        assert!(reset.enabled);
        assert_eq!(reset.dispatch_attempts, 0);
        assert_eq!(reset.retry_at, None);
        assert_eq!(
            reset.dispatch_status,
            crate::automation::types::DispatchStatus::Idle
        );
    }

    #[test]
    fn pause_only_applies_to_active_rows() {
        let (_dir, store, _clock) = temp_store(1_000);
        let id = store
            .create(&params("t"), CreateOptions::default())
            .unwrap()
            .automation_id;
        assert!(store.pause(&id, None).unwrap());
        assert!(!store.pause(&id, None).unwrap());
        let paused = store.get(&id, None).unwrap().unwrap();
        assert!(!paused.enabled);
        assert_eq!(paused.lifecycle_status, LifecycleStatus::Paused);

        store.set_enabled(&id, true, None).unwrap();
        poke(
            &store,
            "UPDATE automations SET lifecycle_status = 'completed'",
        );
        assert!(!store.pause(&id, None).unwrap());
        assert_eq!(
            store.get(&id, None).unwrap().unwrap().lifecycle_status,
            LifecycleStatus::Completed
        );
        assert!(!store.pause("automation-missing", None).unwrap());
    }

    #[test]
    fn restart_returns_a_terminal_row_to_the_schedule() {
        let (_dir, store, _clock) = temp_store(1_000);
        let id = store
            .create(&params("t"), CreateOptions::default())
            .unwrap()
            .automation_id;
        poke(
            &store,
            "UPDATE automations SET lifecycle_status = 'failed', enabled = 0, run_count = 3,
             scheduled_run_count = 2, dispatch_attempts = 4, retry_at = 9, running = 1,
             claimed_at = 8, last_error = 'boom', dispatch_status = 'failed_to_dispatch'",
        );
        store.restart(&id, Some(5_000), Some("/w")).unwrap();
        let restarted = store.get(&id, None).unwrap().unwrap();
        assert!(restarted.enabled);
        assert_eq!(restarted.lifecycle_status, LifecycleStatus::Active);
        assert_eq!(restarted.run_count, 0);
        assert_eq!(store.scheduled_run_count(&id, None).unwrap(), Some(0));
        assert_eq!(restarted.dispatch_attempts, 0);
        assert_eq!(restarted.retry_at, None);
        assert_eq!(restarted.next_run_at, Some(5_000));
        assert_eq!(restarted.last_error, None);
        assert_eq!(column_i64(&store, &id, "running"), Some(0));
        assert_eq!(column_i64(&store, &id, "claimed_at"), None);
    }

    #[test]
    fn dispatch_selection_refuses_missing_or_corrupt_values() {
        let (_dir, store, _clock) = temp_store(1_000);
        let id = store
            .create(
                &AutomationCreateParams {
                    model_selection: Some(ModelSelection::new("p", "m")),
                    ..params("t")
                },
                CreateOptions::default(),
            )
            .unwrap()
            .automation_id;
        assert_eq!(
            store.model_selection_for_dispatch(&id, "/w").unwrap(),
            Some(ModelSelection::new("p", "m"))
        );
        // 损坏值、缺配置都不能当成「跟随默认」。
        for corrupt in ["NULL", "'{'", "'{\"providerId\":\" \",\"modelId\":\"m\"}'"] {
            poke(
                &store,
                &format!("UPDATE automations SET model_selection = {corrupt}"),
            );
            assert!(
                matches!(
                    store.model_selection_for_dispatch(&id, "/w"),
                    Err(AutomationError::ModelSelectionUnavailable)
                ),
                "{corrupt}"
            );
        }
        assert!(matches!(
            store.model_selection_for_dispatch("automation-missing", "/w"),
            Err(AutomationError::NotInWorkspace)
        ));
    }

    #[test]
    fn dirty_columns_read_as_absent_instead_of_breaking_the_list() {
        let (_dir, store, _clock) = temp_store(1_000);
        let id = store
            .create(&params("t"), CreateOptions::default())
            .unwrap()
            .automation_id;
        poke(
            &store,
            "UPDATE automations SET
               mode = '',
               schedule_rule = 'not json',
               additional_directories = '[\"\"]',
               model_selection = '[1]',
               lifecycle_status = 'exploded',
               dispatch_status = 'unknown',
               location_kind = 'mars'",
        );
        let automation = store.get(&id, None).unwrap().unwrap();
        assert_eq!(automation.mode, None);
        assert_eq!(automation.schedule_rule, None);
        assert_eq!(automation.additional_directories, None);
        assert_eq!(automation.model_selection, None);
        assert_eq!(automation.lifecycle_status, LifecycleStatus::Failed);
        assert_eq!(
            automation.dispatch_status,
            crate::automation::types::DispatchStatus::Idle
        );
        assert_eq!(
            automation.location_kind,
            crate::automation::types::LocationKind::Local
        );
        assert_eq!(store.list(None).unwrap().len(), 1);
    }

    #[test]
    fn undecodable_rows_are_skipped_by_the_list() {
        let (_dir, store, _clock) = temp_store(1_000);
        let good = store
            .create(&params("good"), CreateOptions::default())
            .unwrap();
        let bad = store
            .create(&params("bad"), CreateOptions::default())
            .unwrap();
        poke(
            &store,
            &format!(
                "UPDATE automations SET run_count = 'many', title = x'FF'
                 WHERE automation_id = '{}'",
                bad.automation_id
            ),
        );
        let listed = store.list(None).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].automation_id, good.automation_id);
    }

    #[test]
    fn hostile_text_is_stored_verbatim_not_interpreted() {
        let (_dir, store, _clock) = temp_store(1_000);
        let title = "'; DROP TABLE automations; --";
        let id = store
            .create(&params(title), CreateOptions::default())
            .unwrap()
            .automation_id;
        assert_eq!(store.get(&id, None).unwrap().unwrap().title, title);
        // 单元测试同时盯住 update 动态拼 SQL 的那条路径。
        let updated = store
            .update(
                &id,
                &AutomationUpdateParams {
                    prompt: Some(title.into()),
                    model_selection: Some(Some(ModelSelection {
                        options: Some(ModelSelectionOptions {
                            reasoning_level: Some("'--".into()),
                        }),
                        ..ModelSelection::new(title, title)
                    })),
                    ..Default::default()
                },
                UpdateOptions::default(),
                Some("/w' OR '1'='1"),
            )
            .unwrap();
        assert_eq!(updated, None);
        assert_eq!(store.list(None).unwrap().len(), 1);
    }
}
