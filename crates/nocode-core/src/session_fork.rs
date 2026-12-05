//! 对话 fork：把活动分支的一段复制成新会话。
//!
//! 对应原 `core/src/runtime/methods/{session-fork,workspace-fork}.ts`。新会话的
//! 消息和压缩边界都换新 id，父子链照搬映射；整份写到临时文件再改名，所以要么看到完整的
//! 子会话，要么什么都没有。父会话不受影响，进行中的 turn 不用停。
//! 被压缩覆盖的消息也一起复制：子会话可以继续回退，模型上下文仍从最后一个边界开始。

use std::collections::HashMap;

use nocode_providers::{Message, Role};

use crate::checkpoints::{
    read_artifact, restore_files, select_checkpoint, Checkpoint, RestoredFile,
};
use crate::goals::{derive_forked_goal_status, GoalVerificationEntry};
use crate::reminders::{self, is_attachment, is_tool_result_message, reminder_message};
use crate::rewind::{is_turn_prompt, join_lines};
use crate::session::{
    new_session_id, write_new_transcript, BranchEntry, NodeBody, Session, SessionRecord,
    TitleSource, Transcript, TASK_TYPE_FORK, TASK_TYPE_SELECTION_SIDE_CHAT,
};

const SELECTION_SIDE_CHAT_TITLE: &str = "Selection side chat";
const SELECTION_SIDE_CHAT_BOUNDARY: &str = "The preceding conversation was inherited from the parent task for reference only. Do not continue the parent's active work automatically; answer only new questions sent in this side chat. Modify the workspace only when the user explicitly asks you to do so in this side chat.";

/// fork 结果。
#[derive(Debug, Clone)]
pub struct ForkResult {
    /// 已经落盘的子会话。
    pub session: Session,
    pub copied_message_count: usize,
    pub restored_files: Vec<RestoredFile>,
    pub checkpoint: Option<Checkpoint>,
    pub response: String,
}

fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

fn conversation_notice_body(parent: &str, target: &str) -> String {
    [
        "This session was forked from a previous session message.".to_string(),
        format!("parentSessionId: {parent}"),
        format!("targetMessageId: {target}"),
        "No workspace checkpoint was restored for this fork.".to_string(),
        "Continue from this fork. Do not assume messages after the fork point happened in this session.".to_string(),
    ]
    .join("\n")
}

fn file_lines(restored: &[RestoredFile]) -> String {
    restored
        .iter()
        .map(|file| format!("{} {}", file.action.as_str(), file.path))
        .collect::<Vec<_>>()
        .join("\n")
}

fn workspace_notice_body(
    parent: &str,
    checkpoint: &Checkpoint,
    restored: &[RestoredFile],
) -> String {
    join_lines(&[
        "This session was forked from a previous session checkpoint.".to_string(),
        format!("parentSessionId: {parent}"),
        format!("checkpointId: {}", checkpoint.checkpoint_id),
        format!("targetMessageId: {}", checkpoint.message_id),
        format!("restoredSnapshotRef: {}", checkpoint.snapshot_ref),
        format!("restoredFiles: {}", restored.len()),
        file_lines(restored),
        "Continue from this fork. Do not assume messages after the fork point happened in this session.".to_string(),
    ])
}

/// 一次要写出的 fork。
struct ForkPlan<'a> {
    /// 子会话的 `task_type`。
    kind: &'static str,
    title: String,
    /// 子会话的 provider 和模型；None 时沿用分支上最近一条对话消息的。
    model: Option<(String, String)>,
    target: &'a str,
    /// 复制活动分支的前多少个节点。
    node_count: usize,
    copied_messages: usize,
    notice: Message,
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn map_id(ids: &HashMap<String, String>, id: Option<&str>) -> Option<String> {
    ids.get(id?).cloned()
}

fn clone_message(
    mut message: Message,
    ids: &mut HashMap<String, String>,
    parent: Option<String>,
) -> Message {
    let id = new_id();
    if let Some(old) = message.meta.id.take() {
        ids.insert(old, id.clone());
    }
    message.meta.id = Some(id);
    message.meta.parent = parent;
    message
}

