//! 定时任务管理服务，对应 `automationService.ts`：包一层仓库，承载 cron 语义（校验、下次时间计算）
//! 和生命周期重算，供设置页 RPC 与 Cron 工具调用。
//!
//! 入参出参都是 [`super::types`] 里字段名与原版一致的 serde 类型。

use std::sync::Arc;

use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};

use super::schedule::{
    assert_valid_cron, assert_valid_interval_carrier, assert_valid_relative_delay,
    assert_valid_schedule_rule, build_interval_schedule_rule, build_relative_delay_schedule,
    compute_automation_next_run_at, compute_initial_next_run_at, force_interval_carrier_recurring,
    infer_minute_interval_schedule_rule, same_rule_definition, IntervalCarrierInput,
};
use super::store::{AutomationStore, ClaimedManualRun, CreateOptions, UpdateOptions};
use super::types::{
    Automation, AutomationCreateParams, AutomationError, AutomationRun, AutomationUpdateParams,
    LifecycleStatus, ScheduleRule, WorkspaceScope,
};

/// 把立即运行交给调度器派发。认领已经完成，实现方负责结算并释放。
pub trait ManualRunDispatcher: Send + Sync {
    fn dispatch_manual(&self, claimed: ClaimedManualRun);
}

/// `run_now` 的结果；`duplicate` 表示同一 automation 已有派发在途（或它不存在）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunNowStatus {
    Queued,
    Duplicate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunNowResult {
    pub status: RunNowStatus,
}

/// scope → workspaceKey；缺省返回 `None`（不加归属过滤）。
fn scope_key(scope: Option<&WorkspaceScope>) -> Option<String> {
    scope
        .filter(|scope| !scope.workspace_path.is_empty())
        .map(WorkspaceScope::key)
}

/// 创建前的领域归一化：校验入参，算出落库内容和首次运行时间。
fn plan_create<Tz: TimeZone>(
    mut params: AutomationCreateParams,
    created_at: i64,
    tz: &Tz,
) -> Result<(AutomationCreateParams, CreateOptions), AutomationError> {
    // carrier 只用于本次归一化，不进入持久化字段。
    let relative_delay = params.relative_delay_minutes.take();
    let interval_unit = params.interval_unit.take();
    let interval = params.interval.take();
    if let Some(delay) = relative_delay {
        assert_valid_relative_delay(
            delay,
            params.recurring,
            params.max_runs.is_some(),
            params.schedule_rule.is_some(),
        )?;
    }
    assert_valid_interval_carrier(IntervalCarrierInput {
        interval_unit,
        interval,
        has_schedule_rule: params.schedule_rule.is_some(),
        has_relative_delay: relative_delay.is_some(),
        recurring: Some(params.recurring),
        has_numeric_max_runs: params.max_runs.is_some(),
    })?;
    // 模型只知道日期时会自行猜测当前时刻，把「3 分钟后」算成两小时后或过去时间。
    // 相对时间必须由领域层基于真实时钟建立锚点，不能信任模型换算的绝对 cron。
    if let Some(delay) = relative_delay {
        let (cron_expr, rule) =
            build_relative_delay_schedule(delay, created_at, tz).ok_or_else(|| {
                AutomationError::InvalidRelativeDelay("delayMinutes 必须是 1-525600 的整数".into())
            })?;
        params.cron_expr = cron_expr;
        params.schedule_rule = Some(rule);
        params.recurring = false;
    }
    // 会话侧自定义重复 carrier 归一化：真实间隔由 scheduleRule 承载，cronExpr 仅作展示。
    if let (Some(unit), Some(interval)) = (interval_unit, interval) {
        // carrier 必须无限循环，避免写出首次派发即完成的矛盾状态。
        params.recurring = true;
        params.max_runs = None;
        params.schedule_rule = Some(
            build_interval_schedule_rule(unit, interval, &params.cron_expr, created_at, tz)
                .ok_or_else(|| AutomationError::InvalidCronExpr(params.cron_expr.clone()))?,
        );
    }
    assert_valid_cron(&params.cron_expr)?;
    // 写库前必须在领域层拒绝非法规则，不能依赖 UI 选择器兜底。
    if let Some(rule) = &params.schedule_rule {
        assert_valid_schedule_rule(rule)?;
    }
    // 标准 `*/N` cron 会对齐墙钟刻度，11:46 创建「每 10 分钟」会在 11:50 提前触发。
    // 产品语义是从创建时刻计时，因此缺少显式规则时在领域层补上分钟锚点。
    params.schedule_rule = match params.schedule_rule.take() {
        Some(rule) => Some(ScheduleRule {
            anchor_at: created_at,
            ..rule
        }),
        None => infer_minute_interval_schedule_rule(&params.cron_expr, created_at, tz),
    };
    // 五段 cron 不含年份；一次性固定月日任务若在创建过程中刚错过目标分钟，普通 nextRun 会滚到
    // 下一年。首次计算只补偿小于一分钟的跨分钟误差，陈旧目标在写库前拒绝。
    let next_run_at = compute_initial_next_run_at(
        &params.cron_expr,
        params.recurring,
        params.schedule_rule.as_ref(),
        created_at,
        tz,
    )?;
    let ended_before_first_run = params
        .end_at
        .is_some_and(|end_at| next_run_at.is_none_or(|next| next > end_at));
    let options = CreateOptions {
        next_run_at: if ended_before_first_run {
            None
        } else {
            next_run_at
        },
        lifecycle_status: ended_before_first_run.then_some(LifecycleStatus::Completed),
    };
    Ok((params, options))
}

