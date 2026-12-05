//! turn 泵：串行执行一个连接上的 turn（原版 `drainRuntimeCommandQueue` 与
//! `autoDrainV4QueueIfReady`）。
//!
//! 泵按需启动：有命令时跑，命令空了就看队首能否自动提升，都没有就退出。退出判断和
//! 提交都在泵的锁里，队列项不会在泵退出的瞬间搁浅（提交方排完项后总要 `wake` 一次）。
//!
//! 提升的顺序与原版 sendQueuedNow 相同：预约 → 等旧轮结束 → 启动 → 摘除。启动前失败
//! 时项回到原位；自动提升失败还要暂停队列，不能越过这道 FIFO 屏障继续往后提升。

use std::sync::{Arc, Mutex as StdMutex, MutexGuard};

use nocode_protocol::TurnAttachment;
use tokio::task::JoinHandle;

use super::command::{CommandPriority, RuntimeCommandQueue};
use super::pending::{InputKind, ModelPin, SessionInputQueue, TurnEnd};

const CONNECTION_CLOSED: &str = "connection closed before the turn started";

/// 队列项提升的凭据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Promotion {
    pub input_id: String,
    pub reservation_id: String,
    /// 泵自己发起的提升；失败时要暂停队列。
    pub auto_drain: bool,
}

/// 一条待执行的 turn。
#[derive(Debug)]
pub struct TurnCommand<T> {
    pub text: String,
    pub kind: InputKind,
    pub attachments: Vec<TurnAttachment>,
    pub model: Option<ModelPin>,
    /// 提交方等结果的凭据；队列提升的 turn 没有人等。
    pub request: Option<T>,
    pub promotion: Option<Promotion>,
}

/// 泵服务的会话。
pub struct PumpTarget<C> {
    pub queue: Arc<SessionInputQueue>,
    pub context: C,
}

impl<C: Clone> Clone for PumpTarget<C> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            context: self.context.clone(),
        }
    }
}

/// 执行 turn 的一方（协议层、测试）。
#[async_trait::async_trait]
pub trait TurnRunner: Send + Sync + 'static {
    type Context: Clone + Send + Sync + 'static;
    type Prepared: Send + 'static;
    type Request: Send + 'static;
    /// 跑完之后要给提交方的答复。
    type Reply: Send + 'static;

    /// 启动前的准备（建 agent 等）。失败时这一轮没有开始。
    async fn prepare(
        &self,
        context: &Self::Context,
        command: &TurnCommand<Self::Request>,
    ) -> Result<Self::Prepared, String>;

    /// 跑完一轮。
    async fn run(
        &self,
        context: &Self::Context,
        prepared: Self::Prepared,
        command: TurnCommand<Self::Request>,
    ) -> (TurnEnd, Self::Reply);

    /// 发出答复。泵定好下一步之后才调用：客户端收到答复时立刻再提交，
    /// 不会撞上泵还没释放的窗口而被当成运行中输入。
    async fn reply(&self, reply: Self::Reply);

    /// 这一轮没能开始，告诉提交方。
    async fn rejected(&self, command: TurnCommand<Self::Request>, error: String);
}

struct PumpState<R: TurnRunner> {
    commands: RuntimeCommandQueue<TurnCommand<R::Request>>,
    /// 泵正在服务的会话；None 表示泵没在跑。
    active: Option<PumpTarget<R::Context>>,
    closed: bool,
}

enum Step<R: TurnRunner> {
    Run(PumpTarget<R::Context>, TurnCommand<R::Request>),
    Idle,
    Closed(PumpTarget<R::Context>, Vec<TurnCommand<R::Request>>),
}

pub struct TurnPump<R: TurnRunner> {
    runner: Arc<R>,
    state: StdMutex<PumpState<R>>,
}

