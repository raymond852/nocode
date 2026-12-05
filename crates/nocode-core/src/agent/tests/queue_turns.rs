//! 输入队列接进 turn 循环后的行为：引导送达、账本、抢占。

use super::*;
use crate::input_queue::{
    CommandPriority, InputDelivery, Promotion, PumpTarget, SessionInputLedger, SessionInputQueue,
    SessionInputRecord, SessionInputStatus, TurnCommand, TurnEnd, TurnPump, TurnRunner,
};

struct Setup {
    _dir: tempfile::TempDir,
    ledger: Arc<SessionInputLedger>,
    session: Arc<Mutex<Session>>,
    session_id: String,
    queue: Arc<SessionInputQueue>,
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(SessionInputLedger::new(dir.path().join("db.sqlite")));
    let session = temp_session();
    let (session_id, queue) = {
        let mut current = session.lock().await;
        let queue = Arc::new(SessionInputQueue::new(
            current.id.clone(),
            Some(ledger.clone()),
        ));
        current.runtime.input_queue = Some(queue.clone());
        (current.id.clone(), queue)
    };
    Setup {
        _dir: dir,
        ledger,
        session,
        session_id,
        queue,
    }
}

impl Setup {
    fn rows(&self) -> Vec<SessionInputRecord> {
        self.ledger.list(&self.session_id, None).unwrap()
    }

    fn enqueue(&self, text: &str, delivery: InputDelivery) -> String {
        self.queue
            .enqueue(text, delivery, None)
            .unwrap()
            .pending_input_id
    }
}

/// 跑一轮，每收到一个事件交给 `on_event`。容量 1 的通道让测试的动作赶在循环判定之前。
pub(super) async fn drive(
    agent: &Arc<AgentHandle>,
    session: &Arc<Mutex<Session>>,
    mut on_event: impl FnMut(&AgentEvent),
) -> TurnOutput {
    let (tx, mut rx) = mpsc::channel(1);
    let task = {
        let agent = agent.clone();
        let session = session.clone();
        tokio::spawn(async move { agent.submit_with_usage(session, "go", tx).await })
    };
    while let Some(event) = rx.recv().await {
        on_event(&event);
    }
    task.await.unwrap().unwrap()
}

fn message_with_text<'a>(session: &'a Session, text: &str) -> &'a Message {
    session
        .messages
        .iter()
        .find(|message| message.text() == text)
        .unwrap_or_else(|| panic!("no message {text}"))
}

#[tokio::test]
async fn a_delivered_guide_is_promoted_with_its_message_id() {
    let client = ScriptedClient::new(vec![tool_reply("t1", "echo", "{}"), text_reply("done")]);
    let agent = agent(client, vec![Arc::new(EchoTool)]);
    let setup = setup().await;
    let output = drive(&agent, &setup.session, |event| {
        if matches!(event, AgentEvent::TurnStarted { .. }) {
            setup.enqueue("use the other file", InputDelivery::Guide);
        }
    })
    .await;
    assert_eq!(output.stop_reason, "end_turn");
    assert!(output.pending_guides.is_empty());
    assert!(setup.queue.is_empty());
    let rows = setup.rows();
    assert_eq!(rows[0].status, SessionInputStatus::Promoted);
    let session = setup.session.lock().await;
    let message = message_with_text(&session, "use the other file");
    assert_eq!(rows[0].promoted_message_id, message.meta.id);
    assert_eq!(message.meta.source.as_deref(), Some(message_source::GUIDE));
}