fn is_terminal(lifecycle: LifecycleStatus) -> bool {
    matches!(
        lifecycle,
        LifecycleStatus::Completed | LifecycleStatus::Failed
    )
}

/// 编辑前的领域归一化：校验入参，重算 next_run_at 和生命周期。
fn plan_update<Tz: TimeZone>(
    existing: &Automation,
    scheduled_run_count: i64,
    mut params: AutomationUpdateParams,
    updated_at: i64,
    tz: &Tz,
) -> Result<(AutomationUpdateParams, UpdateOptions), AutomationError> {
    if let Some(Some(rule)) = &params.schedule_rule {
        assert_valid_schedule_rule(rule)?;
    }
    // `None` 表示不修改，`Some(None)` 表示显式清除已有规则，两者不能混为一谈。
    let interval_unit = params.interval_unit.take();
    let interval = params.interval.take();
    let direct_rule = params.schedule_rule.take();
    assert_valid_interval_carrier(IntervalCarrierInput {
        interval_unit,
        interval,
        has_schedule_rule: direct_rule.is_some(),
        has_relative_delay: false,
        recurring: params.recurring,
        has_numeric_max_runs: matches!(params.max_runs, Some(Some(_))),
    })?;
    let carrier = interval_unit.zip(interval);

    // 把 maxRuns=null 当成未传又按一次性任务上限 1 计算，会将已运行过的有限次任务静默改成
    // completed。清空上限必须与切换无限循环原子提交。
    if carrier.is_none() && params.max_runs == Some(None) && params.recurring != Some(true) {
        return Err(AutomationError::InvalidMaxRunsUpdate(
            "清空 maxRuns 时必须在同一次更新中设置 recurring=true".into(),
        ));
    }
    let next_recurring = carrier.is_some() || params.recurring.unwrap_or(existing.recurring);
    if next_recurring && matches!(params.max_runs, Some(Some(_))) {
        return Err(AutomationError::InvalidMaxRunsUpdate(
            "无限循环任务不能设置有限次数 maxRuns".into(),
        ));
    }
    // 有限任务只提交 recurring=true 时旧 maxRuns 会被原样保留，形成「无限循环 + 有限上限」的矛盾
    // 隐藏状态。领域层统一清空，同时修复历史上已经存在的同类脏数据。
    if carrier.is_some() {
        force_interval_carrier_recurring(&mut params);
    } else if next_recurring
        && params.max_runs.is_none()
        && (params.recurring == Some(true) || existing.max_runs.is_some())
    {
        params.max_runs = Some(None);
    }

    let mut options = UpdateOptions::default();

    // 改 cron_expr：校验 + 以 now 重算 next_run_at + 清 retry 态。
    let cron_changed = params
        .cron_expr
        .as_ref()
        .is_some_and(|cron_expr| *cron_expr != existing.cron_expr);
    if let Some(cron_expr) = &params.cron_expr {
        assert_valid_cron(cron_expr)?;
    }
    let effective_cron = params
        .cron_expr
        .clone()
        .unwrap_or_else(|| existing.cron_expr.clone());
    // carrier 提交即代表用户要重设间隔，统一走本次保存重新计时。
    let carrier_rule = match carrier {
        Some((unit, interval)) => Some(
            build_interval_schedule_rule(unit, interval, &effective_cron, updated_at, tz)
                .ok_or_else(|| AutomationError::InvalidCronExpr(effective_cron.clone()))?,
        ),
        None => None,
    };
    let effective_direct_rule = match direct_rule {
        Some(rule) => Some(rule),
        None => carrier_rule.map(Some),
    };
    if let Some(Some(rule)) = &effective_direct_rule {
        assert_valid_schedule_rule(rule)?;
    }
    // 规则内容没变只是保存其它字段时保留原锚点；真正修改频率才从本次保存重新计时。
    let explicit_rule = effective_direct_rule.clone().map(|rule| {
        rule.map(|rule| {
            let anchor_at = existing
                .schedule_rule
                .as_ref()
                .filter(|old| same_rule_definition(old, &rule))
                .map_or(updated_at, |old| old.anchor_at);
            ScheduleRule { anchor_at, ..rule }
        })
    });
    // cron 改变但调用方没有显式 scheduleRule 时，旧规则不能继续覆盖新 cron；分钟间隔以本次修改
    // 时间重新锚定，其它 cron 则清空旧规则并恢复日历 cron 语义。
    let (effective_rule, rule_update) = match explicit_rule {
        Some(rule) => (rule.clone(), Some(rule)),
        None if cron_changed => {
            let inferred = infer_minute_interval_schedule_rule(&effective_cron, updated_at, tz);
            (inferred.clone(), Some(inferred))
        }
        None => (existing.schedule_rule.clone(), None),
    };
    params.schedule_rule = rule_update;
    let compute_next = |rule: Option<&ScheduleRule>| {
        compute_automation_next_run_at(&effective_cron, rule, updated_at, tz)
    };
    if cron_changed || params.end_at.is_some() || effective_direct_rule.is_some() {
        options.next_run_at = Some(compute_next(effective_rule.as_ref())?);
        options.reset_retry = true;
    }

    let effective_end_at = match params.end_at {
        None => existing.end_at,
        Some(end_at) => end_at,
    };
    let next_for_end = options.next_run_at.flatten().or(existing.next_run_at);
    if effective_end_at.is_some_and(|end_at| next_for_end.is_none_or(|next| next > end_at)) {
        options.next_run_at = Some(None);
        options.lifecycle_status = Some(LifecycleStatus::Completed);
    } else if params.end_at.is_some() && is_terminal(existing.lifecycle_status) {
        options.lifecycle_status = Some(LifecycleStatus::Active);
    }

    // 改 recurring / max_runs：重算生命周期。
    if params.recurring.is_some() || params.max_runs.is_some() {
        let next_max_runs = match params.max_runs {
            None => existing.max_runs,
            Some(max_runs) => max_runs,
        };
        // runCount 是 Card 的累计展示数，包含 manual run；若用它重算有限计划，用户只要手动执行
        // 过就可能在编辑 maxRuns 时把任务提前改成 completed。与 mark_dispatched 口径一致：
        // 有限次任务未显式设 max_runs 时按一次性任务（上限 1）处理。
        let reached_max = !next_recurring && scheduled_run_count >= next_max_runs.unwrap_or(1);
        if reached_max {
            options.lifecycle_status = Some(LifecycleStatus::Completed);
        } else if is_terminal(existing.lifecycle_status) {
            // 原为终态，编辑后又变得可跑 → 复活为 active 并重算 next_run_at。
            options.lifecycle_status = Some(LifecycleStatus::Active);
            if options.next_run_at.is_none() {
                options.next_run_at = Some(compute_next(effective_rule.as_ref())?);
            }
        }
    }
    Ok((params, options))
}

