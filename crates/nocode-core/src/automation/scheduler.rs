//! 桌面进程内的定时任务调度器，对应 `scheduler/index.ts`、`manualClaimRelease.ts` 和 Host 侧的
//! `cronRunLifecycle.ts`。
//!
//! 原版分在两个进程：scheduler 认领并结算，Host 开轮并回写终态。这里合成一个 tokio 任务，通过
//! [`AutomationTurnHost`] 开轮，不依赖 `nocode-server`。
//!
//! 同一个计划点最多运行一次。租约只保证同一时刻没有两个持有者；崩溃之后重新认领到的是同一个
//! runId，这时要看台账：run 在开轮之前就落成 `claimed`，所以再次认领时看到 `claimed` 就说明上一次
//! 没有结算，那一轮可能已经开过，只能跳过，不能重跑。原版只靠「租约超时大于 misfire 宽限」挡住
//! 首轮崩溃，重试中崩溃和 manual run 崩溃都会重跑，这里补上了。

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Local;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::schedule::{is_one_shot_automation, next_run_for_automation};
use super::service::ManualRunDispatcher;
use super::store::{
    AutomationStore, ClaimedManualRun, DispatchFailure, DispatchFailureKind, RunClaim, SkipRun,
};
use super::types::{
    resolve_workspace_key, Automation, AutomationError, ModelSelection, RunDispatchStatus,
    RunOutcome, RunTrigger,
};

/// 轮询间隔：cron 最小粒度是分钟，20s 轮询足以按时命中且开销低。
const POLL_INTERVAL: Duration = Duration::from_secs(20);
/// misfire 宽限：next_run_at 早于 now 超过该值，视为关机/休眠/退出期间错过的窗口，记 skipped 不补跑。
const MISFIRE_GRACE_MS: i64 = 5 * 60_000;
const MANUAL_CLAIM_HEARTBEAT: Duration = Duration::from_secs(60);
/// 开轮超时，必须小于认领租约：超时按 transient 失败结算，不等租约过期后被当成崩溃跳过。
const DISPATCH_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(1_500);

const MISSED_WINDOW_REASON: &str = "computer_asleep_or_app_not_running";
/// 上一次尝试没有结算，运行与否未知。
const INTERRUPTED_REASON: &str = "previous_attempt_interrupted";
const DISPATCH_FAILED_MESSAGE: &str = "dispatch failed";
const DISPATCH_TIMEOUT_MESSAGE: &str = "dispatch timed out";
const SHUTDOWN_MESSAGE: &str = "scheduler shutdown";
const TURN_LOST_MESSAGE: &str = "turn ended without reporting an outcome";
const REMOTE_HOST_UNAVAILABLE: &str = "Automation 目标 Remote Host 当前不可用";
/// 远程 workspace identity 的前缀（`remote:ssh:...` 等）。
const REMOTE_IDENTITY_PREFIX: &str = "remote:";

/// 调度器要开的一轮。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRequest {
    /// 必须带进这一轮的 `UserInput`：它是工具判定「执行轮」的唯一身份。
    pub automation_id: String,
    /// 与 prompt 的 traceId 同一身份，一个 run 只开一次。
    pub run_id: String,
    pub trigger: RunTrigger,
    pub prompt: String,
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    /// 绑定的会话；`None` 时新建一个。
    pub session_id: Option<String>,
    /// 这一轮固定使用的模型；`None` 跟随 Workspace 首选。
    pub model_selection: Option<ModelSelection>,
    pub mode: Option<String>,
    pub additional_directories: Option<Vec<String>>,
    pub project_id: Option<String>,
    pub host_id: Option<String>,
}

/// `start_turn` 被接受（已开始或已排队）的结果。
#[derive(Debug)]
pub struct StartedTurn {
    pub session_id: String,
    /// 这一轮真实结束时发送。sender 被 drop 视为失败。
    pub ended: oneshot::Receiver<TurnEnd>,
}

/// 一轮的终态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutcome {
    Succeeded,
    Failed,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnEnd {
    pub outcome: TurnOutcome,
    pub error: Option<String>,
}

/// 开轮失败。没有开出这一轮才能返回它，transient 会用同一个 runId 重试。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnStartError {
    pub message: String,
    pub kind: DispatchFailureKind,
}

impl TurnStartError {
    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: DispatchFailureKind::Transient,
        }
    }

    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: DispatchFailureKind::Permanent,
        }
    }
}