/// 模型选型取分支上最近一条对话消息；隐藏提醒只带 provider/model，不是这一点的选型。
fn fork_model(session: &Session, history: &[BranchEntry]) -> Option<String> {
    history
        .iter()
        .rev()
        .filter(|entry| !is_attachment(&entry.message))
        .find_map(|entry| entry.message.meta.model.clone())
        .or_else(|| session.model.clone())
}

/// fork 继承目标：校验记录裁到 fork 点，锚点换成子会话的消息 id，目标状态以留下的校验
/// 为准。没有锚点的记录算在 fork 点之前。
fn fork_goal_records(
    transcript: &Transcript,
    ids: &HashMap<String, String>,
    child_id: &str,
    timestamp: &str,
) -> Vec<SessionRecord> {
    let Some(goal) = transcript.goal() else {
        return Vec::new();
    };
    let remap = |entry: &GoalVerificationEntry| {
        let mut entry = entry.clone();
        if let Some(anchor) = &entry.anchor_assistant_message_id {
            entry.anchor_assistant_message_id = Some(ids.get(anchor)?.clone());
        }
        Some(entry)
    };
    let copied: Vec<GoalVerificationEntry> = transcript
        .goal_verifications()
        .iter()
        .filter(|entry| entry.target_id == goal.target_id)
        .filter_map(remap)
        .collect();
    let status = derive_forked_goal_status(goal.status, &copied);
    let mut records = vec![SessionRecord::Goal {
        goal: Some(goal.clone_for_fork(child_id, status)),
        timestamp: timestamp.to_string(),
    }];
    records.extend(
        copied
            .into_iter()
            .map(|verification| SessionRecord::GoalVerification {
                verification,
                timestamp: timestamp.to_string(),
            }),
    );
    records
}

/// 复制节点 + 写 notice → 新文件。父会话只读。
fn commit_fork(session: &Session, plan: ForkPlan<'_>) -> Result<ForkResult, String> {
    let transcript = session.read_transcript()?;
    let branch = transcript.branch();
    let nodes = transcript.active_nodes();
    let child_id = new_session_id();
    let timestamp = chrono::Local::now().to_rfc3339();
    let mut records = vec![SessionRecord::Meta {
        session_id: child_id.clone(),
        created_at: timestamp.clone(),
        workspace: session.workspace.clone(),
        provider: session.provider.clone(),
        model: fork_model(session, &branch[..plan.copied_messages]),
        parent_id: Some(session.id.clone()),
        task_type: Some(plan.kind.to_string()),
        fork_target: Some(plan.target.to_string()),
        title: Some(plan.title.clone()),
        title_source: Some(TitleSource::Generated),
        mode: session.mode.clone(),
    }];
    let mut ids: HashMap<String, String> = HashMap::new();
    let mut head = None;
    for node in nodes.iter().take(plan.node_count) {
        let parent = map_id(&ids, node.parent.as_deref());
        match &node.body {
            NodeBody::Message(message) => {
                let cloned = clone_message(message.as_ref().clone(), &mut ids, parent);
                head.clone_from(&cloned.meta.id);
                records.push(SessionRecord::Message { message: cloned });
            }
            NodeBody::Compaction(compaction) => {
                let id = new_id();
                ids.insert(node.id.clone(), id.clone());
                let parts = compaction.parts.clone();
                let mut remap = |messages: Vec<Message>| -> Vec<Message> {
                    messages
                        .into_iter()
                        .map(|message| clone_message(message, &mut ids, None))
                        .collect()
                };
                let leading = remap(parts.leading);
                let attachments = remap(parts.attachments);
                let summary = remap(vec![parts.summary]).remove(0);
                // 保留尾部是分支上已有消息的副本，沿用它们的新 id
                let preserved = parts
                    .preserved
                    .into_iter()
                    .map(|mut message| {
                        message.meta.id = map_id(&ids, message.meta.id.as_deref());
                        message.meta.parent = map_id(&ids, message.meta.parent.as_deref());
                        message
                    })
                    .collect();
                head = Some(id.clone());
                records.push(SessionRecord::Compaction {
                    id: Some(id),
                    parent,
                    trigger: compaction.trigger.clone(),
                    timestamp: compaction.timestamp.clone(),
                    summary,
                    preserved,
                    tokens_before: compaction.tokens_before,
                    leading,
                    attachments,
                });
            }
        }
    }
    // 划词辅助对话只读父会话的上下文，不继承目标
    if plan.kind == TASK_TYPE_FORK {
        records.extend(fork_goal_records(&transcript, &ids, &child_id, &timestamp));
    }
    // 读转录时模型跟着 assistant 消息走：指定的模型要记在复制来的历史后面
    if let Some((provider, model)) = plan.model {
        records.push(SessionRecord::Model {
            provider: Some(provider),
            model: Some(model),
            timestamp: timestamp.clone(),
        });
    }
    let mut notice = plan.notice;
    notice.meta.id = Some(new_id());
    notice.meta.timestamp = Some(timestamp);
    notice.meta.parent = head;
    records.push(SessionRecord::Message { message: notice });

    let dir = session.sessions_dir();
    write_new_transcript(&dir, &child_id, &records)?;
    let child = Session::load_from(dir, &child_id)?;
    let copied = plan.copied_messages;
    let target = plan.target;
    let response = if plan.kind == TASK_TYPE_SELECTION_SIDE_CHAT {
        format!("Created selection side chat {child_id}.")
    } else {
        format!("Forked session {child_id} from message {target}: copied {copied} messages.")
    };
    Ok(ForkResult {
        session: child,
        copied_message_count: copied,
        restored_files: Vec::new(),
        checkpoint: None,
        response,
    })
}

