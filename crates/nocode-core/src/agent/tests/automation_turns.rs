//! 定时任务接进 turn 循环后的行为：执行轮身份、工具可见性、创建上限的收口。

use super::*;
use crate::automation::service::AutomationService;
use crate::automation::store::test_support::{params, temp_store};
use crate::automation::store::{AutomationStore, CreateOptions};
use crate::automation::tools::cron_tools;
use crate::automation::{ModelSelection, AUTOMATION_CREATE_LIMIT};

const NOW: i64 = 1_777_975_200_000;
const LIMIT_MESSAGE: &str = "Automation creation was not performed because the global retained-task limit of 20 was reached. This limit cannot be recovered automatically in the current turn. Do not list, delete, overwrite, retry, or use another tool. Reply once in the user's language that they must manually delete an existing task on the Automations page and then retry.";
const FALLBACK_EN: &str = "The limit of 20 scheduled tasks has been reached, so no task was created. Manually delete an existing task on the Automations page, then try again.";
const FALLBACK_ZH: &str =
    "定时任务已达到 20 个上限，本次未创建。请前往“自动化”手动删除一个已有任务后重试。";
const CREATE_INPUT: &str = r#"{"cron": "0 9 * * *", "prompt": "p", "title": "t"}"#;

struct Setup {
    _dir: tempfile::TempDir,
    store: Arc<AutomationStore>,
    client: Arc<ScriptedClient>,
    agent: Arc<AgentHandle>,
    session: Arc<Mutex<Session>>,
}

fn setup(script: Vec<Script>) -> Setup {
    let (dir, store, _clock) = temp_store(NOW);
    let gate: Arc<dyn PermissionGate> = Arc::new(AlwaysAllowGate);
    let mut tools: Vec<Arc<dyn nocode_tools::Tool>> = vec![Arc::new(EchoTool)];
    tools.extend(cron_tools(
        AutomationService::new(store.clone()),
        ModelSelection::new("provider", "model"),
        gate.clone(),
    ));
    let client = ScriptedClient::new(script);
    let agent = agent_with(client.clone(), tools, gate, config());
    Setup {
        _dir: dir,
        store,
        client,
        agent,
        session: temp_session(),
    }
}

fn at_limit(script: Vec<Script>) -> Setup {
    let setup = setup(script);
    for index in 0..AUTOMATION_CREATE_LIMIT {
        setup
            .store
            .create(
                &params(&format!("t{index}")),
                CreateOptions {
                    next_run_at: Some(NOW + 60_000),
                    lifecycle_status: None,
                },
            )
            .unwrap();
    }
    setup
}

async fn submit(setup: &Setup, input: UserInput) -> (Result<TurnOutput, String>, Vec<AgentEvent>) {
    let (tx, mut rx) = mpsc::channel(1024);
    let collector = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    });
    let result = setup
        .agent
        .submit_input(setup.session.clone(), input, None, tx)
        .await;
    (result, collector.await.unwrap())
}

async fn tool_names(client: &ScriptedClient, request: usize) -> Vec<String> {
    client.requests.lock().await[request]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

async fn request_count(client: &ScriptedClient) -> usize {
    client.requests.lock().await.len()
}

fn completed_text(events: &[AgentEvent]) -> Option<&str> {
    events.iter().find_map(|event| match event {
        AgentEvent::MessageCompleted { text } => Some(text.as_str()),
        _ => None,
    })
}

async fn tool_results(session: &Arc<Mutex<Session>>) -> Vec<(String, bool)> {
    let session = session.lock().await;
    session
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => Some((content.clone(), *is_error)),
            _ => None,
        })
        .collect()
}

async fn has_tool_use_after_results(session: &Arc<Mutex<Session>>) -> bool {
    let session = session.lock().await;
    let last = session.messages.last().unwrap();
    last.content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
}

#[tokio::test]
async fn ordinary_turns_see_the_mutation_tools_and_not_pause_self() {
    let setup = setup(vec![text_reply("ok")]);
    submit(&setup, UserInput::text("hi")).await.0.unwrap();
    let names = tool_names(&setup.client, 0).await;
    for name in ["CronCreate", "CronList", "CronUpdate", "CronDelete"] {
        assert!(names.iter().any(|tool| tool == name), "{name}: {names:?}");
    }
    assert!(!names.iter().any(|tool| tool == "CronPauseSelf"));
}

