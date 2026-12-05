//! 调度状态机：single-flight 认领、租约回收和派发结算。
//!
//! `running` / `claimed_at` 是租约：认领时原子置位，结算时清除；持有者崩溃后超过
//! [`CLAIM_STALE_MS`] 由下一次认领回收。

use rusqlite::{named_params, Connection, OptionalExtension, TransactionBehavior};

use super::rows::{collect_decodable, read_automation, read_run};
use super::AutomationStore;
use crate::automation::types::{
    Automation, AutomationError, AutomationRun, DispatchStatus, RunTrigger,
};

/// 派发失败退避常量。
pub const DISPATCH_RETRY_BASE_MS: i64 = 30_000;
pub const DISPATCH_RETRY_CAP_MS: i64 = 15 * 60_000;
pub const DISPATCH_MAX_ATTEMPTS: i64 = 5;
/// 认领超时回收：running=1 超过该时长仍未结算，视为持有者已崩溃，允许重新认领。
pub const CLAIM_STALE_MS: i64 = 10 * 60_000;

/// 退避重试时间：`now + min(BASE * 2^(attempts-1), CAP)`。
fn compute_retry_at(now: i64, attempts: i64) -> i64 {
    // 2^5 * 30s 已超过上限，提前截断避免脏计数把移位打爆。
    let exponent = (attempts - 1).clamp(0, 16) as u32;
    let backoff = (DISPATCH_RETRY_BASE_MS << exponent).min(DISPATCH_RETRY_CAP_MS);
    now.saturating_add(backoff)
}

/// 被认领的立即运行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedManualRun {
    pub automation: Automation,
    pub run: AutomationRun,
}

/// 派发失败的性质：transient 退避重试，permanent 直接终态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchFailureKind {
    Transient,
    Permanent,
}

/// `mark_dispatch_failed` 的入参。
#[derive(Debug, Clone, Copy)]
pub struct DispatchFailure<'a> {
    pub failed_at: i64,
    pub error: &'a str,
    pub kind: DispatchFailureKind,
    /// transient 达上限后，循环任务的下一个正常 next_run_at（调用方重算）。
    pub next_run_at: Option<i64>,
}

/// `skip_and_reschedule` 的入参。
#[derive(Debug, Clone, Copy)]
pub struct SkipRun<'a> {
    pub automation_id: &'a str,
    pub run_id: &'a str,
    pub workspace_key: &'a str,
    pub scheduled_at: Option<i64>,
    pub reason: &'a str,
    pub next_run_at: Option<i64>,
    /// 纯一次性任务：目标时刻已错过即终态，不得再从兼容性 scheduleRule 推导后续周期。
    pub finalize: bool,
}

/// 回收僵尸认领（持有者崩溃，running=1 但 claimed_at 过期）。
fn release_stale_claims(conn: &Connection, now: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE automations
         SET running = 0, claimed_at = NULL
         WHERE running = 1 AND claimed_at IS NOT NULL AND claimed_at <= @stale",
        named_params! {"@stale": now - CLAIM_STALE_MS},
    )
}

impl AutomationStore {
    /// 立即运行：写入由当前 host 直接持有的 manual run，不修改 automation 的 cron 计划/生命周期。
    /// 复用 scheduler 的 single-flight 锁，连续点击不会并发投递到同一个 target task；派发结算后
    /// 释放。attempts=1 表示已经交给直接派发方。automation 不存在或正在运行时返回 `None`。
    pub(crate) fn run_now(
        &self,
        automation_id: &str,
        now: i64,
        workspace_key: Option<&str>,
    ) -> Result<Option<ClaimedManualRun>, AutomationError> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        release_stale_claims(&tx, now)?;

        let Some(mut automation) = Self::find_row(&tx, automation_id, workspace_key)? else {
            tx.commit()?;
            return Ok(None);
        };
        let claimed = tx.execute(
            "UPDATE automations
             SET running = 1, claimed_at = @now, updated_at = @now
             WHERE automation_id = @id
               AND running = 0
               AND (@workspace_key IS NULL OR workspace_key = @workspace_key)",
            named_params! {
                "@id": automation_id,
                "@now": now,
                "@workspace_key": workspace_key,
            },
        )?;
        if claimed != 1 {
            tx.commit()?;
            return Ok(None);
        }

