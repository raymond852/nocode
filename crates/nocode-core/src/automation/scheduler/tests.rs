use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

use tempfile::TempDir;

use super::*;
use crate::automation::service::{AutomationService, RunNowStatus};
use crate::automation::store::test_support::{column_i64, params, poke, temp_store, TestClock};
use crate::automation::store::{CreateOptions, CLAIM_STALE_MS, DISPATCH_MAX_ATTEMPTS};
use crate::automation::types::{AutomationCreateParams, DispatchStatus, LifecycleStatus};

const NOW: i64 = 1_777_975_200_000;
const MINUTE: i64 = 60_000;

/// `start_turn` 的脚本步骤，按调用顺序消费；耗尽后一律接受。
enum Step {
    Accept,
    Fail(TurnStartError),
    Hang,
}

/// 记录请求、按脚本回应的假 Host。接受的 turn 由测试决定怎么结束。
#[derive(Default)]
struct ScriptedHost {
    script: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<TurnRequest>>,
    turns: Mutex<Vec<Option<oneshot::Sender<TurnEnd>>>>,
    resolved: Mutex<Option<Result<Option<ModelSelection>, TurnStartError>>>,
    resolve_calls: AtomicUsize,
    dropped_starts: Arc<AtomicUsize>,
}

/// 只在 future 被取消时计数。
struct DropCounter(Arc<AtomicUsize>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl ScriptedHost {
    fn scripted(steps: Vec<Step>) -> Arc<Self> {
        let host = Self::default();
        *lock(&host.script) = steps.into();
        Arc::new(host)
    }

    fn started(&self) -> usize {
        lock(&self.requests).len()
    }

    fn request(&self, index: usize) -> TurnRequest {
        lock(&self.requests)[index].clone()
    }

    fn finish(&self, index: usize, outcome: TurnOutcome, error: Option<&str>) {
        let sender = lock(&self.turns)[index].take().expect("turn already ended");
        let end = TurnEnd {
            outcome,
            error: error.map(str::to_string),
        };
        sender.send(end).expect("scheduler stopped waiting");
    }

    fn lose(&self, index: usize) {
        lock(&self.turns)[index].take();
    }
}

#[async_trait]
impl AutomationTurnHost for ScriptedHost {
    async fn start_turn(&self, request: TurnRequest) -> Result<StartedTurn, TurnStartError> {
        lock(&self.requests).push(request);
        let step = lock(&self.script).pop_front().unwrap_or(Step::Accept);
        match step {
            Step::Accept => {
                let (sender, ended) = oneshot::channel();
                let mut turns = lock(&self.turns);
                turns.push(Some(sender));
                Ok(StartedTurn {
                    session_id: format!("session-{}", turns.len()),
                    ended,
                })
            }
            Step::Fail(error) => {
                lock(&self.turns).push(None);
                Err(error)
            }
            Step::Hang => {
                lock(&self.turns).push(None);
                let _counter = DropCounter(self.dropped_starts.clone());
                std::future::pending().await
            }
        }
    }

    async fn resolve_model_selection(
        &self,
        _workspace_path: &str,
        selection: Option<ModelSelection>,
    ) -> Result<Option<ModelSelection>, TurnStartError> {
        self.resolve_calls.fetch_add(1, Ordering::SeqCst);
        match lock(&self.resolved).clone() {
            Some(result) => result,
            None => Ok(selection),
        }
    }
}

async fn eventually(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..2_500 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("timed out waiting for: {what}");
}

fn test_config() -> SchedulerConfig {
    SchedulerConfig {
        poll_interval: Duration::from_secs(3_600),
        dispatch_timeout: Duration::from_secs(30),
        heartbeat_interval: Duration::from_millis(5),
        shutdown_grace: Duration::from_millis(50),
    }
}

struct Fixture {
    _dir: TempDir,
    store: Arc<AutomationStore>,
    clock: TestClock,
    host: Arc<ScriptedHost>,
    scheduler: AutomationScheduler,
}

impl Fixture {
    fn new(host: Arc<ScriptedHost>) -> Self {
        Self::with_config(host, test_config())
    }

    fn with_config(host: Arc<ScriptedHost>, config: SchedulerConfig) -> Self {
        let (dir, store, clock) = temp_store(NOW);
        let scheduler = AutomationScheduler::new(store.clone(), host.clone(), config);
        Self {
            _dir: dir,
            store,
            clock,
            host,
            scheduler,
        }
    }

    /// 同一个库上换一个新调度器，模拟进程重启。
    fn restarted(&self, host: Arc<ScriptedHost>) -> AutomationScheduler {
        AutomationScheduler::new(self.store.clone(), host, test_config())
    }

    async fn tick(&self) {
        self.scheduler.inner.tick().await.unwrap();
    }

    fn create(&self, input: AutomationCreateParams, next_run_at: i64) -> String {
        self.store
            .create(
                &input,
                CreateOptions {
                    next_run_at: Some(next_run_at),
                    lifecycle_status: None,
                },
            )
            .unwrap()
            .automation_id
    }

    fn due(&self) -> String {
        self.create(params("t"), NOW - 1)
    }

    fn get(&self, id: &str) -> Automation {
        self.store.get(id, None).unwrap().unwrap()
    }

    fn run(&self, run_id: &str) -> crate::automation::types::AutomationRun {
        self.store.get_run(run_id).unwrap().unwrap()
    }

    fn service(&self) -> AutomationService {
        AutomationService::new(self.store.clone()).with_dispatcher(Arc::new(self.scheduler.clone()))
    }
}

fn schedule_run_id(id: &str, at: i64) -> String {
    format!("{id}:{at}")
}

#[tokio::test]
async fn a_due_automation_runs_once_from_claim_to_outcome() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.create(
        AutomationCreateParams {
            mode: Some("build".into()),
            model_selection: Some(ModelSelection::new("p", "m")),
            additional_directories: Some(vec!["/extra".into()]),
            ..params("t")
        },
        NOW - 1,
    );
    let run_id = schedule_run_id(&id, NOW - 1);

    fixture.tick().await;
    eventually("dispatch settled", || {
        fixture.get(&id).dispatch_status == DispatchStatus::Dispatched
    })
    .await;

    assert_eq!(
        fixture.host.request(0),
        TurnRequest {
            automation_id: id.clone(),
            run_id: run_id.clone(),
            trigger: RunTrigger::Schedule,
            prompt: "do it".into(),
            workspace_path: "/w".into(),
            workspace_identity: None,
            session_id: None,
            model_selection: Some(ModelSelection::new("p", "m")),
            mode: Some("build".into()),
            additional_directories: Some(vec!["/extra".into()]),
            project_id: None,
            host_id: None,
        }
    );
    let automation = fixture.get(&id);
    assert_eq!(automation.run_count, 1);
    assert_eq!(automation.last_run_at, Some(NOW));
    assert!(automation.next_run_at.is_some_and(|next| next > NOW));
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(0));

    let run = fixture.run(&run_id);
    assert_eq!(run.dispatch_status, RunDispatchStatus::Dispatched);
    assert_eq!(run.session_id.as_deref(), Some("session-1"));
    assert_eq!(run.outcome, Some(RunOutcome::Running));
    assert_eq!(run.attempts, 0);
    assert_eq!(run.scheduled_at, Some(NOW - 1));

    fixture.host.finish(0, TurnOutcome::Succeeded, None);
    eventually("outcome recorded", || {
        fixture.run(&run_id).outcome == Some(RunOutcome::Succeeded)
    })
    .await;

    fixture.tick().await;
    tokio::task::yield_now().await;
    assert_eq!(fixture.host.started(), 1);
}