impl From<AutomationError> for TurnStartError {
    fn from(error: AutomationError) -> Self {
        Self::transient(error.to_string())
    }
}

/// 调度器开轮的接缝：在 workspace W、会话 S 用这段 prompt 开一轮，并告诉我它怎么结束的。
#[async_trait]
pub trait AutomationTurnHost: Send + Sync {
    /// 开一轮。返回 `Ok` 表示这一轮已被接受。
    ///
    /// 必须 cancel-safe：调度器超时或关机时会 drop 这个 future，此时这一轮不能开出来，否则同一个
    /// runId 的重试会跑第二遍。
    async fn start_turn(&self, request: TurnRequest) -> Result<StartedTurn, TurnStartError>;

    /// 在首次派发前解析模型：校验 `selection`，或把 `None`（跟随 Workspace）解析成具体选择。
    /// 返回 `Some` 时固定到 run 台账，同一 run 的重试不再解析。默认原样透传。
    async fn resolve_model_selection(
        &self,
        _workspace_path: &str,
        selection: Option<ModelSelection>,
    ) -> Result<Option<ModelSelection>, TurnStartError> {
        Ok(selection)
    }
}

/// 调度器参数，默认值与原版一致。
#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    pub poll_interval: Duration,
    pub dispatch_timeout: Duration,
    pub heartbeat_interval: Duration,
    pub shutdown_grace: Duration,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            poll_interval: POLL_INTERVAL,
            dispatch_timeout: DISPATCH_TIMEOUT,
            heartbeat_interval: MANUAL_CLAIM_HEARTBEAT,
            shutdown_grace: SHUTDOWN_GRACE,
        }
    }
}

/// 一次派发的上下文。
struct Job {
    automation: Automation,
    workspace_key: String,
    run_id: String,
    trigger: RunTrigger,
    scheduled_at: Option<i64>,
    /// 已固定 run 是执行事实；重试不能重新解释。
    fixed_selection: Option<ModelSelection>,
}

impl Job {
    fn id(&self) -> &str {
        &self.automation.automation_id
    }

    fn claim(&self) -> RunClaim<'_> {
        RunClaim {
            run_id: &self.run_id,
            automation_id: self.id(),
            workspace_key: &self.workspace_key,
            scheduled_at: self.scheduled_at,
            trigger: self.trigger,
        }
    }

    fn manual(claimed: ClaimedManualRun) -> Self {
        let ClaimedManualRun { automation, run } = claimed;
        Self {
            workspace_key: resolve_workspace_key(
                &automation.workspace_path,
                automation.workspace_identity.as_deref(),
            ),
            automation,
            run_id: run.run_id,
            trigger: RunTrigger::Manual,
            scheduled_at: run.scheduled_at,
            fixed_selection: run.model_selection,
        }
    }

    /// 派发没有开出这一轮就结束：记失败并释放认领，不推进计划，下次启动可以合法重试。
    fn settle_interrupted(
        &self,
        store: &AutomationStore,
        reason: &str,
    ) -> Result<(), AutomationError> {
        let marked = store.mark_run_dispatch(
            &self.run_id,
            RunDispatchStatus::FailedToDispatch,
            None,
            Some(reason),
        );
        let released = match self.trigger {
            RunTrigger::Schedule => store.release_claim(self.id()),
            RunTrigger::Manual => store.release_manual_claim(self.id(), &self.workspace_key),
        };
        marked.and(released)
    }
}

struct Inner {
    store: Arc<AutomationStore>,
    host: Arc<dyn AutomationTurnHost>,
    config: SchedulerConfig,
    runtime: tokio::runtime::Handle,
    wake: Notify,
    /// 停止轮询和等待 turn 终态。
    shutdown: CancellationToken,
    /// 宽限期后取消仍卡在开轮阶段的派发。
    hard_stop: CancellationToken,
    /// 每个派发任务持有一个克隆；全部 drop 后 `drained` 收到 `None`。关机时取走，不再接新派发。
    active: Mutex<Option<mpsc::Sender<()>>>,
    drained: tokio::sync::Mutex<mpsc::Receiver<()>>,
    poller: Mutex<Option<JoinHandle<()>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl Inner {
    async fn db<T, F>(&self, work: F) -> Result<T, AutomationError>
    where
        T: Send + 'static,
        F: FnOnce(&AutomationStore) -> Result<T, AutomationError> + Send + 'static,
    {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || work(&store))
            .await
            .map_err(|error| AutomationError::Join(error.to_string()))?
    }