impl<R: TurnRunner> TurnPump<R> {
    pub fn new(runner: Arc<R>) -> Arc<Self> {
        Arc::new(Self {
            runner,
            state: StdMutex::new(PumpState {
                commands: RuntimeCommandQueue::default(),
                active: None,
                closed: false,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, PumpState<R>> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 泵正在服务的会话 id。
    pub fn active_session(&self) -> Option<String> {
        self.lock()
            .active
            .as_ref()
            .map(|target| target.queue.session_id().to_string())
    }

    /// 排一条 turn。这次调用启动了泵时返回它的句柄。
    pub fn submit(
        self: &Arc<Self>,
        target: PumpTarget<R::Context>,
        command: TurnCommand<R::Request>,
        priority: CommandPriority,
    ) -> Option<JoinHandle<()>> {
        let mut state = self.lock();
        state.commands.enqueue(priority, command);
        self.ensure_running(&mut state, target)
    }

    /// startNow / sendQueuedNow：排在最前并打断在跑的一轮，两步在同一把锁里完成，
    /// 打断之后没有别的命令能抢在它前面。
    pub fn submit_preempting(
        self: &Arc<Self>,
        target: PumpTarget<R::Context>,
        command: TurnCommand<R::Request>,
    ) -> Option<JoinHandle<()>> {
        let mut state = self.lock();
        state.commands.enqueue(CommandPriority::Now, command);
        if state.active.is_some() {
            target.queue.preempt();
            return None;
        }
        self.ensure_running(&mut state, target)
    }

    /// 队列有变化（新项、恢复 autoDrain）后调用：空闲且有活可干时启动泵。
    pub fn wake(self: &Arc<Self>, target: PumpTarget<R::Context>) -> Option<JoinHandle<()>> {
        let mut state = self.lock();
        if !state.commands.has_pending() && !target.queue.can_auto_drain() {
            return None;
        }
        self.ensure_running(&mut state, target)
    }

    /// 连接关闭：在跑的一轮收尾后停下，排队的不再启动。
    pub fn close(&self) {
        self.lock().closed = true;
    }

    fn ensure_running(
        self: &Arc<Self>,
        state: &mut PumpState<R>,
        target: PumpTarget<R::Context>,
    ) -> Option<JoinHandle<()>> {
        if state.active.is_some() {
            return None;
        }
        state.active = Some(target);
        Some(tokio::spawn(self.clone().run_loop()))
    }

    async fn run_loop(self: Arc<Self>) {
        let mut pending_reply = None;
        loop {
            let step = self.next_step();
            if let Some(reply) = pending_reply.take() {
                self.runner.reply(reply).await;
            }
            match step {
                Step::Run(target, command) => {
                    pending_reply = self.run_command(&target, command).await;
                }
                Step::Idle => return,
                Step::Closed(target, commands) => {
                    for command in commands {
                        if let Some(promotion) = &command.promotion {
                            target.queue.release_reservation(
                                &promotion.input_id,
                                &promotion.reservation_id,
                            );
                        }
                        self.runner
                            .rejected(command, CONNECTION_CLOSED.to_string())
                            .await;
                    }
                    return;
                }
            }
        }
    }

    /// 取下一步：命令优先，其次队首自动提升；都没有时在同一把锁里释放泵。
    fn next_step(&self) -> Step<R> {
        let mut state = self.lock();
        let Some(target) = state.active.clone() else {
            return Step::Idle;
        };
        if state.closed {
            state.active = None;
            let commands = state.commands.drain();
            return Step::Closed(target, commands.into_iter().map(|c| c.payload).collect());
        }
        if let Some(command) = state.commands.dequeue() {
            target.queue.mark_turn_starting();
            return Step::Run(target, command.payload);
        }
        let reservation_id = uuid::Uuid::new_v4().to_string();
        if let Some(item) = target.queue.reserve_auto_drain_head(&reservation_id) {
            target.queue.mark_turn_starting();
            let command = TurnCommand {
                text: item.text,
                kind: item.kind,
                attachments: item.attachments,
                model: item.model,
                request: None,
                promotion: Some(Promotion {
                    input_id: item.id,
                    reservation_id,
                    auto_drain: true,
                }),
            };
            return Step::Run(target, command);
        }
        state.active = None;
        Step::Idle
    }

    async fn run_command(
        &self,
        target: &PumpTarget<R::Context>,
        command: TurnCommand<R::Request>,
    ) -> Option<R::Reply> {
        let queue = &target.queue;
        if let Some(promotion) = &command.promotion {
            queue.mark_promoting(&promotion.input_id, &promotion.reservation_id);
        }
        let prepared = match self.runner.prepare(&target.context, &command).await {
            Ok(prepared) => prepared,
            Err(error) => {
                queue.on_turn_aborted();
                if let Some(promotion) = &command.promotion {
                    queue.release_reservation(&promotion.input_id, &promotion.reservation_id);
                    if promotion.auto_drain {
                        queue.set_auto_drain(false);
                    }
                }
                self.runner.rejected(command, error).await;
                return None;
            }
        };
        let promoted = command.promotion.as_ref().map(|p| p.input_id.clone());
        if let Some(promotion) = &command.promotion {
            if !queue.commit_promotion(&promotion.input_id, &promotion.reservation_id) {
                queue.on_turn_aborted();
                return None;
            }
        }
        let (end, reply) = self.runner.run(&target.context, prepared, command).await;
        queue.on_turn_finished(end);
        if let Some(input_id) = promoted {
            queue.settle_unpromoted(&input_id, end);
        }
        Some(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_queue::{InputDelivery, SessionInputLedger, SessionInputStatus};
    use std::collections::HashMap;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Script {
        /// 等 `release` 或被取消。
        Hold,
        Fail,
        /// 模拟用户停止：登记后立刻以 Cancelled 收场。
        Stopped,
    }

    #[derive(Default)]
    struct FakeRunner {
        started: StdMutex<Vec<String>>,
        rejected: StdMutex<Vec<(Option<u32>, String)>>,
        finished: StdMutex<Vec<(Option<u32>, TurnEnd)>>,
        scripts: StdMutex<HashMap<String, Script>>,
        unprepared: StdMutex<Vec<String>>,
        replies: StdMutex<Vec<Option<u32>>>,
        replied_while_busy: StdMutex<Vec<bool>>,
        pump: StdMutex<std::sync::Weak<TurnPump<FakeRunner>>>,
        release: Notify,
        progress: Notify,
    }

    impl FakeRunner {
        fn script(&self, text: &str, script: Script) {
            self.scripts
                .lock()
                .unwrap()
                .insert(text.to_string(), script);
        }

        fn started(&self) -> Vec<String> {
            self.started.lock().unwrap().clone()
        }

        fn pump_busy(&self) -> bool {
            let pump = self.pump.lock().unwrap().upgrade();
            pump.is_some_and(|pump| pump.active_session().is_some())
        }
    }

    #[async_trait::async_trait]
    impl TurnRunner for FakeRunner {
        type Context = Arc<SessionInputQueue>;
        type Prepared = ();
        type Request = u32;
        type Reply = Option<u32>;

        async fn prepare(
            &self,
            _context: &Self::Context,
            command: &TurnCommand<u32>,
        ) -> Result<(), String> {
            if self.unprepared.lock().unwrap().contains(&command.text) {
                return Err("no provider".to_string());
            }
            Ok(())
        }

        async fn run(
            &self,
            queue: &Self::Context,
            _: (),
            command: TurnCommand<u32>,
        ) -> (TurnEnd, Option<u32>) {
            let cancel = CancellationToken::new();
            queue.begin_turn(&format!("turn-{}", command.text), cancel.clone());
            self.started.lock().unwrap().push(command.text.clone());
            let script = self.scripts.lock().unwrap().get(&command.text).copied();
            self.progress.notify_waiters();
            let end = match script {
                Some(Script::Hold) => {
                    let released = self.release.notified();
                    tokio::select! {
                        _ = released => TurnEnd::Completed,
                        _ = cancel.cancelled() => TurnEnd::Cancelled,
                    }
                }
                Some(Script::Fail) => TurnEnd::Failed,
                Some(Script::Stopped) => TurnEnd::Cancelled,
                None => TurnEnd::Completed,
            };
            self.finished.lock().unwrap().push((command.request, end));
            (end, command.request)
        }

        async fn reply(&self, reply: Option<u32>) {
            if reply.is_some() {
                self.replied_while_busy
                    .lock()
                    .unwrap()
                    .push(self.pump_busy());
            }
            self.replies.lock().unwrap().push(reply);
        }

        async fn rejected(&self, command: TurnCommand<u32>, error: String) {
            self.rejected.lock().unwrap().push((command.request, error));
        }
    }

    struct Harness {
        runner: Arc<FakeRunner>,
        pump: Arc<TurnPump<FakeRunner>>,
        queue: Arc<SessionInputQueue>,
    }

    impl Harness {
        fn new(queue: SessionInputQueue) -> Self {
            let runner = Arc::new(FakeRunner::default());
            let pump = TurnPump::new(runner.clone());
            *runner.pump.lock().unwrap() = Arc::downgrade(&pump);
            Self {
                pump,
                runner,
                queue: Arc::new(queue),
            }
        }

        fn target(&self) -> PumpTarget<Arc<SessionInputQueue>> {
            PumpTarget {
                queue: self.queue.clone(),
                context: self.queue.clone(),
            }
        }

        fn start(&self, text: &str, request: u32) -> Option<JoinHandle<()>> {
            self.pump.submit(
                self.target(),
                TurnCommand {
                    kind: Default::default(),
                    text: text.to_string(),
                    attachments: Vec::new(),
                    model: None,
                    request: Some(request),
                    promotion: None,
                },
                CommandPriority::Next,
            )
        }

        fn start_now(&self, text: &str, request: u32) -> Option<JoinHandle<()>> {
            self.pump.submit_preempting(
                self.target(),
                TurnCommand {
                    kind: Default::default(),
                    text: text.to_string(),
                    attachments: Vec::new(),
                    model: None,
                    request: Some(request),
                    promotion: None,
                },
            )
        }

        fn send_now(&self, id: &str) -> Option<JoinHandle<()>> {
            let item = self.queue.get(id).unwrap();
            let reservation_id = format!("reservation-{id}");
            assert!(self.queue.reserve(id, &reservation_id));
            self.pump.submit_preempting(
                self.target(),
                TurnCommand {
                    text: item.text,
                    kind: item.kind,
                    attachments: item.attachments,
                    model: item.model,
                    request: None,
                    promotion: Some(Promotion {
                        input_id: id.to_string(),
                        reservation_id,
                        auto_drain: false,
                    }),
                },
            )
        }

        fn queued(&self, text: &str) -> String {
            self.queue
                .enqueue(text, InputDelivery::Queue, None)
                .unwrap()
                .pending_input_id
        }

        async fn started(&self, text: &str) {
            for _ in 0..500 {
                if self.runner.started().iter().any(|t| t == text) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
            panic!("turn {text} never started: {:?}", self.runner.started());
        }

        async fn idle(&self, task: JoinHandle<()>) {
            tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .expect("pump stops")
                .unwrap();
            assert_eq!(self.pump.active_session(), None);
        }
    }

    #[tokio::test]
    async fn queued_input_runs_after_the_current_turn_in_order() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        h.runner.script("first", Script::Hold);
        let task = h.start("first", 1).unwrap();
        h.started("first").await;
        assert_eq!(h.pump.active_session().as_deref(), Some("s1"));
        h.queued("second");
        h.queued("third");
        assert!(
            h.pump.wake(h.target()).is_none(),
            "the pump is already running"
        );
        h.runner.release.notify_waiters();
        h.idle(task).await;
        assert_eq!(h.runner.started(), ["first", "second", "third"]);
        assert!(h.queue.is_empty());
        let finished = h.runner.finished.lock().unwrap();
        assert_eq!(finished[0], (Some(1), TurnEnd::Completed));
        assert_eq!(
            finished[1],
            (None, TurnEnd::Completed),
            "nobody waits on a promoted turn"
        );
    }

    #[tokio::test]
    async fn a_reply_means_the_next_submit_finds_the_pump_free() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        let task = h.start("only", 1).unwrap();
        h.idle(task).await;
        assert_eq!(*h.runner.replies.lock().unwrap(), [Some(1)]);
        assert_eq!(*h.runner.replied_while_busy.lock().unwrap(), [false]);
    }

    #[tokio::test]
    async fn start_now_preempts_ahead_of_the_queue() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        h.runner.script("first", Script::Hold);
        let task = h.start("first", 1).unwrap();
        h.started("first").await;
        h.queued("queued");
        assert!(h.start_now("urgent", 2).is_none());
        h.idle(task).await;
        assert_eq!(h.runner.started(), ["first", "urgent", "queued"]);
        assert_eq!(
            h.runner.finished.lock().unwrap()[0],
            (Some(1), TurnEnd::Cancelled)
        );
        assert!(h.queue.auto_drain(), "preemption is not a user stop");
    }

    #[tokio::test]
    async fn start_now_while_idle_does_not_cancel_itself() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        let task = h.start_now("only", 1).unwrap();
        h.idle(task).await;
        assert_eq!(
            h.runner.finished.lock().unwrap()[0],
            (Some(1), TurnEnd::Completed)
        );
    }

    #[tokio::test]
    async fn send_now_jumps_the_queue_and_keeps_the_rest_running() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        h.runner.script("first", Script::Hold);
        let task = h.start("first", 1).unwrap();
        h.started("first").await;
        h.queued("a");
        let b = h.queued("b");
        assert!(h.send_now(&b).is_none());
        h.idle(task).await;
        assert_eq!(h.runner.started(), ["first", "b", "a"]);
        assert!(h.queue.is_empty());
    }

    #[tokio::test]
    async fn a_user_stop_holds_the_queue_until_auto_drain_resumes() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        h.runner.script("first", Script::Hold);
        h.runner.script("stopped", Script::Stopped);
        let task = h.start("stopped", 1).unwrap();
        h.queued("held");
        h.idle(task).await;
        assert_eq!(h.runner.started(), ["stopped"]);
        assert!(!h.queue.auto_drain());
        assert!(
            h.pump.wake(h.target()).is_none(),
            "a paused queue does not start"
        );

        h.queue.set_auto_drain(true);
        let task = h.pump.wake(h.target()).expect("resuming starts the head");
        h.idle(task).await;
        assert_eq!(h.runner.started(), ["stopped", "held"]);
    }

    #[tokio::test]
    async fn a_failed_turn_pauses_the_queue() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        h.runner.script("broken", Script::Fail);
        let task = h.start("broken", 1).unwrap();
        h.queued("next");
        h.idle(task).await;
        assert_eq!(h.runner.started(), ["broken"]);
        assert_eq!(h.queue.len(), 1);
        assert!(!h.queue.auto_drain());
    }

    #[tokio::test]
    async fn a_failed_auto_promotion_keeps_the_item_and_pauses() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        h.runner
            .unprepared
            .lock()
            .unwrap()
            .push("second".to_string());
        h.runner.script("first", Script::Hold);
        let task = h.start("first", 1).unwrap();
        h.started("first").await;
        h.queued("second");
        h.queued("third");
        h.runner.release.notify_waiters();
        h.idle(task).await;
        assert_eq!(h.runner.started(), ["first"]);
        assert_eq!(h.queue.len(), 2);
        assert_eq!(h.queue.snapshot().items[0].dispatch_state, "queued");
        assert!(!h.queue.auto_drain(), "the failed head is a barrier");
        assert_eq!(
            h.runner.rejected.lock().unwrap()[0],
            (None, "no provider".to_string())
        );
    }