        let run_id = format!("{automation_id}:manual:{}", uuid::Uuid::new_v4());
        // 认领尚未经过目标 Host 解析；原意图仍在 automation，run 等首次派发再固定。
        tx.execute(
            "INSERT INTO automation_runs (
               run_id, automation_id, workspace_key, scheduled_at, trigger,
               model_selection, dispatch_status, attempts, created_at, updated_at
             ) VALUES (
               @run_id, @automation_id, @workspace_key, @scheduled_at, 'manual',
               NULL, 'claimed', 1, @now, @now
             )",
            named_params! {
                "@run_id": run_id,
                "@automation_id": automation_id,
                "@workspace_key": automation.workspace_key,
                "@scheduled_at": now,
                "@now": now,
            },
        )?;
        tx.commit()?;
        automation.updated_at = now;
        let run = AutomationRun {
            run_id,
            automation_id: automation_id.to_string(),
            workspace_key: automation.workspace_key.clone(),
            scheduled_at: Some(now),
            trigger: RunTrigger::Manual,
            model_selection: None,
            dispatch_status: crate::automation::types::RunDispatchStatus::Claimed,
            outcome: None,
            session_id: None,
            error: None,
            attempts: 1,
            created_at: now,
            updated_at: now,
        };
        Ok(Some(ClaimedManualRun { automation, run }))
    }

    /// single-flight 认领到期项：原子 running=0→1，同时回收认领超时的僵尸项。
    /// due 判定同时看 next_run_at 与 retry_at，任一到期即 due。
    pub(crate) fn claim_due(&self, now: i64) -> Result<Vec<Automation>, AutomationError> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // 截止日期是计划边界；过期任务先转终态，避免继续被正常 cron 或 retry 认领。
        tx.execute(
            "UPDATE automations
             SET lifecycle_status = 'completed', enabled = 0, next_run_at = NULL,
                 retry_at = NULL, running = 0, claimed_at = NULL, updated_at = @now
             WHERE enabled = 1 AND end_at IS NOT NULL AND end_at < @now",
            named_params! {"@now": now},
        )?;
        release_stale_claims(&tx, now)?;
        // 认领条件：enabled 且未在途。
        // - 有 retry_at（transient 退避中）：只按 retry_at 到期认领，忽略 next_run_at——
        //   否则 next_run_at 仍停在过去会让退避被绕过、每 tick 立即重试。next_run_at 保持不变，
        //   保证重试复用同一个 runId（scheduler 以 next_run_at 作 scheduledAt）。
        // - 无 retry_at：按 next_run_at 到期认领。
        let due = {
            let mut statement = tx.prepare(
                "SELECT * FROM automations
                 WHERE enabled = 1 AND running = 0
                   AND (
                     (retry_at IS NOT NULL AND retry_at <= @now)
                     OR (retry_at IS NULL AND next_run_at IS NOT NULL AND next_run_at <= @now)
                   )",
            )?;
            let rows = statement.query_map(named_params! {"@now": now}, read_automation)?;
            collect_decodable(rows)?
        };
        let mut claimed = Vec::with_capacity(due.len());
        {
            let mut claim = tx.prepare(
                "UPDATE automations
                 SET running = 1, claimed_at = @now, dispatch_status = 'claimed', updated_at = @now
                 WHERE automation_id = @id AND running = 0",
            )?;
            for mut automation in due {
                let changes =
                    claim.execute(named_params! {"@id": automation.automation_id, "@now": now})?;
                if changes == 1 {
                    automation.dispatch_status = DispatchStatus::Claimed;
                    claimed.push(automation);
                }
            }
        }
        tx.commit()?;
        Ok(claimed)
    }

    /// 认领待派发的 manual run：旧版本排队（attempts=0）或持有者崩溃（超时未结算）留下的行。
    /// 立即运行不能改 next_run_at，否则会污染原 cron 节奏；automation_runs 作队列，短暂占用
    /// running 锁来避免和定时触发并发投递同一个 task。
    pub(crate) fn claim_manual_runs(
        &self,
        now: i64,
    ) -> Result<Vec<ClaimedManualRun>, AutomationError> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        release_stale_claims(&tx, now)?;

        let candidates: Vec<(String, String)> = {
            let mut statement = tx.prepare(
                "SELECT a.automation_id, r.run_id
                 FROM automation_runs r
                 JOIN automations a ON a.automation_id = r.automation_id
                 WHERE r.trigger = 'manual'
                   AND r.dispatch_status = 'claimed'
                   AND a.running = 0
                   AND (r.attempts = 0 OR r.updated_at <= @stale)
                 ORDER BY r.created_at ASC",
            )?;
            let rows = statement
                .query_map(named_params! {"@stale": now - CLAIM_STALE_MS}, |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
            collect_decodable(rows)?
        };

        let mut claimed = Vec::with_capacity(candidates.len());
        for (automation_id, run_id) in candidates {
            // 先解码后占锁：解码不了的行留在原地，不会把 automation 永远锁住。
            let decoded = (|| {
                let automation = Self::find_row(&tx, &automation_id, None)?;
                let run = tx
                    .query_row(
                        "SELECT * FROM automation_runs WHERE run_id = @run_id",
                        named_params! {"@run_id": run_id},
                        read_run,
                    )
                    .optional()?;
                Ok::<_, rusqlite::Error>(automation.zip(run))
            })();
            let (mut automation, mut run) = match decoded {
                Ok(Some(pair)) => pair,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(%error, run_id, "skipping undecodable manual run");
                    continue;
                }
            };
            let changes = tx.execute(
                "UPDATE automations
                 SET running = 1, claimed_at = @now, updated_at = @now
                 WHERE automation_id = @id AND running = 0",
                named_params! {"@id": automation_id, "@now": now},
            )?;
            if changes != 1 {
                continue;
            }
            tx.execute(
                "UPDATE automation_runs
                 SET attempts = attempts + 1, updated_at = @now
                 WHERE run_id = @run_id AND trigger = 'manual' AND dispatch_status = 'claimed'",
                named_params! {"@run_id": run_id, "@now": now},
            )?;
            automation.updated_at = now;
            run.attempts += 1;
            run.updated_at = now;
            claimed.push(ClaimedManualRun { automation, run });
        }
        tx.commit()?;
        Ok(claimed)
    }

    /// 派发成功结算：展示总数与定时派发数各 +1、写 last_run_at、清重试态、复位 running；
    /// 循环任务回 active（nextRunAt 由调用方按实际派发时间重算传入）；
    /// 有限次任务达 max_runs 转 completed（enabled=0、next_run_at=NULL）；
    /// 派发窗口内已被暂停（CronPauseSelf / UI 暂停）的任务保持 paused，只记录本次派发。
    pub(crate) fn mark_dispatched(
        &self,
        automation_id: &str,
        dispatched_at: i64,
        next_run_at: Option<i64>,
    ) -> Result<(), AutomationError> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(i64, i64, Option<i64>, Option<i64>)> = tx
            .query_row(
                "SELECT scheduled_run_count, recurring, max_runs, end_at
                 FROM automations WHERE automation_id = @id",
                named_params! {"@id": automation_id},
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        // 已删除，丢弃回写，避免复活
        let Some((scheduled_run_count, recurring, max_runs, end_at)) = row else {
            return Ok(());
        };
        let scheduled_run_count = scheduled_run_count + 1;
        // 有限次任务（recurring=0）达上限即 completed。未显式设 max_runs 时按一次性任务处理
        // （默认上限 1），否则一次性 cron 会一直停在 active 并被 cron 反复触发，永不结束。这里必须
        // 使用独立的 scheduled_run_count；run_count 还包含 manual run，只能用于 Card 累计展示。
        let reached_max = recurring == 0 && scheduled_run_count >= max_runs.unwrap_or(1);
        let reached_end = match (end_at, next_run_at) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some(end_at), Some(next)) => next > end_at,
        };
        let completed = i64::from(reached_max || reached_end);
        // 暂停（CronPauseSelf / UI）可能落在派发窗口内：在同一条 UPDATE 里按行的当前值判定
        // （SQLite SET 表达式读取更新前的旧值）：completed 优先收口；否则 enabled=0 的行保持原
        // lifecycle / enabled，只记录本次派发；其余仍回 active。
        tx.execute(
            "UPDATE automations
             SET run_count = run_count + 1,
                 scheduled_run_count = @scheduled_run_count,
                 last_run_at = @dispatched_at,
                 dispatch_status = 'dispatched',
                 dispatch_attempts = 0,
                 retry_at = NULL,
                 last_error = NULL,
                 running = 0,
                 claimed_at = NULL,
                 lifecycle_status = CASE
                   WHEN @completed = 1 THEN 'completed'
                   WHEN enabled = 0 THEN lifecycle_status
                   ELSE 'active'
                 END,
                 enabled = CASE WHEN @completed = 1 THEN 0 ELSE enabled END,
                 next_run_at = CASE WHEN @completed = 1 THEN NULL ELSE @next_run_at END,
                 updated_at = @now
             WHERE automation_id = @id",
            named_params! {
                "@id": automation_id,
                "@scheduled_run_count": scheduled_run_count,
                "@dispatched_at": dispatched_at,
                "@completed": completed,
                "@next_run_at": next_run_at,
                "@now": dispatched_at,
            },
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 派发失败：transient 累加 attempts 并按退避写 retry_at；达上限后循环任务放弃本轮跳下一个
    /// next_run_at（调用方传入），有限次任务转 failed。permanent 直接 failed 终态停用。
    pub(crate) fn mark_dispatch_failed(
        &self,
        automation_id: &str,
        failure: DispatchFailure<'_>,
    ) -> Result<(), AutomationError> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(i64, i64)> = tx
            .query_row(
                "SELECT dispatch_attempts, recurring FROM automations WHERE automation_id = @id",
                named_params! {"@id": automation_id},
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((dispatch_attempts, recurring)) = row else {
            return Ok(());
        };
        let now = failure.failed_at;
        let fail_terminally = |conn: &Connection| {
            conn.execute(
                "UPDATE automations
                 SET dispatch_status = 'failed_to_dispatch', lifecycle_status = 'failed',
                     enabled = 0, running = 0, claimed_at = NULL,
                     last_error = @error, updated_at = @now
                 WHERE automation_id = @id",
                named_params! {"@id": automation_id, "@error": failure.error, "@now": now},
            )
        };
        let attempts = dispatch_attempts + 1;
        if failure.kind == DispatchFailureKind::Permanent {
            fail_terminally(&tx)?;
        } else if attempts >= DISPATCH_MAX_ATTEMPTS {
            if recurring == 1 {
                // 循环任务：放弃本轮，跳下一个正常 next_run_at，清重试态回 idle。
                tx.execute(
                    "UPDATE automations
                     SET dispatch_status = 'idle', dispatch_attempts = 0, retry_at = NULL,
                         running = 0, claimed_at = NULL, next_run_at = @next_run_at,
                         last_error = @error, updated_at = @now
                     WHERE automation_id = @id",
                    named_params! {
                        "@id": automation_id,
                        "@next_run_at": failure.next_run_at,
                        "@error": failure.error,
                        "@now": now,
                    },
                )?;
            } else {
                fail_terminally(&tx)?;
            }
        } else {
            // 未达上限：写退避 retry_at，复位 running 等下轮重认领。
            tx.execute(
                "UPDATE automations
                 SET dispatch_status = 'failed_to_dispatch', dispatch_attempts = @attempts,
                     retry_at = @retry_at, running = 0, claimed_at = NULL,
                     last_error = @error, updated_at = @now
                 WHERE automation_id = @id",
                named_params! {
                    "@id": automation_id,
                    "@attempts": attempts,
                    "@retry_at": compute_retry_at(now, attempts),
                    "@error": failure.error,
                    "@now": now,
                },
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 关机/退出时释放认领：清 running、保留 next_run_at，不记失败不推进。
    pub(crate) fn release_claim(&self, automation_id: &str) -> Result<(), AutomationError> {
        self.lock().execute(
            "UPDATE automations
             SET running = 0, claimed_at = NULL, dispatch_status = 'idle', updated_at = @now
             WHERE automation_id = @id AND running = 1",
            named_params! {"@id": automation_id, "@now": self.now()},
        )?;
        Ok(())
    }

    /// manual run 结束后只释放 single-flight 锁，不修改 automation 的调度状态。
    pub(crate) fn release_manual_claim(
        &self,
        automation_id: &str,
        workspace_key: &str,
    ) -> Result<(), AutomationError> {
        self.lock().execute(
            "UPDATE automations
             SET running = 0, claimed_at = NULL, updated_at = @now
             WHERE automation_id = @id
               AND workspace_key = @workspace_key
               AND running = 1",
            named_params! {
                "@id": automation_id,
                "@workspace_key": workspace_key,
                "@now": self.now(),
            },
        )?;
        Ok(())
    }

    /// host 仍持有 queued/running manual run 时续租，避免长任务被当作僵尸认领回收。
    pub(crate) fn touch_manual_claim(
        &self,
        automation_id: &str,
        workspace_key: &str,
    ) -> Result<(), AutomationError> {
        self.lock().execute(
            "UPDATE automations
             SET claimed_at = @now, updated_at = @now
             WHERE automation_id = @id
               AND workspace_key = @workspace_key
               AND running = 1",
            named_params! {
                "@id": automation_id,
                "@workspace_key": workspace_key,
                "@now": self.now(),
            },
        )?;
        Ok(())
    }

    /// 错过触发窗口：原子地记一条 skipped run + 把 next_run_at 前推到下一个未来触发点 + 复位认领。
    /// 不计 run_count。
    pub(crate) fn skip_and_reschedule(&self, skip: SkipRun<'_>) -> Result<(), AutomationError> {
        let now = self.now();
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO automation_runs (
               run_id, automation_id, workspace_key, scheduled_at, trigger,
               dispatch_status, error, attempts, created_at, updated_at
             ) VALUES (
               @run_id, @automation_id, @workspace_key, @scheduled_at, 'schedule',
               'skipped', @reason, 0, @now, @now
             )
             ON CONFLICT(run_id) DO UPDATE SET
               dispatch_status = 'skipped', error = excluded.error, updated_at = excluded.updated_at",
            named_params! {
                "@run_id": skip.run_id,
                "@automation_id": skip.automation_id,
                "@workspace_key": skip.workspace_key,
                "@scheduled_at": skip.scheduled_at,
                "@reason": skip.reason,
                "@now": now,
            },
        )?;
        if skip.finalize {
            tx.execute(
                "UPDATE automations
                 SET lifecycle_status = 'completed', enabled = 0, next_run_at = NULL,
                     running = 0, claimed_at = NULL,
                     dispatch_status = 'idle', dispatch_attempts = 0, retry_at = NULL,
                     updated_at = @now
                 WHERE automation_id = @id",
                named_params! {"@id": skip.automation_id, "@now": now},
            )?;
        } else {
            tx.execute(
                "UPDATE automations
                 SET next_run_at = @next_run_at, running = 0, claimed_at = NULL,
                     dispatch_status = 'idle', dispatch_attempts = 0, retry_at = NULL,
                     updated_at = @now
                 WHERE automation_id = @id",
                named_params! {
                    "@id": skip.automation_id,
                    "@next_run_at": skip.next_run_at,
                    "@now": now,
                },
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::super::{CreateOptions, RunClaim};
    use super::*;
    use crate::automation::types::{
        AutomationCreateParams, LifecycleStatus, RunDispatchStatus, RunOutcome,
    };
    use std::sync::Arc;

    const NOW: i64 = 1_000_000_000;

    fn scheduled(store: &AutomationStore, next_run_at: i64) -> String {
        store
            .create(
                &params("t"),
                CreateOptions {
                    next_run_at: Some(next_run_at),
                    lifecycle_status: None,
                },
            )
            .unwrap()
            .automation_id
    }

    fn failure(at: i64, kind: DispatchFailureKind, next: Option<i64>) -> DispatchFailure<'static> {
        DispatchFailure {
            failed_at: at,
            error: "boom",
            kind,
            next_run_at: next,
        }
    }

    #[test]
    fn retry_backoff_doubles_up_to_the_cap() {
        assert_eq!(compute_retry_at(100, 0), 100 + 30_000);
        assert_eq!(compute_retry_at(100, 1), 100 + 30_000);
        assert_eq!(compute_retry_at(100, 2), 100 + 60_000);
        assert_eq!(compute_retry_at(100, 5), 100 + 480_000);
        assert_eq!(compute_retry_at(100, 6), 100 + 900_000);
        assert_eq!(compute_retry_at(100, i64::MAX), 100 + 900_000);
        assert_eq!(compute_retry_at(i64::MAX, 1), i64::MAX);
    }

    #[test]
    fn a_due_row_is_claimed_once() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW - 1);
        let future = scheduled(&store, NOW + 1);

        let claimed = store.claim_due(NOW).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].automation_id, id);
        assert_eq!(claimed[0].dispatch_status, DispatchStatus::Claimed);
        assert_eq!(column_i64(&store, &id, "running"), Some(1));
        assert_eq!(column_i64(&store, &id, "claimed_at"), Some(NOW));
        assert_eq!(column_i64(&store, &future, "running"), Some(0));

        assert!(store
            .claim_due(NOW + 1)
            .unwrap()
            .iter()
            .all(|a| a.automation_id != id));
    }

    #[test]
    fn concurrent_schedulers_cannot_both_claim_a_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks-index.sqlite");
        let clock = TestClock::new(NOW);
        let store = Arc::new(AutomationStore::open_with_clock(&path, clock.as_clock()).unwrap());
        scheduled(&store, NOW - 1);
        // 第二个连接模拟另一个进程：两者之间只有 SQLite 的锁。
        let other = Arc::new(AutomationStore::open_with_clock(&path, clock.as_clock()).unwrap());
        let handles: Vec<_> = [store, other]
            .into_iter()
            .flat_map(|store| {
                (0..4).map(move |_| {
                    let store = store.clone();
                    std::thread::spawn(move || store.claim_due(NOW).unwrap().len())
                })
            })
            .collect();
        let total: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(total, 1);
    }

    #[test]
    fn disabled_or_backing_off_rows_are_not_claimed() {
        let (_dir, store, _clock) = temp_store(NOW);
        let paused = scheduled(&store, NOW - 1);
        store.set_enabled(&paused, false, None).unwrap();
        let backing_off = scheduled(&store, NOW - 1);
        poke(
            &store,
            &format!(
                "UPDATE automations SET retry_at = {} WHERE automation_id = '{backing_off}'",
                NOW + 1
            ),
        );
        assert!(store.claim_due(NOW).unwrap().is_empty());
        // retry_at 到期后才认领；next_run_at 保持不变，重试复用同一个 runId。
        let claimed = store.claim_due(NOW + 1).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].next_run_at, Some(NOW - 1));
    }

    #[test]
    fn a_stale_lease_is_reclaimed_only_after_the_timeout() {
        let (_dir, store, clock) = temp_store(NOW);
        let id = scheduled(&store, NOW - 1);
        assert_eq!(store.claim_due(NOW).unwrap().len(), 1);

        clock.advance(CLAIM_STALE_MS - 1);
        assert!(store.claim_due(clock.now()).unwrap().is_empty());
        clock.advance(1);
        let reclaimed = store.claim_due(clock.now()).unwrap();
        assert_eq!(reclaimed.len(), 1);
        assert_eq!(reclaimed[0].automation_id, id);
    }

    #[test]
    fn a_passed_end_date_finishes_the_automation_before_claiming() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = store
            .create(
                &AutomationCreateParams {
                    end_at: Some(NOW - 1),
                    ..params("t")
                },
                CreateOptions {
                    next_run_at: Some(NOW - 5),
                    lifecycle_status: None,
                },
            )
            .unwrap()
            .automation_id;
        assert!(store.claim_due(NOW).unwrap().is_empty());
        let finished = store.get(&id, None).unwrap().unwrap();
        assert_eq!(finished.lifecycle_status, LifecycleStatus::Completed);
        assert!(!finished.enabled);
        assert_eq!(finished.next_run_at, None);
    }

    #[test]
    fn undecodable_rows_do_not_block_the_rest_of_the_tick() {
        let (_dir, store, _clock) = temp_store(NOW);
        let good = scheduled(&store, NOW - 1);
        let bad = scheduled(&store, NOW - 1);
        poke(
            &store,
            &format!("UPDATE automations SET run_count = 'x' WHERE automation_id = '{bad}'"),
        );
        let claimed = store.claim_due(NOW).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].automation_id, good);
        assert_eq!(column_i64(&store, &bad, "running"), Some(0));
    }

    #[test]
    fn mark_dispatched_keeps_recurring_rows_active() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW - 1);
        store.claim_due(NOW).unwrap();
        poke(
            &store,
            "UPDATE automations SET dispatch_attempts = 2, retry_at = 5, last_error = 'old'",
        );
        store
            .mark_dispatched(&id, NOW + 1, Some(NOW + 100))
            .unwrap();
        let row = store.get(&id, None).unwrap().unwrap();
        assert_eq!(row.run_count, 1);
        assert_eq!(store.scheduled_run_count(&id, None).unwrap(), Some(1));
        assert_eq!(row.last_run_at, Some(NOW + 1));
        assert_eq!(row.next_run_at, Some(NOW + 100));
        assert_eq!(row.dispatch_status, DispatchStatus::Dispatched);
        assert_eq!(row.dispatch_attempts, 0);
        assert_eq!(row.retry_at, None);
        assert_eq!(row.last_error, None);
        assert_eq!(row.lifecycle_status, LifecycleStatus::Active);
        assert_eq!(column_i64(&store, &id, "running"), Some(0));
        assert_eq!(column_i64(&store, &id, "claimed_at"), None);
    }

    #[test]
    fn limited_rows_complete_on_scheduled_runs_not_manual_ones() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = store
            .create(
                &AutomationCreateParams {
                    recurring: false,
                    max_runs: Some(2),
                    ..params("t")
                },
                CreateOptions {
                    next_run_at: Some(NOW - 1),
                    lifecycle_status: None,
                },
            )
            .unwrap()
            .automation_id;
        // manual run 只进 Card 累计，不消耗 maxRuns。
        poke(&store, "UPDATE automations SET run_count = 50");
        store.mark_dispatched(&id, NOW, Some(NOW + 1)).unwrap();
        assert_eq!(
            store.get(&id, None).unwrap().unwrap().lifecycle_status,
            LifecycleStatus::Active
        );
        store.mark_dispatched(&id, NOW + 1, Some(NOW + 2)).unwrap();
        let row = store.get(&id, None).unwrap().unwrap();
        assert_eq!(row.lifecycle_status, LifecycleStatus::Completed);
        assert!(!row.enabled);
        assert_eq!(row.next_run_at, None);
        assert_eq!(row.run_count, 52);
    }

    #[test]
    fn one_shots_without_max_runs_complete_after_one_run() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = store
            .create(
                &AutomationCreateParams {
                    recurring: false,
                    ..params("t")
                },
                CreateOptions {
                    next_run_at: Some(NOW - 1),
                    lifecycle_status: None,
                },
            )
            .unwrap()
            .automation_id;
        store.mark_dispatched(&id, NOW, Some(NOW + 1)).unwrap();
        assert_eq!(
            store.get(&id, None).unwrap().unwrap().lifecycle_status,
            LifecycleStatus::Completed
        );
    }

    #[test]
    fn the_end_date_finishes_a_recurring_row_at_settlement() {
        let (_dir, store, _clock) = temp_store(NOW);
        let create = |end_at| {
            store
                .create(
                    &AutomationCreateParams {
                        end_at: Some(end_at),
                        ..params("t")
                    },
                    CreateOptions {
                        next_run_at: Some(NOW),
                        lifecycle_status: None,
                    },
                )
                .unwrap()
                .automation_id
        };
        let lifecycle = |id: &str| store.get(id, None).unwrap().unwrap().lifecycle_status;

        let inside = create(NOW + 100);
        store
            .mark_dispatched(&inside, NOW, Some(NOW + 100))
            .unwrap();
        assert_eq!(lifecycle(&inside), LifecycleStatus::Active);

        let beyond = create(NOW + 100);
        store
            .mark_dispatched(&beyond, NOW, Some(NOW + 101))
            .unwrap();
        assert_eq!(lifecycle(&beyond), LifecycleStatus::Completed);

        // 没有下一次也算到头（nextRunAt ?? Infinity）。
        let no_next = create(NOW + 100);
        store.mark_dispatched(&no_next, NOW, None).unwrap();
        assert_eq!(lifecycle(&no_next), LifecycleStatus::Completed);
    }

    #[test]
    fn a_pause_during_dispatch_survives_settlement() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW - 1);
        store.claim_due(NOW).unwrap();
        assert!(store.pause(&id, None).unwrap());
        store
            .mark_dispatched(&id, NOW + 1, Some(NOW + 100))
            .unwrap();
        let row = store.get(&id, None).unwrap().unwrap();
        assert_eq!(row.lifecycle_status, LifecycleStatus::Paused);
        assert!(!row.enabled);
        assert_eq!(row.run_count, 1);
        assert_eq!(row.next_run_at, Some(NOW + 100));
    }

    #[test]
    fn settling_a_deleted_row_does_not_resurrect_it() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW - 1);
        store.claim_due(NOW).unwrap();
        store.delete(&id, None).unwrap();
        store.mark_dispatched(&id, NOW, Some(NOW + 1)).unwrap();
        store
            .mark_dispatch_failed(&id, failure(NOW, DispatchFailureKind::Transient, None))
            .unwrap();
        assert_eq!(store.get(&id, None).unwrap(), None);
    }

    #[test]
    fn transient_failures_back_off_then_recurring_rows_skip_the_round() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW - 1);
        for attempt in 1..DISPATCH_MAX_ATTEMPTS {
            store
                .mark_dispatch_failed(
                    &id,
                    failure(NOW, DispatchFailureKind::Transient, Some(NOW + 9)),
                )
                .unwrap();
            let row = store.get(&id, None).unwrap().unwrap();
            assert_eq!(row.dispatch_attempts, attempt);
            assert_eq!(row.retry_at, Some(compute_retry_at(NOW, attempt)));
            assert_eq!(row.dispatch_status, DispatchStatus::FailedToDispatch);
            assert_eq!(row.next_run_at, Some(NOW - 1), "同一 runId 重试");
            assert_eq!(row.last_error.as_deref(), Some("boom"));
        }
        store
            .mark_dispatch_failed(
                &id,
                failure(NOW, DispatchFailureKind::Transient, Some(NOW + 9)),
            )
            .unwrap();
        let row = store.get(&id, None).unwrap().unwrap();
        assert_eq!(row.lifecycle_status, LifecycleStatus::Active);
        assert_eq!(row.dispatch_status, DispatchStatus::Idle);
        assert_eq!(row.dispatch_attempts, 0);
        assert_eq!(row.retry_at, None);
        assert_eq!(row.next_run_at, Some(NOW + 9));
        assert_eq!(row.last_error.as_deref(), Some("boom"));
    }

    #[test]
    fn exhausted_one_shots_and_permanent_failures_are_terminal() {
        let (_dir, store, _clock) = temp_store(NOW);
        let one_shot = store
            .create(
                &AutomationCreateParams {
                    recurring: false,
                    ..params("t")
                },
                CreateOptions::default(),
            )
            .unwrap()
            .automation_id;
        for _ in 0..DISPATCH_MAX_ATTEMPTS {
            store
                .mark_dispatch_failed(
                    &one_shot,
                    failure(NOW, DispatchFailureKind::Transient, None),
                )
                .unwrap();
        }
        let permanent = scheduled(&store, NOW - 1);
        store
            .mark_dispatch_failed(
                &permanent,
                failure(NOW, DispatchFailureKind::Permanent, None),
            )
            .unwrap();
        for id in [&one_shot, &permanent] {
            let row = store.get(id, None).unwrap().unwrap();
            assert_eq!(row.lifecycle_status, LifecycleStatus::Failed);
            assert!(!row.enabled);
            assert_eq!(row.dispatch_status, DispatchStatus::FailedToDispatch);
            assert_eq!(column_i64(&store, id, "running"), Some(0));
        }
    }

    #[test]
    fn release_claim_keeps_the_schedule_untouched() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW - 1);
        store.claim_due(NOW).unwrap();
        store.release_claim(&id).unwrap();
        let row = store.get(&id, None).unwrap().unwrap();
        assert_eq!(row.next_run_at, Some(NOW - 1));
        assert_eq!(row.dispatch_status, DispatchStatus::Idle);
        assert_eq!(row.run_count, 0);
        assert_eq!(column_i64(&store, &id, "running"), Some(0));
    }

    #[test]
    fn skip_records_a_run_and_moves_the_schedule() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW - 1);
        store.claim_due(NOW).unwrap();
        let run_id = format!("{id}:{}", NOW - 1);
        store
            .skip_and_reschedule(SkipRun {
                automation_id: &id,
                run_id: &run_id,
                workspace_key: "/w",
                scheduled_at: Some(NOW - 1),
                reason: "computer_asleep_or_app_not_running",
                next_run_at: Some(NOW + 60),
                finalize: false,
            })
            .unwrap();
        let row = store.get(&id, None).unwrap().unwrap();
        assert_eq!(row.next_run_at, Some(NOW + 60));
        assert_eq!(row.run_count, 0);
        assert_eq!(row.dispatch_status, DispatchStatus::Idle);
        assert_eq!(column_i64(&store, &id, "running"), Some(0));
        let run = store.get_run(&run_id).unwrap().unwrap();
        assert_eq!(run.dispatch_status, RunDispatchStatus::Skipped);
        assert_eq!(
            run.error.as_deref(),
            Some("computer_asleep_or_app_not_running")
        );
        assert_eq!(run.attempts, 0);
        assert_eq!(run.trigger, RunTrigger::Schedule);
    }

    #[test]
    fn skip_can_finalize_a_one_shot() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW - 1);
        store
            .skip_and_reschedule(SkipRun {
                automation_id: &id,
                run_id: "run",
                workspace_key: "/w",
                scheduled_at: None,
                reason: "missed",
                next_run_at: Some(NOW + 60),
                finalize: true,
            })
            .unwrap();
        let row = store.get(&id, None).unwrap().unwrap();
        assert_eq!(row.lifecycle_status, LifecycleStatus::Completed);
        assert!(!row.enabled);
        assert_eq!(row.next_run_at, None);
    }

    #[test]
    fn skip_overwrites_an_existing_run_row() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW - 1);
        let claim = RunClaim {
            run_id: "run",
            automation_id: &id,
            workspace_key: "/w",
            scheduled_at: Some(NOW - 1),
            trigger: RunTrigger::Schedule,
        };
        store.upsert_run_claimed(claim, None).unwrap();
        store
            .skip_and_reschedule(SkipRun {
                automation_id: &id,
                run_id: "run",
                workspace_key: "/w",
                scheduled_at: Some(NOW - 1),
                reason: "missed",
                next_run_at: None,
                finalize: false,
            })
            .unwrap();
        let run = store.get_run("run").unwrap().unwrap();
        assert_eq!(run.dispatch_status, RunDispatchStatus::Skipped);
        assert_eq!(run.error.as_deref(), Some("missed"));
    }

    #[test]
    fn run_now_holds_the_lock_without_touching_the_schedule() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW + 60);
        let claimed = store.run_now(&id, NOW, Some("/w")).unwrap().unwrap();
        assert!(claimed.run.run_id.starts_with(&format!("{id}:manual:")));
        assert_eq!(claimed.run.attempts, 1);
        assert_eq!(claimed.run.trigger, RunTrigger::Manual);
        assert_eq!(claimed.run.scheduled_at, Some(NOW));
        assert_eq!(claimed.run.dispatch_status, RunDispatchStatus::Claimed);
        assert_eq!(
            store.get_run(&claimed.run.run_id).unwrap(),
            Some(claimed.run)
        );

        let row = store.get(&id, None).unwrap().unwrap();
        assert_eq!(row.next_run_at, Some(NOW + 60));
        assert_eq!(row.run_count, 0);
        assert_eq!(column_i64(&store, &id, "running"), Some(1));

        // 连点：single-flight 拒绝第二次。
        assert_eq!(store.run_now(&id, NOW, Some("/w")).unwrap(), None);
        // 定时触发也得等锁。
        assert!(store.claim_due(NOW + 61).unwrap().is_empty());
    }

    #[test]
    fn run_now_refuses_missing_or_foreign_rows() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW + 60);
        assert_eq!(
            store.run_now("automation-missing", NOW, None).unwrap(),
            None
        );
        assert_eq!(store.run_now(&id, NOW, Some("/other")).unwrap(), None);
        assert_eq!(column_i64(&store, &id, "running"), Some(0));
    }

    #[test]
    fn run_now_reclaims_a_stale_lock() {
        let (_dir, store, clock) = temp_store(NOW);
        let id = scheduled(&store, NOW - 1);
        store.claim_due(NOW).unwrap();
        clock.advance(CLAIM_STALE_MS);
        assert!(store.run_now(&id, clock.now(), None).unwrap().is_some());
    }

    #[test]
    fn manual_runs_are_recovered_only_after_the_lease_expires() {
        let (_dir, store, clock) = temp_store(NOW);
        let id = scheduled(&store, NOW + 60);
        let claimed = store.run_now(&id, NOW, None).unwrap().unwrap();
        // 持有者还活着：既不回收锁，也不重领。
        assert!(store.claim_manual_runs(NOW + 1).unwrap().is_empty());
        clock.advance(CLAIM_STALE_MS);
        let recovered = store.claim_manual_runs(clock.now()).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].run.run_id, claimed.run.run_id);
        assert_eq!(recovered[0].run.attempts, 2);
        assert_eq!(recovered[0].run.updated_at, clock.now());
        assert_eq!(column_i64(&store, &id, "claimed_at"), Some(clock.now()));
        // 已被领走，同一轮不会再出现。
        assert!(store.claim_manual_runs(clock.now()).unwrap().is_empty());
    }

    #[test]
    fn a_heartbeat_keeps_a_manual_claim_alive() {
        let (_dir, store, clock) = temp_store(NOW);
        let id = scheduled(&store, NOW + 60);
        store.run_now(&id, NOW, None).unwrap().unwrap();
        clock.advance(CLAIM_STALE_MS - 1);
        store.touch_manual_claim(&id, "/w").unwrap();
        clock.advance(CLAIM_STALE_MS - 1);
        store.claim_manual_runs(clock.now()).unwrap();
        assert_eq!(
            column_i64(&store, &id, "claimed_at"),
            Some(NOW + CLAIM_STALE_MS - 1)
        );
        store.touch_manual_claim(&id, "/other").unwrap();
        assert_eq!(
            column_i64(&store, &id, "claimed_at"),
            Some(NOW + CLAIM_STALE_MS - 1)
        );
    }

    #[test]
    fn queued_manual_rows_from_the_original_are_claimed() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW + 60);
        poke(
            &store,
            &format!(
                "INSERT INTO automation_runs (run_id, automation_id, workspace_key, trigger,
                   dispatch_status, attempts, created_at, updated_at)
                 VALUES ('queued', '{id}', '/w', 'manual', 'claimed', 0, 1, 1)"
            ),
        );
        let claimed = store.claim_manual_runs(NOW).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].run.attempts, 1);
        assert_eq!(column_i64(&store, &id, "running"), Some(1));
    }

    #[test]
    fn a_manual_claim_release_is_scoped_and_leaves_scheduling_alone() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW + 60);
        store.run_now(&id, NOW, None).unwrap().unwrap();
        store.release_manual_claim(&id, "/other").unwrap();
        assert_eq!(column_i64(&store, &id, "running"), Some(1));
        store.release_manual_claim(&id, "/w").unwrap();
        assert_eq!(column_i64(&store, &id, "running"), Some(0));
        let row = store.get(&id, None).unwrap().unwrap();
        assert_eq!(row.next_run_at, Some(NOW + 60));
        assert_eq!(row.dispatch_status, DispatchStatus::Idle);
    }

    #[test]
    fn manual_settlement_counts_once_and_keeps_the_claim() {
        let (_dir, store, _clock) = temp_store(NOW);
        let id = scheduled(&store, NOW + 60);
        let run = store.run_now(&id, NOW, None).unwrap().unwrap().run;
        assert!(store
            .mark_manual_run_dispatched(&run.run_id, Some("session"), NOW + 1)
            .unwrap());
        // 迟到回报不重复计数。
        assert!(!store
            .mark_manual_run_dispatched(&run.run_id, Some("other"), NOW + 2)
            .unwrap());
        let row = store.get(&id, None).unwrap().unwrap();
        assert_eq!(row.run_count, 1);
        assert_eq!(store.scheduled_run_count(&id, None).unwrap(), Some(0));
        assert_eq!(row.last_run_at, Some(NOW + 1));
        assert_eq!(column_i64(&store, &id, "running"), Some(1));
        let settled = store.get_run(&run.run_id).unwrap().unwrap();
        assert_eq!(settled.session_id.as_deref(), Some("session"));
        assert_eq!(settled.dispatch_status, RunDispatchStatus::Dispatched);

        store
            .mark_run_outcome(&run.run_id, RunOutcome::Succeeded, None)
            .unwrap();
        assert_eq!(
            store.get_run(&run.run_id).unwrap().unwrap().outcome,
            Some(RunOutcome::Succeeded)
        );
    }
}
