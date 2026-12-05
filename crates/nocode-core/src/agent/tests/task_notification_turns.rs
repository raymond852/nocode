//! 后台任务通知与子 agent 回信进入会话：运行中的一轮在工具批次之后取走，空闲时整批开一轮；
//! 子 agent 收到的父 agent 消息同样在工具批次或文本回复之后送达。

use super::*;
use nocode_tools::{
    NotificationKind, TaskCompletion, TaskNotification, TaskSnapshot, TaskStatus, TASK_TYPE_AGENT,
    TASK_TYPE_BASH,
};

/// 执行时有一个后台命令恰好结束。
struct FinishesBackgroundTask;

#[async_trait]
impl nocode_tools::Tool for FinishesBackgroundTask {
    fn name(&self) -> &'static str {
        "finish_task"
    }
    fn description(&self) -> &'static str {
        "finish_task"
    }
    fn input_schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    fn permission(&self) -> nocode_tools::PermissionKind {
        nocode_tools::PermissionKind::ReadOnly
    }
    async fn execute(
        &self,
        _input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> nocode_tools::ToolOutcome {
        let mut task = TaskSnapshot::new("exec_bg", TASK_TYPE_BASH, "build");
        task.session_id = ctx.session_id.clone();
        ctx.tasks.register(task, None);
        let mut completion = TaskCompletion::new(TaskStatus::Completed);
        completion.exit_code = Some(0);
        ctx.tasks.finish("exec_bg", completion);
        nocode_tools::ToolOutcome::ok("started")
    }
}

fn texts_of(request: &CompletionRequest) -> Vec<String> {
    request.messages.iter().map(Message::text).collect()
}

#[tokio::test]
async fn running_turns_take_notifications_after_a_tool_batch() {
    let client = ScriptedClient::new(vec![
        tool_reply("c1", "finish_task", "{}"),
        text_reply("done"),
    ]);
    let agent = agent(client.clone(), vec![Arc::new(FinishesBackgroundTask)]);
    let session = temp_session();
    let (result, _) = run(&agent, &session, "go").await;
    assert_eq!(result.unwrap().stop_reason, "end_turn");

    let tasks = &agent.tool_context().tasks;
    assert!(!tasks.has_pending_notifications(None));
    let history = session.lock().await;
    let steer = history
        .messages
        .iter()
        .position(|m| {
            m.meta.source.as_deref() == Some(crate::incoming::SOURCE_TASK_NOTIFICATION_STEER)
        })
        .expect("notification in history");
    assert!(reminders::is_tool_result_message(
        &history.messages[steer - 1]
    ));
    assert!(history.messages[steer]
        .text()
        .starts_with("<task-notification>\n<task-id>exec_bg</task-id>"));

    let requests = client.requests.lock().await;
    let second = texts_of(&requests[1]).join("\n");
    assert!(
        second.contains("[SYSTEM NOTIFICATION - NOT USER INPUT]"),
        "{second}"
    );
    assert!(
        second.contains("Background command \"build\" completed (exit code 0)"),
        "{second}"
    );
    // 第一次请求之前没有可取的通知
    assert!(!texts_of(&requests[0])
        .join("\n")
        .contains("task-notification"));
}

#[tokio::test]
async fn idle_notifications_open_a_model_only_turn() {
    let client = ScriptedClient::new(vec![text_reply("noted")]);
    let agent = agent(client.clone(), vec![]);
    let session = temp_session();
    let (tx, mut rx) = mpsc::channel(64);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let queued = |kind, text: &str| TaskNotification {
        task_id: "t".into(),
        session_id: None,
        text: text.into(),
        kind,
    };
    let notifications = vec![
        queued(
            NotificationKind::Task,
            "<task-notification>one</task-notification>",
        ),
        queued(NotificationKind::Task, "two"),
        queued(
            NotificationKind::SubagentMessage,
            "<subagent-message>progress</subagent-message>",
        ),
    ];
    let output = agent
        .submit_task_notifications(session.clone(), notifications, tx)
        .await
        .unwrap();
    drain.await.unwrap();
    assert_eq!(output.stop_reason, "end_turn");

    let history = session.lock().await;
    let input = &history.messages[0];
    assert_eq!(
        input.meta.source.as_deref(),
        Some(crate::incoming::SOURCE_TASK_NOTIFICATION)
    );
    assert_eq!(input.content.len(), 2);
    assert_eq!(
        history.messages[1].meta.source.as_deref(),
        Some(crate::incoming::SOURCE_SUBAGENT_REPLY)
    );
    // 不是用户键入的输入：不能回退或编辑
    assert!(!crate::rewind::is_rewindable_prompt(input));
    assert!(!crate::rewind::is_rewindable_prompt(&history.messages[1]));

    let requests = client.requests.lock().await;
    let first = &requests[0].messages;
    assert_eq!(
        first.len(),
        2,
        "no input attachments on the first request: {:?}",
        texts_of(&requests[0])
    );
    let text = first[0].text();
    assert!(
        text.starts_with("<system-reminder>\n[SYSTEM NOTIFICATION - NOT USER INPUT]"),
        "{text}"
    );
    assert!(
        text.contains("<task-notification>one</task-notification>"),
        "{text}"
    );
    let reply = first[1].text();
    assert!(
        reply.starts_with("Another NoCode session sent a message:\n<subagent-message>progress</subagent-message>\n\n"),
        "{reply}"
    );
}

