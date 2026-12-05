//! 异常守卫接进 turn 循环后的行为：提醒的位置、上限、引导清零、打断。

use super::queue_turns::drive;
use super::*;
use crate::model_anomaly::ModelAnomalyGuardConfig;
use crate::reminders::SOURCE_MODEL_ANOMALY;

const REPEATED_THREE: &str = "You have called echo with the same input 3 times in a row.";

fn anomaly_reminders(session: &Session) -> Vec<String> {
    session
        .messages
        .iter()
        .filter(|message| message.meta.source.as_deref() == Some(SOURCE_MODEL_ANOMALY))
        .map(Message::text)
        .collect()
}

fn guarded(guard: ModelAnomalyGuardConfig) -> AgentConfig {
    AgentConfig {
        model_anomaly_guard: guard,
        ..config()
    }
}

fn echo_agent(client: Arc<ScriptedClient>, config: AgentConfig) -> Arc<AgentHandle> {
    agent_with(
        client,
        vec![Arc::new(EchoTool)],
        Arc::new(AlwaysAllowGate),
        config,
    )
}

/// 每个 tool_use 恰好一条结果。
fn assert_paired(session: &Session) {
    let mut uses = Vec::new();
    let mut results = Vec::new();
    for message in &session.messages {
        for block in &message.content {
            match block {
                ContentBlock::ToolUse { id, .. } => uses.push(id.clone()),
                ContentBlock::ToolResult { tool_use_id, .. } => results.push(tool_use_id.clone()),
                _ => {}
            }
        }
    }
    assert_eq!(uses, results);
}

fn result_index(session: &Session, call_id: &str) -> usize {
    session
        .messages
        .iter()
        .position(|message| {
            message.content.iter().any(
                |block| matches!(block, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == call_id),
            )
        })
        .unwrap_or_else(|| panic!("no result for {call_id}"))
}