#[tokio::test]
async fn guides_land_in_order_on_one_boundary_and_queue_items_wait() {
    let client = ScriptedClient::new(vec![tool_reply("t1", "echo", "{}"), text_reply("done")]);
    let agent = agent(client.clone(), vec![Arc::new(EchoTool)]);
    let setup = setup().await;
    drive(&agent, &setup.session, |event| {
        if matches!(event, AgentEvent::TurnStarted { .. }) {
            setup.enqueue("first", InputDelivery::Guide);
            setup.enqueue("later", InputDelivery::Queue);
            setup.enqueue("second", InputDelivery::Guide);
        }
    })
    .await;
    let requests = client.requests.lock().await;
    let texts: Vec<String> = requests[1].messages.iter().map(|m| m.text()).collect();
    // 中途引导按原版投影成 incoming_message 提醒，发给模型时带说明
    let guides = &texts[texts.len() - 2..];
    assert!(
        guides[0].contains("first") && guides[1].contains("second"),
        "{guides:?}"
    );
    assert!(!texts.iter().any(|text| text.contains("later")));
    assert_eq!(setup.queue.snapshot().items[0].text, "later");
    assert_eq!(setup.rows()[1].status, SessionInputStatus::Admitted);
}

#[tokio::test]
async fn a_guide_after_a_text_reply_continues_the_same_turn() {
    let client = ScriptedClient::new(vec![text_reply("one"), text_reply("two")]);
    let agent = agent(client.clone(), vec![]);
    let setup = setup().await;
    let mut turns = 0;
    let mut completed = Vec::new();
    drive(&agent, &setup.session, |event| match event {
        AgentEvent::TurnStarted { .. } => {
            turns += 1;
            setup.enqueue("more", InputDelivery::Guide);
        }
        AgentEvent::MessageCompleted { text } => completed.push(text.clone()),
        _ => {}
    })
    .await;
    assert_eq!(turns, 1);
    assert_eq!(client.requests.lock().await.len(), 2);
    // 引导把回复分成两段，收尾的文本不能再把前一段算进去
    assert_eq!(completed, ["two"]);
}

#[tokio::test]
async fn a_driven_queue_keeps_late_guides_for_the_pump() {
    let client = ScriptedClient::new(vec![text_reply("done")]);
    let agent = agent(client, vec![]);
    let setup = setup().await;
    let output = drive(&agent, &setup.session, |event| {
        if matches!(event, AgentEvent::MessageCompleted { .. }) {
            setup.enqueue("too late for this turn", InputDelivery::Guide);
        }
    })
    .await;
    assert!(output.pending_guides.is_empty());
    assert_eq!(setup.queue.len(), 1);
    setup.queue.on_turn_finished(TurnEnd::Completed);
    let item = &setup.queue.snapshot().items[0];
    assert_eq!(item.delivery, "queue");
    assert_eq!(
        item.fallback_reason_code.as_deref(),
        Some("guide.noToolBoundary")
    );
}

#[tokio::test]
async fn a_turn_without_a_queue_hands_undelivered_guides_back() {
    let client = ScriptedClient::new(vec![Script::Events(vec![
        StreamEvent::ToolUseStart {
            id: "a".into(),
            name: "hang".into(),
        },
        stop(StopReason::ToolUse),
    ])]);
    let agent = agent(client, vec![Arc::new(HangTool)]);
    let session = temp_session();
    let session_id = session.lock().await.id.clone();
    let output = drive(&agent, &session, |event| {
        if matches!(event, AgentEvent::ToolStarted { .. }) {
            assert!(agent.enqueue_guide(&session_id, "undelivered"));
            agent.interrupt();
        }
    })
    .await;
    assert_eq!(output.pending_guides, ["undelivered"]);
}