#[tokio::test]
async fn automation_turns_see_only_the_read_tool_and_pause_self() {
    let setup = setup(vec![text_reply("ok")]);
    let input = UserInput::text("run").with_automation_id("automation-1");
    submit(&setup, input).await.0.unwrap();
    let names = tool_names(&setup.client, 0).await;
    for name in ["CronList", "CronPauseSelf"] {
        assert!(names.iter().any(|tool| tool == name), "{name}: {names:?}");
    }
    for name in ["CronCreate", "CronUpdate", "CronDelete"] {
        assert!(!names.iter().any(|tool| tool == name), "{name}: {names:?}");
    }
}

#[tokio::test]
async fn the_run_identity_does_not_outlive_its_turn() {
    let setup = setup(vec![text_reply("run"), text_reply("user")]);
    let input = UserInput::text("run").with_automation_id("automation-1");
    submit(&setup, input).await.0.unwrap();
    submit(&setup, UserInput::text("follow up"))
        .await
        .0
        .unwrap();
    let names = tool_names(&setup.client, 1).await;
    assert!(names.iter().any(|tool| tool == "CronCreate"), "{names:?}");
    assert!(
        !names.iter().any(|tool| tool == "CronPauseSelf"),
        "{names:?}"
    );
}

#[tokio::test]
async fn a_hallucinated_mutation_in_a_run_is_refused_at_execution() {
    let setup = setup(vec![
        tool_reply("c1", "CronCreate", CREATE_INPUT),
        text_reply("done"),
    ]);
    let input = UserInput::text("run").with_automation_id("automation-1");
    submit(&setup, input).await.0.unwrap();
    assert_eq!(
        tool_results(&setup.session).await,
        [(
            "CronCreate is not allowed while running a scheduled automation.".to_string(),
            true
        )]
    );
    assert_eq!(setup.store.list(None).unwrap().len(), 0);
}

#[tokio::test]
async fn pause_self_reaches_the_automation_of_the_run() {
    let setup = setup(vec![
        tool_reply("c1", "CronPauseSelf", "{}"),
        text_reply("paused"),
    ]);
    let id = setup
        .store
        .create(
            &crate::automation::AutomationCreateParams {
                workspace_path: std::env::temp_dir().to_string_lossy().into_owned(),
                ..params("t")
            },
            CreateOptions::default(),
        )
        .unwrap()
        .automation_id;
    submit(
        &setup,
        UserInput::text("run").with_automation_id(id.as_str()),
    )
    .await
    .0
    .unwrap();
    let results = tool_results(&setup.session).await;
    assert!(!results[0].1, "{}", results[0].0);
    assert!(results[0].0.contains("\"paused\":true"), "{}", results[0].0);
    let automation = setup.store.get(&id, None).unwrap().unwrap();
    assert_eq!(
        automation.lifecycle_status,
        crate::automation::LifecycleStatus::Paused
    );
}

#[tokio::test]
async fn the_create_limit_leaves_one_text_only_reply() {
    let setup = at_limit(vec![
        tool_reply("c1", "CronCreate", CREATE_INPUT),
        text_reply("请先手动删除一个任务"),
    ]);
    let (result, events) = submit(&setup, UserInput::text("每天提醒我")).await;
    assert_eq!(result.unwrap().stop_reason, "end_turn");
    assert_eq!(completed_text(&events), Some("请先手动删除一个任务"));
    assert_eq!(
        tool_results(&setup.session).await,
        [(LIMIT_MESSAGE.to_string(), true)]
    );
    assert!(!tool_names(&setup.client, 0).await.is_empty());
    assert!(tool_names(&setup.client, 1).await.is_empty(), "工具已关闭");
    assert_eq!(request_count(&setup.client).await, 2);
}

#[tokio::test]
async fn later_calls_of_the_step_are_cancelled_after_the_limit() {
    let setup = at_limit(vec![
        Script::Events(vec![
            StreamEvent::ToolUseStart {
                id: "c1".into(),
                name: "CronCreate".into(),
            },
            StreamEvent::ToolInputDelta {
                id: "c1".into(),
                json: CREATE_INPUT.into(),
            },
            StreamEvent::ToolUseStart {
                id: "c2".into(),
                name: "echo".into(),
            },
            StreamEvent::ToolInputDelta {
                id: "c2".into(),
                json: "{}".into(),
            },
            StreamEvent::ToolUseStart {
                id: "c3".into(),
                name: "CronList".into(),
            },
            StreamEvent::ToolInputDelta {
                id: "c3".into(),
                json: "{}".into(),
            },
            stop(StopReason::ToolUse),
        ]),
        text_reply("done"),
    ]);
    let (_, events) = submit(&setup, UserInput::text("hi")).await;
    let cancelled = "Tool cancelled because a previous tool result requested a turn stop.";
    assert_eq!(
        tool_results(&setup.session).await,
        [
            (LIMIT_MESSAGE.to_string(), true),
            (cancelled.to_string(), true),
            (cancelled.to_string(), true),
        ],
        "每个 tool_use 都有结果，顺序不变"
    );
    let finished = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::ToolFinished { .. }))
        .count();
    assert_eq!(finished, 3);
}