#[tokio::test]
async fn bound_automations_go_back_to_their_session() {
    let fixture = Fixture::new(Arc::default());
    fixture.create(
        AutomationCreateParams {
            target_task_id: Some("session-bound".into()),
            ..params("t")
        },
        NOW - 1,
    );
    fixture.tick().await;
    eventually("started", || fixture.host.started() == 1).await;
    assert_eq!(
        fixture.host.request(0).session_id.as_deref(),
        Some("session-bound")
    );
}

#[tokio::test]
async fn a_turn_failure_is_a_run_outcome_not_a_dispatch_failure() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.due();
    let run_id = schedule_run_id(&id, NOW - 1);
    fixture.tick().await;
    eventually("dispatched", || {
        fixture.get(&id).dispatch_status == DispatchStatus::Dispatched
    })
    .await;
    fixture
        .host
        .finish(0, TurnOutcome::Failed, Some("model exploded"));
    eventually("outcome", || {
        fixture.run(&run_id).outcome == Some(RunOutcome::Failed)
    })
    .await;
    let run = fixture.run(&run_id);
    assert_eq!(run.dispatch_status, RunDispatchStatus::Dispatched);
    assert_eq!(run.error.as_deref(), Some("model exploded"));
    assert_eq!(fixture.get(&id).lifecycle_status, LifecycleStatus::Active);
}

#[tokio::test]
async fn a_lost_turn_counts_as_failed() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.due();
    let run_id = schedule_run_id(&id, NOW - 1);
    fixture.tick().await;
    eventually("dispatched", || {
        fixture.get(&id).dispatch_status == DispatchStatus::Dispatched
    })
    .await;
    fixture.host.lose(0);
    eventually("outcome", || {
        fixture.run(&run_id).outcome == Some(RunOutcome::Failed)
    })
    .await;
    assert_eq!(
        fixture.run(&run_id).error.as_deref(),
        Some("turn ended without reporting an outcome")
    );
}

#[tokio::test]
async fn one_shots_complete_after_their_dispatch() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.create(
        AutomationCreateParams {
            recurring: false,
            ..params("t")
        },
        NOW - 1,
    );
    fixture.tick().await;
    eventually("completed", || {
        fixture.get(&id).lifecycle_status == LifecycleStatus::Completed
    })
    .await;
    let automation = fixture.get(&id);
    assert!(!automation.enabled);
    assert_eq!(automation.next_run_at, None);
    fixture.tick().await;
    assert_eq!(fixture.host.started(), 1);
}