    /// 结算写入失败不打断派发：租约过期后由下一次认领按台账收口。
    async fn settle<F>(&self, job: &Job, work: F)
    where
        F: FnOnce(&AutomationStore) -> Result<(), AutomationError> + Send + 'static,
    {
        if let Err(error) = self.db(work).await {
            tracing::warn!(automation = job.id(), run = %job.run_id, %error, "结算定时任务失败");
        }
    }

    async fn poll(self: Arc<Self>) {
        loop {
            if let Err(error) = self.tick().await {
                tracing::error!(%error, "定时任务 tick 失败");
            }
            // Notify 存一个许可：tick 期间的唤醒不会丢，本轮完成后立即补跑。
            tokio::select! {
                _ = self.shutdown.cancelled() => break,
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(self.config.poll_interval) => {}
            }
        }
    }

    async fn tick(self: &Arc<Self>) -> Result<(), AutomationError> {
        let now = self.store.now();
        for automation in self.db(move |store| store.claim_due(now)).await? {
            let id = automation.automation_id.clone();
            if let Err(error) = self.handle_claimed(automation, now).await {
                tracing::error!(automation = %id, %error, "处理到期定时任务失败");
            }
        }
        for claimed in self.db(move |store| store.claim_manual_runs(now)).await? {
            self.handle_claimed_manual(claimed).await;
        }
        Ok(())
    }

    async fn handle_claimed(
        self: &Arc<Self>,
        automation: Automation,
        now: i64,
    ) -> Result<(), AutomationError> {
        // 优先用 next_run_at（重试期间不变，保证 runId 稳定），退到 retry_at / now。
        let scheduled_at = automation
            .next_run_at
            .or(automation.retry_at)
            .unwrap_or(now);
        let is_retry = automation.dispatch_attempts > 0;
        let missed = !is_retry
            && automation
                .next_run_at
                .is_some_and(|next| next <= now - MISFIRE_GRACE_MS);
        let mut job = Job {
            workspace_key: resolve_workspace_key(
                &automation.workspace_path,
                automation.workspace_identity.as_deref(),
            ),
            run_id: format!("{}:{scheduled_at}", automation.automation_id),
            automation,
            trigger: RunTrigger::Schedule,
            scheduled_at: Some(scheduled_at),
            fixed_selection: None,
        };

        let run_id = job.run_id.clone();
        let prior = self
            .db(move |store| store.get_run(&run_id))
            .await?
            .map(|run| run.dispatch_status);
        // 上次崩溃在两步结算之间：这一轮已经开过，只补完结算。必须排在 misfire 之前，
        // 否则真实运行过的 run 会被改写成 skipped。
        if prior == Some(RunDispatchStatus::Dispatched) {
            tracing::info!(run = %job.run_id, "补完中断的派发结算");
            let next = next_run_for_automation(&job.automation, now, &Local);
            let id = job.automation.automation_id.clone();
            return self
                .db(move |store| store.mark_dispatched(&id, now, next))
                .await;
        }
        if missed {
            tracing::info!(run = %job.run_id, "跳过错过的触发窗口");
            return self.skip(job, MISSED_WINDOW_REASON, now).await;
        }
        if prior == Some(RunDispatchStatus::Claimed) {
            tracing::warn!(run = %job.run_id, "上一次派发没有结算，不重跑");
            return self.skip(job, INTERRUPTED_REASON, now).await;
        }

        // 先落台账再开轮：这一行就是崩溃后判定「可能已开过」的依据。
        job.fixed_selection = {
            let run_id = job.run_id.clone();
            let automation_id = job.id().to_string();
            let workspace_key = job.workspace_key.clone();
            self.db(move |store| {
                store.upsert_run_claimed(
                    RunClaim {
                        run_id: &run_id,
                        automation_id: &automation_id,
                        workspace_key: &workspace_key,
                        scheduled_at: Some(scheduled_at),
                        trigger: RunTrigger::Schedule,
                    },
                    None,
                )?;
                Ok(store.get_run(&run_id)?.and_then(|run| run.model_selection))
            })
            .await?
        };
        self.launch(job).await
    }

