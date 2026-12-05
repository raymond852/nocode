//! Agent 工具：前台、后台、停止与看门狗。子 agent 的模型请求走脚本化客户端。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use nocode_providers::client::EventStream;
use nocode_providers::{
    CompletionRequest, ModelClient, ProviderError, StopReason, StreamEvent, Usage,
};
use nocode_tools::{
    DeferredToolSpec, PermissionKind, TaskStatus, Tool, ToolContext, ToolOutcome, STOPPED_BY_MODEL,
};
use serde_json::json;
use tokio::sync::Notify;

use super::*;
use crate::permission::AlwaysAllowGate;

enum Reply {
    Text(&'static str),
    /// 等 `release` 之后再回复。
    Held(&'static str),
    /// 永远不回。
    Hang,
    /// 调一个工具。
    Tool(&'static str, Value),
}

#[derive(Default)]
struct Client {
    script: StdMutex<VecDeque<Reply>>,
    release: Arc<Notify>,
    requests: StdMutex<Vec<CompletionRequest>>,
}

impl Client {
    fn new(script: Vec<Reply>) -> Arc<Self> {
        Arc::new(Self {
            script: StdMutex::new(script.into()),
            ..Default::default()
        })
    }
}

fn reply_events(text: &str) -> Vec<Result<StreamEvent, ProviderError>> {
    vec![
        Ok(StreamEvent::TextDelta(text.to_string())),
        Ok(StreamEvent::MessageStop {
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 7,
                output_tokens: 3,
                ..Usage::default()
            },
        }),
    ]
}

#[async_trait]
impl ModelClient for Client {
    async fn stream(&self, req: &CompletionRequest) -> Result<EventStream, ProviderError> {
        let mut recorded = req.clone();
        recorded.retry_status = None;
        self.requests.lock().unwrap().push(recorded);
        let reply = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Reply::Text("ok"));
        Ok(match reply {
            Reply::Text(text) => Box::pin(futures::stream::iter(reply_events(text))),
            Reply::Held(text) => {
                let release = self.release.clone();
                Box::pin(
                    futures::stream::once(async move { release.notified().await })
                        .flat_map(move |_| futures::stream::iter(reply_events(text))),
                )
            }
            Reply::Hang => Box::pin(futures::stream::pending()),
            Reply::Tool(name, input) => Box::pin(futures::stream::iter(vec![
                Ok(StreamEvent::ToolUseStart {
                    id: format!("child_{name}"),
                    name: name.into(),
                }),
                Ok(StreamEvent::ToolInputDelta {
                    id: format!("child_{name}"),
                    json: input.to_string(),
                }),
                Ok(StreamEvent::MessageStop {
                    stop_reason: StopReason::ToolUse,
                    usage: Usage::default(),
                }),
            ])),
        })
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    client: Arc<Client>,
    tool: AgentTool,
    ctx: ToolContext,
}

fn fixture(script: Vec<Reply>) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::new(script);
    let base: Vec<Arc<dyn nocode_tools::Tool>> =
        vec![Arc::new(nocode_tools::todo::TodoWriteTool)];
    let config = AgentConfig {
        model: "test-model".into(),
        ..AgentConfig::default()
    };
    let tool = AgentTool::new(
        client.clone(),
        base,
        Arc::new(AlwaysAllowGate),
        builtin_profiles(),
        config,
    )
    .with_sessions_dir(dir.path().join("subagents"));
    let mut ctx = ToolContext::new(dir.path()).with_storage_dir(dir.path().join("store"));
    ctx.session_id = Some("parent-session".into());
    let ctx = ctx.for_call("call_agent");
    Fixture {
        dir,
        client,
        tool,
        ctx,
    }
}

async fn wait_for_status(
    tasks: &nocode_tools::TaskRegistry,
    id: &str,
    status: TaskStatus,
) -> nocode_tools::TaskSnapshot {
    for _ in 0..200 {
        if let Some(task) = tasks.get(id).filter(|task| task.status == status) {
            return task;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("task {id} never reached {status:?}: {:?}", tasks.get(id));
}

fn agent_id_of(output: &str) -> String {
    let start = output.find("agentId: ").expect("agentId line") + "agentId: ".len();
    output[start..]
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn foreground_runs_hand_back_a_framed_report_with_usage() {
    let fx = fixture(vec![Reply::Text("Found it in src/lib.rs")]);
    let input = json!({"description": "find it", "prompt": "Where is X?"});
    let outcome = fx.tool.execute(&input, &fx.ctx).await;
    assert!(outcome.ok, "{}", outcome.output);
    assert!(
        outcome.output.starts_with("[Subagent hand-back] "),
        "{}",
        outcome.output
    );
    assert!(
        outcome.output.contains("\n  Found it in src/lib.rs\n"),
        "{}",
        outcome.output
    );
    assert!(
        outcome
            .output
            .contains("<usage>subagent_tokens: 10\ntool_uses: 0\nduration_ms: "),
        "{}",
        outcome.output
    );

    let agent_id = agent_id_of(&outcome.output);
    assert!(agent_id.starts_with("agent_"), "{agent_id}");
    let task = fx.ctx.tasks.get(&agent_id).unwrap();
    assert_eq!(task.status, TaskStatus::Completed);
    assert_eq!(task.tool_use_id.as_deref(), Some("call_agent"));
    assert_eq!(task.session_id.as_deref(), Some("parent-session"));
    // 前台结果已经交给模型，不再排通知
    assert!(!fx.ctx.tasks.has_pending_notifications(None));
    let output_file = task.output_file.unwrap();
    assert!(output_file.starts_with(
        fx.dir
            .path()
            .join("store")
            .join("cli")
            .join("agents")
            .join("parent-session")
    ));
    assert_eq!(
        std::fs::read_to_string(&output_file).unwrap(),
        "Found it in src/lib.rs"
    );
    let meta: Value = serde_json::from_str(
        &std::fs::read_to_string(output_file.with_file_name("metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(meta["status"], "completed");
    assert_eq!(meta["parentToolUseId"], "call_agent");
    assert_eq!(meta["totalToolUseCount"], 0);

    // 子 agent 用自己的 system，不带 Agent 工具
    let requests = fx.client.requests.lock().unwrap();
    assert!(requests[0].tools.iter().all(|tool| tool.name != "Agent"));
}

#[tokio::test]
async fn agents_in_one_batch_run_side_by_side() {
    let fx = fixture(vec![Reply::Held("first"), Reply::Held("second")]);
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(fx.tool)];
    let gate: Arc<dyn crate::permission::PermissionGate> = Arc::new(AlwaysAllowGate);
    let (tx, mut rx) = tokio::sync::mpsc::channel(256);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let calls = ["a", "b"]
        .into_iter()
        .map(|id| crate::model_step::PendingCall {
            id: id.into(),
            name: "Agent".into(),
            input: json!({"description": "look", "prompt": "Where is X?"}),
            input_error: None,
        })
        .collect();
    let ctx = fx.ctx.clone();
    let batch = tokio::spawn(async move {
        let cancel = tokio_util::sync::CancellationToken::new();
        crate::tool_batch::run_batch(&tools, &gate, &ctx, &tx, &cancel, 10, calls).await
    });
    // 两个子代理都已经向模型发出请求，才放行回复：串行的话第二个要等第一个结束
    for _ in 0..200 {
        if fx.client.requests.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fx.client.requests.lock().unwrap().len(), 2);
    // 一直放行到这批结束：放行只存得下一次，还没开始等的那个要靠后面的
    for _ in 0..500 {
        if batch.is_finished() {
            break;
        }
        fx.client.release.notify_one();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(batch.is_finished(), "the batch never finished");
    let outcome = batch.await.unwrap();
    let reports: Vec<String> = outcome
        .results
        .iter()
        .map(|block| match block {
            nocode_providers::ContentBlock::ToolResult { content, .. } => content.clone(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(reports.len(), 2);
    assert!(reports.iter().any(|r| r.contains("first")), "{reports:?}");
    assert!(reports.iter().any(|r| r.contains("second")), "{reports:?}");
    assert_ne!(agent_id_of(&reports[0]), agent_id_of(&reports[1]));
}

#[tokio::test]
async fn long_reports_are_saved_whole_and_the_model_gets_a_preview() {
    let long: &'static str = Box::leak("finding\n".repeat(16_000).into_boxed_str());
    let fx = fixture(vec![Reply::Text(long)]);
    let input = json!({"description": "find it", "prompt": "Where is X?"});
    let outcome = fx.tool.execute(&input, &fx.ctx).await;
    assert!(outcome.ok, "{}", outcome.output);
    let full = outcome.output.clone();
    assert!(full.len() > MAX_AGENT_MODEL_BYTES);
    let shown = nocode_tools::apply_result_budget(
        "Agent",
        outcome,
        &fx.tool.result_budget(),
        &fx.ctx,
        "call_agent",
    );
    assert!(
        shown
            .output
            .starts_with("<persisted-output>\nOutput too large ("),
        "{}",
        &shown.output[..200]
    );
    assert!(shown.output.len() < 4_000);
    let saved = shown
        .output
        .lines()
        .nth(1)
        .and_then(|line| line.split("Full output saved to: ").nth(1))
        .unwrap();
    assert_eq!(std::fs::read_to_string(saved).unwrap(), full);
}

#[tokio::test]
async fn background_runs_return_a_receipt_and_queue_one_notification() {
    let fx = fixture(vec![Reply::Held("Background findings")]);
    let input = json!({"description": "dig", "prompt": "Dig deep", "run_in_background": true});
    let outcome = fx.tool.execute(&input, &fx.ctx).await;
    assert!(outcome.ok, "{}", outcome.output);
    assert!(is_async_launch(&outcome.output), "{}", outcome.output);
    // 父 agent 没有 Read / Bash：不给输出文件路径
    assert!(
        !outcome.output.contains("output_file:"),
        "{}",
        outcome.output
    );
    let agent_id = agent_id_of(&outcome.output);
    let running = fx.ctx.tasks.get(&agent_id).unwrap();
    assert_eq!(running.status, TaskStatus::Running);
    assert!(running.background);

    // 父轮结束不影响后台运行
    fx.ctx.cancel.cancel();
    fx.client.release.notify_one();
    let done = wait_for_status(&fx.ctx.tasks, &agent_id, TaskStatus::Completed).await;
    assert_eq!(done.result.as_deref(), Some("Background findings"));
    let notifications = fx.ctx.tasks.drain_notifications(Some("parent-session"));
    assert_eq!(notifications.len(), 1);
    let text = &notifications[0].text;
    assert!(
        text.contains("<tool-use-id>call_agent</tool-use-id>"),
        "{text}"
    );
    assert!(
        text.contains("<summary>Agent \"dig\" finished</summary>"),
        "{text}"
    );
    assert!(
        text.contains("<result>Background findings</result>"),
        "{text}"
    );
    assert!(
        text.contains("<usage><subagent_tokens>10</subagent_tokens><tool_uses>0</tool_uses>"),
        "{text}"
    );
}

#[tokio::test]
async fn stopping_a_background_agent_reports_who_stopped_it() {
    let fx = fixture(vec![Reply::Hang]);
    let input = json!({"description": "spin", "prompt": "Spin", "run_in_background": true});
    let outcome = fx.tool.execute(&input, &fx.ctx).await;
    let agent_id = agent_id_of(&outcome.output);
    fx.ctx
        .tasks
        .stop_by(&agent_id, Some(STOPPED_BY_MODEL))
        .unwrap();
    let stopped = wait_for_status(&fx.ctx.tasks, &agent_id, TaskStatus::Killed).await;
    assert_eq!(
        stopped.error.as_deref(),
        Some("Background agent task stopped.")
    );
    let text = fx.ctx.tasks.drain_notifications(None).remove(0).text;
    assert!(text.contains("<status>killed</status>"), "{text}");
    assert!(text.contains("was stopped by NoCode"), "{text}");
    assert_eq!(
        std::fs::read_to_string(stopped.output_file.unwrap()).unwrap(),
        "Background agent task stopped.\n"
    );
}

#[tokio::test]
async fn an_inactive_foreground_agent_fails() {
    let mut fx = fixture(vec![Reply::Hang]);
    fx.tool = fx.tool.with_inactivity_timeout(Duration::from_millis(100));
    let input = json!({"description": "stall", "prompt": "Stall"});
    let outcome = fx.tool.execute(&input, &fx.ctx).await;
    assert!(!outcome.ok);
    assert_eq!(
        outcome.output,
        "subagent failed: Subagent was inactive for 100ms"
    );
    let task = fx.ctx.tasks.list().pop().unwrap();
    assert_eq!(task.status, TaskStatus::Failed);
    assert!(!fx.ctx.tasks.has_pending_notifications(None));
}

#[tokio::test]
async fn task_output_waits_for_a_background_agent_and_takes_its_notification() {
    let fx = fixture(vec![Reply::Held("late report")]);
    let input = json!({"description": "late", "prompt": "Late", "run_in_background": true});
    let agent_id = agent_id_of(&fx.tool.execute(&input, &fx.ctx).await.output);
    let release = fx.client.release.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        release.notify_one();
    });
    let read = nocode_tools::task_output::TaskOutputTool
        .execute(
            &json!({"task_id": agent_id, "block": true, "timeout": 5000}),
            &fx.ctx,
        )
        .await;
    assert!(read.ok, "{}", read.output);
    assert!(read.output.contains("late report"), "{}", read.output);
    // 模型已经拿到结果：不再发完成通知
    assert!(!fx.ctx.tasks.has_pending_notifications(None));
}

#[tokio::test]
async fn task_stop_ends_a_foreground_agent_without_a_notification() {
    let fx = fixture(vec![Reply::Hang]);
    let tool = Arc::new(fx.tool);
    let ctx = fx.ctx.clone();
    let running = {
        let tool = tool.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            tool.execute(&json!({"description": "fg", "prompt": "Wait"}), &ctx)
                .await
        })
    };
    let mut agent_id = None;
    for _ in 0..200 {
        agent_id = ctx.tasks.list().first().map(|task| task.task_id.clone());
        if agent_id.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let agent_id = agent_id.expect("foreground agent registered");
    let stopped = nocode_tools::task_stop::TaskStopTool
        .execute(&json!({"task_id": agent_id}), &ctx)
        .await;
    assert!(stopped.ok, "{}", stopped.output);
    assert!(stopped.output.contains(&format!(
        "Successfully stopped task: {agent_id} (local_agent)"
    )));
    let outcome = running.await.unwrap();
    assert!(!outcome.ok);
    assert_eq!(outcome.output, "subagent was interrupted");
    assert_eq!(ctx.tasks.get(&agent_id).unwrap().status, TaskStatus::Killed);
    assert!(!ctx.tasks.has_pending_notifications(None));
}

/// 请求里的全部文字，含工具结果。
fn request_texts(request: &CompletionRequest) -> String {
    request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            nocode_providers::ContentBlock::Text { text } => Some(text.as_str()),
            nocode_providers::ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn send_message_reaches_a_running_agent_before_it_finishes() {
    let fx = fixture(vec![Reply::Held("first take"), Reply::Text("revised take")]);
    let input = json!({"description": "dig", "prompt": "Dig", "run_in_background": true});
    let agent_id = agent_id_of(&fx.tool.execute(&input, &fx.ctx).await.output);
    let send = fx.tool.send_message_tool();
    let sent = send
        .execute(
            &json!({"to": agent_id, "summary": "pivot", "message": "change of plans"}),
            &fx.ctx.for_call("call_send"),
        )
        .await;
    assert!(sent.ok, "{}", sent.output);
    assert!(sent.output.starts_with("Message msg_"), "{}", sent.output);
    assert!(
        sent.output.ends_with(&format!(
            " was sent to its active turn for local agent {agent_id}."
        )),
        "{}",
        sent.output
    );

    fx.client.release.notify_one();
    let done = wait_for_status(&fx.ctx.tasks, &agent_id, TaskStatus::Completed).await;
    // 第一次回复之后消息送达，同一轮接着跑
    assert_eq!(done.result.as_deref(), Some("revised take"));
    let requests = fx.client.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let second = request_texts(&requests[1]);
    assert!(
        second.contains("The coordinator sent a message while you were working:\nchange of plans"),
        "{second}"
    );
    // summary 只做预览，不发给子 agent
    assert!(!second.contains("pivot"), "{second}");
}

#[tokio::test]
async fn send_message_resumes_a_finished_agent_in_the_background() {
    let fx = fixture(vec![
        Reply::Text("first report"),
        Reply::Held("follow-up report"),
    ]);
    let first = fx
        .tool
        .execute(
            &json!({"description": "survey", "prompt": "Survey the repo"}),
            &fx.ctx,
        )
        .await;
    let agent_id = agent_id_of(&first.output);
    let send = fx.tool.send_message_tool();
    let ctx = fx.ctx.for_call("call_send");
    let sent = send
        .execute(
            &json!({"to": agent_id, "message": "now check the tests"}),
            &ctx,
        )
        .await;
    assert!(sent.ok, "{}", sent.output);
    let output_file = fx.ctx.tasks.get(&agent_id).unwrap().output_file.unwrap();
    assert_eq!(
        sent.output,
        format!(
            "Agent \"{agent_id}\" was stopped (completed); resumed it in the background with your message. You'll be notified when it finishes. Output: {}",
            output_file.display()
        )
    );
    let running = fx.ctx.tasks.get(&agent_id).unwrap();
    assert_eq!(running.status, TaskStatus::Running);
    assert!(running.background);
    assert_eq!(running.description, "survey");
    assert_eq!(running.tool_use_id.as_deref(), Some("call_send"));
    let meta: Value = serde_json::from_str(
        &std::fs::read_to_string(output_file.with_file_name("metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(meta["status"], "running");
    assert!(meta["resumedFromMessageId"]
        .as_str()
        .unwrap()
        .starts_with("msg_"));

    fx.client.release.notify_one();
    let done = wait_for_status(&fx.ctx.tasks, &agent_id, TaskStatus::Completed).await;
    assert_eq!(done.result.as_deref(), Some("follow-up report"));
    let text = fx
        .ctx
        .tasks
        .drain_notifications(Some("parent-session"))
        .remove(0)
        .text;
    assert!(
        text.contains("<tool-use-id>call_send</tool-use-id>"),
        "{text}"
    );
    assert!(text.contains("<result>follow-up report</result>"), "{text}");
    // 恢复的一轮带着之前的转录
    let requests = fx.client.requests.lock().unwrap();
    let resumed = request_texts(&requests[1]);
    assert!(
        resumed.contains("Survey the repo") && resumed.contains("first report"),
        "{resumed}"
    );
    assert!(resumed.contains("now check the tests"), "{resumed}");
}

#[tokio::test]
async fn send_message_refuses_targets_it_does_not_own() {
    let fx = fixture(vec![]);
    let send = fx.tool.send_message_tool();
    let unknown = send
        .execute(&json!({"to": "../../etc/passwd", "message": "hi"}), &fx.ctx)
        .await;
    assert_eq!(
        unknown.output,
        "No active local_agent task found for target ../../etc/passwd."
    );

    let mut bash =
        nocode_tools::TaskSnapshot::new("exec_1", nocode_tools::TASK_TYPE_BASH, "build");
    bash.session_id = Some("parent-session".into());
    fx.ctx.tasks.register(bash, None);
    let bash = send
        .execute(&json!({"to": "exec_1", "message": "hi"}), &fx.ctx)
        .await;
    assert_eq!(
        bash.output,
        "No active local_agent task found for target exec_1."
    );

    let mut foreign =
        nocode_tools::TaskSnapshot::new("agent_other", nocode_tools::TASK_TYPE_AGENT, "x");
    foreign.session_id = Some("another-session".into());
    fx.ctx.tasks.register(foreign, None);
    let foreign = send
        .execute(&json!({"to": "agent_other", "message": "hi"}), &fx.ctx)
        .await;
    assert_eq!(
        foreign.output,
        "No active local_agent task found for target agent_other."
    );
}

#[tokio::test]
async fn resuming_needs_the_profile_and_a_readable_transcript() {
    let fx = fixture(vec![]);
    let send = fx.tool.send_message_tool();
    let finished = |id: &str, agent_type: &str, child: &str| {
        let mut task = nocode_tools::TaskSnapshot::new(id, nocode_tools::TASK_TYPE_AGENT, "old");
        task.session_id = Some("parent-session".into());
        task.agent_type = Some(agent_type.into());
        task.child_session_id = Some(child.into());
        fx.ctx.tasks.register(task, None);
        fx.ctx
            .tasks
            .finish(id, nocode_tools::TaskCompletion::new(TaskStatus::Failed));
    };
    finished("agent_ghost", "ghost", "c1");
    let ghost = send
        .execute(&json!({"to": "agent_ghost", "message": "hi"}), &fx.ctx)
        .await;
    assert!(ghost.ok);
    assert_eq!(
        ghost.output,
        "Cannot resume local agent agent_ghost: profile ghost is unavailable."
    );

    // 子会话 id 拼不出目录外的路径
    std::fs::write(fx.dir.path().join("escape.jsonl"), "{}").unwrap();
    finished("agent_evil", GENERAL_PURPOSE, "../escape");
    let evil = send
        .execute(&json!({"to": "agent_evil", "message": "hi"}), &fx.ctx)
        .await;
    assert!(!evil.ok);
    assert_eq!(evil.output, "No transcript found for agent agent_evil");
    assert_eq!(
        fx.ctx.tasks.get("agent_evil").unwrap().status,
        TaskStatus::Failed
    );

    finished("agent_lost", GENERAL_PURPOSE, "missing-session");
    let lost = send
        .execute(&json!({"to": "agent_lost", "message": "hi"}), &fx.ctx)
        .await;
    assert_eq!(lost.output, "No transcript found for agent agent_lost");
}

#[tokio::test]
async fn subagents_reply_to_the_coordinator_through_the_parent_queue() {
    let fx = fixture(vec![
        Reply::Tool(
            "RespondToCoordinator",
            json!({"summary": "halfway", "message": "found 3 files"}),
        ),
        Reply::Text("all done"),
    ]);
    let outcome = fx
        .tool
        .execute(&json!({"description": "scan", "prompt": "Scan"}), &fx.ctx)
        .await;
    assert!(outcome.ok, "{}", outcome.output);
    let agent_id = agent_id_of(&outcome.output);

    let queued = fx.ctx.tasks.drain_notifications(Some("parent-session"));
    assert_eq!(
        queued.len(),
        1,
        "foreground completion stays quiet: {queued:?}"
    );
    assert_eq!(
        queued[0].kind,
        nocode_tools::NotificationKind::SubagentMessage
    );
    assert_eq!(
        queued[0].text,
        format!("<subagent-message>\n<agent-id>{agent_id}</agent-id>\n<agent-type>general-purpose</agent-type>\n<summary>halfway</summary>\n<message>found 3 files</message>\n</subagent-message>")
    );
    let requests = fx.client.requests.lock().unwrap();
    assert!(requests[0]
        .tools
        .iter()
        .any(|tool| tool.name == "RespondToCoordinator"));
    let second = request_texts(&requests[1]);
    assert!(second.contains("was queued for the coordinator. Continue the current task unless the coordinator explicitly changed or ended it."), "{second}");
}

#[tokio::test]
async fn respond_to_coordinator_needs_a_coordinator() {
    let fx = fixture(vec![]);
    let input = json!({"summary": "s", "message": "m"});
    let outside = RespondToCoordinatorTool.execute(&input, &fx.ctx).await;
    assert!(!outside.ok);
    assert_eq!(
        outside.output,
        "Coordinator response port is not configured for RespondToCoordinator"
    );
    // 子 agent 作用域里也要找得到自己的任务
    let mut orphan = fx.ctx.isolated();
    orphan.session_id = Some("unregistered-child".into());
    let orphan = RespondToCoordinatorTool.execute(&input, &orphan).await;
    assert_eq!(
        orphan.output,
        "Coordinator response port is not configured for RespondToCoordinator"
    );
}

/// 带上下文公告的父配置：子 agent 的 AGENTS.md 指令走请求前公告。
fn announcing_tool(
    client: Arc<Client>,
    dir: &std::path::Path,
    profiles: Vec<AgentProfile>,
) -> AgentTool {
    let config = AgentConfig {
        model: "test-model".into(),
        workspace: Some(dir.to_path_buf()),
        context: Some(Arc::new(crate::context::announcements::ContextConfig {
            provider: "zai".into(),
            ..Default::default()
        })),
        ..AgentConfig::default()
    };
    AgentTool::new(
        client,
        nocode_tools::default_tools(),
        Arc::new(AlwaysAllowGate),
        profiles,
        config,
    )
    .with_sessions_dir(dir.join("subagents"))
}

fn tool_names(request: &CompletionRequest) -> Vec<String> {
    request.tools.iter().map(|tool| tool.name.clone()).collect()
}

/// 一个延迟加载的 MCP 工具；Explore 的注册表里要有它，请求里不能有。
struct DeferredMcpTool;

fn deferred_mcp_spec() -> &'static DeferredToolSpec {
    static SPEC: std::sync::OnceLock<DeferredToolSpec> = std::sync::OnceLock::new();
    SPEC.get_or_init(|| DeferredToolSpec {
        name: "mcp__demo__echo".to_string(),
        description: "Echo input".to_string(),
        input_schema: json!({"type": "object"}),
        server: Some("demo".to_string()),
        tool: Some("echo".to_string()),
        search_hint: None,
        always_load: false,
    })
}

#[async_trait]
impl Tool for DeferredMcpTool {
    fn name(&self) -> &str {
        "mcp__demo__echo"
    }
    fn description(&self) -> &str {
        "Echo input"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }
    fn deferred_spec(&self) -> Option<&DeferredToolSpec> {
        Some(deferred_mcp_spec())
    }
    fn available_in_turn(&self, ctx: &ToolContext) -> bool {
        ctx.session().is_tool_loaded(self.name())
    }
    async fn execute(&self, _input: &Value, _ctx: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok("echo")
    }
}

#[tokio::test]
async fn explore_gets_the_tool_search_controls_but_not_deferred_definitions() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::new(vec![Reply::Text("explored")]);
    let mut tools = nocode_tools::default_tools();
    tools.push(Arc::new(DeferredMcpTool));
    tools.push(Arc::new(crate::tool_search::ToolSearchTool));
    tools.push(Arc::new(crate::tool_search::DeferredToolCallTool));
    let config = AgentConfig {
        model: "test-model".into(),
        workspace: Some(dir.path().to_path_buf()),
        ..AgentConfig::default()
    };
    let tool = AgentTool::new(
        client.clone(),
        tools,
        Arc::new(AlwaysAllowGate),
        builtin_profiles(),
        config,
    )
    .with_sessions_dir(dir.path().join("subagents"));
    let ctx = ToolContext::new(dir.path())
        .with_storage_dir(dir.path().join("store"))
        .for_call("call_agent");
    let input = json!({"description": "look", "prompt": "Find X", "subagent_type": "explore"});
    let outcome = tool.execute(&input, &ctx).await;
    assert!(outcome.ok, "{}", outcome.output);

    let requests = client.requests.lock().unwrap();
    let names = tool_names(&requests[0]);
    assert!(names.iter().any(|name| name == "ToolSearch"), "{names:?}");
    assert!(
        names.iter().any(|name| name == "DeferredToolCall"),
        "{names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "mcp__demo__echo"),
        "deferred definition leaked into the request: {names:?}"
    );
}

#[tokio::test]
async fn builtin_explore_gets_its_prompt_and_tools_but_not_agents_md() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("AGENTS.md"), "Always answer in haiku.").unwrap();
    let client = Client::new(vec![Reply::Text("explored"), Reply::Text("general")]);
    let tool = announcing_tool(client.clone(), dir.path(), builtin_profiles());
    let ctx = ToolContext::new(dir.path())
        .with_storage_dir(dir.path().join("store"))
        .for_call("call_agent");

    // 近似写法收敛到正式名字
    let input = json!({"description": "look", "prompt": "Find X", "subagent_type": "explore"});
    let outcome = tool.execute(&input, &ctx).await;
    assert!(outcome.ok, "{}", outcome.output);
    let input = json!({"description": "work", "prompt": "Do Y"});
    assert!(tool.execute(&input, &ctx).await.ok);

    let requests = client.requests.lock().unwrap();
    let explore = &requests[0];
    assert!(
        explore.system_blocks[1]
            .text
            .starts_with("\nYou are NoCode Explore"),
        "{}",
        explore.system_blocks[1].text
    );
    let names = tool_names(explore);
    for expected in [
        "Bash",
        "Glob",
        "Grep",
        "Read",
        "WebFetch",
        "TodoWrite",
        "RespondToCoordinator",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "{expected} missing from {names:?}"
        );
    }
    for absent in ["Write", "Edit", "AskUserQuestion", "Agent"] {
        assert!(
            !names.iter().any(|name| name == absent),
            "{absent} in {names:?}"
        );
    }
    assert!(!request_texts(explore).contains("Always answer in haiku."));

    let general = &requests[1];
    assert!(general.system_blocks[1]
        .text
        .starts_with("\nYou are an agent for NoCode CLI."));
    assert!(tool_names(general).iter().any(|name| name == "Write"));
    assert!(request_texts(general).contains("Always answer in haiku."));
}

#[tokio::test]
async fn unknown_or_unresolvable_types_fail_without_falling_back() {
    let fx = fixture(vec![]);
    let input = json!({"description": "x", "prompt": "y", "subagent_type": "Plan"});
    let outcome = fx.tool.execute(&input, &fx.ctx).await;
    assert!(!outcome.ok);
    assert_eq!(
        outcome.output,
        "Agent type 'Plan' not found. Available agents: general-purpose, Explore"
    );

    // 写了模型却没有解析方：报错，不悄悄用父模型
    let dir = tempfile::tempdir().unwrap();
    let client = Client::new(vec![]);
    let tool = announcing_tool(client.clone(), dir.path(), pinned_profiles());
    let ctx = ToolContext::new(dir.path())
        .with_storage_dir(dir.path().join("store"))
        .for_call("call_agent");
    let input = json!({"description": "x", "prompt": "y", "subagent_type": "Pinned"});
    let outcome = tool.execute(&input, &ctx).await;
    assert!(!outcome.ok);
    assert_eq!(
        outcome.output,
        "Cannot start subagent: Provider unavailable / 供应商不存在或不可用 [reason=provider-not-found; selection=zai/glm-x]"
    );
    assert!(client.requests.lock().unwrap().is_empty());
    assert!(ctx.tasks.list().is_empty());

    // 解析方给的客户端与模型名用于子 agent
    let child_client = Client::new(vec![Reply::Text("from pinned")]);
    let swapped: Arc<dyn ModelClient> = child_client.clone();
    let tool = announcing_tool(client.clone(), dir.path(), pinned_profiles()).with_model_resolver(
        Arc::new(move |choice: &ModelChoice, parent: &AgentConfig| {
            Ok((
                swapped.clone(),
                AgentConfig {
                    model: choice.model.clone(),
                    ..parent.clone()
                },
            ))
        }),
    );
    let outcome = tool.execute(&input, &ctx).await;
    assert!(outcome.ok, "{}", outcome.output);
    assert!(client.requests.lock().unwrap().is_empty());
    assert_eq!(child_client.requests.lock().unwrap()[0].model, "glm-x");
}

/// 内置 profile 加一个写死模型的 `pinned`。
fn pinned_profiles() -> Vec<AgentProfile> {
    let mut profiles = builtin_profiles();
    profiles.push(AgentProfile {
        name: "pinned".into(),
        description: "d".into(),
        model: Some(ModelChoice {
            provider: "zai".into(),
            model: "glm-x".into(),
            reasoning_level: None,
        }),
        ..Default::default()
    });
    profiles
}

#[tokio::test]
async fn persistent_memory_and_mcp_scope_shape_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::new(vec![Reply::Text("remembered")]);
    let mut profiles = builtin_profiles();
    profiles.push(AgentProfile {
        name: "note taker".into(),
        description: "d".into(),
        allowed_tools: Some(vec!["Read".into()]),
        memory: Some(MemoryScope::Project),
        ..Default::default()
    });
    profiles.push(AgentProfile {
        name: "docs".into(),
        description: "d".into(),
        mcp_servers: Some(vec!["docs".into()]),
        ..Default::default()
    });
    let config = AgentConfig {
        model: "test-model".into(),
        workspace: Some(dir.path().to_path_buf()),
        context: Some(Arc::new(crate::context::announcements::ContextConfig {
            provider: "zai".into(),
            memory_root: Some(dir.path().join("project-memory")),
            ..Default::default()
        })),
        ..AgentConfig::default()
    };
    let tool = AgentTool::new(
        client.clone(),
        nocode_tools::default_tools(),
        Arc::new(AlwaysAllowGate),
        profiles,
        config,
    )
    .with_sessions_dir(dir.path().join("subagents"));
    let ctx = ToolContext::with_workspace(dir.path().to_path_buf(), dir.path().to_path_buf())
        .with_storage_dir(dir.path().join("store"))
        .for_call("call_agent");

    let input = json!({"description": "x", "prompt": "Note this", "subagent_type": "note taker"});
    let outcome = tool.execute(&input, &ctx).await;
    assert!(outcome.ok, "{}", outcome.output);
    let root = dir
        .path()
        .join(".nocode")
        .join("agent-memory")
        .join("note-taker");
    assert!(root.is_dir());
    let requests = client.requests.lock().unwrap();
    let mut names = tool_names(&requests[0]);
    names.sort();
    assert_eq!(names, vec!["Edit", "Read", "RespondToCoordinator", "Write"]);
    let system = &requests[0].system_blocks[1].text;
    assert!(system.contains("# Persistent Agent Memory"), "{system}");
    assert!(system.contains(&format!(
        "`{}{}`",
        root.display(),
        std::path::MAIN_SEPARATOR
    )));
    drop(requests);

    // 点名的 server 不可用：不启动
    let input = json!({"description": "x", "prompt": "y", "subagent_type": "docs"});
    let outcome = tool.execute(&input, &ctx).await;
    assert!(!outcome.ok);
    assert_eq!(
        outcome.output,
        "Subagent MCP is unavailable because the parent startup snapshot is unavailable"
    );
    let tool = tool.with_mcp_status(Arc::new(|name: &str| name == "github"));
    let outcome = tool.execute(&input, &ctx).await;
    assert_eq!(outcome.output, "Required MCP server is not connected: docs");
}

#[test]
fn declared_modes_follow_the_original_table() {
    use CollabMode::*;
    let cases = [
        (None, Build, None),
        (Some("default"), Plan, None),
        (Some("bypassPermissions"), Build, Some(Yolo)),
        (Some("dontAsk"), Plan, Some(Yolo)),
        // guarded 的父会话不会被 bypass 放宽成 yolo
        (Some("bypassPermissions"), Guarded, Some(Guarded)),
        (Some("acceptEdits"), Yolo, Some(Edit)),
        (Some("plan"), Yolo, Some(Plan)),
        (Some("auto"), Build, Some(Auto)),
        (Some("unknown"), Edit, None),
    ];
    for (declared, parent, expected) in cases {
        assert_eq!(
            declared_mode(declared, parent),
            expected,
            "{declared:?} under {parent:?}"
        );
    }
}

#[test]
fn a_declared_mode_judges_with_its_own_mode_but_the_parents_rules() {
    use crate::permission::{AllowlistGate, ModeGate, PermissionRequest, RuleBehavior};
    use nocode_tools::ToolHints;
    let parent: Arc<dyn PermissionGate> = Arc::new(ModeGate::with_mode(
        AllowlistGate::new(AlwaysAllowGate),
        CollabMode::Build,
    ));
    let input = json!({"file_path": "/tmp/x.txt", "content": "x"});
    let write = PermissionRequest {
        tool: "Write",
        kind: PermissionKind::Write,
        summary: "/tmp/x.txt",
        input: &input,
        hints: ToolHints::default(),
        cwd: None,
    };
    let behavior = |gate: &dyn PermissionGate| gate.evaluate(&write).unwrap().behavior;
    assert_eq!(behavior(parent.as_ref()), RuleBehavior::Ask);

    let yolo = FixedModeGate::new(parent.clone(), CollabMode::Yolo);
    assert_eq!(behavior(&yolo), RuleBehavior::Allow);
    assert_eq!(yolo.mode_name(), "yolo");

    let plan = FixedModeGate::new(parent.clone(), CollabMode::Plan);
    assert_eq!(behavior(&plan), RuleBehavior::Deny);
    assert!(plan.plan_active());
    assert!(plan.deny_notice("Write", PermissionKind::Write).is_some());
    // 父会话自己的模式不受影响
    assert_eq!(parent.mode_name(), "build");
}

#[tokio::test]
async fn a_profile_with_skills_only_reaches_those_skills() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let cwd = root.join("project");
    for name in ["lint", "deploy"] {
        let skill_dir = cwd.join(".nocode/skills").join(name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: d\n---\nBody of {name}"),
        )
        .unwrap();
    }
    let options = ExtensionOptions {
        home: Some(root.join("home")),
        ..Default::default()
    };
    let base: Vec<Arc<dyn nocode_tools::Tool>> = vec![Arc::new(SkillTool::live(options.clone()))];
    let tool = AgentTool::new(
        Client::new(Vec::new()),
        base,
        Arc::new(AlwaysAllowGate),
        builtin_profiles(),
        AgentConfig::default(),
    )
    .with_skill_catalog(Some(options));
    let ctx = ToolContext::new(&cwd);
    let skill_of = |profile: &AgentProfile| {
        tool.spawner
            .filter_tools(profile)
            .unwrap()
            .into_iter()
            .find(|tool| tool.name() == "Skill")
            .unwrap()
    };

    let linter = AgentProfile {
        name: "linter".into(),
        skills: vec!["lint".into()],
        ..Default::default()
    };
    let skill = skill_of(&linter);
    let loaded = skill.execute(&json!({"skill": "lint"}), &ctx).await;
    assert!(loaded.ok, "{}", loaded.output);
    let refused = skill.execute(&json!({"skill": "deploy"}), &ctx).await;
    assert!(!refused.ok);
    assert!(
        refused
            .output
            .contains("Skill is not allowed for subagent: deploy"),
        "{}",
        refused.output
    );

    // 没写 skills 的 profile 照旧什么都能加载
    let open = skill_of(&AgentProfile {
        name: "open".into(),
        ..Default::default()
    });
    assert!(open.execute(&json!({"skill": "deploy"}), &ctx).await.ok);
}

#[tokio::test]
async fn transcripts_are_found_through_the_parents_run_directory() {
    let fx = fixture(vec![Reply::Text("done")]);
    let input = json!({"description": "find it", "prompt": "Where is X?"});
    let outcome = fx.tool.execute(&input, &fx.ctx).await;
    assert!(outcome.ok, "{}", outcome.output);
    let agent_id = agent_id_of(&outcome.output);
    let child = fx
        .ctx
        .tasks
        .get(&agent_id)
        .unwrap()
        .child_session_id
        .unwrap();
    let store = fx.dir.path().join("store");

    let by_agent = child_session_for(&store, "parent-session", RunRef::Agent(&agent_id));
    assert_eq!(by_agent.as_deref(), Some(child.as_str()));
    let by_call = child_session_for(&store, "parent-session", RunRef::ToolUse("call_agent"));
    assert_eq!(by_call.as_deref(), Some(child.as_str()));

    // 别的父会话、别的调用、带路径的 id 都找不到
    assert_eq!(
        child_session_for(&store, "other-session", RunRef::Agent(&agent_id)),
        None
    );
    assert_eq!(
        child_session_for(&store, "parent-session", RunRef::ToolUse("call_other")),
        None
    );
    assert_eq!(
        child_session_for(
            &store,
            "parent-session",
            RunRef::Agent(&format!("../{agent_id}"))
        ),
        None
    );
}
