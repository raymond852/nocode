//! 运行历史 automation_runs，同时是 runId 幂等台账。

use rusqlite::{named_params, OptionalExtension, TransactionBehavior};

use super::rows::{collect_decodable, read_run, read_selection, serialize_selection};
use super::AutomationStore;
use crate::automation::types::{
    AutomationError, AutomationRun, ModelSelection, RunDispatchStatus, RunOutcome, RunTrigger,
};

/// 写入 run 台账时的身份字段。
#[derive(Debug, Clone, Copy)]
pub struct RunClaim<'a> {
    pub run_id: &'a str,
    pub automation_id: &'a str,
    pub workspace_key: &'a str,
    pub scheduled_at: Option<i64>,
    pub trigger: RunTrigger,
}

impl AutomationStore {
    /// 确保 run 历史存在。用于 outcome 回写兜底，不增加 attempts，避免和 retry 计数互相污染。
    pub(crate) fn ensure_run_claimed(&self, claim: RunClaim<'_>) -> Result<(), AutomationError> {
        self.lock().execute(
            "INSERT INTO automation_runs (
               run_id, automation_id, workspace_key, scheduled_at, trigger,
               dispatch_status, attempts, created_at, updated_at
             ) VALUES (
               @run_id, @automation_id, @workspace_key, @scheduled_at, @trigger,
               'claimed', 0, @now, @now
             )
             ON CONFLICT(run_id) DO NOTHING",
            named_params! {
                "@run_id": claim.run_id,
                "@automation_id": claim.automation_id,
                "@workspace_key": claim.workspace_key,
                "@scheduled_at": claim.scheduled_at,
                "@trigger": claim.trigger.as_str(),
                "@now": self.now(),
            },
        )?;
        Ok(())
    }

    /// 认领时 upsert 一行 run（run_id 冲突即命中本轮 retry，不新建）。
    pub(crate) fn upsert_run_claimed(
        &self,
        claim: RunClaim<'_>,
        selection: Option<&ModelSelection>,
    ) -> Result<(), AutomationError> {
        let selection = serialize_selection(selection)?;
        self.lock().execute(
            "INSERT INTO automation_runs (
               run_id, automation_id, workspace_key, scheduled_at, trigger,
               model_selection, dispatch_status, attempts, created_at, updated_at
             ) VALUES (
               @run_id, @automation_id, @workspace_key, @scheduled_at, @trigger,
               @model_selection, 'claimed', 0, @now, @now
             )
             ON CONFLICT(run_id) DO UPDATE SET
               dispatch_status = 'claimed',
               model_selection = COALESCE(automation_runs.model_selection, excluded.model_selection),
               outcome = NULL,
               error = NULL,
               attempts = attempts + 1,
               updated_at = excluded.updated_at",
            named_params! {
                "@run_id": claim.run_id,
                "@automation_id": claim.automation_id,
                "@workspace_key": claim.workspace_key,
                "@scheduled_at": claim.scheduled_at,
                "@trigger": claim.trigger.as_str(),
                "@model_selection": selection,
                "@now": self.now(),
            },
        )?;
        Ok(())
    }

    /// 首次形成 Submission 时原子固定 run Selection；之后调用只能读回原值，同一 run 的
    /// transient retry 不会换模型。
    pub(crate) fn fix_run_model_selection(
        &self,
        run_id: &str,
        selection: &ModelSelection,
    ) -> Result<ModelSelection, AutomationError> {
        let encoded = serialize_selection(Some(selection))?;
        let conn = self.lock();
        conn.execute(
            "UPDATE automation_runs
             SET model_selection = COALESCE(model_selection, @model_selection), updated_at = @now
             WHERE run_id = @run_id",
            named_params! {
                "@run_id": run_id,
                "@model_selection": encoded,
                "@now": self.now(),
            },
        )?;
        let stored: Option<Option<String>> = conn
            .query_row(
                "SELECT model_selection FROM automation_runs WHERE run_id = @run_id",
                named_params! {"@run_id": run_id},
                |row| row.get(0),
            )
            .optional()?;
        read_selection(stored.flatten().as_deref())
            .ok_or_else(|| AutomationError::RunSelectionUnavailable(run_id.to_string()))
    }

    /// 派发结果回写 run（dispatched 回填 session_id / failed_to_dispatch 记 error）。
    pub(crate) fn mark_run_dispatch(
        &self,
        run_id: &str,
        dispatch_status: RunDispatchStatus,
        session_id: Option<&str>,
        error: Option<&str>,
    ) -> Result<(), AutomationError> {
        self.lock().execute(
            "UPDATE automation_runs
             SET dispatch_status = @dispatch_status,
                 session_id = COALESCE(@session_id, session_id),
                 error = @error,
                 updated_at = @now
             WHERE run_id = @run_id",
            named_params! {
                "@run_id": run_id,
                "@dispatch_status": dispatch_status.as_str(),
                "@session_id": session_id,
                "@error": error,
                "@now": self.now(),
            },
        )?;
        Ok(())
    }

    /// manual run 首次派发成功结算：原子更新 run 台账与累计运行次数。
    /// 以 dispatch_status 首次进入 dispatched 作为幂等边界，同一个 runId 的迟到回报不会重复计数。
    /// manual 不推进 cron/maxRuns/lifecycle，也不释放 single-flight claim，claim 由真实 turn 终态收口。
    pub(crate) fn mark_manual_run_dispatched(
        &self,
        run_id: &str,
        session_id: Option<&str>,
        dispatched_at: i64,
    ) -> Result<bool, AutomationError> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run: Option<(String, String, String)> = tx
            .query_row(
                "SELECT automation_id, workspace_key, dispatch_status
                 FROM automation_runs
                 WHERE run_id = @run_id AND trigger = 'manual'",
                named_params! {"@run_id": run_id},
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((automation_id, workspace_key, dispatch_status)) = run else {
            return Ok(false);
        };
        if dispatch_status == RunDispatchStatus::Dispatched.as_str() {
            return Ok(false);
        }
        tx.execute(
            "UPDATE automation_runs
             SET dispatch_status = 'dispatched',
                 session_id = COALESCE(@session_id, session_id),
                 error = NULL,
                 updated_at = @now
             WHERE run_id = @run_id AND trigger = 'manual' AND dispatch_status <> 'dispatched'",
            named_params! {
                "@run_id": run_id,
                "@session_id": session_id,
                "@now": dispatched_at,
            },
        )?;
        let changes = tx.execute(
            "UPDATE automations
             SET run_count = run_count + 1,
                 last_run_at = @dispatched_at,
                 updated_at = @now
             WHERE automation_id = @automation_id AND workspace_key = @workspace_key",
            named_params! {
                "@automation_id": automation_id,
                "@workspace_key": workspace_key,
                "@dispatched_at": dispatched_at,
                "@now": dispatched_at,
            },
        )?;
        tx.commit()?;
        Ok(changes > 0)
    }

    /// 回写运行结果（running / succeeded / failed / stopped）。终态不被迟到的 running 覆盖。
    pub(crate) fn mark_run_outcome(
        &self,
        run_id: &str,
        outcome: RunOutcome,
        error: Option<&str>,
    ) -> Result<(), AutomationError> {
        self.lock().execute(
            "UPDATE automation_runs
             SET outcome = CASE
                   WHEN @outcome = 'running' AND outcome IS NOT NULL AND outcome <> 'running' THEN outcome
                   ELSE @outcome
                 END,
                 error = CASE
                   WHEN @outcome = 'running' AND outcome IS NOT NULL AND outcome <> 'running' THEN error
                   ELSE COALESCE(@error, error)
                 END,
                 updated_at = @now
             WHERE run_id = @run_id",
            named_params! {
                "@run_id": run_id,
                "@outcome": outcome.as_str(),
                "@error": error,
                "@now": self.now(),
            },
        )?;
        Ok(())
    }

    pub(crate) fn list_runs(
        &self,
        automation_id: &str,
        workspace_key: Option<&str>,
    ) -> Result<Vec<AutomationRun>, AutomationError> {
        let conn = self.lock();
        let mut statement = conn.prepare(
            "SELECT * FROM automation_runs
             WHERE automation_id = @id
               AND (@workspace_key IS NULL OR workspace_key = @workspace_key)
             ORDER BY created_at DESC",
        )?;
        let rows = statement.query_map(
            named_params! {"@id": automation_id, "@workspace_key": workspace_key},
            read_run,
        )?;
        Ok(collect_decodable(rows)?)
    }

    pub(crate) fn get_run(&self, run_id: &str) -> Result<Option<AutomationRun>, AutomationError> {
        Ok(self
            .lock()
            .query_row(
                "SELECT * FROM automation_runs WHERE run_id = @run_id",
                named_params! {"@run_id": run_id},
                read_run,
            )
            .optional()?)
    }

    pub(crate) fn delete_run(
        &self,
        run_id: &str,
        workspace_key: Option<&str>,
    ) -> Result<(), AutomationError> {
        self.lock().execute(
            "DELETE FROM automation_runs
             WHERE run_id = @run_id
               AND (@workspace_key IS NULL OR workspace_key = @workspace_key)",
            named_params! {"@run_id": run_id, "@workspace_key": workspace_key},
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    fn claim<'a>(run_id: &'a str, trigger: RunTrigger) -> RunClaim<'a> {
        RunClaim {
            run_id,
            automation_id: "automation-1",
            workspace_key: "/w",
            scheduled_at: Some(10),
            trigger,
        }
    }

    #[test]
    fn upsert_reopens_a_run_for_retry_without_a_new_row() {
        let (_dir, store, clock) = temp_store(1_000);
        let selection = ModelSelection::new("p", "m");
        store
            .upsert_run_claimed(claim("run", RunTrigger::Schedule), Some(&selection))
            .unwrap();
        let first = store.get_run("run").unwrap().unwrap();
        assert_eq!(first.attempts, 0);
        assert_eq!(first.model_selection, Some(selection.clone()));

        store
            .mark_run_dispatch(
                "run",
                RunDispatchStatus::FailedToDispatch,
                None,
                Some("boom"),
            )
            .unwrap();
        store
            .mark_run_outcome("run", RunOutcome::Failed, Some("boom"))
            .unwrap();
        clock.advance(5);
        store
            .upsert_run_claimed(
                claim("run", RunTrigger::Schedule),
                Some(&ModelSelection::new("other", "m")),
            )
            .unwrap();
        let retried = store.get_run("run").unwrap().unwrap();
        assert_eq!(retried.attempts, 1);
        assert_eq!(retried.dispatch_status, RunDispatchStatus::Claimed);
        assert_eq!(retried.outcome, None);
        assert_eq!(retried.error, None);
        assert_eq!(
            retried.model_selection,
            Some(selection),
            "同一 run 不换模型"
        );
        assert_eq!(retried.created_at, first.created_at);
        assert_eq!(retried.updated_at, clock.now());
    }

    #[test]
    fn ensure_claimed_never_disturbs_an_existing_run() {
        let (_dir, store, _clock) = temp_store(1_000);
        store
            .upsert_run_claimed(claim("run", RunTrigger::Schedule), None)
            .unwrap();
        store
            .upsert_run_claimed(claim("run", RunTrigger::Schedule), None)
            .unwrap();
        store
            .mark_run_dispatch("run", RunDispatchStatus::Dispatched, Some("s"), None)
            .unwrap();
        store
            .ensure_run_claimed(claim("run", RunTrigger::Schedule))
            .unwrap();
        let run = store.get_run("run").unwrap().unwrap();
        assert_eq!(run.attempts, 1);
        assert_eq!(run.dispatch_status, RunDispatchStatus::Dispatched);

        store
            .ensure_run_claimed(claim("new", RunTrigger::Manual))
            .unwrap();
        let created = store.get_run("new").unwrap().unwrap();
        assert_eq!(created.attempts, 0);
        assert_eq!(created.trigger, RunTrigger::Manual);
    }

    #[test]
    fn a_fixed_selection_cannot_be_replaced() {
        let (_dir, store, _clock) = temp_store(1_000);
        store
            .upsert_run_claimed(claim("run", RunTrigger::Schedule), None)
            .unwrap();
        let first = ModelSelection::new("p", "m");
        assert_eq!(store.fix_run_model_selection("run", &first).unwrap(), first);
        assert_eq!(
            store
                .fix_run_model_selection("run", &ModelSelection::new("q", "n"))
                .unwrap(),
            first
        );
        let error = store
            .fix_run_model_selection("missing", &first)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Automation run 不存在或无法固定模型选择: missing"
        );
    }

    #[test]
    fn dispatch_marks_keep_the_session_and_replace_the_error() {
        let (_dir, store, _clock) = temp_store(1_000);
        store
            .upsert_run_claimed(claim("run", RunTrigger::Schedule), None)
            .unwrap();
        store
            .mark_run_dispatch(
                "run",
                RunDispatchStatus::FailedToDispatch,
                None,
                Some("boom"),
            )
            .unwrap();
        store
            .mark_run_dispatch("run", RunDispatchStatus::Dispatched, Some("s"), None)
            .unwrap();
        let run = store.get_run("run").unwrap().unwrap();
        assert_eq!(run.session_id.as_deref(), Some("s"));
        assert_eq!(run.error, None);
        store
            .mark_run_dispatch("run", RunDispatchStatus::Dispatched, None, None)
            .unwrap();
        assert_eq!(
            store.get_run("run").unwrap().unwrap().session_id.as_deref(),
            Some("s")
        );
    }

    #[test]
    fn a_late_running_mark_cannot_undo_a_terminal_outcome() {
        let (_dir, store, _clock) = temp_store(1_000);
        store
            .upsert_run_claimed(claim("run", RunTrigger::Schedule), None)
            .unwrap();
        store
            .mark_run_outcome("run", RunOutcome::Running, None)
            .unwrap();
        store
            .mark_run_outcome("run", RunOutcome::Failed, Some("boom"))
            .unwrap();
        store
            .mark_run_outcome("run", RunOutcome::Running, Some("late"))
            .unwrap();
        let run = store.get_run("run").unwrap().unwrap();
        assert_eq!(run.outcome, Some(RunOutcome::Failed));
        assert_eq!(run.error.as_deref(), Some("boom"));
        store
            .mark_run_outcome("run", RunOutcome::Succeeded, None)
            .unwrap();
        let run = store.get_run("run").unwrap().unwrap();
        assert_eq!(run.outcome, Some(RunOutcome::Succeeded));
        assert_eq!(run.error.as_deref(), Some("boom"));
    }

    #[test]
    fn runs_list_newest_first_and_stay_in_their_workspace() {
        let (_dir, store, clock) = temp_store(1_000);
        store
            .ensure_run_claimed(claim("old", RunTrigger::Schedule))
            .unwrap();
        clock.advance(1);
        store
            .ensure_run_claimed(claim("new", RunTrigger::Manual))
            .unwrap();
        let ids: Vec<String> = store
            .list_runs("automation-1", Some("/w"))
            .unwrap()
            .into_iter()
            .map(|run| run.run_id)
            .collect();
        assert_eq!(ids, vec!["new", "old"]);
        assert!(store
            .list_runs("automation-1", Some("/other"))
            .unwrap()
            .is_empty());

        store.delete_run("new", Some("/other")).unwrap();
        assert!(store.get_run("new").unwrap().is_some());
        store.delete_run("new", Some("/w")).unwrap();
        assert_eq!(store.get_run("new").unwrap(), None);
    }

    #[test]
    fn dirty_run_rows_read_safely() {
        let (_dir, store, _clock) = temp_store(1_000);
        store
            .ensure_run_claimed(claim("run", RunTrigger::Schedule))
            .unwrap();
        store
            .ensure_run_claimed(claim("broken", RunTrigger::Schedule))
            .unwrap();
        poke(
            &store,
            "UPDATE automation_runs SET trigger = 'alien', dispatch_status = 'alien',
               outcome = 'alien', model_selection = '{' WHERE run_id = 'run';
             UPDATE automation_runs SET attempts = 'x' WHERE run_id = 'broken';",
        );
        let runs = store.list_runs("automation-1", None).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].trigger, RunTrigger::Schedule);
        assert_eq!(runs[0].dispatch_status, RunDispatchStatus::Claimed);
        assert_eq!(runs[0].outcome, None);
        assert_eq!(runs[0].model_selection, None);
    }
}