    /// 跳过这个计划点。纯一次性任务错过即终态，通用重算会给出下一周期，让「只跑一次」继续执行。
    async fn skip(&self, job: Job, reason: &'static str, now: i64) -> Result<(), AutomationError> {
        let finalize = is_one_shot_automation(job.automation.recurring, job.automation.max_runs);
        let next_run_at = if finalize {
            None
        } else {
            next_run_for_automation(&job.automation, now, &Local)
        };
        self.db(move |store| {
            store.skip_and_reschedule(SkipRun {
                automation_id: job.id(),
                run_id: &job.run_id,
                workspace_key: &job.workspace_key,
                scheduled_at: job.scheduled_at,
                reason,
                next_run_at,
                finalize,
            })
        })
        .await
    }

    async fn handle_claimed_manual(self: &Arc<Self>, claimed: ClaimedManualRun) {
        let attempts = claimed.run.attempts;
        let job = Job::manual(claimed);
        // 认领时 attempts 已加一：>1 表示此前的持有者没有结算，那一轮可能已经开过。
        if attempts > 1 {
            tracing::warn!(run = %job.run_id, "manual run 上一次派发没有结算，不重跑");
            let reason = INTERRUPTED_REASON;
            let job = Arc::new(job);
            let settling = job.clone();
            self.settle(&job, move |store| {
                settling.settle_interrupted(store, reason)
            })
            .await;
            self.wake.notify_one();
            return;
        }
        if let Err(error) = self.launch(job).await {
            tracing::warn!(%error, "结束被拒绝的 manual run 失败");
        }
    }

    /// 在派发任务里跑这一轮，不阻塞 tick。已经关机时直接结束这次认领。
    async fn launch(self: &Arc<Self>, job: Job) -> Result<(), AutomationError> {
        match self.try_spawn(job) {
            Ok(()) => Ok(()),
            Err(job) => {
                self.db(move |store| job.settle_interrupted(store, SHUTDOWN_MESSAGE))
                    .await
            }
        }
    }

    /// 已经关机时把这次认领原样退回，由调用方收口。
    fn try_spawn(self: &Arc<Self>, job: Job) -> Result<(), Box<Job>> {
        if self.shutdown.is_cancelled() {
            return Err(Box::new(job));
        }
        let Some(guard) = lock(&self.active).clone() else {
            return Err(Box::new(job));
        };
        let inner = self.clone();
        self.runtime.spawn(async move {
            let _guard = guard;
            inner.dispatch(Arc::new(job)).await;
        });
        Ok(())
    }

    async fn dispatch(self: Arc<Self>, job: Arc<Job>) {
        let deadline = Instant::now() + self.config.dispatch_timeout;
        // 模型解析失败发生在开轮之前，没有运行可言，不记 failed outcome。
        let started = match self.bounded(deadline, self.prepare_request(&job)).await {
            Ok(request) => {
                self.record_outcome(&job, RunOutcome::Running, None).await;
                let started = self.bounded(deadline, self.host.start_turn(request)).await;
                if let Err(error) = &started {
                    self.record_outcome(&job, RunOutcome::Failed, Some(error.message.clone()))
                        .await;
                }
                started
            }
            Err(error) => Err(error),
        };
        match started {
            Ok(started) => {
                self.settle_accepted(&job, started.session_id).await;
                self.wait_for_end(&job, started.ended).await;
            }
            Err(_) if self.hard_stop.is_cancelled() => {
                let settling = job.clone();
                self.settle(&job, move |store| {
                    settling.settle_interrupted(store, SHUTDOWN_MESSAGE)
                })
                .await;
            }
            Err(error) => self.settle_failed(&job, error).await,
        }
        // 前一轮结算释放 single-flight 锁后主动 tick，等待中的 manual run 不用再等一轮轮询。
        self.wake.notify_one();
    }

    /// 给开轮阶段加上超时和关机取消。超时/取消时 drop `work`，由 trait 的 cancel-safe 约定兜底。
    async fn bounded<T>(
        &self,
        deadline: Instant,
        work: impl Future<Output = Result<T, TurnStartError>>,
    ) -> Result<T, TurnStartError> {
        tokio::select! {
            biased;
            _ = self.hard_stop.cancelled() => Err(TurnStartError::transient(SHUTDOWN_MESSAGE)),
            result = tokio::time::timeout_at(deadline, work) => {
                result.unwrap_or_else(|_| Err(TurnStartError::transient(DISPATCH_TIMEOUT_MESSAGE)))
            }
        }
    }