fn fork_title(session: &Session) -> String {
    format!(
        "Fork of {}",
        session.title.as_deref().unwrap_or("Untitled session")
    )
}

/// 同一轮的 assistant 目标要带上这一轮后续的工具往返，否则切在轮中间。
fn fork_end(branch: &[BranchEntry], target: usize) -> usize {
    if branch[target].message.role != Role::Assistant {
        return target + 1;
    }
    let mut end = target + 1;
    for entry in &branch[target + 1..] {
        if entry.message.role != Role::Assistant && !is_tool_result_message(&entry.message) {
            break;
        }
        end += 1;
    }
    end
}

fn node_count(branch: &[BranchEntry], end: usize) -> usize {
    if end == 0 {
        0
    } else {
        branch[end - 1].node + 1
    }
}

fn fork_plan_at<'a>(
    session: &Session,
    branch: &[BranchEntry],
    target: &'a str,
    notice: Message,
) -> Result<ForkPlan<'a>, String> {
    let index = branch
        .iter()
        .position(|entry| entry.id == target)
        .ok_or_else(|| format!("Fork target message not found in session store: {target}"))?;
    let end = fork_end(branch, index);
    Ok(ForkPlan {
        kind: TASK_TYPE_FORK,
        title: fork_title(session),
        model: None,
        target,
        node_count: node_count(branch, end),
        copied_messages: end,
        notice,
    })
}

/// 从某条消息 fork：历史到这一轮结束，工作区不动。
pub fn fork_conversation(session: &Session, target: &str) -> Result<ForkResult, String> {
    let branch = session.read_transcript()?.branch();
    let notice = reminder_message(
        reminders::SOURCE_CONVERSATION_FORK,
        &conversation_notice_body(&session.id, target),
    );
    let plan = fork_plan_at(session, &branch, target, notice)?;
    commit_fork(session, plan)
}