/// 执行时父 agent 正好发来一条消息（SendMessage 写进这个子 agent 的收件箱）。
struct CoordinatorWritesMidBatch;

#[async_trait]
impl nocode_tools::Tool for CoordinatorWritesMidBatch {
    fn name(&self) -> &'static str {
        "work"
    }
    fn description(&self) -> &'static str {
        "work"
    }
    fn input_schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    fn permission(&self) -> nocode_tools::PermissionKind {
        nocode_tools::PermissionKind::ReadOnly
    }
    async fn execute(
        &self,
        _input: &serde_json::Value,
        ctx: &ToolContext,
    ) -> nocode_tools::ToolOutcome {
        ctx.tasks
            .deliver_to_agent("agent_child", "focus on the tests".into())
            .unwrap();
        nocode_tools::ToolOutcome::ok("worked")
    }
}

/// 子 agent：会话 id 登记成 `agent_child` 任务的子会话。
async fn child_agent(
    client: Arc<ScriptedClient>,
    tools: Vec<Arc<dyn nocode_tools::Tool>>,
) -> (Arc<AgentHandle>, Arc<Mutex<Session>>) {
    let agent = agent_with(
        client,
        tools,
        Arc::new(AlwaysAllowGate),
        AgentConfig {
            subagent: true,
            ..config()
        },
    );
    let session = temp_session();
    let mut task = TaskSnapshot::new("agent_child", TASK_TYPE_AGENT, "child");
    task.session_id = Some("parent".into());
    task.child_session_id = Some(session.lock().await.id.clone());
    agent.tool_context().tasks.register(task, None);
    (agent, session)
}

#[tokio::test]
async fn subagents_take_coordinator_messages_after_a_tool_batch() {
    let client = ScriptedClient::new(vec![tool_reply("c1", "work", "{}"), text_reply("done")]);
    let (agent, session) =
        child_agent(client.clone(), vec![Arc::new(CoordinatorWritesMidBatch)]).await;
    let (result, _) = run(&agent, &session, "go").await;
    assert_eq!(result.unwrap().stop_reason, "end_turn");

    let history = session.lock().await;
    let steer = history
        .messages
        .iter()
        .position(|m| m.meta.source.as_deref() == Some(crate::incoming::SOURCE_COORDINATOR_STEER))
        .expect("coordinator message in history");
    assert!(reminders::is_tool_result_message(
        &history.messages[steer - 1]
    ));
    let requests = client.requests.lock().await;
    let second = texts_of(&requests[1]).join("\n");
    assert!(
        second.contains("The coordinator sent a message while you were working:\nfocus on the tests\n\nAddress this before completing your current task."),
        "{second}"
    );
}

#[tokio::test]
async fn a_coordinator_message_after_the_reply_continues_the_turn() {
    let client = ScriptedClient::new(vec![
        text_reply("first answer"),
        text_reply("second answer"),
    ]);
    let (agent, session) = child_agent(client.clone(), vec![]).await;
    agent
        .tool_context()
        .tasks
        .deliver_to_agent("agent_child", "also check docs".into())
        .unwrap();
    let (result, events) = run(&agent, &session, "go").await;
    assert_eq!(result.unwrap().stop_reason, "end_turn");
    let finals: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageCompleted { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(finals, ["second answer"]);
    let requests = client.requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert!(texts_of(&requests[1])
        .join("\n")
        .contains("also check docs"));
}

#[tokio::test]
async fn main_agents_ignore_agent_inboxes() {
    let client = ScriptedClient::new(vec![text_reply("only answer")]);
    let agent = agent(client.clone(), vec![]);
    let session = temp_session();
    let mut task = TaskSnapshot::new("agent_child", TASK_TYPE_AGENT, "child");
    task.child_session_id = Some(session.lock().await.id.clone());
    agent.tool_context().tasks.register(task, None);
    agent
        .tool_context()
        .tasks
        .deliver_to_agent("agent_child", "not for you".into())
        .unwrap();
    let (result, _) = run(&agent, &session, "go").await;
    assert_eq!(result.unwrap().stop_reason, "end_turn");
    assert_eq!(client.requests.lock().await.len(), 1);
}