#[tokio::test]
async fn a_failed_start_backs_off_and_retries_the_same_run() {
    let host = ScriptedHost::scripted(vec![Step::Fail(TurnStartError::transient("no session"))]);
    let fixture = Fixture::new(host);
    let id = fixture.due();
    let run_id = schedule_run_id(&id, NOW - 1);

    fixture.tick().await;
    eventually("failure settled", || {
        fixture.get(&id).dispatch_status == DispatchStatus::FailedToDispatch
    })
    .await;
    let failed = fixture.run(&run_id);
    assert_eq!(failed.dispatch_status, RunDispatchStatus::FailedToDispatch);
    assert_eq!(failed.outcome, Some(RunOutcome::Failed));
    assert_eq!(failed.error.as_deref(), Some("no session"));
    let automation = fixture.get(&id);
    assert_eq!(automation.dispatch_attempts, 1);
    assert_eq!(automation.next_run_at, Some(NOW - 1), "runId 不变");
    assert_eq!(automation.last_error.as_deref(), Some("no session"));
    let retry_at = automation.retry_at.unwrap();
    assert_eq!(retry_at, NOW + 30_000);

    // 退避期内不重试。
    fixture.tick().await;
    tokio::task::yield_now().await;
    assert_eq!(fixture.host.started(), 1);

    fixture.clock.set(retry_at);
    fixture.tick().await;
    eventually("retry dispatched", || {
        fixture.get(&id).dispatch_status == DispatchStatus::Dispatched
    })
    .await;
    assert_eq!(fixture.host.started(), 2);
    assert_eq!(fixture.host.request(1).run_id, run_id);
    let retried = fixture.run(&run_id);
    assert_eq!(retried.attempts, 1);
    assert_eq!(retried.dispatch_status, RunDispatchStatus::Dispatched);
    assert_eq!(retried.outcome, Some(RunOutcome::Running));
    assert_eq!(retried.error, None);
    assert_eq!(fixture.get(&id).dispatch_attempts, 0);
}

#[tokio::test]
async fn exhausted_retries_give_up_the_round_for_recurring_rows() {
    let steps = (0..DISPATCH_MAX_ATTEMPTS)
        .map(|_| Step::Fail(TurnStartError::transient("down")))
        .collect();
    let fixture = Fixture::new(ScriptedHost::scripted(steps));
    let id = fixture.due();

    for attempt in 1..=DISPATCH_MAX_ATTEMPTS as usize {
        fixture.tick().await;
        eventually("attempt", || {
            fixture.host.started() == attempt
                && column_i64(&fixture.store, &id, "running") == Some(0)
        })
        .await;
        if let Some(retry_at) = fixture.get(&id).retry_at {
            fixture.clock.set(retry_at);
        }
    }
    let automation = fixture.get(&id);
    assert_eq!(automation.dispatch_status, DispatchStatus::Idle);
    assert_eq!(automation.dispatch_attempts, 0);
    assert_eq!(automation.retry_at, None);
    assert_eq!(automation.lifecycle_status, LifecycleStatus::Active);
    assert!(automation.next_run_at.is_some_and(|next| next > NOW));
    assert_eq!(automation.last_error.as_deref(), Some("down"));
}

#[tokio::test]
async fn a_permanent_failure_stops_the_automation() {
    let host = ScriptedHost::scripted(vec![Step::Fail(TurnStartError::permanent("gone"))]);
    let fixture = Fixture::new(host);
    let id = fixture.due();
    fixture.tick().await;
    eventually("failed", || {
        fixture.get(&id).lifecycle_status == LifecycleStatus::Failed
    })
    .await;
    assert!(!fixture.get(&id).enabled);
    assert_eq!(fixture.get(&id).last_error.as_deref(), Some("gone"));
}

#[tokio::test]
async fn a_start_that_never_returns_times_out_as_transient() {
    let host = ScriptedHost::scripted(vec![Step::Hang]);
    let config = SchedulerConfig {
        dispatch_timeout: Duration::from_millis(20),
        ..test_config()
    };
    let fixture = Fixture::with_config(host, config);
    let id = fixture.due();
    let run_id = schedule_run_id(&id, NOW - 1);
    fixture.tick().await;
    eventually("timed out", || {
        fixture.get(&id).dispatch_status == DispatchStatus::FailedToDispatch
    })
    .await;
    assert_eq!(fixture.host.dropped_starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        fixture.run(&run_id).error.as_deref(),
        Some("dispatch timed out")
    );
    assert_eq!(fixture.get(&id).dispatch_attempts, 1);
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(0));
}

#[tokio::test]
async fn a_slow_tick_does_not_block_on_running_turns() {
    let host = ScriptedHost::scripted(vec![Step::Hang]);
    let fixture = Fixture::new(host);
    fixture.due();
    fixture.create(params("other"), NOW - 1);
    tokio::time::timeout(Duration::from_secs(5), fixture.tick())
        .await
        .expect("tick must not wait for turns");
    eventually("both started", || fixture.host.started() == 2).await;
}

#[tokio::test]
async fn missed_windows_are_recorded_and_skipped() {
    let fixture = Fixture::new(Arc::default());
    let scheduled_at = NOW - 5 * MINUTE;
    let id = fixture.create(params("t"), scheduled_at);
    fixture.tick().await;
    let run = fixture.run(&schedule_run_id(&id, scheduled_at));
    assert_eq!(run.dispatch_status, RunDispatchStatus::Skipped);
    assert_eq!(
        run.error.as_deref(),
        Some("computer_asleep_or_app_not_running")
    );
    let automation = fixture.get(&id);
    assert_eq!(automation.run_count, 0);
    assert!(automation.next_run_at.is_some_and(|next| next > NOW));
    assert_eq!(automation.lifecycle_status, LifecycleStatus::Active);
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(0));
    assert_eq!(fixture.host.started(), 0);
}