#[tokio::test]
async fn other_failures_of_create_keep_the_loop_going() {
    let setup = setup(vec![
        tool_reply(
            "c1",
            "CronCreate",
            r#"{"cron": "nonsense", "prompt": "p", "title": "t"}"#,
        ),
        text_reply("retrying"),
    ]);
    submit(&setup, UserInput::text("hi")).await.0.unwrap();
    assert!(!tool_names(&setup.client, 1).await.is_empty());
}

#[tokio::test]
async fn hallucinated_tool_calls_after_the_limit_are_replaced_by_the_fallback() {
    let setup = at_limit(vec![
        tool_reply("c1", "CronCreate", CREATE_INPUT),
        tool_reply("c2", "CronDelete", r#"{"id": "x"}"#),
    ]);
    let (result, events) = submit(&setup, UserInput::text("每天提醒我")).await;
    assert_eq!(result.unwrap().stop_reason, "end_turn");
    assert_eq!(completed_text(&events), Some(FALLBACK_ZH));
    assert_eq!(
        setup.store.list(None).unwrap().len(),
        AUTOMATION_CREATE_LIMIT as usize
    );
    assert_eq!(
        tool_results(&setup.session).await.len(),
        1,
        "幻觉调用不进执行器"
    );
    assert!(
        !has_tool_use_after_results(&setup.session).await,
        "历史里不留悬空的 tool_use"
    );
}

#[tokio::test]
async fn an_empty_reply_after_the_limit_gets_the_fallback_without_retrying() {
    let setup = at_limit(vec![
        tool_reply("c1", "CronCreate", CREATE_INPUT),
        Script::Events(vec![stop(StopReason::EndTurn)]),
    ]);
    let (result, events) = submit(&setup, UserInput::text("remind me")).await;
    result.unwrap();
    assert_eq!(completed_text(&events), Some(FALLBACK_EN));
    let streamed: String = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::TextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(streamed, FALLBACK_EN, "界面靠增量显示");
    assert_eq!(
        setup.session.lock().await.messages.last().unwrap().text(),
        FALLBACK_EN
    );
}

#[tokio::test]
async fn a_rejected_reply_after_the_limit_still_tells_the_user() {
    let setup = at_limit(vec![
        tool_reply("c1", "CronCreate", CREATE_INPUT),
        Script::OpenError(ProviderError::Http {
            status: 400,
            body: "Requests which include tool_use blocks must define tools".into(),
        }),
    ]);
    let (result, events) = submit(&setup, UserInput::text("remind me")).await;
    assert_eq!(result.unwrap().stop_reason, "end_turn");
    assert_eq!(completed_text(&events), Some(FALLBACK_EN));
    assert_eq!(request_count(&setup.client).await, 2);
    assert!(failed_code(&events).is_none());
}

#[tokio::test]
async fn hitting_max_tokens_after_the_limit_does_not_continue() {
    let setup = at_limit(vec![
        tool_reply("c1", "CronCreate", CREATE_INPUT),
        Script::Events(vec![
            StreamEvent::TextDelta("partial".into()),
            stop(StopReason::MaxTokens),
        ]),
    ]);
    let (result, events) = submit(&setup, UserInput::text("hi")).await;
    result.unwrap();
    assert_eq!(completed_text(&events), Some("partial"));
    assert_eq!(request_count(&setup.client).await, 2, "不再续写");
}

#[tokio::test]
async fn the_next_turn_gets_its_tools_back() {
    let setup = at_limit(vec![
        tool_reply("c1", "CronCreate", CREATE_INPUT),
        text_reply("limit"),
        text_reply("back"),
    ]);
    submit(&setup, UserInput::text("hi")).await.0.unwrap();
    submit(&setup, UserInput::text("again")).await.0.unwrap();
    assert!(!tool_names(&setup.client, 2).await.is_empty());
}
