//! 目标的运行时：续跑循环、完成校验、记账和目标命令。

use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Notify;

use super::*;
use crate::agent::goal_turns::beat_goal_run;
use crate::goals::{
    format_goal_changed, GoalOutcome, GoalStatus, GoalVerification, GoalVerificationEntry,
    GoalVerificationStatus, SessionGoal, SetGoal, GOAL_CLEARED_REMINDER, GOAL_PAUSED_REMINDER,
    GOAL_PLAN_CONFLICT_ERROR, GOAL_RESUMED_REMINDER, GOAL_TURN_CONFLICT_ERROR,
};
use crate::reminders::{
    is_tool_result_message, SOURCE_GOAL_STATE_CHANGE, SOURCE_RESUME_GOAL_STATE,
    SOURCE_TARGET_CONTINUATION,
};
use crate::session::TitleSource;
use crate::session_title::TitleGeneration;

const VERIFY_PROMPT: &str = "Verify whether the active session goal is actually complete.";
const CONTINUE_PROMPT: &str = "Continue working toward the active session goal.";

fn verdict(passed: bool, next_action: &str) -> Script {
    let body = json!({"passed": passed, "reason": "checked", "nextAction": next_action});
    text_reply(&body.to_string())
}

fn sink() -> (
    mpsc::Sender<AgentEvent>,
    tokio::task::JoinHandle<Vec<AgentEvent>>,
) {
    let (tx, mut rx) = mpsc::channel(1024);
    let collector = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    });
    (tx, collector)
}

fn objective(text: &str) -> SetGoal {
    SetGoal {
        objective: text.to_string(),
        ..SetGoal::default()
    }
}

async fn set_goal(
    agent: &AgentHandle,
    session: &Arc<Mutex<Session>>,
    request: SetGoal,
) -> (Result<GoalOutcome, String>, Vec<AgentEvent>) {
    let (tx, collector) = sink();
    let result = agent.set_goal(session, request, &tx).await;
    drop(tx);
    (result, collector.await.unwrap())
}

async fn command(
    agent: &AgentHandle,
    session: &Arc<Mutex<Session>>,
    text: &str,
) -> Result<GoalOutcome, String> {
    let (tx, _collector) = sink();
    Ok(agent
        .run_goal_command(session, text, &tx)
        .await?
        .expect("a goal command"))
}

async fn store_goal(session: &Arc<Mutex<Session>>, status: GoalStatus) -> SessionGoal {
    let mut locked = session.lock().await;
    let goal = SessionGoal::new(&locked.id, "ship it".to_string(), status, None, 1_000);
    locked.store_goal(Some(goal.clone()));
    goal
}

async fn goal_of(session: &Arc<Mutex<Session>>) -> SessionGoal {
    session.lock().await.goal.clone().expect("a goal")
}

/// 目标概要在后台写入，不算在内。
fn goal_actions(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::GoalChanged { action, .. } if action != "summary_updated" => {
                Some(action.clone())
            }
            _ => None,
        })
        .collect()
}

fn verification_statuses(events: &[AgentEvent]) -> Vec<GoalVerificationStatus> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::GoalVerification(entry) => Some(entry.status),
            _ => None,
        })
        .collect()
}

fn count_source(session: &Session, source: &str) -> usize {
    session
        .messages
        .iter()
        .filter(|m| m.meta.source.as_deref() == Some(source))
        .count()
}

async fn wait_for(rx: &mut mpsc::Receiver<AgentEvent>, wanted: impl Fn(&AgentEvent) -> bool) {
    while let Some(event) = rx.recv().await {
        if wanted(&event) {
            return;
        }
    }
    panic!("event never arrived");
}

fn submit(
    agent: &Arc<AgentHandle>,
    session: &Arc<Mutex<Session>>,
    tx: mpsc::Sender<AgentEvent>,
) -> tokio::task::JoinHandle<Result<TurnOutput, String>> {
    let (agent, session) = (agent.clone(), session.clone());
    tokio::spawn(async move { agent.submit_with_usage(session, "hi", tx).await })
}

fn is_verification_start(event: &AgentEvent) -> bool {
    matches!(event, AgentEvent::GoalVerification(entry) if entry.status == GoalVerificationStatus::Started)
}