#[tokio::test]
async fn a_late_run_inside_the_grace_window_still_runs() {
    let fixture = Fixture::new(Arc::default());
    fixture.create(params("t"), NOW - 5 * MINUTE + 1);
    fixture.tick().await;
    eventually("started", || fixture.host.started() == 1).await;
}

#[tokio::test]
async fn a_missed_one_shot_is_finished_not_rescheduled() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.create(
        AutomationCreateParams {
            recurring: false,
            ..params("t")
        },
        NOW - 10 * MINUTE,
    );
    fixture.tick().await;
    let automation = fixture.get(&id);
    assert_eq!(automation.lifecycle_status, LifecycleStatus::Completed);
    assert_eq!(automation.next_run_at, None);
    assert_eq!(fixture.host.started(), 0);
}

#[tokio::test]
async fn retries_are_not_treated_as_misfires() {
    let fixture = Fixture::new(Arc::default());
    let scheduled_at = NOW - 20 * MINUTE;
    let id = fixture.create(params("t"), scheduled_at);
    let claim = RunClaim {
        run_id: &schedule_run_id(&id, scheduled_at),
        automation_id: &id,
        workspace_key: "/w",
        scheduled_at: Some(scheduled_at),
        trigger: RunTrigger::Schedule,
    };
    fixture.store.upsert_run_claimed(claim, None).unwrap();
    fixture
        .store
        .mark_run_dispatch(
            claim.run_id,
            RunDispatchStatus::FailedToDispatch,
            None,
            Some("boom"),
        )
        .unwrap();
    poke(
        &fixture.store,
        &format!(
            "UPDATE automations SET dispatch_attempts = 3, retry_at = {}",
            NOW - 1
        ),
    );
    fixture.tick().await;
    eventually("retried", || fixture.host.started() == 1).await;
    assert_eq!(fixture.host.request(0).run_id, claim.run_id);
}

#[tokio::test]
async fn the_selection_is_resolved_once_and_fixed_on_the_run() {
    let host = ScriptedHost::scripted(vec![Step::Fail(TurnStartError::transient("no session"))]);
    *lock(&host.resolved) = Some(Ok(Some(ModelSelection::new("preferred", "m"))));
    let fixture = Fixture::new(host);
    let id = fixture.due();
    let run_id = schedule_run_id(&id, NOW - 1);
    fixture.tick().await;
    eventually("failed once", || {
        fixture.get(&id).dispatch_status == DispatchStatus::FailedToDispatch
    })
    .await;
    assert_eq!(
        fixture.run(&run_id).model_selection,
        Some(ModelSelection::new("preferred", "m"))
    );

    // Workspace 首选变了：重试仍用固定值，不再解析。
    *lock(&fixture.host.resolved) = Some(Ok(Some(ModelSelection::new("changed", "m"))));
    fixture.clock.set(fixture.get(&id).retry_at.unwrap());
    fixture.tick().await;
    eventually("retried", || fixture.host.started() == 2).await;
    assert_eq!(
        fixture.host.request(1).model_selection,
        Some(ModelSelection::new("preferred", "m"))
    );
    assert_eq!(fixture.host.resolve_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn following_the_workspace_passes_no_selection_by_default() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.due();
    fixture.tick().await;
    eventually("started", || fixture.host.started() == 1).await;
    assert_eq!(fixture.host.request(0).model_selection, None);
    eventually("settled", || {
        fixture.get(&id).dispatch_status == DispatchStatus::Dispatched
    })
    .await;
    assert_eq!(
        fixture.run(&schedule_run_id(&id, NOW - 1)).model_selection,
        None
    );
}

#[tokio::test]
async fn a_selection_failure_never_opens_a_turn() {
    let host = Arc::new(ScriptedHost::default());
    *lock(&host.resolved) = Some(Err(TurnStartError::transient(
        "Automation 无法从目标 Host 解析首选模型",
    )));
    let fixture = Fixture::new(host);
    let id = fixture.due();
    let run_id = schedule_run_id(&id, NOW - 1);
    fixture.tick().await;
    eventually("failed", || {
        fixture.get(&id).dispatch_status == DispatchStatus::FailedToDispatch
    })
    .await;
    assert_eq!(fixture.host.started(), 0);
    let run = fixture.run(&run_id);
    assert_eq!(run.dispatch_status, RunDispatchStatus::FailedToDispatch);
    assert_eq!(run.outcome, None);
    assert_eq!(
        run.error.as_deref(),
        Some("Automation 无法从目标 Host 解析首选模型")
    );
}

#[tokio::test]
async fn a_corrupt_selection_is_not_taken_for_the_default() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.due();
    poke(
        &fixture.store,
        "UPDATE automations SET model_selection = NULL",
    );
    fixture.tick().await;
    eventually("failed", || {
        fixture.get(&id).dispatch_status == DispatchStatus::FailedToDispatch
    })
    .await;
    assert_eq!(fixture.host.started(), 0);
    assert_eq!(
        fixture.get(&id).last_error.as_deref(),
        Some("Automation 模型选择不可用，请重新选择模型与思考档位")
    );
}

#[tokio::test]
async fn remote_workspaces_fail_instead_of_running_locally() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.create(
        AutomationCreateParams {
            workspace_identity: Some("remote:ssh:host:22:me:/w".into()),
            ..params("t")
        },
        NOW - 1,
    );
    fixture.tick().await;
    eventually("failed", || {
        fixture.get(&id).dispatch_status == DispatchStatus::FailedToDispatch
    })
    .await;
    assert_eq!(fixture.host.started(), 0);
    assert_eq!(
        fixture.get(&id).last_error.as_deref(),
        Some("Automation 目标 Remote Host 当前不可用")
    );
}