#[tokio::test]
async fn empty_guides_are_refused() {
    let client = ScriptedClient::new(vec![text_reply("done")]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    let session_id = session.lock().await.id.clone();
    drive(&agent, &session, |event| {
        if matches!(event, AgentEvent::TurnStarted { .. }) {
            assert!(!agent.enqueue_guide(&session_id, "   "));
        }
    })
    .await;
}

#[tokio::test]
async fn promotion_marks_the_ledger_with_the_user_message() {
    let client = ScriptedClient::new(vec![text_reply("done")]);
    let agent = agent(client, vec![]);
    let setup = setup().await;
    let id = setup.enqueue("queued prompt", InputDelivery::Queue);
    assert!(setup.queue.reserve(&id, "r"));
    assert!(setup.queue.commit_promotion(&id, "r"));
    assert_eq!(setup.rows()[0].status, SessionInputStatus::Admitted);
    let (tx, _rx) = mpsc::channel(64);
    agent
        .submit_promoted(
            setup.session.clone(),
            "queued prompt",
            Vec::new(),
            None,
            &id,
            tx,
        )
        .await
        .unwrap();
    let row = &setup.rows()[0];
    assert_eq!(row.status, SessionInputStatus::Promoted);
    let session = setup.session.lock().await;
    assert_eq!(
        row.promoted_message_id,
        message_with_text(&session, "queued prompt").meta.id
    );
}

#[tokio::test]
async fn a_preempted_stream_leaves_no_interrupt_marker() {
    let client = ScriptedClient::new(vec![Script::Hang(vec![StreamEvent::TextDelta(
        "partial".into(),
    )])]);
    let agent = agent(client, vec![]);
    let setup = setup().await;
    let output = drive(&agent, &setup.session, |event| {
        if matches!(event, AgentEvent::TextDelta(_)) {
            assert!(setup.queue.preempt());
        }
    })
    .await;
    assert_eq!(output.stop_reason, "interrupted");
    let session = setup.session.lock().await;
    assert_eq!(session.messages.last().unwrap().text(), "partial");
    assert!(!session
        .messages
        .iter()
        .any(|m| m.text() == INTERRUPT_MARKER));
}

#[tokio::test]
async fn a_preempted_tool_batch_keeps_the_tools_own_cancel_text() {
    let client = ScriptedClient::new(vec![Script::Events(vec![
        StreamEvent::ToolUseStart {
            id: "a".into(),
            name: "hang".into(),
        },
        stop(StopReason::ToolUse),
    ])]);
    let agent = agent(client, vec![Arc::new(HangTool)]);
    let setup = setup().await;
    drive(&agent, &setup.session, |event| {
        if matches!(event, AgentEvent::ToolStarted { .. }) {
            assert!(setup.queue.preempt());
        }
    })
    .await;
    let session = setup.session.lock().await;
    let last = session.messages.last().unwrap();
    assert_eq!(
        last.content.len(),
        1,
        "every tool_use still gets its result"
    );
    assert!(
        matches!(&last.content[0], ContentBlock::ToolResult { content, is_error: true, .. }
        if content == "Tool execution cancelled")
    );
}

#[tokio::test]
async fn a_user_stop_with_a_queue_still_leaves_the_marker() {
    let client = ScriptedClient::new(vec![Script::Hang(vec![StreamEvent::TextDelta(
        "partial".into(),
    )])]);
    let agent = agent(client, vec![]);
    let setup = setup().await;
    let output = drive(&agent, &setup.session, |event| {
        if matches!(event, AgentEvent::TextDelta(_)) {
            agent.interrupt();
        }
    })
    .await;
    assert_eq!(output.stop_reason, "interrupted");
    let session = setup.session.lock().await;
    assert_eq!(session.messages.last().unwrap().text(), INTERRUPT_MARKER);
}

/// 泵 + 真实 turn 循环。
struct AgentRunner {
    agent: Arc<AgentHandle>,
    started: StdMutex<Vec<String>>,
}

#[async_trait]
impl TurnRunner for AgentRunner {
    type Context = Arc<Mutex<Session>>;
    type Prepared = ();
    type Request = u32;
    type Reply = ();

    async fn prepare(&self, _: &Self::Context, _: &TurnCommand<u32>) -> Result<(), String> {
        Ok(())
    }

    async fn run(
        &self,
        session: &Self::Context,
        _: (),
        command: TurnCommand<u32>,
    ) -> (TurnEnd, ()) {
        self.started.lock().unwrap().push(command.text.clone());
        let (tx, mut rx) = mpsc::channel(64);
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let session = session.clone();
        let result = match command.promotion.map(|p: Promotion| p.input_id) {
            Some(id) => {
                self.agent
                    .submit_promoted(session, &command.text, Vec::new(), None, &id, tx)
                    .await
            }
            None => {
                self.agent
                    .submit_input(session, UserInput::text(command.text), None, tx)
                    .await
            }
        };
        drain.await.unwrap();
        let end = match result {
            Ok(output) if output.stop_reason == "interrupted" => TurnEnd::Cancelled,
            Ok(_) => TurnEnd::Completed,
            Err(_) => TurnEnd::Failed,
        };
        (end, ())
    }

    async fn reply(&self, _: ()) {}

    async fn rejected(&self, _: TurnCommand<u32>, _: String) {}
}

fn prompt(text: &str) -> TurnCommand<u32> {
    TurnCommand {
        kind: Default::default(),
        text: text.to_string(),
        attachments: Vec::new(),
        model: None,
        request: Some(1),
        promotion: None,
    }
}

fn user_texts(session: &Session) -> Vec<String> {
    session
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .map(Message::text)
        .collect()
}

#[tokio::test]
async fn queued_input_becomes_its_own_turn_after_the_current_one() {
    let client = ScriptedClient::new(vec![
        Script::Hang(vec![StreamEvent::TextDelta("x".into())]),
        text_reply("answer to the urgent input"),
        text_reply("answer to the follow-up"),
    ]);
    let agent = agent(client.clone(), vec![]);
    let setup = setup().await;
    let runner = Arc::new(AgentRunner {
        agent: agent.clone(),
        started: StdMutex::default(),
    });
    let pump = TurnPump::new(runner.clone());
    let target = PumpTarget {
        queue: setup.queue.clone(),
        context: setup.session.clone(),
    };
    let task = pump
        .submit(target.clone(), prompt("first"), CommandPriority::Next)
        .unwrap();
    wait_until(|| agent.has_active_turn(&setup.session_id)).await;
    setup.enqueue("follow-up", InputDelivery::Queue);
    // 第一轮挂在流上：抢占它，后面的 startNow 先跑，队列项跟在后面
    assert!(pump.submit_preempting(target, prompt("urgent")).is_none());
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        *runner.started.lock().unwrap(),
        ["first", "urgent", "follow-up"]
    );
    assert!(setup.queue.is_empty());
    assert!(setup.queue.auto_drain());
    let rows = setup.rows();
    assert_eq!(rows[0].status, SessionInputStatus::Promoted);
    let session = setup.session.lock().await;
    assert_eq!(user_texts(&session), ["first", "urgent", "follow-up"]);
    assert!(!session
        .messages
        .iter()
        .any(|m| m.text() == INTERRUPT_MARKER));
}