#[tokio::test]
async fn setting_a_goal_starts_work_without_verifying_first() {
    let client = ScriptedClient::new(vec![text_reply("done"), verdict(true, "")]);
    let agent = agent(client.clone(), vec![]);
    let session = temp_session();
    let (result, events) = set_goal(&agent, &session, objective("  ship it  ")).await;

    let outcome = result.unwrap();
    let set = outcome.goal.as_ref().unwrap();
    assert_eq!(set.objective, "ship it");
    assert_eq!(outcome.response, format_goal_changed("Goal active", set));
    assert_eq!(outcome.output.as_ref().unwrap().stop_reason, "end_turn");

    let goal = goal_of(&session).await;
    assert_eq!(goal.status, GoalStatus::Complete);
    assert_eq!(goal.tokens_used, 2, "校验的用量不算进目标");
    assert_eq!(goal.active_input_id, None);

    let requests = client.requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert!(requests[0]
        .messages
        .last()
        .unwrap()
        .text()
        .contains(CONTINUE_PROMPT));
    assert!(requests[1]
        .messages
        .last()
        .unwrap()
        .text()
        .starts_with(VERIFY_PROMPT));
    assert!(requests[1].tools.is_empty());
    assert_eq!(client.generate_calls(), 1, "校验走非流式");

    assert_eq!(
        goal_actions(&events),
        ["set", "run_started", "run_finished", "status_updated"]
    );
    assert_eq!(
        verification_statuses(&events),
        [
            GoalVerificationStatus::Started,
            GoalVerificationStatus::Completed
        ]
    );

    let locked = session.lock().await;
    assert_eq!(locked.messages[0].text(), "ship it");
    assert_eq!(locked.messages[0].meta.source, None);
    assert_eq!(
        locked.messages[1].meta.source.as_deref(),
        Some(SOURCE_TARGET_CONTINUATION)
    );
    let verifications = &locked.goal_verifications;
    assert_eq!(verifications.len(), 1, "只落终态");
    assert_eq!(verifications[0].goal_iteration, 1);
    assert_eq!(
        verifications[0].anchor_assistant_message_id,
        locked.messages[2].meta.id
    );
}

#[tokio::test]
async fn a_failed_verdict_feeds_the_next_action_into_the_next_turn() {
    let client = ScriptedClient::new(vec![
        text_reply("first"),
        verdict(false, "run the tests"),
        text_reply("second"),
        verdict(true, ""),
    ]);
    let agent = agent(client.clone(), vec![]);
    let session = temp_session();
    set_goal(&agent, &session, objective("ship it"))
        .await
        .0
        .unwrap();

    let goal = goal_of(&session).await;
    assert_eq!(goal.status, GoalStatus::Complete);
    assert_eq!(goal.tokens_used, 4);
    let requests = client.requests.lock().await;
    let continuation = requests[2].messages.last().unwrap().text();
    assert!(
        continuation.contains(&format!("{CONTINUE_PROMPT} run the tests")),
        "{continuation}"
    );
    assert!(continuation
        .contains("Completion verifier result:\nReason: checked\nNext action: run the tests"));
    let locked = session.lock().await;
    let iterations: Vec<u32> = locked
        .goal_verifications
        .iter()
        .map(|v| v.goal_iteration)
        .collect();
    assert_eq!(iterations, [1, 2]);
    assert_eq!(count_source(&locked, SOURCE_TARGET_CONTINUATION), 2);
}

#[tokio::test]
async fn a_failed_verdict_without_a_next_action_stops_the_loop() {
    let client = ScriptedClient::new(vec![text_reply("first"), verdict(false, "  ")]);
    let agent = agent(client.clone(), vec![]);
    let session = temp_session();
    set_goal(&agent, &session, objective("ship it"))
        .await
        .0
        .unwrap();

    assert_eq!(goal_of(&session).await.status, GoalStatus::Active);
    assert_eq!(client.requests.lock().await.len(), 2);
}

#[tokio::test]
async fn a_plain_turn_on_an_active_goal_is_accounted_and_verified() {
    let client = ScriptedClient::new(vec![text_reply("ok"), verdict(true, "")]);
    let agent = agent(client.clone(), vec![]);
    let session = temp_session();
    store_goal(&session, GoalStatus::Active).await;
    let (result, events) = run(&agent, &session, "hi").await;

    assert_eq!(result.unwrap().stop_reason, "end_turn");
    let goal = goal_of(&session).await;
    assert_eq!(goal.status, GoalStatus::Complete);
    assert_eq!(goal.tokens_used, 2);
    assert_eq!(
        goal_actions(&events),
        ["run_started", "run_finished", "status_updated"]
    );
}

#[tokio::test]
async fn turns_without_an_active_goal_are_not_verified() {
    let session = temp_session();
    let client = ScriptedClient::new(vec![text_reply("ok")]);
    let plain = agent(client.clone(), vec![]);
    run(&plain, &session, "hi").await.0.unwrap();
    assert_eq!(client.requests.lock().await.len(), 1);

    let client = ScriptedClient::new(vec![text_reply("ok")]);
    let paused = agent(client.clone(), vec![]);
    store_goal(&session, GoalStatus::Paused).await;
    let (_, events) = run(&paused, &session, "hi").await;
    assert_eq!(client.requests.lock().await.len(), 1);
    assert!(goal_actions(&events).is_empty());
    assert_eq!(goal_of(&session).await.tokens_used, 0, "暂停的目标不记账");
}