/// 进程死在开轮之前或之中：台账是 `claimed`，租约没人释放。
fn crash_after_claiming(fixture: &Fixture, id: &str, scheduled_at: i64) -> String {
    let run_id = schedule_run_id(id, scheduled_at);
    let now = fixture.clock.now();
    assert_eq!(fixture.store.claim_due(now).unwrap().len(), 1);
    fixture
        .store
        .upsert_run_claimed(
            RunClaim {
                run_id: &run_id,
                automation_id: id,
                workspace_key: "/w",
                scheduled_at: Some(scheduled_at),
                trigger: RunTrigger::Schedule,
            },
            None,
        )
        .unwrap();
    run_id
}

#[tokio::test]
async fn a_crash_on_the_first_attempt_is_not_rerun() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.due();
    let run_id = crash_after_claiming(&fixture, &id, NOW - 1);

    // 持有者还没过期：谁也拿不到这行。
    fixture.tick().await;
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(1));

    fixture.clock.advance(CLAIM_STALE_MS);
    fixture.tick().await;
    assert_eq!(fixture.host.started(), 0);
    assert_eq!(
        fixture.run(&run_id).dispatch_status,
        RunDispatchStatus::Skipped
    );
    let automation = fixture.get(&id);
    assert_eq!(automation.run_count, 0);
    assert!(automation.next_run_at.is_some_and(|next| next > NOW));
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(0));
}

#[tokio::test]
async fn a_crash_during_a_retry_is_not_rerun() {
    // 原版的洞：重试不看 misfire，崩溃的重试会在租约过期后再跑一遍。
    let fixture = Fixture::new(Arc::default());
    let id = fixture.due();
    let run_id = crash_after_claiming(&fixture, &id, NOW - 1);
    fixture
        .store
        .mark_run_dispatch(
            &run_id,
            RunDispatchStatus::FailedToDispatch,
            None,
            Some("first attempt failed"),
        )
        .unwrap();
    poke(
        &fixture.store,
        &format!(
            "UPDATE automations SET running = 0, claimed_at = NULL, dispatch_attempts = 1,
             retry_at = {NOW}"
        ),
    );
    // 第二次尝试：认领、落台账，然后进程死了。
    crash_after_claiming(&fixture, &id, NOW - 1);

    fixture.clock.advance(CLAIM_STALE_MS);
    poke(
        &fixture.store,
        &format!("UPDATE automations SET retry_at = {}", fixture.clock.now()),
    );
    fixture.tick().await;
    assert_eq!(fixture.host.started(), 0);
    let run = fixture.run(&run_id);
    assert_eq!(run.dispatch_status, RunDispatchStatus::Skipped);
    assert_eq!(run.error.as_deref(), Some("previous_attempt_interrupted"));
    let automation = fixture.get(&id);
    assert_eq!(automation.retry_at, None);
    assert_eq!(automation.dispatch_attempts, 0);
    assert!(automation.next_run_at.is_some_and(|next| next > NOW));
}

#[tokio::test]
async fn an_interrupted_one_shot_is_finished_not_rerun() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.create(
        AutomationCreateParams {
            recurring: false,
            ..params("t")
        },
        NOW - 1,
    );
    crash_after_claiming(&fixture, &id, NOW - 1);
    fixture.clock.advance(CLAIM_STALE_MS);
    fixture.tick().await;
    assert_eq!(fixture.host.started(), 0);
    assert_eq!(
        fixture.get(&id).lifecycle_status,
        LifecycleStatus::Completed
    );
}

#[tokio::test]
async fn a_crash_between_settlement_writes_is_completed_not_rerun() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.due();
    let run_id = crash_after_claiming(&fixture, &id, NOW - 1);
    // run 已写 dispatched，automation 还没结算，进程死了。
    fixture
        .store
        .mark_run_dispatch(
            &run_id,
            RunDispatchStatus::Dispatched,
            Some("session"),
            None,
        )
        .unwrap();

    fixture.clock.advance(CLAIM_STALE_MS);
    fixture.tick().await;
    assert_eq!(fixture.host.started(), 0);
    let run = fixture.run(&run_id);
    assert_eq!(run.dispatch_status, RunDispatchStatus::Dispatched);
    assert_eq!(run.session_id.as_deref(), Some("session"));
    let automation = fixture.get(&id);
    assert_eq!(automation.run_count, 1);
    assert_eq!(automation.dispatch_status, DispatchStatus::Dispatched);
    assert!(automation
        .next_run_at
        .is_some_and(|next| next > fixture.clock.now()));
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(0));
}

#[tokio::test]
async fn a_crashed_manual_run_is_failed_not_rerun() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.create(params("t"), NOW + 60 * MINUTE);
    let claimed = fixture.store.run_now(&id, NOW, None).unwrap().unwrap();

    // 还在租约内：不动。
    fixture.tick().await;
    assert_eq!(fixture.host.started(), 0);
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(1));

    fixture.clock.advance(CLAIM_STALE_MS);
    fixture.tick().await;
    assert_eq!(fixture.host.started(), 0);
    let run = fixture.run(&claimed.run.run_id);
    assert_eq!(run.dispatch_status, RunDispatchStatus::FailedToDispatch);
    assert_eq!(run.error.as_deref(), Some("previous_attempt_interrupted"));
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(0));
    assert_eq!(fixture.get(&id).run_count, 0);
}