#[tokio::test]
async fn a_user_stop_leaves_queued_input_unsent() {
    let client = ScriptedClient::new(vec![
        Script::Hang(vec![StreamEvent::TextDelta("x".into())]),
        text_reply("resumed"),
        text_reply("resumed again"),
    ]);
    let agent = agent(client.clone(), vec![]);
    let setup = setup().await;
    let runner = Arc::new(AgentRunner {
        agent: agent.clone(),
        started: StdMutex::default(),
    });
    let pump = TurnPump::new(runner.clone());
    let target = PumpTarget {
        queue: setup.queue.clone(),
        context: setup.session.clone(),
    };
    let task = pump
        .submit(target.clone(), prompt("first"), CommandPriority::Next)
        .unwrap();
    wait_until(|| agent.has_active_turn(&setup.session_id)).await;
    setup.enqueue("held", InputDelivery::Queue);
    setup.enqueue("guide", InputDelivery::Guide);
    agent.interrupt();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(*runner.started.lock().unwrap(), ["first"]);
    assert!(!setup.queue.auto_drain());
    let items = setup.queue.snapshot().items;
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[1].fallback_reason_code.as_deref(),
        Some("guide.turnInterrupted")
    );

    setup.queue.set_auto_drain(true);
    let task = pump.wake(target).expect("resuming starts the head");
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*runner.started.lock().unwrap(), ["first", "held", "guide"]);
}

async fn wait_until(condition: impl Fn() -> bool) {
    for _ in 0..1000 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("condition never held");
}