/// 建立划词辅助对话：继承活动分支作为模型上下文，界面上从空白开始（见
/// [`crate::proto::read_transcript`]）。生成中只留到这一轮的用户输入，流式增量不复制。
/// `model` 是父会话此刻选着的 provider 和模型。
pub fn selection_side_chat(
    session: &Session,
    active_turn: bool,
    model: Option<(String, String)>,
) -> Result<ForkResult, String> {
    let branch = session.read_transcript()?.branch();
    let mut end = branch.len();
    if active_turn {
        if let Some(prompt) = branch
            .iter()
            .rposition(|entry| is_turn_prompt(&entry.message))
        {
            end = prompt + 1;
        }
    }
    let target = branch[..end]
        .last()
        .map_or_else(new_id, |entry| entry.id.clone());
    commit_fork(
        session,
        ForkPlan {
            kind: TASK_TYPE_SELECTION_SIDE_CHAT,
            title: SELECTION_SIDE_CHAT_TITLE.to_string(),
            model,
            target: &target,
            node_count: node_count(&branch, end),
            copied_messages: end,
            notice: reminder_message(
                reminders::SOURCE_SELECTION_SIDE_CHAT,
                SELECTION_SIDE_CHAT_BOUNDARY,
            ),
        },
    )
}

/// 从检查点 fork：回到这个检查点修改之前。不给 id 时取最新。
pub fn fork_workspace_from_checkpoint(
    session: &Session,
    checkpoint_id: Option<&str>,
) -> Result<ForkResult, String> {
    let transcript = session.read_transcript()?;
    let checkpoint =
        select_checkpoint(transcript.checkpoints(), checkpoint_id).ok_or_else(|| {
            match checkpoint_id {
                Some(id) => format!("Checkpoint not found: {id}"),
                None => "No workspace checkpoint is available yet.".to_string(),
            }
        })?;
    let artifact = read_artifact(session, checkpoint)?;
    let branch = transcript.branch();
    let target = checkpoint.target();
    let index = branch
        .iter()
        .position(|entry| entry.id == target)
        .ok_or_else(|| format!("Checkpoint message not found in session store: {target}"))?;
    let restored = restore_files(&artifact.files)?;
    let body = workspace_notice_body(&session.id, checkpoint, &restored);
    let mut result = commit_fork(
        session,
        ForkPlan {
            kind: TASK_TYPE_FORK,
            title: fork_title(session),
            model: None,
            target,
            node_count: node_count(&branch, index + 1),
            copied_messages: index + 1,
            notice: reminder_message(reminders::SOURCE_CONVERSATION_FORK, &body),
        },
    )?;
    result.response = format!(
        "Forked session {} from checkpoint {}: copied {} messages and restored {} file{}.",
        result.session.id,
        checkpoint.checkpoint_id,
        result.copied_message_count,
        restored.len(),
        plural(restored.len())
    );
    result.restored_files = restored;
    result.checkpoint = Some(checkpoint.clone());
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoints::FileCapture;
    use crate::goals::{GoalStatus, GoalVerification, GoalVerificationStatus, SessionGoal};
    use crate::model_step::PendingCall;
    use crate::session::CompactionParts;
    use nocode_providers::{message_source, ContentBlock};
    use serde_json::json;
    use std::path::{Path, PathBuf};

    struct Fixture {
        _base: tempfile::TempDir,
        workspace: PathBuf,
        session: Session,
    }

    fn fixture() -> Fixture {
        let base = tempfile::tempdir().unwrap();
        let workspace = base.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::create_in(
            base.path().join("sessions"),
            Some("/w".into()),
            "p".into(),
            "m".into(),
        );
        session.set_title("Parent", TitleSource::Generated);
        Fixture {
            _base: base,
            workspace,
            session,
        }
    }

    impl Fixture {
        fn turn(&mut self, prompt: &str, reply: &str) -> (String, String) {
            self.session.push(Message::user_text(prompt));
            let user = self.session.head().unwrap().to_string();
            self.session.push(Message::assistant_text(reply));
            (user, self.session.head().unwrap().to_string())
        }

        fn write(&self, id: &str, path: &Path, content: &str) {
            let calls = vec![PendingCall {
                id: id.into(),
                name: "Write".into(),
                input: json!({"file_path": path}),
                input_error: None,
            }];
            let capture = FileCapture::before(&calls, &self.workspace);
            std::fs::write(path, content).unwrap();
            capture.commit(
                &self.session,
                &[ContentBlock::ToolResult {
                    tool_use_id: id.into(),
                    content: "ok".into(),
                    is_error: false,
                    images: vec![],
                }],
            );
        }
    }

    /// 目标 + 第一轮通过的校验 + 第二轮。返回目标 id 和两轮的 assistant 消息。
    fn goal_fixture(fixture: &mut Fixture) -> (String, String, String) {
        let goal = SessionGoal::new(
            &fixture.session.id,
            "ship".into(),
            GoalStatus::Active,
            Some(9),
            1,
        );
        let target_id = goal.target_id.clone();
        fixture.session.store_goal(Some(goal));
        let (_, first) = fixture.turn("one", "first reply");
        fixture
            .session
            .record_goal_verification(verified(&target_id, 1, false, Some(&first)));
        let (_, second) = fixture.turn("two", "second reply");
        (target_id, first, second)
    }

    fn verified(
        target: &str,
        iteration: u32,
        passed: bool,
        anchor: Option<&str>,
    ) -> GoalVerificationEntry {
        GoalVerificationEntry {
            target_id: target.to_string(),
            verification_id: format!("v{iteration}"),
            goal_iteration: iteration,
            status: GoalVerificationStatus::Completed,
            verification: Some(GoalVerification {
                passed,
                reason: "r".into(),
                next_action: None,
            }),
            anchor_assistant_message_id: anchor.map(str::to_string),
        }
    }

    fn texts(session: &Session) -> Vec<String> {
        session
            .messages
            .iter()
            .filter(|m| !is_attachment(m))
            .map(Message::text)
            .collect()
    }

    fn tool_round(session: &mut Session, id: &str) {
        session.push(Message::new(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: id.into(),
                name: "Bash".into(),
                input: json!({}),
            }],
        ));
        session.push(Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: id.into(),
            content: "done".into(),
            is_error: false,
            images: vec![],
        }]));
    }

    #[test]
    fn fork_copies_the_prefix_with_new_identities() {
        let mut f = fixture();
        let (user, assistant) = f.turn("one", "first");
        f.turn("two", "second");
        let result = fork_conversation(&f.session, &assistant).unwrap();
        let child = &result.session;

        assert_eq!(result.copied_message_count, 2);
        assert_eq!(
            result.response,
            format!(
                "Forked session {} from message {assistant}: copied 2 messages.",
                child.id
            )
        );
        assert_eq!(child.parent_id.as_deref(), Some(f.session.id.as_str()));
        assert_eq!(child.task_type.as_deref(), Some("fork"));
        assert_eq!(child.fork_target.as_deref(), Some(assistant.as_str()));
        assert_eq!(child.title.as_deref(), Some("Fork of Parent"));
        assert_eq!(child.title_source, TitleSource::Generated);
        assert_eq!(child.workspace.as_deref(), Some("/w"));
        assert_eq!(texts(child), vec!["one", "first"]);
        assert_ne!(child.messages[0].meta.id.as_deref(), Some(user.as_str()));
        assert_eq!(child.messages[1].meta.parent, child.messages[0].meta.id);
        // 父会话原样
        assert_eq!(texts(&f.session), vec!["one", "first", "two", "second"]);
    }

    #[test]
    fn notice_sits_after_history_and_before_the_new_question() {
        let mut f = fixture();
        let (_, assistant) = f.turn("one", "first");
        let result = fork_conversation(&f.session, &assistant).unwrap();
        let mut child = result.session;
        let notice = child.messages.last().unwrap();
        assert_eq!(
            notice.meta.source.as_deref(),
            Some(reminders::SOURCE_CONVERSATION_FORK)
        );
        assert_eq!(
            reminders::reminder_body(notice).unwrap(),
            format!(
                "This session was forked from a previous session message.\nparentSessionId: {}\ntargetMessageId: {assistant}\nNo workspace checkpoint was restored for this fork.\nContinue from this fork. Do not assume messages after the fork point happened in this session.",
                f.session.id
            )
        );
        child.push(Message::user_text("new question"));
        let dir = child.transcript_path().parent().unwrap().to_path_buf();
        let loaded = Session::load_from(dir, &child.id).unwrap();
        assert_eq!(loaded.messages.len(), 4);
        assert_eq!(loaded.messages[3].text(), "new question");
        assert_eq!(loaded.messages[3].meta.parent, loaded.messages[2].meta.id);
    }

    #[test]
    fn assistant_target_keeps_the_rest_of_its_turn() {
        let mut f = fixture();
        f.session.push(Message::user_text("one"));
        tool_round(&mut f.session, "t1");
        let middle = f.session.messages[1].meta.id.clone().unwrap();
        f.session.push(Message::assistant_text("done"));
        f.turn("two", "second");
        let result = fork_conversation(&f.session, &middle).unwrap();
        assert_eq!(result.copied_message_count, 4);
        assert_eq!(result.session.messages[3].text(), "done");
    }

    #[test]
    fn user_target_stops_at_the_message() {
        let mut f = fixture();
        let (user, _) = f.turn("one", "first");
        let result = fork_conversation(&f.session, &user).unwrap();
        assert_eq!(result.copied_message_count, 1);
    }

    #[test]
    fn unknown_target_creates_nothing() {
        let f = fixture();
        let error = fork_conversation(&f.session, "nope").unwrap_err();
        assert_eq!(
            error,
            "Fork target message not found in session store: nope"
        );
        let dir = f.session.transcript_path().parent().unwrap().to_path_buf();
        let sessions = std::fs::read_dir(dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|x| x == "jsonl")
            })
            .count();
        assert_eq!(sessions, 1);
    }

    #[test]
    fn rewound_branch_is_not_copied() {
        let mut f = fixture();
        let (_, assistant) = f.turn("one", "first");
        let (second, _) = f.turn("two", "second");
        crate::rewind::rewind_conversation_to_message(&mut f.session, None, &second).unwrap();
        let _ = f.turn("two again", "second again");
        let last = f.session.head().unwrap().to_string();
        let result = fork_conversation(&f.session, &last).unwrap();
        assert_eq!(
            texts(&result.session),
            vec!["one", "first", "two again", "second again"]
        );
        assert!(fork_conversation(&f.session, &second).is_err());
        assert_ne!(assistant, last);
    }

    #[test]
    fn compaction_is_copied_with_remapped_tail() {
        let mut f = fixture();
        f.turn("one", "first");
        let (_, assistant) = f.turn("two", "second");
        let tail = f.session.messages[3].clone();
        f.session.apply_compaction(
            "auto",
            CompactionParts {
                leading: vec![reminder_message(reminders::SOURCE_DATE, "today")],
                summary: Message::user_text("summary").with_source(message_source::COMPACT_SUMMARY),
                preserved: vec![tail],
                attachments: Vec::new(),
            },
            10,
        );
        let (_, latest) = f.turn("three", "third");
        let result = fork_conversation(&f.session, &latest).unwrap();
        let child = &result.session;
        assert_eq!(texts(child), vec!["summary", "second", "three", "third"]);
        // 保留尾部的 id 映射到子会话，子会话可以回到压缩之前
        let tail_id = child.messages[2].meta.id.clone().unwrap();
        assert_ne!(tail_id, assistant);
        let transcript = child.read_transcript().unwrap();
        assert!(transcript.branch().iter().any(|entry| entry.id == tail_id));
        assert_eq!(transcript.branch()[0].message.text(), "one");
    }

    #[test]
    fn target_before_compaction_drops_the_boundary() {
        let mut f = fixture();
        let (_, assistant) = f.turn("one", "first");
        f.session.apply_compaction(
            "auto",
            CompactionParts {
                leading: Vec::new(),
                summary: Message::user_text("summary").with_source(message_source::COMPACT_SUMMARY),
                preserved: Vec::new(),
                attachments: Vec::new(),
            },
            10,
        );
        let result = fork_conversation(&f.session, &assistant).unwrap();
        assert_eq!(texts(&result.session), vec!["one", "first"]);
    }

    #[test]
    fn checkpoint_fork_restores_that_checkpoint() {
        let mut f = fixture();
        let path = f.workspace.join("a.txt");
        std::fs::write(&path, "v0").unwrap();
        f.turn("one", "first");
        f.write("c1", &path, "v1");
        let checkpoint = f.session.read_transcript().unwrap().checkpoints()[0].clone();
        let result = fork_workspace_from_checkpoint(&f.session, None).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v0");
        assert_eq!(result.copied_message_count, 1);
        assert_eq!(
            result.response,
            format!(
                "Forked session {} from checkpoint {}: copied 1 messages and restored 1 file.",
                result.session.id, checkpoint.checkpoint_id
            )
        );
        let body = reminders::reminder_body(result.session.messages.last().unwrap()).unwrap();
        assert!(body.starts_with("This session was forked from a previous session checkpoint."));
        assert!(body.contains(&format!("restoredSnapshotRef: {}", checkpoint.snapshot_ref)));
    }

    #[test]
    fn checkpoint_fork_errors_are_verbatim() {
        let f = fixture();
        assert_eq!(
            fork_workspace_from_checkpoint(&f.session, None).unwrap_err(),
            "No workspace checkpoint is available yet."
        );
        assert_eq!(
            fork_workspace_from_checkpoint(&f.session, Some("c9")).unwrap_err(),
            "Checkpoint not found: c9"
        );
    }

    #[test]
    fn model_follows_the_latest_conversation_message() {
        let mut f = fixture();
        f.session.push(Message::user_text("one"));
        let mut reply = Message::assistant_text("first");
        reply.meta.model = Some("glm-5".into());
        f.session.push(reply);
        let id = f.session.head().unwrap().to_string();
        let mut reminder = reminder_message(reminders::SOURCE_TODO, "todo");
        reminder.meta.model = Some("ignored".into());
        f.session.push(reminder);
        let result = fork_conversation(&f.session, &id).unwrap();
        assert_eq!(result.session.model.as_deref(), Some("glm-5"));
    }

    #[test]
    fn forks_keep_the_goal_and_only_the_verifications_before_the_fork_point() {
        let mut fixture = fixture();
        let (target_id, first, second) = goal_fixture(&mut fixture);
        fixture
            .session
            .record_goal_verification(verified(&target_id, 2, false, Some(&second)));
        fixture
            .session
            .record_goal_verification(verified(&target_id, 3, false, None));
        fixture
            .session
            .record_goal_verification(verified("other", 1, true, Some(&first)));

        let child = fork_conversation(&fixture.session, &first).unwrap().session;
        let goal = child.goal.as_ref().unwrap();
        assert_eq!(goal.session_id, child.id);
        assert_eq!(goal.target_id, target_id);
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(goal.token_budget, Some(9));

        let iterations: Vec<u32> = child
            .goal_verifications
            .iter()
            .map(|v| v.goal_iteration)
            .collect();
        assert_eq!(
            iterations,
            [1, 3],
            "fork 点之后的和别的目标的都不带，没有锚点的算之前"
        );
        let anchor = child.goal_verifications[0]
            .anchor_assistant_message_id
            .as_deref()
            .unwrap();
        assert_ne!(anchor, first, "锚点换成子会话的消息");
        assert!(child
            .messages
            .iter()
            .any(|m| m.meta.id.as_deref() == Some(anchor)));
        assert_eq!(
            child.goal_verifications[1].anchor_assistant_message_id,
            None
        );
    }

    #[test]
    fn a_fork_from_before_the_final_verdict_reopens_the_goal() {
        let mut fixture = fixture();
        let (target_id, first, second) = goal_fixture(&mut fixture);
        fixture
            .session
            .record_goal_verification(verified(&target_id, 2, true, Some(&second)));
        fixture.session.update_goal(|goal| {
            goal.update_status(GoalStatus::Complete, 2);
            true
        });

        let earlier = fork_conversation(&fixture.session, &first).unwrap().session;
        assert_eq!(earlier.goal.unwrap().status, GoalStatus::Active);
        let latest = fork_conversation(&fixture.session, &second)
            .unwrap()
            .session;
        assert_eq!(latest.goal.unwrap().status, GoalStatus::Complete);
    }

    #[test]
    fn forks_do_not_inherit_a_running_turn() {
        let mut fixture = fixture();
        let (_, first, _) = goal_fixture(&mut fixture);
        fixture
            .session
            .update_goal(|goal| goal.start_run("input", 5));
        let child = fork_conversation(&fixture.session, &first).unwrap().session;
        let goal = child.goal.unwrap();
        assert_eq!(goal.active_input_id, None);
        assert_eq!(goal.active_run_started_at_ms, None);
        assert!(
            fixture
                .session
                .goal
                .as_ref()
                .unwrap()
                .active_input_id
                .is_some(),
            "父会话不受影响"
        );
    }

    #[test]
    fn side_chat_inherits_context_behind_a_boundary() {
        let mut f = fixture();
        f.turn("one", "first");
        f.session.push(Message::user_text("still running"));
        f.session.push(Message::assistant_text("partial"));
        let idle = selection_side_chat(&f.session, false, None).unwrap();
        assert_eq!(idle.copied_message_count, 4);
        assert_eq!(
            idle.session.task_type.as_deref(),
            Some(TASK_TYPE_SELECTION_SIDE_CHAT)
        );
        assert_eq!(
            idle.session.parent_id.as_deref(),
            Some(f.session.id.as_str())
        );
        assert_eq!(idle.session.title.as_deref(), Some("Selection side chat"));
        assert_eq!(
            idle.response,
            format!("Created selection side chat {}.", idle.session.id)
        );
        let boundary = idle.session.messages.last().unwrap();
        assert_eq!(
            boundary.meta.source.as_deref(),
            Some(reminders::SOURCE_SELECTION_SIDE_CHAT)
        );
        assert_eq!(
            reminders::reminder_body(boundary).unwrap(),
            SELECTION_SIDE_CHAT_BOUNDARY
        );

        // 生成中：只留到这一轮的用户输入
        let running = selection_side_chat(&f.session, true, None).unwrap();
        assert_eq!(running.copied_message_count, 3);
        assert_eq!(texts(&running.session).last().unwrap(), "still running");
    }

    #[test]
    fn side_chats_use_the_parents_current_model() {
        let mut f = fixture();
        f.session.push(Message::user_text("one"));
        let mut reply = Message::assistant_text("first");
        reply.meta.model = Some("glm-5".into());
        f.session.push(reply);
        let child = selection_side_chat(&f.session, false, Some(("q".into(), "kimi".into())))
            .unwrap()
            .session;
        assert_eq!(child.provider.as_deref(), Some("q"));
        assert_eq!(child.model.as_deref(), Some("kimi"));
    }

    #[test]
    fn an_empty_parent_still_gets_a_side_chat() {
        let f = fixture();
        let child = selection_side_chat(&f.session, false, None).unwrap();
        assert_eq!(child.copied_message_count, 0);
        assert_eq!(child.session.messages.len(), 1);
    }

    #[test]
    fn side_chats_do_not_inherit_the_goal() {
        let mut fixture = fixture();
        goal_fixture(&mut fixture);
        let child = selection_side_chat(&fixture.session, false, None)
            .unwrap()
            .session;
        assert_eq!(child.goal, None);
        assert!(child.goal_verifications.is_empty());
    }
}