#[tokio::test]
async fn a_manual_row_queued_by_the_original_runs_once() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.create(params("t"), NOW + 60 * MINUTE);
    poke(
        &fixture.store,
        &format!(
            "INSERT INTO automation_runs (run_id, automation_id, workspace_key, scheduled_at,
               trigger, dispatch_status, attempts, created_at, updated_at)
             VALUES ('{id}:manual:queued', '{id}', '/w', {NOW}, 'manual', 'claimed', 0, 1, 1)"
        ),
    );
    fixture.tick().await;
    eventually("started", || fixture.host.started() == 1).await;
    assert_eq!(fixture.host.request(0).trigger, RunTrigger::Manual);
    fixture.tick().await;
    assert_eq!(fixture.host.started(), 1);
}

#[tokio::test]
async fn run_now_holds_the_lock_until_the_turn_ends() {
    let fixture = Fixture::new(Arc::default());
    let service = fixture.service();
    let next_run_at = NOW + 60 * MINUTE;
    let id = fixture.create(params("t"), next_run_at);

    let result = service.run_now(&id, None).await.unwrap();
    assert_eq!(result.status, RunNowStatus::Queued);
    eventually("settled", || fixture.get(&id).run_count == 1).await;
    let request = fixture.host.request(0);
    assert_eq!(request.trigger, RunTrigger::Manual);
    assert!(request.run_id.starts_with(&format!("{id}:manual:")));

    let run = fixture.run(&request.run_id);
    assert_eq!(run.dispatch_status, RunDispatchStatus::Dispatched);
    assert_eq!(run.outcome, Some(RunOutcome::Running));
    let automation = fixture.get(&id);
    assert_eq!(automation.next_run_at, Some(next_run_at));
    assert_eq!(
        fixture.store.scheduled_run_count(&id, None).unwrap(),
        Some(0)
    );

    // turn 结束前锁一直在：连点拿不到，定时触发也拿不到。
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(1));
    assert_eq!(
        service.run_now(&id, None).await.unwrap().status,
        RunNowStatus::Duplicate
    );
    fixture.clock.set(next_run_at);
    fixture.tick().await;
    assert_eq!(fixture.host.started(), 1);

    fixture.host.finish(0, TurnOutcome::Succeeded, None);
    eventually("released", || {
        column_i64(&fixture.store, &id, "running") == Some(0)
    })
    .await;
    assert_eq!(
        fixture.run(&request.run_id).outcome,
        Some(RunOutcome::Succeeded)
    );
    assert_eq!(
        service.run_now(&id, None).await.unwrap().status,
        RunNowStatus::Queued
    );
}

#[tokio::test]
async fn a_long_manual_turn_keeps_its_lease_alive() {
    let fixture = Fixture::new(Arc::default());
    let service = fixture.service();
    let id = fixture.create(params("t"), NOW + 60 * MINUTE);
    service.run_now(&id, None).await.unwrap();
    eventually("settled", || fixture.get(&id).run_count == 1).await;

    fixture.clock.advance(CLAIM_STALE_MS - 1);
    let renewed = fixture.clock.now();
    eventually("heartbeat", || {
        column_i64(&fixture.store, &id, "claimed_at") == Some(renewed)
    })
    .await;

    fixture.clock.advance(CLAIM_STALE_MS - 1);
    fixture.tick().await;
    assert_eq!(fixture.host.started(), 1, "续租中的任务不会被重领");
}

#[tokio::test]
async fn a_failed_manual_start_releases_the_lock() {
    let host = ScriptedHost::scripted(vec![Step::Fail(TurnStartError::transient("no session"))]);
    let fixture = Fixture::new(host);
    let service = fixture.service();
    let id = fixture.create(params("t"), NOW + 60 * MINUTE);
    service.run_now(&id, None).await.unwrap();
    eventually("released", || {
        column_i64(&fixture.store, &id, "running") == Some(0)
    })
    .await;
    let run = fixture.store.list_runs(&id, None).unwrap().remove(0);
    assert_eq!(run.dispatch_status, RunDispatchStatus::FailedToDispatch);
    assert_eq!(run.outcome, Some(RunOutcome::Failed));
    assert_eq!(run.error.as_deref(), Some("no session"));
    let automation = fixture.get(&id);
    assert_eq!(automation.run_count, 0);
    assert_eq!(automation.dispatch_attempts, 0, "manual 不进调度退避");
    assert_eq!(automation.retry_at, None);
    assert_eq!(automation.next_run_at, Some(NOW + 60 * MINUTE));
}

#[tokio::test]
async fn a_pause_during_dispatch_survives_settlement() {
    let host = ScriptedHost::scripted(vec![Step::Hang]);
    let fixture = Fixture::new(host);
    let id = fixture.due();
    fixture.tick().await;
    eventually("starting", || fixture.host.started() == 1).await;
    assert!(fixture.store.pause(&id, None).unwrap());
    // 开轮失败结算不复活暂停的任务。
    fixture.scheduler.inner.hard_stop.cancel();
    eventually("settled", || {
        column_i64(&fixture.store, &id, "running") == Some(0)
    })
    .await;
    let automation = fixture.get(&id);
    assert_eq!(automation.lifecycle_status, LifecycleStatus::Paused);
    assert!(!automation.enabled);
}