/// 定时任务管理服务。克隆共享同一个仓库。
#[derive(Clone)]
pub struct AutomationService {
    store: Arc<AutomationStore>,
    dispatcher: Option<Arc<dyn ManualRunDispatcher>>,
}

impl std::fmt::Debug for AutomationService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutomationService").finish_non_exhaustive()
    }
}

impl AutomationService {
    pub fn new(store: Arc<AutomationStore>) -> Self {
        Self {
            store,
            dispatcher: None,
        }
    }

    /// 配置立即运行的派发方（通常是 [`super::scheduler::AutomationScheduler`]）。
    pub fn with_dispatcher(mut self, dispatcher: Arc<dyn ManualRunDispatcher>) -> Self {
        self.dispatcher = Some(dispatcher);
        self
    }

    async fn blocking<T, F>(&self, work: F) -> Result<T, AutomationError>
    where
        T: Send + 'static,
        F: FnOnce(&AutomationStore) -> Result<T, AutomationError> + Send + 'static,
    {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || work(&store))
            .await
            .map_err(|error| AutomationError::Join(error.to_string()))?
    }

    pub async fn create(
        &self,
        params: AutomationCreateParams,
    ) -> Result<Automation, AutomationError> {
        let (params, options) = plan_create(params, self.store.now(), &Local)?;
        // 绑项目的任务要 host 把项目解析成执行目录，这里没有项目，一律不收
        if params.project_id.as_ref().is_some_and(|id| !id.is_empty()) {
            if params
                .target_task_id
                .as_ref()
                .is_some_and(|id| !id.is_empty())
            {
                return Err(AutomationError::ProjectBoundTask);
            }
            return Err(AutomationError::ProjectCreationUnavailable);
        }
        self.blocking(move |store| store.create(&params, options))
            .await
    }

    pub async fn list(
        &self,
        scope: Option<&WorkspaceScope>,
    ) -> Result<Vec<Automation>, AutomationError> {
        let key = scope_key(scope);
        self.blocking(move |store| store.list(key.as_deref())).await
    }

    /// 会话是否已绑定定时任务：CronCreate 的准入判据。
    pub async fn has_task_binding(
        &self,
        scope: &WorkspaceScope,
        target_task_id: &str,
    ) -> Result<bool, AutomationError> {
        let scope = scope.clone();
        let target_task_id = target_task_id.to_string();
        self.blocking(move |store| store.has_task_binding(&scope, &target_task_id))
            .await
    }

    pub async fn get(
        &self,
        automation_id: &str,
        scope: Option<&WorkspaceScope>,
    ) -> Result<Option<Automation>, AutomationError> {
        let key = scope_key(scope);
        let automation_id = automation_id.to_string();
        self.blocking(move |store| store.get(&automation_id, key.as_deref()))
            .await
    }

    /// 编辑定义字段；automation 不存在或不属于 scope 时返回 `None`。
    pub async fn update(
        &self,
        automation_id: &str,
        params: AutomationUpdateParams,
        scope: Option<&WorkspaceScope>,
    ) -> Result<Option<Automation>, AutomationError> {
        let key = scope_key(scope);
        let automation_id = automation_id.to_string();
        self.blocking(move |store| {
            let key = key.as_deref();
            let Some(existing) = store.get(&automation_id, key)? else {
                return Ok(None);
            };
            let Some(scheduled_run_count) = store.scheduled_run_count(&automation_id, key)? else {
                return Ok(None);
            };
            let (params, options) =
                plan_update(&existing, scheduled_run_count, params, store.now(), &Local)?;
            store.update(&automation_id, &params, options, key)
        })
        .await
    }

    pub async fn delete(
        &self,
        automation_id: &str,
        scope: Option<&WorkspaceScope>,
    ) -> Result<bool, AutomationError> {
        let key = scope_key(scope);
        let automation_id = automation_id.to_string();
        self.blocking(move |store| store.delete(&automation_id, key.as_deref()))
            .await
    }

    /// 设置页的开关：paused ↔ active，保留 next_run_at / run_count。
    pub async fn set_enabled(
        &self,
        automation_id: &str,
        enabled: bool,
        scope: Option<&WorkspaceScope>,
    ) -> Result<(), AutomationError> {
        let key = scope_key(scope);
        let automation_id = automation_id.to_string();
        self.blocking(move |store| store.set_enabled(&automation_id, enabled, key.as_deref()))
            .await
    }

    /// 只暂停 active 的任务，返回是否生效（CronPauseSelf 用它）。
    pub async fn pause(
        &self,
        automation_id: &str,
        scope: Option<&WorkspaceScope>,
    ) -> Result<bool, AutomationError> {
        let key = scope_key(scope);
        let automation_id = automation_id.to_string();
        self.blocking(move |store| store.pause(&automation_id, key.as_deref()))
            .await
    }

    /// 失败任务手动重跑：回 active、清计数，按 cron 重算下次时间。
    pub async fn restart(
        &self,
        automation_id: &str,
        scope: Option<&WorkspaceScope>,
    ) -> Result<(), AutomationError> {
        let key = scope_key(scope);
        let automation_id = automation_id.to_string();
        self.blocking(move |store| {
            let key = key.as_deref();
            let Some(existing) = store.get(&automation_id, key)? else {
                return Ok(());
            };
            // completed 是有限次计划自然耗尽后的终态，不能被 restart 复活；只有 failed 代表
            // 可恢复异常，允许用户手动重排下一次运行。
            if existing.lifecycle_status != LifecycleStatus::Failed {
                return Ok(());
            }
            let next_run_at = compute_automation_next_run_at(
                &existing.cron_expr,
                existing.schedule_rule.as_ref(),
                store.now(),
                &Local,
            )?;
            store.restart(&automation_id, next_run_at, key)
        })
        .await
    }

    /// 立即运行：不修改原 cron 计划。没有派发方时在认领之前失败，不留下卡住的锁。
    pub async fn run_now(
        &self,
        automation_id: &str,
        scope: Option<&WorkspaceScope>,
    ) -> Result<RunNowResult, AutomationError> {
        let dispatcher = self
            .dispatcher
            .clone()
            .ok_or(AutomationError::DispatcherUnavailable)?;
        let key = scope_key(scope);
        let automation_id = automation_id.to_string();
        let claimed = self
            .blocking(move |store| store.run_now(&automation_id, store.now(), key.as_deref()))
            .await?;
        let status = match claimed {
            Some(claimed) => {
                dispatcher.dispatch_manual(claimed);
                RunNowStatus::Queued
            }
            None => RunNowStatus::Duplicate,
        };
        Ok(RunNowResult { status })
    }

    pub async fn list_runs(
        &self,
        automation_id: &str,
        scope: Option<&WorkspaceScope>,
    ) -> Result<Vec<AutomationRun>, AutomationError> {
        let key = scope_key(scope);
        let automation_id = automation_id.to_string();
        self.blocking(move |store| store.list_runs(&automation_id, key.as_deref()))
            .await
    }

    pub async fn delete_run(
        &self,
        run_id: &str,
        scope: Option<&WorkspaceScope>,
    ) -> Result<(), AutomationError> {
        let key = scope_key(scope);
        let run_id = run_id.to_string();
        self.blocking(move |store| store.delete_run(&run_id, key.as_deref()))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::super::store::test_support::*;
    use super::*;
    use crate::automation::types::{ModelSelection, MonthlyMode, ScheduleUnit};
    use chrono::Utc;
    use std::sync::Mutex;

    /// 2026-05-05T10:00:00Z，周二。
    const NOW: i64 = 1_777_975_200_000;
    const MINUTE: i64 = 60_000;

    fn existing(overrides: impl FnOnce(&mut Automation)) -> Automation {
        let mut automation = Automation {
            project_id: None,
            host_id: None,
            additional_directories: None,
            automation_id: "automation-1".into(),
            title: "t".into(),
            cron_expr: "0 9 * * *".into(),
            prompt: "p".into(),
            model_selection: None,
            mode: None,
            workspace_key: "/w".into(),
            workspace_path: "/w".into(),
            workspace_identity: None,
            target_task_id: None,
            location_kind: crate::automation::types::LocationKind::Local,
            recurring: true,
            max_runs: None,
            end_at: None,
            schedule_rule: None,
            schedule_edited_by_user: None,
            run_count: 0,
            enabled: true,
            lifecycle_status: LifecycleStatus::Active,
            next_run_at: Some(NOW + 60 * MINUTE),
            last_run_at: None,
            dispatch_status: crate::automation::types::DispatchStatus::Idle,
            dispatch_attempts: 0,
            retry_at: None,
            last_error: None,
            created_at: 1,
            updated_at: 1,
        };
        overrides(&mut automation);
        automation
    }

    fn update(
        automation: &Automation,
        count: i64,
        params: AutomationUpdateParams,
    ) -> Result<(AutomationUpdateParams, UpdateOptions), AutomationError> {
        plan_update(automation, count, params, NOW, &Utc)
    }

    fn rule(unit: ScheduleUnit, interval: i64) -> ScheduleRule {
        ScheduleRule {
            unit,
            interval,
            hour: 9,
            minute: 0,
            anchor_at: 5,
            weekdays: None,
            month_days: None,
            months: None,
            monthly_mode: None,
        }
    }

    #[test]
    fn create_computes_the_first_run_from_the_cron() {
        let (planned, options) = plan_create(params("t"), NOW, &Utc).unwrap();
        assert_eq!(planned.schedule_rule, None);
        // 2026-05-06 09:00 UTC
        assert_eq!(options.next_run_at, Some(1_778_058_000_000));
        assert_eq!(options.lifecycle_status, None);
    }

    #[test]
    fn create_rejects_bad_cron_with_the_original_text() {
        let error = plan_create(
            AutomationCreateParams {
                cron_expr: "nope".into(),
                ..params("t")
            },
            NOW,
            &Utc,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "非法的 cron 表达式：nope");
    }

    #[test]
    fn minute_steps_are_anchored_at_creation_not_the_wall_clock() {
        let (planned, options) = plan_create(
            AutomationCreateParams {
                cron_expr: "*/10 * * * *".into(),
                ..params("t")
            },
            NOW + 46 * MINUTE,
            &Utc,
        )
        .unwrap();
        let rule = planned.schedule_rule.unwrap();
        assert_eq!(rule.unit, ScheduleUnit::Minute);
        assert_eq!(rule.interval, 10);
        assert_eq!(rule.anchor_at, NOW + 46 * MINUTE);
        assert_eq!(options.next_run_at, Some(NOW + 56 * MINUTE));
    }

    #[test]
    fn relative_delay_comes_from_the_real_clock_and_runs_once() {
        let (planned, options) = plan_create(
            AutomationCreateParams {
                cron_expr: "* * * * *".into(),
                relative_delay_minutes: Some(8),
                recurring: false,
                ..params("t")
            },
            NOW,
            &Utc,
        )
        .unwrap();
        assert_eq!(planned.cron_expr, "8 10 5 5 *");
        assert_eq!(planned.relative_delay_minutes, None);
        assert!(!planned.recurring);
        assert_eq!(options.next_run_at, Some(NOW + 8 * MINUTE));
    }

    #[test]
    fn relative_delay_conflicts_are_refused() {
        let base = || AutomationCreateParams {
            relative_delay_minutes: Some(8),
            recurring: false,
            ..params("t")
        };
        let message = |params| plan_create(params, NOW, &Utc).unwrap_err().to_string();
        assert_eq!(
            message(AutomationCreateParams {
                relative_delay_minutes: Some(0),
                ..base()
            }),
            "非法的相对时间定时任务：delayMinutes 必须是 1-525600 的整数"
        );
        assert_eq!(
            message(AutomationCreateParams {
                relative_delay_minutes: Some(525_601),
                ..base()
            }),
            "非法的相对时间定时任务：delayMinutes 必须是 1-525600 的整数"
        );
        assert_eq!(
            message(AutomationCreateParams {
                recurring: true,
                ..base()
            }),
            "非法的相对时间定时任务：相对延迟任务必须设置 recurring=false"
        );
        assert_eq!(
            message(AutomationCreateParams {
                max_runs: Some(1),
                ..base()
            }),
            "非法的相对时间定时任务：相对延迟任务固定只运行一次，不能设置 maxRuns"
        );
        assert_eq!(
            message(AutomationCreateParams {
                schedule_rule: Some(rule(ScheduleUnit::Daily, 1)),
                ..base()
            }),
            "非法的相对时间定时任务：不能同时提交 delayMinutes 和 scheduleRule"
        );
    }

    #[test]
    fn interval_carrier_becomes_a_recurring_rule() {
        let (planned, options) = plan_create(
            AutomationCreateParams {
                interval_unit: Some(ScheduleUnit::Daily),
                interval: Some(40),
                recurring: true,
                ..params("t")
            },
            NOW,
            &Utc,
        )
        .unwrap();
        assert!(planned.recurring);
        assert_eq!(planned.interval_unit, None);
        assert_eq!(planned.interval, None);
        let rule = planned.schedule_rule.unwrap();
        assert_eq!((rule.unit, rule.interval), (ScheduleUnit::Daily, 40));
        assert_eq!((rule.hour, rule.minute), (9, 0));
        assert_eq!(rule.anchor_at, NOW);
        assert!(options.next_run_at.is_some());
    }

    #[test]
    fn carrier_conflicts_are_refused() {
        let base = || AutomationCreateParams {
            interval_unit: Some(ScheduleUnit::Hourly),
            interval: Some(2),
            ..params("t")
        };
        let message = |params| plan_create(params, NOW, &Utc).unwrap_err().to_string();
        assert_eq!(
            message(AutomationCreateParams {
                interval: None,
                ..base()
            }),
            "非法的自定义重复入参：intervalUnit 与 interval 必须同时提交或同时省略"
        );
        assert_eq!(
            message(AutomationCreateParams {
                interval: Some(201),
                ..base()
            }),
            "非法的自定义重复入参：interval 必须是 1-200 的整数"
        );
        assert_eq!(
            message(AutomationCreateParams {
                schedule_rule: Some(rule(ScheduleUnit::Daily, 1)),
                ..base()
            }),
            "非法的自定义重复入参：intervalUnit carrier 不能与直传 scheduleRule 同时提交"
        );
        assert_eq!(
            message(AutomationCreateParams {
                recurring: false,
                ..base()
            }),
            "非法的自定义重复入参：intervalUnit carrier 必须使用 recurring=true"
        );
        assert_eq!(
            message(AutomationCreateParams {
                max_runs: Some(2),
                ..base()
            }),
            "非法的自定义重复入参：intervalUnit carrier 不能与有限 maxRuns 同时提交"
        );
    }

    #[test]
    fn explicit_rules_are_validated_and_reanchored() {
        let bad = plan_create(
            AutomationCreateParams {
                schedule_rule: Some(rule(ScheduleUnit::Daily, 0)),
                ..params("t")
            },
            NOW,
            &Utc,
        )
        .unwrap_err();
        assert!(matches!(bad, AutomationError::InvalidScheduleRule(_)));

        let (planned, _) = plan_create(
            AutomationCreateParams {
                schedule_rule: Some(rule(ScheduleUnit::Daily, 2)),
                ..params("t")
            },
            NOW,
            &Utc,
        )
        .unwrap();
        assert_eq!(planned.schedule_rule.unwrap().anchor_at, NOW);
    }

    #[test]
    fn an_end_date_before_the_first_run_completes_on_arrival() {
        let (_, options) = plan_create(
            AutomationCreateParams {
                end_at: Some(NOW + 1),
                ..params("t")
            },
            NOW,
            &Utc,
        )
        .unwrap();
        assert_eq!(options.next_run_at, None);
        assert_eq!(options.lifecycle_status, Some(LifecycleStatus::Completed));
    }

    #[test]
    fn stale_absolute_one_shots_are_refused() {
        // 2026-05-05 09:50 UTC 刚过去十分钟，还在陈旧窗口内。
        let error = plan_create(
            AutomationCreateParams {
                cron_expr: "50 9 5 5 *".into(),
                recurring: false,
                ..params("t")
            },
            NOW,
            &Utc,
        )
        .unwrap_err();
        assert!(matches!(error, AutomationError::StaleOneShot(_)), "{error}");
    }

    #[test]
    fn clearing_max_runs_requires_recurring_in_the_same_update() {
        let automation = existing(|a| {
            a.recurring = false;
            a.max_runs = Some(3);
        });
        let error = update(
            &automation,
            0,
            AutomationUpdateParams {
                max_runs: Some(None),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "清空 maxRuns 时必须在同一次更新中设置 recurring=true"
        );
        let (planned, _) = update(
            &automation,
            0,
            AutomationUpdateParams {
                max_runs: Some(None),
                recurring: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(planned.max_runs, Some(None));
    }

    #[test]
    fn recurring_rows_cannot_take_a_numeric_limit() {
        let error = update(
            &existing(|_| {}),
            0,
            AutomationUpdateParams {
                max_runs: Some(Some(3)),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "无限循环任务不能设置有限次数 maxRuns");
    }

    #[test]
    fn switching_to_recurring_clears_an_old_limit() {
        let automation = existing(|a| {
            a.recurring = false;
            a.max_runs = Some(3);
        });
        let (planned, _) = update(
            &automation,
            1,
            AutomationUpdateParams {
                recurring: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(planned.max_runs, Some(None));

        // 历史脏数据：recurring + maxRuns 顺手修复。
        let dirty = existing(|a| a.max_runs = Some(3));
        let (planned, _) = update(
            &dirty,
            0,
            AutomationUpdateParams {
                title: Some("x".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(planned.max_runs, Some(None));
    }

    #[test]
    fn changing_the_cron_reschedules_and_clears_the_retry_state() {
        let (planned, options) = update(
            &existing(|_| {}),
            0,
            AutomationUpdateParams {
                cron_expr: Some("30 11 * * *".into()),
                ..Default::default()
            },
        )
        .unwrap();
        // 2026-05-05 11:30 UTC
        assert_eq!(options.next_run_at, Some(Some(NOW + 90 * MINUTE)));
        assert!(options.reset_retry);
        // 非分钟 cron 恢复日历语义：显式清空旧规则。
        assert_eq!(planned.schedule_rule, Some(None));
    }

    #[test]
    fn a_new_cron_replaces_the_old_rule_with_an_inferred_one() {
        let automation = existing(|a| a.schedule_rule = Some(rule(ScheduleUnit::Daily, 2)));
        let (planned, options) = update(
            &automation,
            0,
            AutomationUpdateParams {
                cron_expr: Some("*/7 * * * *".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let inferred = planned.schedule_rule.unwrap().unwrap();
        assert_eq!(
            (inferred.unit, inferred.interval),
            (ScheduleUnit::Minute, 7)
        );
        assert_eq!(inferred.anchor_at, NOW);
        assert_eq!(options.next_run_at, Some(Some(NOW + 7 * MINUTE)));
    }

    #[test]
    fn an_unchanged_cron_keeps_the_rule_and_the_schedule() {
        let automation = existing(|a| a.schedule_rule = Some(rule(ScheduleUnit::Daily, 2)));
        let (planned, options) = update(
            &automation,
            0,
            AutomationUpdateParams {
                cron_expr: Some(automation.cron_expr.clone()),
                title: Some("x".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(planned.schedule_rule, None);
        assert_eq!(options.next_run_at, None);
        assert!(!options.reset_retry);
    }

    #[test]
    fn saving_the_same_rule_keeps_its_anchor() {
        let old = rule(ScheduleUnit::Daily, 2);
        let automation = existing(|a| a.schedule_rule = Some(old.clone()));
        let (planned, options) = update(
            &automation,
            0,
            AutomationUpdateParams {
                schedule_rule: Some(Some(ScheduleRule {
                    anchor_at: 999,
                    ..old.clone()
                })),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            planned.schedule_rule.unwrap().unwrap().anchor_at,
            old.anchor_at
        );
        assert!(options.reset_retry);

        let (planned, _) = update(
            &automation,
            0,
            AutomationUpdateParams {
                schedule_rule: Some(Some(rule(ScheduleUnit::Daily, 3))),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(planned.schedule_rule.unwrap().unwrap().anchor_at, NOW);
    }

    #[test]
    fn a_null_rule_is_a_clear_not_a_no_op() {
        let automation = existing(|a| a.schedule_rule = Some(rule(ScheduleUnit::Daily, 2)));
        let (planned, options) = update(
            &automation,
            0,
            AutomationUpdateParams {
                schedule_rule: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(planned.schedule_rule, Some(None));
        // 回到普通 cron：下一个 09:00。
        assert_eq!(options.next_run_at, Some(Some(1_778_058_000_000)));

        // null 同样不能与 carrier 混用。
        let error = update(
            &automation,
            0,
            AutomationUpdateParams {
                schedule_rule: Some(None),
                interval_unit: Some(ScheduleUnit::Daily),
                interval: Some(2),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(error, AutomationError::InvalidIntervalCarrier(_)));
    }

    #[test]
    fn carrier_updates_force_recurring_and_reanchor() {
        let automation = existing(|a| {
            a.recurring = false;
            a.max_runs = Some(3);
        });
        let (planned, options) = update(
            &automation,
            1,
            AutomationUpdateParams {
                interval_unit: Some(ScheduleUnit::Monthly),
                interval: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(planned.recurring, Some(true));
        assert_eq!(planned.max_runs, Some(None));
        assert_eq!(planned.interval_unit, None);
        let rule = planned.schedule_rule.unwrap().unwrap();
        assert_eq!((rule.unit, rule.interval), (ScheduleUnit::Monthly, 2));
        assert_eq!(rule.monthly_mode, Some(MonthlyMode::Date));
        assert_eq!(rule.anchor_at, NOW);
        assert!(options.next_run_at.is_some());
    }

    #[test]
    fn an_end_date_before_the_next_run_completes_the_row() {
        let (_, options) = update(
            &existing(|_| {}),
            0,
            AutomationUpdateParams {
                end_at: Some(Some(NOW + 1)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(options.next_run_at, Some(None));
        assert_eq!(options.lifecycle_status, Some(LifecycleStatus::Completed));
    }

    #[test]
    fn extending_the_end_date_revives_a_finished_row() {
        let automation = existing(|a| {
            a.lifecycle_status = LifecycleStatus::Completed;
            a.enabled = false;
            a.next_run_at = None;
            a.end_at = Some(NOW - 1);
        });
        let (_, options) = update(
            &automation,
            0,
            AutomationUpdateParams {
                end_at: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(options.lifecycle_status, Some(LifecycleStatus::Active));
        assert_eq!(options.next_run_at, Some(Some(1_778_058_000_000)));
    }

    #[test]
    fn limits_count_scheduled_runs_only() {
        let automation = existing(|a| {
            a.recurring = false;
            a.max_runs = Some(5);
            a.run_count = 50;
        });
        let (_, options) = update(
            &automation,
            1,
            AutomationUpdateParams {
                max_runs: Some(Some(2)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(options.lifecycle_status, None, "manual run 不消耗 maxRuns");

        let (_, options) = update(
            &automation,
            2,
            AutomationUpdateParams {
                max_runs: Some(Some(2)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(options.lifecycle_status, Some(LifecycleStatus::Completed));
    }

    #[test]
    fn raising_the_limit_revives_a_completed_row_with_a_new_schedule() {
        let automation = existing(|a| {
            a.recurring = false;
            a.max_runs = Some(2);
            a.lifecycle_status = LifecycleStatus::Completed;
            a.enabled = false;
            a.next_run_at = None;
        });
        let (_, options) = update(
            &automation,
            2,
            AutomationUpdateParams {
                max_runs: Some(Some(3)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(options.lifecycle_status, Some(LifecycleStatus::Active));
        assert_eq!(options.next_run_at, Some(Some(1_778_058_000_000)));
    }

    #[tokio::test]
    async fn the_service_round_trips_through_the_store() {
        let (_dir, store, _clock) = temp_store(NOW);
        let service = AutomationService::new(store);
        let scope = WorkspaceScope::new("/w");
        let created = service.create(params("t")).await.unwrap();
        assert!(created.next_run_at.is_some());
        assert_eq!(service.list(Some(&scope)).await.unwrap().len(), 1);
        assert_eq!(
            service
                .get(&created.automation_id, Some(&scope))
                .await
                .unwrap()
                .as_ref(),
            Some(&created)
        );

        let updated = service
            .update(
                &created.automation_id,
                AutomationUpdateParams {
                    cron_expr: Some("*/5 * * * *".into()),
                    ..Default::default()
                },
                Some(&scope),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.schedule_rule.map(|rule| rule.interval), Some(5));

        assert!(service
            .pause(&created.automation_id, Some(&scope))
            .await
            .unwrap());
        service
            .set_enabled(&created.automation_id, true, Some(&scope))
            .await
            .unwrap();
        let resumed = service
            .get(&created.automation_id, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resumed.lifecycle_status, LifecycleStatus::Active);
        assert!(resumed.enabled);

        assert!(service
            .delete(&created.automation_id, Some(&scope))
            .await
            .unwrap());
        assert_eq!(
            service
                .update(
                    &created.automation_id,
                    AutomationUpdateParams::default(),
                    None
                )
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn the_create_limit_surfaces_through_the_service() {
        let (_dir, store, _clock) = temp_store(NOW);
        let service = AutomationService::new(store);
        for index in 0..20 {
            service.create(params(&format!("t{index}"))).await.unwrap();
        }
        let error = service.create(params("over")).await.unwrap_err();
        assert!(error.is_create_limit());
    }

    #[tokio::test]
    async fn projects_are_refused() {
        let (_dir, store, _clock) = temp_store(NOW);
        let service = AutomationService::new(store.clone());
        let project = AutomationCreateParams {
            project_id: Some("project".into()),
            ..params("t")
        };
        let bound = AutomationCreateParams {
            target_task_id: Some("session".into()),
            ..project.clone()
        };
        assert_eq!(
            service.create(bound).await.unwrap_err().to_string(),
            "project.bound-task"
        );
        assert_eq!(
            service
                .create(project.clone())
                .await
                .unwrap_err()
                .to_string(),
            "project.creation-unavailable"
        );
    }

    #[tokio::test]
    async fn restart_only_applies_to_failed_rows() {
        let (_dir, store, _clock) = temp_store(NOW);
        let service = AutomationService::new(store.clone());
        let id = service.create(params("t")).await.unwrap().automation_id;
        poke(
            &store,
            "UPDATE automations SET lifecycle_status = 'completed', enabled = 0, next_run_at = NULL",
        );
        service.restart(&id, None).await.unwrap();
        assert_eq!(
            service
                .get(&id, None)
                .await
                .unwrap()
                .unwrap()
                .lifecycle_status,
            LifecycleStatus::Completed
        );

        poke(&store, "UPDATE automations SET lifecycle_status = 'failed'");
        service.restart(&id, None).await.unwrap();
        let restarted = service.get(&id, None).await.unwrap().unwrap();
        assert_eq!(restarted.lifecycle_status, LifecycleStatus::Active);
        assert!(restarted.next_run_at.is_some());
    }

    #[derive(Default)]
    struct RecordingDispatcher(Mutex<Vec<ClaimedManualRun>>);

    impl ManualRunDispatcher for RecordingDispatcher {
        fn dispatch_manual(&self, claimed: ClaimedManualRun) {
            self.0.lock().unwrap().push(claimed);
        }
    }

    #[tokio::test]
    async fn run_now_without_a_dispatcher_fails_before_claiming() {
        let (_dir, store, _clock) = temp_store(NOW);
        let service = AutomationService::new(store.clone());
        let id = service.create(params("t")).await.unwrap().automation_id;
        let error = service.run_now(&id, None).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Automation immediate dispatcher is unavailable."
        );
        assert_eq!(column_i64(&store, &id, "running"), Some(0));
        assert!(service.list_runs(&id, None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_now_dispatches_once_and_reports_duplicates() {
        let (_dir, store, _clock) = temp_store(NOW);
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let service = AutomationService::new(store).with_dispatcher(dispatcher.clone());
        let id = service
            .create(AutomationCreateParams {
                model_selection: Some(ModelSelection::new("p", "m")),
                ..params("t")
            })
            .await
            .unwrap()
            .automation_id;
        let first = service.run_now(&id, None).await.unwrap();
        assert_eq!(first.status, RunNowStatus::Queued);
        let second = service.run_now(&id, None).await.unwrap();
        assert_eq!(second.status, RunNowStatus::Duplicate);
        let missing = service.run_now("automation-missing", None).await.unwrap();
        assert_eq!(missing.status, RunNowStatus::Duplicate);

        let dispatched = std::mem::take(&mut *dispatcher.0.lock().unwrap());
        assert_eq!(dispatched.len(), 1);
        assert_eq!(dispatched[0].automation.automation_id, id);
        let runs = service.list_runs(&id, None).await.unwrap();
        assert_eq!(runs, vec![dispatched[0].run.clone()]);

        assert_eq!(
            serde_json::to_value(first).unwrap(),
            serde_json::json!({"status": "queued"})
        );
    }

    #[tokio::test]
    async fn scope_with_an_empty_path_means_no_filter() {
        let (_dir, store, _clock) = temp_store(NOW);
        let service = AutomationService::new(store);
        service.create(params("t")).await.unwrap();
        let empty = WorkspaceScope::default();
        assert_eq!(service.list(Some(&empty)).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn runs_can_be_deleted_inside_their_workspace() {
        let (_dir, store, _clock) = temp_store(NOW);
        let dispatcher = Arc::new(RecordingDispatcher::default());
        let service = AutomationService::new(store).with_dispatcher(dispatcher.clone());
        let id = service.create(params("t")).await.unwrap().automation_id;
        service.run_now(&id, None).await.unwrap();
        let run_id = dispatcher.0.lock().unwrap()[0].run.run_id.clone();
        service
            .delete_run(&run_id, Some(&WorkspaceScope::new("/other")))
            .await
            .unwrap();
        assert_eq!(service.list_runs(&id, None).await.unwrap().len(), 1);
        service
            .delete_run(&run_id, Some(&WorkspaceScope::new("/w")))
            .await
            .unwrap();
        assert!(service.list_runs(&id, None).await.unwrap().is_empty());
    }
}