#[tokio::test]
async fn the_third_identical_call_warns_right_after_its_result() {
    let client = ScriptedClient::new(vec![
        tool_reply("t1", "echo", r#"{"limit":5,"path":"README.md"}"#),
        tool_reply("t2", "echo", r#"{"path":"README.md","limit":5}"#),
        tool_reply("t3", "echo", r#"{"limit":5,"path":"README.md"}"#),
        text_reply("done"),
    ]);
    let agent = agent(client.clone(), vec![Arc::new(EchoTool)]);
    let session = temp_session();
    run(&agent, &session, "go").await.0.unwrap();

    let current = session.lock().await;
    let reminders = anomaly_reminders(&current);
    assert_eq!(reminders.len(), 1);
    assert_eq!(
        reminders[0],
        format!(
            "<system-reminder>\n{REPEATED_THREE}\n\
             Do not repeat the exact same tool call again unless the user explicitly asked you to retry it unchanged.\n\
             Use the existing result to take a different next step, explain the blocker, or ask the user for guidance.\n\
             </system-reminder>"
        )
    );
    let warned_at = result_index(&current, "t3") + 1;
    assert_eq!(
        current.messages[warned_at].meta.source.as_deref(),
        Some(SOURCE_MODEL_ANOMALY)
    );
    assert!(current.messages[warned_at].is_synthetic());
    assert_paired(&current);

    let requests = client.requests.lock().await;
    assert_eq!(requests.len(), 4);
    let sees_warning = |index: usize| {
        requests[index]
            .messages
            .iter()
            .any(|message| message.text().contains(REPEATED_THREE))
    };
    assert!(!sees_warning(2));
    assert!(sees_warning(3));
}

#[tokio::test]
async fn further_repeats_do_not_warn_again() {
    let client = ScriptedClient::new(vec![
        tool_reply("t1", "echo", "{}"),
        tool_reply("t2", "echo", "{}"),
        tool_reply("t3", "echo", "{}"),
        tool_reply("t4", "echo", "{}"),
        tool_reply("t5", "echo", "{}"),
        text_reply("done"),
    ]);
    let agent = agent(client, vec![Arc::new(EchoTool)]);
    let session = temp_session();
    run(&agent, &session, "go").await.0.unwrap();
    assert_eq!(anomaly_reminders(&*session.lock().await).len(), 1);
}

#[tokio::test]
async fn a_changed_input_restarts_the_count() {
    // 对应原版用例：a a b b b 只在最后一次 b 触发
    let client = ScriptedClient::new(vec![
        tool_reply("a1", "echo", r#"{"n":1}"#),
        tool_reply("a2", "echo", r#"{"n":1}"#),
        tool_reply("b1", "echo", r#"{"n":2}"#),
        tool_reply("b2", "echo", r#"{"n":2}"#),
        tool_reply("b3", "echo", r#"{"n":2}"#),
        text_reply("done"),
    ]);
    let agent = agent(client, vec![Arc::new(EchoTool)]);
    let session = temp_session();
    run(&agent, &session, "go").await.0.unwrap();
    let current = session.lock().await;
    assert_eq!(anomaly_reminders(&current).len(), 1);
    let warned_at = result_index(&current, "b3") + 1;
    assert!(current.messages[warned_at].text().contains(REPEATED_THREE));
}

#[tokio::test]
async fn a_delivered_guide_restarts_the_count() {
    let client = ScriptedClient::new(vec![
        tool_reply("t1", "echo", "{}"),
        tool_reply("t2", "echo", "{}"),
        tool_reply("t3", "echo", "{}"),
        tool_reply("t4", "echo", "{}"),
        tool_reply("t5", "echo", "{}"),
        text_reply("done"),
    ]);
    let agent = agent(client, vec![Arc::new(EchoTool)]);
    let session = temp_session();
    let session_id = session.lock().await.id.clone();
    let steering = agent.clone();
    drive(&agent, &session, |event| {
        if matches!(event, AgentEvent::ToolStarted { call_id, .. } if call_id == "t2") {
            assert!(steering.enqueue_guide(&session_id, "look elsewhere"));
        }
    })
    .await;
    let current = session.lock().await;
    assert!(current
        .messages
        .iter()
        .any(|message| message.text() == "look elsewhere"));
    // t1 t2 被引导清零，t3 t4 t5 才凑满三次
    let warned_at = result_index(&current, "t5") + 1;
    assert_eq!(anomaly_reminders(&current).len(), 1);
    assert!(current.messages[warned_at].text().contains(REPEATED_THREE));
}

#[tokio::test]
async fn the_warning_lands_before_a_guide_of_the_same_step() {
    let client = ScriptedClient::new(vec![
        tool_reply("t1", "echo", "{}"),
        tool_reply("t2", "echo", "{}"),
        tool_reply("t3", "echo", "{}"),
        text_reply("done"),
    ]);
    let agent = agent(client, vec![Arc::new(EchoTool)]);
    let session = temp_session();
    let session_id = session.lock().await.id.clone();
    let steering = agent.clone();
    drive(&agent, &session, |event| {
        if matches!(event, AgentEvent::ToolStarted { call_id, .. } if call_id == "t3") {
            assert!(steering.enqueue_guide(&session_id, "look elsewhere"));
        }
    })
    .await;
    let current = session.lock().await;
    let warned_at = result_index(&current, "t3") + 1;
    assert_eq!(
        current.messages[warned_at].meta.source.as_deref(),
        Some(SOURCE_MODEL_ANOMALY)
    );
    assert_eq!(current.messages[warned_at + 1].text(), "look elsewhere");
}

#[tokio::test]
async fn a_guide_after_a_text_reply_restarts_the_count() {
    // 第一次文本回复时送达引导，turn 继续；清零的是文本收尾那个送达点
    let client = ScriptedClient::new(vec![
        tool_reply("t1", "echo", "{}"),
        tool_reply("t2", "echo", "{}"),
        Script::Events(vec![
            StreamEvent::TextDelta("thinking aloud".into()),
            stop(StopReason::EndTurn),
        ]),
        tool_reply("t3", "echo", "{}"),
        tool_reply("t4", "echo", "{}"),
        text_reply("done"),
    ]);
    let agent = agent(client, vec![Arc::new(EchoTool)]);
    let session = temp_session();
    let session_id = session.lock().await.id.clone();
    let steering = agent.clone();
    let mut sent = false;
    drive(&agent, &session, |event| {
        if !sent && matches!(event, AgentEvent::TextDelta(_)) {
            sent = steering.enqueue_guide(&session_id, "keep going");
        }
    })
    .await;
    assert!(sent);
    let current = session.lock().await;
    assert!(current
        .messages
        .iter()
        .any(|message| message.text() == "keep going"));
    assert!(anomaly_reminders(&current).is_empty());
}

#[tokio::test]
async fn the_budget_warning_needs_a_configured_threshold() {
    let script = || {
        vec![
            tool_reply("t1", "echo", r#"{"step":1}"#),
            tool_reply("t2", "echo", r#"{"step":2}"#),
            tool_reply("t3", "echo", r#"{"step":3}"#),
            text_reply("done"),
        ]
    };
    let unset = agent(ScriptedClient::new(script()), vec![Arc::new(EchoTool)]);
    let session = temp_session();
    run(&unset, &session, "go").await.0.unwrap();
    assert!(anomaly_reminders(&*session.lock().await).is_empty());

    let client = ScriptedClient::new(script());
    let set = echo_agent(
        client.clone(),
        guarded(ModelAnomalyGuardConfig {
            tool_call_warning_threshold: Some(2),
            ..Default::default()
        }),
    );
    let session = temp_session();
    run(&set, &session, "go").await.0.unwrap();
    let current = session.lock().await;
    let reminders = anomaly_reminders(&current);
    assert_eq!(reminders.len(), 1);
    assert!(reminders[0].contains("This turn has already made 2 tool calls."));
    let warned_at = result_index(&current, "t2") + 1;
    assert_eq!(
        current.messages[warned_at].meta.source.as_deref(),
        Some(SOURCE_MODEL_ANOMALY)
    );
    let requests = client.requests.lock().await;
    assert!(requests[2].messages.iter().any(|message| message
        .text()
        .contains("This turn has already made 2 tool calls.")));
}

#[tokio::test]
async fn the_cap_counts_every_warning_of_the_turn() {
    let client = ScriptedClient::new(vec![
        tool_reply("a1", "echo", r#"{"n":1}"#),
        tool_reply("a2", "echo", r#"{"n":1}"#),
        tool_reply("b1", "echo", r#"{"n":2}"#),
        tool_reply("b2", "echo", r#"{"n":2}"#),
        tool_reply("c1", "echo", r#"{"n":3}"#),
        tool_reply("c2", "echo", r#"{"n":3}"#),
        text_reply("done"),
    ]);
    let agent = echo_agent(
        client,
        guarded(ModelAnomalyGuardConfig {
            repeated_tool_call_warning_threshold: Some(2),
            max_budget_warnings_per_turn: Some(2),
            ..Default::default()
        }),
    );
    let session = temp_session();
    run(&agent, &session, "go").await.0.unwrap();
    let current = session.lock().await;
    assert_eq!(anomaly_reminders(&current).len(), 2);
    assert_paired(&current);
}

#[tokio::test]
async fn counters_start_over_in_every_turn() {
    let client = ScriptedClient::new(vec![
        tool_reply("t1", "echo", "{}"),
        tool_reply("t2", "echo", "{}"),
        text_reply("one"),
        tool_reply("t3", "echo", "{}"),
        tool_reply("t4", "echo", "{}"),
        text_reply("two"),
    ]);
    let agent = agent(client, vec![Arc::new(EchoTool)]);
    let session = temp_session();
    run(&agent, &session, "first").await.0.unwrap();
    run(&agent, &session, "second").await.0.unwrap();
    assert!(anomaly_reminders(&*session.lock().await).is_empty());
}

#[tokio::test]
async fn a_zero_threshold_turns_the_repeat_check_off() {
    let client = ScriptedClient::new(vec![
        tool_reply("t1", "echo", "{}"),
        tool_reply("t2", "echo", "{}"),
        tool_reply("t3", "echo", "{}"),
        text_reply("done"),
    ]);
    let agent = echo_agent(
        client,
        guarded(ModelAnomalyGuardConfig {
            repeated_tool_call_warning_threshold: Some(0),
            ..Default::default()
        }),
    );
    let session = temp_session();
    run(&agent, &session, "go").await.0.unwrap();
    assert!(anomaly_reminders(&*session.lock().await).is_empty());
}

#[tokio::test]
async fn subagents_run_with_the_default_thresholds() {
    // 用户把重复阈值调到 1，子 agent 仍按默认的 3 算
    let client = ScriptedClient::new(vec![
        tool_reply("t1", "echo", "{}"),
        tool_reply("t2", "echo", "{}"),
        text_reply("done"),
    ]);
    let agent = echo_agent(
        client,
        AgentConfig {
            subagent: true,
            ..guarded(ModelAnomalyGuardConfig {
                repeated_tool_call_warning_threshold: Some(1),
                ..Default::default()
            })
        },
    );
    let session = temp_session();
    run(&agent, &session, "go").await.0.unwrap();
    assert!(anomaly_reminders(&*session.lock().await).is_empty());
}

#[tokio::test]
async fn an_interrupted_batch_writes_no_warning() {
    let client = ScriptedClient::new(vec![tool_reply("t1", "hang", "{}")]);
    let agent = agent_with(
        client,
        vec![Arc::new(HangTool)],
        Arc::new(AlwaysAllowGate),
        guarded(ModelAnomalyGuardConfig {
            repeated_tool_call_warning_threshold: Some(1),
            tool_call_warning_threshold: Some(1),
            ..Default::default()
        }),
    );
    let session = temp_session();
    let stopping = agent.clone();
    let output = drive(&agent, &session, |event| {
        if matches!(event, AgentEvent::ToolStarted { .. }) {
            stopping.interrupt();
        }
    })
    .await;
    assert_eq!(output.stop_reason, "interrupted");
    let current = session.lock().await;
    assert!(anomaly_reminders(&current).is_empty());
    assert_paired(&current);
}