#[tokio::test]
async fn deleting_during_a_turn_does_not_resurrect_the_row() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.due();
    let run_id = schedule_run_id(&id, NOW - 1);
    fixture.tick().await;
    eventually("dispatched", || {
        fixture.get(&id).dispatch_status == DispatchStatus::Dispatched
    })
    .await;
    assert!(fixture.store.delete(&id, None).unwrap());
    fixture.host.finish(0, TurnOutcome::Succeeded, None);
    eventually("outcome", || {
        fixture.run(&run_id).outcome == Some(RunOutcome::Succeeded)
    })
    .await;
    assert_eq!(fixture.store.get(&id, None).unwrap(), None);
}

#[tokio::test]
async fn an_uncomputable_schedule_runs_once_and_stops() {
    // 原版在这里抛错，automation 卡在 running 上，租约过期后再跑一遍。
    let fixture = Fixture::new(Arc::default());
    let id = fixture.due();
    poke(
        &fixture.store,
        "UPDATE automations SET cron_expr = 'nonsense'",
    );
    fixture.tick().await;
    eventually("settled", || {
        fixture.get(&id).dispatch_status == DispatchStatus::Dispatched
    })
    .await;
    assert_eq!(fixture.get(&id).next_run_at, None);
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(0));
    fixture.clock.advance(CLAIM_STALE_MS);
    fixture.tick().await;
    assert_eq!(fixture.host.started(), 1);
}

#[tokio::test]
async fn two_schedulers_on_one_database_run_a_slot_once() {
    let fixture = Fixture::new(Arc::default());
    fixture.due();
    let other_host: Arc<ScriptedHost> = Arc::default();
    let other = fixture.restarted(other_host.clone());
    let (first, second) = tokio::join!(fixture.scheduler.inner.tick(), other.inner.tick());
    first.unwrap();
    second.unwrap();
    eventually("started", || {
        fixture.host.started() + other_host.started() >= 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fixture.host.started() + other_host.started(), 1);
}

#[tokio::test]
async fn shutdown_stops_waiting_and_releases_manual_claims() {
    let fixture = Fixture::new(Arc::default());
    let service = fixture.service();
    let manual = fixture.create(params("manual"), NOW + 60 * MINUTE);
    let scheduled = fixture.due();
    let scheduled_run = schedule_run_id(&scheduled, NOW - 1);
    service.run_now(&manual, None).await.unwrap();
    fixture.tick().await;
    eventually("both settled", || {
        fixture.get(&manual).run_count == 1 && fixture.get(&scheduled).run_count == 1
    })
    .await;

    tokio::time::timeout(Duration::from_secs(5), fixture.scheduler.shutdown())
        .await
        .expect("shutdown must not wait for turns");

    assert_eq!(column_i64(&fixture.store, &manual, "running"), Some(0));
    let manual_run = fixture.store.list_runs(&manual, None).unwrap().remove(0);
    assert_eq!(manual_run.outcome, Some(RunOutcome::Stopped));
    assert_eq!(
        fixture.run(&scheduled_run).outcome,
        Some(RunOutcome::Stopped)
    );
}

#[tokio::test]
async fn shutdown_cancels_a_stuck_start_so_the_next_process_can_retry() {
    let host = ScriptedHost::scripted(vec![Step::Hang]);
    let fixture = Fixture::new(host);
    let id = fixture.due();
    let run_id = schedule_run_id(&id, NOW - 1);
    fixture.tick().await;
    eventually("starting", || fixture.host.started() == 1).await;

    tokio::time::timeout(Duration::from_secs(5), fixture.scheduler.shutdown())
        .await
        .expect("shutdown must finish");
    assert_eq!(fixture.host.dropped_starts.load(Ordering::SeqCst), 1);

    let run = fixture.run(&run_id);
    assert_eq!(run.dispatch_status, RunDispatchStatus::FailedToDispatch);
    assert_eq!(run.error.as_deref(), Some("scheduler shutdown"));
    let automation = fixture.get(&id);
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(0));
    assert_eq!(automation.next_run_at, Some(NOW - 1), "不推进计划");
    assert_eq!(automation.dispatch_status, DispatchStatus::Idle);
    assert_eq!(automation.dispatch_attempts, 0, "关机不算派发失败");

    // 上一次明确没开出来，下次启动重试是合法的；一共开成一轮。
    let next_host: Arc<ScriptedHost> = Arc::default();
    let next = fixture.restarted(next_host.clone());
    next.inner.tick().await.unwrap();
    eventually("restarted run", || next_host.started() == 1).await;
    assert_eq!(next_host.request(0).run_id, run_id);
    eventually("settled", || fixture.get(&id).run_count == 1).await;
    next.shutdown().await;
}