    #[tokio::test]
    async fn a_failed_send_now_returns_the_item_and_leaves_auto_drain_alone() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        h.runner.unprepared.lock().unwrap().push("a".to_string());
        h.queue.set_auto_drain(false);
        let id = h.queued("a");
        let task = h.send_now(&id).unwrap();
        h.idle(task).await;
        assert_eq!(h.queue.snapshot().items[0].dispatch_state, "queued");
        assert_eq!(h.runner.rejected.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unavailable_agent_answers_the_waiting_request() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        h.runner.unprepared.lock().unwrap().push("x".to_string());
        let task = h.start("x", 7).unwrap();
        h.idle(task).await;
        assert_eq!(
            h.runner.rejected.lock().unwrap()[0],
            (Some(7), "no provider".to_string())
        );
        assert!(h.runner.started().is_empty());
    }

    #[tokio::test]
    async fn close_finishes_the_current_turn_and_starts_nothing_else() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        h.runner.script("first", Script::Hold);
        let task = h.start("first", 1).unwrap();
        h.started("first").await;
        let queued = h.queued("queued");
        assert!(h.start("next", 2).is_none());
        let reserved = h.queued("reserved");
        assert!(h.queue.reserve(&reserved, "r"));
        h.pump.lock().commands.enqueue(
            CommandPriority::Next,
            TurnCommand {
                kind: Default::default(),
                text: "reserved".to_string(),
                attachments: Vec::new(),
                model: None,
                request: None,
                promotion: Some(Promotion {
                    input_id: reserved.clone(),
                    reservation_id: "r".to_string(),
                    auto_drain: false,
                }),
            },
        );
        h.pump.close();
        h.runner.release.notify_waiters();
        h.idle(task).await;
        assert_eq!(h.runner.started(), ["first"]);
        assert!(h.queue.get(&queued).is_some());
        assert_eq!(h.queue.get(&reserved).unwrap().dispatch.as_str(), "queued");
        assert_eq!(
            h.runner.rejected.lock().unwrap()[0],
            (Some(2), CONNECTION_CLOSED.to_string())
        );
    }

    #[tokio::test]
    async fn a_new_item_after_the_pump_stops_is_picked_up_by_wake() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        let task = h.start("first", 1).unwrap();
        h.idle(task).await;
        h.queued("late");
        let task = h.pump.wake(h.target()).expect("idle pump restarts");
        h.idle(task).await;
        assert_eq!(h.runner.started(), ["first", "late"]);
    }

    #[tokio::test]
    async fn wake_with_nothing_to_do_stays_idle() {
        let h = Harness::new(SessionInputQueue::new("s1", None));
        assert!(h.pump.wake(h.target()).is_none());
        assert_eq!(h.pump.active_session(), None);
    }

    #[tokio::test]
    async fn promoted_input_that_never_became_a_message_is_settled() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Arc::new(SessionInputLedger::new(dir.path().join("db.sqlite")));
        let h = Harness::new(SessionInputQueue::new("s1", Some(ledger.clone())));
        h.runner.script("broken", Script::Fail);
        h.runner.script("first", Script::Hold);
        let task = h.start("first", 1).unwrap();
        h.started("first").await;
        h.queued("broken");
        h.queued("after");
        h.runner.release.notify_waiters();
        h.idle(task).await;
        let rows = ledger.list("s1", None).unwrap();
        assert_eq!(rows[0].status, SessionInputStatus::Failed);
        assert_eq!(rows[0].status_reason.as_deref(), Some("turn_failed"));
        assert_eq!(
            rows[1].status,
            SessionInputStatus::Admitted,
            "held behind the failure"
        );
    }
}