#[tokio::test]
async fn subagents_never_run_the_goal_loop() {
    let client = ScriptedClient::new(vec![text_reply("ok")]);
    let child = AgentConfig {
        subagent: true,
        ..config()
    };
    let agent = agent_with(client.clone(), vec![], Arc::new(AlwaysAllowGate), child);
    let session = temp_session();
    store_goal(&session, GoalStatus::Active).await;
    run(&agent, &session, "hi").await.0.unwrap();
    assert_eq!(client.requests.lock().await.len(), 1);
}

#[tokio::test]
async fn interrupting_a_turn_pauses_the_goal_and_charges_no_tokens() {
    let client = ScriptedClient::new(vec![Script::Hang(vec![StreamEvent::TextDelta(
        "part".into(),
    )])]);
    let agent = agent(client.clone(), vec![]);
    let session = temp_session();
    store_goal(&session, GoalStatus::Active).await;
    let (tx, mut rx) = mpsc::channel(1024);
    let task = submit(&agent, &session, tx);
    wait_for(&mut rx, |event| matches!(event, AgentEvent::TextDelta(_))).await;
    agent.interrupt();

    let output = task.await.unwrap().unwrap();
    assert_eq!(output.stop_reason, "interrupted");
    let goal = goal_of(&session).await;
    assert_eq!(goal.status, GoalStatus::Paused);
    assert_eq!(goal.tokens_used, 0);
    assert_eq!(goal.active_input_id, None);
    assert_eq!(client.requests.lock().await.len(), 1, "打断后不校验");
}

#[tokio::test]
async fn a_failed_turn_keeps_the_status_and_charges_nothing() {
    let denied = ProviderError::Http {
        status: 401,
        body: "denied".into(),
    };
    let client = ScriptedClient::new(vec![Script::OpenError(denied)]);
    let agent = agent(client.clone(), vec![]);
    let session = temp_session();
    store_goal(&session, GoalStatus::Active).await;
    let (result, events) = run(&agent, &session, "hi").await;

    assert!(result.is_err());
    let goal = goal_of(&session).await;
    assert_eq!(goal.status, GoalStatus::Active);
    assert_eq!(goal.tokens_used, 0);
    assert_eq!(goal.active_input_id, None);
    assert_eq!(goal_actions(&events), ["run_started", "run_finished"]);
    assert_eq!(client.requests.lock().await.len(), 1);
}

#[tokio::test]
async fn reaching_the_budget_stops_the_loop_before_verifying() {
    let client = ScriptedClient::new(vec![text_reply("ok")]);
    let agent = agent(client.clone(), vec![]);
    let session = temp_session();
    let request = SetGoal {
        token_budget: Some(2),
        ..objective("ship it")
    };
    set_goal(&agent, &session, request).await.0.unwrap();

    let goal = goal_of(&session).await;
    assert_eq!(goal.status, GoalStatus::BudgetLimited);
    assert_eq!(goal.tokens_used, 2);
    assert_eq!(client.requests.lock().await.len(), 1);
}