#[tokio::test]
async fn shutdown_lets_a_quick_start_finish_inside_the_grace_period() {
    struct SlowHost;

    #[async_trait]
    impl AutomationTurnHost for SlowHost {
        async fn start_turn(&self, _: TurnRequest) -> Result<StartedTurn, TurnStartError> {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let (sender, ended) = oneshot::channel();
            // 宿主进程收尾时还没回报，由调度器按 stopped 收口。
            std::mem::forget(sender);
            Ok(StartedTurn {
                session_id: "session".into(),
                ended,
            })
        }
    }

    let (_dir, store, _clock) = temp_store(NOW);
    let config = SchedulerConfig {
        shutdown_grace: Duration::from_secs(5),
        ..test_config()
    };
    let scheduler = AutomationScheduler::new(store.clone(), Arc::new(SlowHost), config);
    let id = store
        .create(
            &params("t"),
            CreateOptions {
                next_run_at: Some(NOW - 1),
                lifecycle_status: None,
            },
        )
        .unwrap()
        .automation_id;
    scheduler.inner.tick().await.unwrap();
    scheduler.shutdown().await;
    let run = store
        .get_run(&schedule_run_id(&id, NOW - 1))
        .unwrap()
        .unwrap();
    assert_eq!(run.dispatch_status, RunDispatchStatus::Dispatched);
    assert_eq!(run.outcome, Some(RunOutcome::Stopped));
    assert_eq!(store.get(&id, None).unwrap().unwrap().run_count, 1);
}

#[tokio::test]
async fn claims_made_while_shutting_down_are_given_back() {
    let fixture = Fixture::new(Arc::default());
    let id = fixture.due();
    fixture.scheduler.shutdown().await;
    fixture.tick().await;
    assert_eq!(fixture.host.started(), 0);
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(0));
    assert_eq!(fixture.get(&id).next_run_at, Some(NOW - 1));
}

#[tokio::test]
async fn manual_runs_after_shutdown_fail_and_release_the_lock() {
    let fixture = Fixture::new(Arc::default());
    let service = fixture.service();
    let id = fixture.create(params("t"), NOW + 60 * MINUTE);
    fixture.scheduler.shutdown().await;
    assert_eq!(
        service.run_now(&id, None).await.unwrap().status,
        RunNowStatus::Queued
    );
    assert_eq!(column_i64(&fixture.store, &id, "running"), Some(0));
    let run = fixture.store.list_runs(&id, None).unwrap().remove(0);
    assert_eq!(run.dispatch_status, RunDispatchStatus::FailedToDispatch);
    assert_eq!(run.error.as_deref(), Some("scheduler shutdown"));
    assert_eq!(fixture.host.started(), 0);
}

#[tokio::test]
async fn the_loop_polls_by_itself_and_shuts_down_cleanly() {
    let (_dir, store, _clock) = temp_store(NOW);
    let host: Arc<ScriptedHost> = Arc::default();
    let id = store
        .create(
            &params("t"),
            CreateOptions {
                next_run_at: Some(NOW - 1),
                lifecycle_status: None,
            },
        )
        .unwrap()
        .automation_id;
    let config = SchedulerConfig {
        poll_interval: Duration::from_millis(5),
        ..test_config()
    };
    let scheduler = AutomationScheduler::spawn(store.clone(), host.clone(), config);
    eventually("started", || host.started() == 1).await;
    tokio::time::timeout(Duration::from_secs(5), scheduler.shutdown())
        .await
        .expect("shutdown must finish");
    // 重复调用没有副作用。
    scheduler.shutdown().await;
    assert_eq!(store.get(&id, None).unwrap().unwrap().run_count, 1);
}

#[tokio::test]
async fn wake_skips_the_rest_of_the_poll_interval() {
    let (_dir, store, clock) = temp_store(NOW);
    let host: Arc<ScriptedHost> = Arc::default();
    let scheduler = AutomationScheduler::spawn(store.clone(), host.clone(), test_config());
    // 等第一次 tick 过去，后面只有 wake 能触发。
    tokio::time::sleep(Duration::from_millis(20)).await;
    store
        .create(
            &params("t"),
            CreateOptions {
                next_run_at: Some(clock.now() - 1),
                lifecycle_status: None,
            },
        )
        .unwrap();
    assert_eq!(host.started(), 0);
    scheduler.wake();
    eventually("started", || host.started() == 1).await;
    scheduler.shutdown().await;
}

#[tokio::test]
async fn a_finished_turn_wakes_the_scheduler_for_waiting_manual_runs() {
    let (_dir, store, _clock) = temp_store(NOW);
    let host: Arc<ScriptedHost> = Arc::default();
    let scheduler = AutomationScheduler::spawn(store.clone(), host.clone(), test_config());
    let service =
        AutomationService::new(store.clone()).with_dispatcher(Arc::new(scheduler.clone()));
    let id = store
        .create(
            &params("t"),
            CreateOptions {
                next_run_at: Some(NOW + 60 * MINUTE),
                lifecycle_status: None,
            },
        )
        .unwrap()
        .automation_id;
    service.run_now(&id, None).await.unwrap();
    eventually("first running", || host.started() == 1).await;
    // 原版排在队列里的 manual 行，要等第一轮释放锁。
    poke(
        &store,
        &format!(
            "INSERT INTO automation_runs (run_id, automation_id, workspace_key, trigger,
               dispatch_status, attempts, created_at, updated_at)
             VALUES ('{id}:manual:queued', '{id}', '/w', 'manual', 'claimed', 0, 1, 1)"
        ),
    );
    eventually("first accepted", || {
        store.get(&id, None).unwrap().unwrap().run_count == 1
    })
    .await;
    host.finish(0, TurnOutcome::Succeeded, None);
    // 轮询间隔是一小时：能跑到第二轮只可能是结算后的唤醒。
    eventually("second started", || host.started() == 2).await;
    scheduler.shutdown().await;
}