    async fn prepare_request(&self, job: &Arc<Job>) -> Result<TurnRequest, TurnStartError> {
        let automation = &job.automation;
        // 远程登录不移植：远程身份只能失败，不能静默落到本地环境执行。
        let is_remote = automation
            .workspace_identity
            .as_deref()
            .is_some_and(|identity| identity.starts_with(REMOTE_IDENTITY_PREFIX));
        if is_remote {
            return Err(TurnStartError::transient(REMOTE_HOST_UNAVAILABLE));
        }
        let model_selection = match &job.fixed_selection {
            Some(fixed) => Some(fixed.clone()),
            None => {
                // 首次派发读持久层校验后的新版意图；损坏值不能当成跟随 Workspace。
                let reading = job.clone();
                let intent = self
                    .db(move |store| {
                        store.model_selection_for_dispatch(reading.id(), &reading.workspace_key)
                    })
                    .await?;
                let resolved = self
                    .host
                    .resolve_model_selection(&automation.workspace_path, intent)
                    .await?;
                match resolved {
                    Some(selection) => {
                        let fixing = job.clone();
                        let fixed = self
                            .db(move |store| {
                                store.fix_run_model_selection(&fixing.run_id, &selection)
                            })
                            .await?;
                        Some(fixed)
                    }
                    None => None,
                }
            }
        };
        Ok(TurnRequest {
            automation_id: automation.automation_id.clone(),
            run_id: job.run_id.clone(),
            trigger: job.trigger,
            prompt: automation.prompt.clone(),
            workspace_path: automation.workspace_path.clone(),
            workspace_identity: automation.workspace_identity.clone(),
            session_id: automation.target_task_id.clone(),
            model_selection,
            mode: automation.mode.clone(),
            additional_directories: automation.additional_directories.clone(),
            project_id: automation.project_id.clone(),
            host_id: automation.host_id.clone(),
        })
    }

    async fn record_outcome(&self, job: &Arc<Job>, outcome: RunOutcome, error: Option<String>) {
        let recording = job.clone();
        self.settle(job, move |store| {
            store.ensure_run_claimed(recording.claim())?;
            store.mark_run_outcome(&recording.run_id, outcome, error.as_deref())
        })
        .await;
    }

    /// 这一轮已被接受。manual 不释放认领，锁要留到真实终态。
    async fn settle_accepted(&self, job: &Arc<Job>, session_id: String) {
        let settling = job.clone();
        self.settle(job, move |store| {
            let now = store.now();
            match settling.trigger {
                RunTrigger::Manual => store
                    .mark_manual_run_dispatched(&settling.run_id, Some(&session_id), now)
                    .map(|_| ()),
                RunTrigger::Schedule => {
                    store.mark_run_dispatch(
                        &settling.run_id,
                        RunDispatchStatus::Dispatched,
                        Some(&session_id),
                        None,
                    )?;
                    let next_run_at = store
                        .get(settling.id(), None)?
                        .and_then(|automation| next_run_for_automation(&automation, now, &Local));
                    store.mark_dispatched(settling.id(), now, next_run_at)
                }
            }
        })
        .await;
    }

    async fn settle_failed(&self, job: &Arc<Job>, error: TurnStartError) {
        let settling = job.clone();
        self.settle(job, move |store| {
            let message = if error.message.is_empty() {
                DISPATCH_FAILED_MESSAGE
            } else {
                error.message.as_str()
            };
            let marked = store.mark_run_dispatch(
                &settling.run_id,
                RunDispatchStatus::FailedToDispatch,
                None,
                Some(message),
            );
            // 派发失败时没有可等待的 turn，manual 只能在这里释放锁。
            let settled = match settling.trigger {
                RunTrigger::Manual => {
                    store.release_manual_claim(settling.id(), &settling.workspace_key)
                }
                RunTrigger::Schedule => {
                    let now = store.now();
                    let next_run_at = store
                        .get(settling.id(), None)?
                        .and_then(|automation| next_run_for_automation(&automation, now, &Local));
                    store.mark_dispatch_failed(
                        settling.id(),
                        DispatchFailure {
                            failed_at: now,
                            error: message,
                            kind: error.kind,
                            next_run_at,
                        },
                    )
                }
            };
            marked.and(settled)
        })
        .await;
    }