#[tokio::test]
async fn a_failing_continuation_fails_the_submission() {
    let denied = ProviderError::Http {
        status: 401,
        body: "denied".into(),
    };
    let client = ScriptedClient::new(vec![
        text_reply("ok"),
        verdict(false, "more"),
        Script::OpenError(denied),
    ]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    store_goal(&session, GoalStatus::Active).await;
    let (result, events) = run(&agent, &session, "hi").await;

    assert!(result.is_err());
    assert!(failed_code(&events).is_some());
    assert_eq!(goal_of(&session).await.status, GoalStatus::Active);
}

/// 跑一轮后校验器给出 `script`。
async fn verified_with(script: Script) -> (SessionGoal, GoalVerificationEntry) {
    let client = ScriptedClient::new(vec![text_reply("ok"), script]);
    let agent = agent(client, vec![Arc::new(EchoTool)]);
    let session = temp_session();
    store_goal(&session, GoalStatus::Active).await;
    run(&agent, &session, "hi").await.0.unwrap();
    let entry = session
        .lock()
        .await
        .goal_verifications
        .last()
        .cloned()
        .unwrap();
    (goal_of(&session).await, entry)
}

#[tokio::test]
async fn an_unreadable_verdict_fails_open() {
    let (goal, entry) = verified_with(text_reply("no json here")).await;
    assert_eq!(goal.status, GoalStatus::Complete);
    assert_eq!(entry.status, GoalVerificationStatus::Completed);
    let verdict = entry.verification.unwrap();
    assert!(verdict.passed);
    assert_eq!(
        verdict.reason,
        "The completion verifier did not return valid JSON."
    );
}

#[tokio::test]
async fn a_verifier_that_calls_tools_fails_open() {
    let (goal, entry) = verified_with(tool_reply("c1", "echo", "{}")).await;
    assert_eq!(goal.status, GoalStatus::Complete);
    assert_eq!(entry.status, GoalVerificationStatus::Completed);
    assert_eq!(
        entry.verification.unwrap(),
        GoalVerification::fail_open(
            "The completion verifier attempted to call tools instead of returning a verification result."
        )
    );
}

#[tokio::test]
async fn a_verifier_request_failure_fails_open() {
    let rejected = ProviderError::Http {
        status: 400,
        body: "bad request".into(),
    };
    let (goal, entry) = verified_with(Script::OpenError(rejected)).await;
    assert_eq!(goal.status, GoalStatus::Complete);
    assert_eq!(entry.status, GoalVerificationStatus::FailedClosed);
    let verdict = entry.verification.unwrap();
    assert!(verdict.passed);
    assert!(
        verdict
            .reason
            .starts_with("Completion verifier request failed: "),
        "{}",
        verdict.reason
    );
}

#[tokio::test]
async fn the_verifier_skips_a_trailing_unanswered_tool_call() {
    let client = ScriptedClient::new(vec![verdict(true, "")]);
    let agent = agent(client.clone(), vec![]);
    let session = temp_session();
    let goal = store_goal(&session, GoalStatus::Active).await;
    session.lock().await.push(Message::user_text("do it"));
    session.lock().await.push(Message::new(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "echo".into(),
            input: json!({}),
        }],
    ));
    let (tx, _collector) = sink();
    let verification = agent
        .verify_goal(&session, &goal, &CancellationToken::new(), &tx)
        .await;
    assert!(verification.passed);
    let requests = client.requests.lock().await;
    let sent = &requests[0].messages;
    assert!(sent.iter().all(|m| !m
        .content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolUse { .. }))));
}