    /// 等这一轮结束。manual 的认领覆盖排队和执行，要一路续租到终态。
    async fn wait_for_end(&self, job: &Arc<Job>, mut ended: oneshot::Receiver<TurnEnd>) {
        let mut heartbeat = tokio::time::interval_at(
            Instant::now() + self.config.heartbeat_interval,
            self.config.heartbeat_interval,
        );
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let is_manual = job.trigger == RunTrigger::Manual;
        let end = loop {
            tokio::select! {
                biased;
                end = &mut ended => break end.unwrap_or_else(|_| TurnEnd {
                    outcome: TurnOutcome::Failed,
                    error: Some(TURN_LOST_MESSAGE.to_string()),
                }),
                _ = self.shutdown.cancelled() => break TurnEnd {
                    outcome: TurnOutcome::Stopped,
                    error: None,
                },
                _ = heartbeat.tick(), if is_manual => {
                    let touching = job.clone();
                    self.settle(job, move |store| {
                        store.touch_manual_claim(touching.id(), &touching.workspace_key)
                    })
                    .await;
                }
            }
        };
        let outcome = match end.outcome {
            TurnOutcome::Succeeded => RunOutcome::Succeeded,
            TurnOutcome::Failed => RunOutcome::Failed,
            TurnOutcome::Stopped => RunOutcome::Stopped,
        };
        self.record_outcome(job, outcome, end.error).await;
        if is_manual {
            let releasing = job.clone();
            self.settle(job, move |store| {
                store.release_manual_claim(releasing.id(), &releasing.workspace_key)
            })
            .await;
        }
    }
}

/// 调度器句柄。克隆共享同一个调度任务。
#[derive(Clone)]
pub struct AutomationScheduler {
    inner: Arc<Inner>,
}

impl AutomationScheduler {
    fn new(
        store: Arc<AutomationStore>,
        host: Arc<dyn AutomationTurnHost>,
        config: SchedulerConfig,
    ) -> Self {
        let (active, drained) = mpsc::channel(1);
        Self {
            inner: Arc::new(Inner {
                store,
                host,
                config,
                runtime: tokio::runtime::Handle::current(),
                wake: Notify::new(),
                shutdown: CancellationToken::new(),
                hard_stop: CancellationToken::new(),
                active: Mutex::new(Some(active)),
                drained: tokio::sync::Mutex::new(drained),
                poller: Mutex::new(None),
            }),
        }
    }

    /// 在当前 tokio 运行时上启动调度循环。
    pub fn spawn(
        store: Arc<AutomationStore>,
        host: Arc<dyn AutomationTurnHost>,
        config: SchedulerConfig,
    ) -> Self {
        let scheduler = Self::new(store, host, config);
        let task = tokio::spawn(scheduler.inner.clone().poll());
        *lock(&scheduler.inner.poller) = Some(task);
        scheduler
    }

    /// 请求立刻检查一次到期任务，不等下一轮轮询。
    pub fn wake(&self) {
        self.inner.wake.notify_one();
    }

    /// 停止调度并收口在途派发，可重复调用。
    ///
    /// 等待 turn 终态的派发记 `stopped` 并释放 manual 认领。还在开轮的派发有
    /// `shutdown_grace` 的时间完成，之后取消：run 记 `failed_to_dispatch`、释放认领，下次启动
    /// 可以合法重试（见 [`AutomationTurnHost::start_turn`] 的 cancel-safe 约定）。
    pub async fn shutdown(&self) {
        let inner = &self.inner;
        inner.shutdown.cancel();
        let poller = lock(&inner.poller).take();
        if let Some(poller) = poller {
            if let Err(error) = poller.await {
                tracing::warn!(%error, "定时任务调度循环异常退出");
            }
        }
        lock(&inner.active).take();
        let mut drained = inner.drained.lock().await;
        let grace = tokio::time::timeout(inner.config.shutdown_grace, drained.recv());
        if grace.await.is_err() {
            inner.hard_stop.cancel();
            drained.recv().await;
        }
    }
}

impl ManualRunDispatcher for AutomationScheduler {
    fn dispatch_manual(&self, claimed: ClaimedManualRun) {
        if let Err(job) = self.inner.try_spawn(Job::manual(claimed)) {
            // 只在关机窗口内发生，一次很短的同步写换确定的收口。
            if let Err(error) = job.settle_interrupted(&self.inner.store, SHUTDOWN_MESSAGE) {
                tracing::warn!(run = %job.run_id, %error, "结束被拒绝的 manual run 失败");
            }
        }
    }
}

#[cfg(test)]
mod tests;