#[tokio::test]
async fn stopping_the_verifier_pauses_the_goal() {
    let client = ScriptedClient::new(vec![text_reply("ok"), Script::Hang(vec![])]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    store_goal(&session, GoalStatus::Active).await;
    let (tx, mut rx) = mpsc::channel(1024);
    let task = submit(&agent, &session, tx);
    wait_for(&mut rx, is_verification_start).await;
    agent.interrupt();

    let output = task.await.unwrap().unwrap();
    assert_eq!(output.stop_reason, "interrupted");
    assert_eq!(goal_of(&session).await.status, GoalStatus::Paused);
    let locked = session.lock().await;
    let entry = locked.goal_verifications.last().unwrap();
    assert_eq!(entry.status, GoalVerificationStatus::Cancelled);
    let verification = entry.verification.as_ref().unwrap();
    assert!(!verification.passed);
    assert_eq!(
        verification.reason,
        "Completion verifier request was cancelled."
    );
    assert_eq!(verification.next_action, None);
}

#[tokio::test]
async fn pausing_during_a_tool_defers_the_reminder_past_the_tool_result() {
    let client = ScriptedClient::new(vec![tool_reply("c1", "hang", "{}")]);
    let agent = agent(client, vec![Arc::new(HangTool)]);
    let session = temp_session();
    store_goal(&session, GoalStatus::Active).await;
    let (tx, mut rx) = mpsc::channel(1024);
    let task = submit(&agent, &session, tx);
    wait_for(&mut rx, |event| {
        matches!(event, AgentEvent::ToolStarted { .. })
    })
    .await;

    let outcome = command(&agent, &session, "/goal pause").await.unwrap();
    assert_eq!(outcome.response, "", "目标面板已经反映结果");
    assert_eq!(
        session
            .lock()
            .await
            .runtime
            .pending_goal_reminder
            .as_deref(),
        Some(GOAL_PAUSED_REMINDER)
    );

    assert_eq!(task.await.unwrap().unwrap().stop_reason, "interrupted");
    let locked = session.lock().await;
    assert_eq!(locked.goal.as_ref().unwrap().status, GoalStatus::Paused);
    assert_eq!(locked.runtime.pending_goal_reminder, None);
    let result = locked
        .messages
        .iter()
        .position(is_tool_result_message)
        .unwrap();
    let reminder = locked
        .messages
        .iter()
        .position(|m| m.meta.source.as_deref() == Some(SOURCE_GOAL_STATE_CHANGE))
        .unwrap();
    assert!(reminder > result);
}

#[tokio::test]
async fn pausing_during_verification_stops_the_continuation() {
    let client = ScriptedClient::new(vec![text_reply("ok"), Script::Hang(vec![])]);
    let agent = agent(client.clone(), vec![]);
    let session = temp_session();
    store_goal(&session, GoalStatus::Active).await;
    let (tx, mut rx) = mpsc::channel(1024);
    let task = submit(&agent, &session, tx);
    wait_for(&mut rx, is_verification_start).await;

    command(&agent, &session, "/goal pause").await.unwrap();
    task.await.unwrap().unwrap();
    let locked = session.lock().await;
    assert_eq!(locked.goal.as_ref().unwrap().status, GoalStatus::Paused);
    assert_eq!(count_source(&locked, SOURCE_GOAL_STATE_CHANGE), 1);
    assert_eq!(locked.runtime.pending_goal_reminder, None);
    assert_eq!(client.requests.lock().await.len(), 2);
}

/// 校验请求停在这里，等测试放行。
struct HeldVerifier {
    inner: Arc<ScriptedClient>,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl ModelClient for HeldVerifier {
    async fn generate(
        &self,
        req: &CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>, ProviderError>
    {
        self.entered.notify_one();
        self.release.notified().await;
        self.inner.generate(req).await
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>, ProviderError>
    {
        self.inner.stream(req).await
    }
}

#[tokio::test]
async fn input_arriving_during_verification_goes_back_to_the_front_end() {
    let inner = ScriptedClient::new(vec![text_reply("ok"), verdict(false, "more")]);
    let held = Arc::new(HeldVerifier {
        inner: inner.clone(),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let agent = Arc::new(AgentHandle::new(
        held.clone(),
        vec![],
        Arc::new(ToolContext::new(std::env::temp_dir())),
        Arc::new(AlwaysAllowGate),
        config(),
    ));
    let session = temp_session();
    store_goal(&session, GoalStatus::Active).await;
    let session_id = session.lock().await.id.clone();
    let (tx, _collector) = sink();
    let task = submit(&agent, &session, tx);
    held.entered.notified().await;
    assert!(agent.has_active_turn(&session_id), "校验期间也算在飞");
    assert!(agent.enqueue_guide(&session_id, "wait for me"));
    held.release.notify_one();

    let output = task.await.unwrap().unwrap();
    assert_eq!(output.pending_guides, ["wait for me"]);
    assert_eq!(inner.requests.lock().await.len(), 2, "不再续跑");
    assert_eq!(goal_of(&session).await.status, GoalStatus::Active);
}

struct PlanGate;

#[async_trait]
impl PermissionGate for PlanGate {
    async fn check(
        &self,
        _: &str,
        _: nocode_tools::PermissionKind,
        _: &str,
        _: &serde_json::Value,
    ) -> PermissionDecision {
        PermissionDecision::Allow
    }

    fn plan_active(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn plan_and_goal_exclude_each_other() {
    let client = ScriptedClient::new(vec![text_reply("ok")]);
    let agent = agent_with(client.clone(), vec![], Arc::new(PlanGate), config());
    let session = temp_session();

    let error = command(&agent, &session, "/goal ship it")
        .await
        .unwrap_err();
    assert_eq!(error, GOAL_PLAN_CONFLICT_ERROR);
    assert_eq!(session.lock().await.goal, None);
    assert_eq!(
        command(&agent, &session, "/goal resume")
            .await
            .unwrap()
            .response,
        "No goal to resume.",
        "没有目标时不算冲突"
    );

    store_goal(&session, GoalStatus::Paused).await;
    let error = command(&agent, &session, "/goal resume").await.unwrap_err();
    assert_eq!(error, GOAL_PLAN_CONFLICT_ERROR);
    assert_eq!(
        goal_of(&session).await.status,
        GoalStatus::Paused,
        "拒绝前不写入"
    );

    // 恢复出来的活跃目标在 Plan 下只记账，不校验也不续跑
    store_goal(&session, GoalStatus::Active).await;
    run(&agent, &session, "hi").await.0.unwrap();
    assert_eq!(client.requests.lock().await.len(), 1);
}

#[tokio::test]
async fn a_crashed_run_settles_at_the_last_heartbeat_and_injects_once() {
    let base = tempfile::tempdir().unwrap();
    let dir = base.path().join("sessions");
    let mut created = Session::create_in(dir.clone(), None, "test".into(), "test-model".into());
    let mut goal = SessionGoal::new(
        &created.id,
        "ship it".into(),
        GoalStatus::Active,
        None,
        1_000,
    );
    goal.start_run("crashed", 2_000);
    goal.heartbeat_run("crashed", 17_000);
    created.store_goal(Some(goal));
    created.push(Message::user_text("earlier"));

    let loaded = Session::load_from(dir.clone(), &created.id).unwrap();
    assert_eq!(
        loaded.goal.as_ref().unwrap().active_input_id.as_deref(),
        Some("crashed")
    );
    assert_eq!(
        count_source(&loaded, SOURCE_RESUME_GOAL_STATE),
        0,
        "只读加载不写转录"
    );
    let session = Arc::new(Mutex::new(loaded));

    let client = ScriptedClient::new(vec![text_reply("one"), text_reply("two")]);
    let agent = agent(client.clone(), vec![]);
    run(&agent, &session, "first").await.0.unwrap();
    run(&agent, &session, "second").await.0.unwrap();

    let goal = goal_of(&session).await;
    assert_eq!(
        goal.status,
        GoalStatus::Paused,
        "用户没有主动继续之前不恢复运行"
    );
    assert_eq!(goal.time_used_seconds, 15);
    assert_eq!(goal.active_input_id, None);
    assert_eq!(
        count_source(&*session.lock().await, SOURCE_RESUME_GOAL_STATE),
        1
    );
    assert_eq!(client.requests.lock().await.len(), 2, "暂停的目标不校验");
    let reloaded = Session::load_from(dir, &session.lock().await.id).unwrap();
    assert_eq!(reloaded.goal.as_ref().unwrap().status, GoalStatus::Paused);
}

#[tokio::test]
async fn showing_a_goal_recovers_a_crashed_run_without_a_reminder() {
    let client = ScriptedClient::new(vec![]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    let mut goal = store_goal(&session, GoalStatus::Active).await;
    goal.start_run("crashed", 2_000);
    session.lock().await.store_goal(Some(goal));

    let outcome = command(&agent, &session, "/goal").await.unwrap();
    assert!(
        outcome
            .response
            .starts_with("Goal paused\nObjective: ship it"),
        "{}",
        outcome.response
    );
    assert_eq!(
        count_source(&*session.lock().await, SOURCE_RESUME_GOAL_STATE),
        0
    );
}

#[tokio::test]
async fn heartbeats_record_that_the_run_is_alive() {
    let session = temp_session();
    let mut goal = store_goal(&session, GoalStatus::Active).await;
    goal.start_run("i1", 2_000);
    session.lock().await.store_goal(Some(goal));

    let beat = tokio::spawn(beat_goal_run(
        session.clone(),
        "i1".to_string(),
        Duration::from_millis(1),
    ));
    for _ in 0..500 {
        if goal_of(&session).await.active_run_last_seen_at_ms > Some(2_000) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    beat.abort();
    assert!(goal_of(&session).await.active_run_last_seen_at_ms > Some(2_000));
}

#[tokio::test]
async fn goal_commands_answer_with_the_original_texts() {
    let client = ScriptedClient::new(vec![]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    let (tx, _collector) = sink();
    assert!(agent
        .run_goal_command(&session, "hello", &tx)
        .await
        .unwrap()
        .is_none());
    for (text, response) in [
        ("/goal", "No goal is set. Use /goal <objective> to set one."),
        (
            "/target show",
            "No goal is set. Use /goal <objective> to set one.",
        ),
        ("/goal pause", "No goal to pause."),
        ("/goal resume", "No goal to resume."),
        ("/goal clear", "No goal to clear."),
        ("/goal replace", "Usage: /goal replace <objective>"),
    ] {
        assert_eq!(
            command(&agent, &session, text).await.unwrap().response,
            response,
            "{text}"
        );
    }
}

#[tokio::test]
async fn the_goal_command_keeps_the_raw_text_visible() {
    let client = ScriptedClient::new(vec![text_reply("ok"), verdict(true, "")]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    let outcome = command(&agent, &session, "/goal replace ship it")
        .await
        .unwrap();
    assert_eq!(outcome.goal.unwrap().objective, "ship it");
    assert_eq!(
        session.lock().await.messages[0].text(),
        "/goal replace ship it"
    );
}

#[tokio::test]
async fn objectives_and_budgets_are_validated() {
    let client = ScriptedClient::new(vec![]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    let error = set_goal(&agent, &session, objective("  "))
        .await
        .0
        .unwrap_err();
    assert_eq!(error, "Usage: /goal <objective>");
    let error = set_goal(&agent, &session, objective(&"x".repeat(4_001)))
        .await
        .0
        .unwrap_err();
    assert_eq!(error, "goal objective must be at most 4000 characters");
    let request = SetGoal {
        token_budget: Some(0),
        ..objective("ship it")
    };
    let error = set_goal(&agent, &session, request).await.0.unwrap_err();
    assert_eq!(error, "goal token budget must be positive");
    assert_eq!(session.lock().await.goal, None);
}

#[tokio::test]
async fn setting_a_goal_again_replaces_it() {
    let client = ScriptedClient::new(vec![
        text_reply("one"),
        verdict(true, ""),
        text_reply("two"),
        verdict(true, ""),
    ]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    set_goal(&agent, &session, objective("first"))
        .await
        .0
        .unwrap();
    let first = goal_of(&session).await;
    set_goal(&agent, &session, objective("second"))
        .await
        .0
        .unwrap();
    let second = goal_of(&session).await;

    assert_ne!(first.target_id, second.target_id);
    assert_eq!(second.objective, "second");
    assert_eq!(second.tokens_used, 2, "新目标从零计");
    let locked = session.lock().await;
    assert_eq!(
        locked.goal_verifications.last().unwrap().goal_iteration,
        1,
        "迭代号按目标计"
    );
}

#[tokio::test]
async fn resuming_a_paused_goal_reminds_the_model_and_continues() {
    let client = ScriptedClient::new(vec![text_reply("more"), verdict(true, "")]);
    let agent = agent(client.clone(), vec![]);
    let session = temp_session();
    store_goal(&session, GoalStatus::Paused).await;

    let outcome = command(&agent, &session, "/goal resume").await.unwrap();
    assert!(
        outcome
            .response
            .starts_with("Goal resumed\nObjective: ship it"),
        "{}",
        outcome.response
    );
    assert_eq!(goal_of(&session).await.status, GoalStatus::Complete);
    let requests = client.requests.lock().await;
    assert!(
        requests[0]
            .messages
            .last()
            .unwrap()
            .text()
            .contains(CONTINUE_PROMPT),
        "恢复后第一轮不校验"
    );
    let sent: String = requests[0].messages.iter().map(Message::text).collect();
    assert!(sent.contains(GOAL_RESUMED_REMINDER));
}

#[tokio::test]
async fn resuming_a_limited_goal_has_no_paused_reminder() {
    let client = ScriptedClient::new(vec![text_reply("more"), verdict(true, "")]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    store_goal(&session, GoalStatus::BudgetLimited).await;
    command(&agent, &session, "/goal resume").await.unwrap();
    assert_eq!(
        count_source(&*session.lock().await, SOURCE_GOAL_STATE_CHANGE),
        0
    );
}

#[tokio::test]
async fn clearing_tells_clients_even_when_nothing_was_set() {
    let client = ScriptedClient::new(vec![]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    let (tx, collector) = sink();
    agent.clear_goal(&session, &tx).await.unwrap();
    drop(tx);
    let events = collector.await.unwrap();
    assert!(matches!(
        &events[..],
        [AgentEvent::GoalChanged { action, goal: None, .. }] if action == "cleared"
    ));
    assert_eq!(
        count_source(&*session.lock().await, SOURCE_GOAL_STATE_CHANGE),
        0
    );

    store_goal(&session, GoalStatus::Active).await;
    let outcome = command(&agent, &session, "/goal clear").await.unwrap();
    assert_eq!(outcome.response, "Goal cleared.");
    let locked = session.lock().await;
    assert_eq!(locked.goal, None);
    let reminder = locked.messages.last().unwrap();
    assert!(reminder.text().contains(GOAL_CLEARED_REMINDER));
}

#[tokio::test]
async fn only_pause_works_while_a_turn_is_running() {
    let client = ScriptedClient::new(vec![Script::Hang(vec![StreamEvent::TextDelta(
        "part".into(),
    )])]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    store_goal(&session, GoalStatus::Active).await;
    let (tx, mut rx) = mpsc::channel(1024);
    let task = submit(&agent, &session, tx);
    wait_for(&mut rx, |event| matches!(event, AgentEvent::TextDelta(_))).await;

    for text in [
        "/goal",
        "/goal clear",
        "/goal resume",
        "/goal new one",
        "/goal replace",
    ] {
        let error = command(&agent, &session, text).await.unwrap_err();
        assert_eq!(error, GOAL_TURN_CONFLICT_ERROR, "{text}");
    }
    command(&agent, &session, "/goal pause").await.unwrap();
    assert_eq!(task.await.unwrap().unwrap().stop_reason, "interrupted");
}

#[tokio::test]
async fn stopping_a_goal_command_pauses_the_goal() {
    let client = ScriptedClient::new(vec![Script::Hang(vec![StreamEvent::TextDelta(
        "part".into(),
    )])]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    let (tx, mut rx) = mpsc::channel(1024);
    let task = {
        let (agent, session) = (agent.clone(), session.clone());
        tokio::spawn(async move { agent.set_goal(&session, objective("ship it"), &tx).await })
    };
    wait_for(&mut rx, |event| matches!(event, AgentEvent::TextDelta(_))).await;
    agent.interrupt();

    let outcome = task.await.unwrap().unwrap();
    assert_eq!(outcome.output.unwrap().stop_reason, "interrupted");
    assert_eq!(goal_of(&session).await.status, GoalStatus::Paused);
}

/// 标题请求（带 `system`）在这里答，其余交给脚本。
struct TitleClient {
    inner: Arc<ScriptedClient>,
    title: Option<&'static str>,
    calls: AtomicUsize,
}

impl TitleClient {
    fn new(script: Vec<Script>, title: Option<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            inner: ScriptedClient::new(script),
            title,
            calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl ModelClient for TitleClient {
    async fn generate(
        &self,
        req: &CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>, ProviderError>
    {
        if req.system.is_none() {
            return self.inner.generate(req).await;
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        let Some(title) = self.title else {
            return Err(ProviderError::Http {
                status: 400,
                body: "no title".into(),
            });
        };
        let events = [
            StreamEvent::TextDelta(json!({ "title": title }).to_string()),
            stop(StopReason::EndTurn),
        ];
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>, ProviderError>
    {
        self.inner.stream(req).await
    }
}

fn titled_agent(client: Arc<TitleClient>) -> Arc<AgentHandle> {
    Arc::new(AgentHandle::new(
        client,
        vec![],
        Arc::new(ToolContext::new(std::env::temp_dir())),
        Arc::new(AlwaysAllowGate),
        AgentConfig {
            title_generation: Some(TitleGeneration::default()),
            ..config()
        },
    ))
}

async fn wait_for_summary(session: &Arc<Mutex<Session>>) -> String {
    for _ in 0..1_000 {
        let title = session
            .lock()
            .await
            .goal
            .as_ref()
            .and_then(|goal| goal.summary_title.clone());
        if let Some(title) = title {
            return title;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("goal summary was never written");
}

#[tokio::test]
async fn the_first_goal_shares_one_title_request_with_the_session() {
    let script = vec![text_reply("ok"), verdict(true, "")];
    let client = TitleClient::new(script, Some("Release checklist"));
    let agent = titled_agent(client.clone());
    let session = temp_session();
    set_goal(&agent, &session, objective("prepare the release checklist"))
        .await
        .0
        .unwrap();

    assert_eq!(wait_for_summary(&session).await, "Release checklist");
    for _ in 0..1_000 {
        if session.lock().await.title_source == TitleSource::Generated {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(
        session.lock().await.title.as_deref(),
        Some("Release checklist")
    );
    assert_eq!(client.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_custom_session_title_still_gets_a_goal_summary() {
    let script = vec![text_reply("ok"), verdict(true, "")];
    let client = TitleClient::new(script, Some("Release checklist"));
    let agent = titled_agent(client);
    let session = temp_session();
    session.lock().await.set_title("Mine", TitleSource::Custom);
    set_goal(&agent, &session, objective("prepare the release checklist"))
        .await
        .0
        .unwrap();

    assert_eq!(wait_for_summary(&session).await, "Release checklist");
    let locked = session.lock().await;
    assert_eq!(locked.title.as_deref(), Some("Mine"));
    assert_eq!(locked.title_source, TitleSource::Custom);
}

#[tokio::test]
async fn a_short_objective_keeps_its_session_title_but_gets_a_summary() {
    let script = vec![text_reply("ok"), verdict(true, "")];
    let client = TitleClient::new(script, Some("Greeting"));
    let agent = titled_agent(client.clone());
    let session = temp_session();
    set_goal(&agent, &session, objective("hi")).await.0.unwrap();

    assert_eq!(wait_for_summary(&session).await, "Greeting");
    let locked = session.lock().await;
    assert_eq!(locked.title.as_deref(), Some("hi"));
    assert_eq!(locked.title_source, TitleSource::FirstInput);
    assert_eq!(client.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_replacing_goal_gets_its_own_summary_only() {
    let script = vec![text_reply("ok"), verdict(true, "")];
    let client = TitleClient::new(script, Some("Second summary"));
    let agent = titled_agent(client);
    let session = temp_session();
    session.lock().await.push(Message::user_text("earlier"));
    session
        .lock()
        .await
        .set_title("Earlier work", TitleSource::Generated);
    set_goal(&agent, &session, objective("do the second thing"))
        .await
        .0
        .unwrap();

    assert_eq!(wait_for_summary(&session).await, "Second summary");
    assert_eq!(session.lock().await.title.as_deref(), Some("Earlier work"));
}

#[tokio::test]
async fn a_failed_title_request_falls_back_to_the_objective() {
    let script = vec![text_reply("ok"), verdict(true, "")];
    let client = TitleClient::new(script, None);
    let agent = titled_agent(client);
    let session = temp_session();
    set_goal(&agent, &session, objective("prepare the release checklist"))
        .await
        .0
        .unwrap();
    assert_eq!(
        wait_for_summary(&session).await,
        "prepare the release checklist"
    );
}

#[tokio::test]
async fn without_title_generation_the_summary_is_the_objective() {
    let client = ScriptedClient::new(vec![text_reply("ok"), verdict(true, "")]);
    let agent = agent(client, vec![]);
    let session = temp_session();
    set_goal(&agent, &session, objective("prepare the release checklist"))
        .await
        .0
        .unwrap();
    assert_eq!(
        wait_for_summary(&session).await,
        "prepare the release checklist"
    );
}
