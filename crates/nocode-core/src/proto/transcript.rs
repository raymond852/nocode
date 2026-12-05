//! 转录读取：把 JSONL 投影成前端要显示的条目。
//!
//! 只取活动分支（回退掉的不算），压缩前的消息还在；只给模型看的提醒、摘要不进显示。

use std::path::Path;

use nocode_providers::{message_source, Message};
use serde_json::{json, Value};

use crate::session::{NodeBody, RecordedFailure, Transcript};

/// 用户看得见的消息：引导是用户自己发的，其余带来源的都是注入给模型的。
fn displayed(message: &Message) -> bool {
    matches!(
        message.meta.source.as_deref(),
        None | Some(message_source::GUIDE)
    )
}

/// 不是用户键入却开启一轮的输入：后台通知、子 agent 回信、目标续跑。
fn opens_turn(source: &str) -> bool {
    crate::incoming::is_new_turn_source(source)
        || source == crate::reminders::SOURCE_TARGET_CONTINUATION
}

/// 失败的一轮：`turn.failed` 的字段加上 `type` 和落盘时间。
fn failed_marker(failure: &RecordedFailure) -> Value {
    let mut marker = serde_json::to_value(&failure.error).unwrap_or_else(|_| json!({}));
    marker["type"] = json!("failed");
    marker["timestamp"] = json!(failure.timestamp);
    marker
}

/// 读取转录。`upto` 是字节上界：在飞 turn 的内容经事件回放，不能算两次。
///
/// 产出：消息原样，用户打断变成 `{"type":"interrupted"}` 标记；压缩边界变成
/// `{"type":"compaction",...}` 标记，摘要本身是给模型看的；没有用户输入的一轮
/// 在开始处留一个 `{"type":"turn","timestamp":...}` 标记，界面从这里另起一段；
/// 失败的一轮在它停下的节点后面留一个 `{"type":"failed",...}`，刷新后错误行还在；
/// fork 出来的会话在复制来的历史后面留一个 `{"type":"fork"}`，界面在这里画「从对话中派生」；
/// 划词辅助对话继承来的历史只给模型看，界面从边界之后的空白开始。
pub fn read_transcript(path: &Path, upto: Option<u64>) -> Vec<Value> {
    let Ok(transcript) = Transcript::read_upto(path, upto) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(failure) = transcript.failure_at(None) {
        out.push(failed_marker(failure));
    }
    for node in transcript.active_nodes() {
        match &node.body {
            NodeBody::Message(message) if displayed(message) => {
                out.push(serde_json::to_value(message).unwrap_or(Value::Null));
            }
            NodeBody::Message(message) => match message.meta.source.as_deref() {
                Some(message_source::INTERRUPT) => out.push(json!({ "type": "interrupted" })),
                Some(crate::reminders::SOURCE_CONVERSATION_FORK) => {
                    out.push(json!({ "type": "fork" }));
                }
                Some(crate::reminders::SOURCE_SELECTION_SIDE_CHAT) => out.clear(),
                Some(source) if opens_turn(source) => out.push(json!({
                    "type": "turn",
                    "timestamp": message.meta.timestamp,
                })),
                _ => {}
            },
            NodeBody::Compaction(compaction) => out.push(json!({
                "type": "compaction",
                "trigger": compaction.trigger,
                "timestamp": compaction.timestamp,
                "tokens_before": compaction.tokens_before,
            })),
        }
        if let Some(failure) = transcript.failure_at(Some(&node.id)) {
            out.push(failed_marker(failure));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::CompactionParts;
    use nocode_providers::Message;

    #[test]
    fn stops_at_byte_bound_and_marks_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut session =
            crate::Session::create_in(dir.path().to_path_buf(), None, "p".into(), "m".into());
        session.push(Message::user_text("one"));
        let bound = std::fs::metadata(session.transcript_path()).unwrap().len();
        let parts = CompactionParts {
            leading: Vec::new(),
            summary: Message::user_text("summary").with_source(message_source::COMPACT_SUMMARY),
            preserved: Vec::new(),
            attachments: Vec::new(),
        };
        session.apply_compaction("manual", parts, 7);
        session.push(Message::user_text("two"));

        let all = read_transcript(session.transcript_path(), None);
        assert_eq!(all.len(), 3);
        assert_eq!(all[1]["type"], "compaction");
        assert_eq!(all[1]["tokens_before"], 7);
        assert_eq!(all[2]["content"][0]["text"], "two");

        let cut = read_transcript(session.transcript_path(), Some(bound));
        assert_eq!(cut.len(), 1);
        assert_eq!(cut[0]["content"][0]["text"], "one");
    }

    #[test]
    fn injected_messages_stay_out_and_interrupts_become_markers() {
        let dir = tempfile::tempdir().unwrap();
        let mut session =
            crate::Session::create_in(dir.path().to_path_buf(), None, "p".into(), "m".into());
        session.push(Message::user_text("go"));
        session.push(crate::reminders::reminder_message(
            crate::reminders::SOURCE_TARGET_CONTINUATION,
            "keep going",
        ));
        session.push(Message::user_text("steer").with_source(message_source::GUIDE));
        session.push(Message::user_text("[stopped]").with_source(message_source::INTERRUPT));

        let shown = read_transcript(session.transcript_path(), None);
        assert_eq!(shown.len(), 4);
        assert_eq!(shown[0]["content"][0]["text"], "go");
        assert_eq!(shown[1]["type"], "turn");
        assert_eq!(shown[2]["content"][0]["text"], "steer");
        assert_eq!(shown[3]["type"], "interrupted");
    }

    #[test]
    fn turns_without_user_input_leave_a_marker() {
        let dir = tempfile::tempdir().unwrap();
        let mut session =
            crate::Session::create_in(dir.path().to_path_buf(), None, "p".into(), "m".into());
        session.push(Message::user_text("go"));
        session.push(Message::assistant_text("started in background"));
        session.push(crate::incoming::task_notification_message(&["done".into()]));
        session.push(Message::assistant_text("it finished"));

        let shown = read_transcript(session.transcript_path(), None);
        assert_eq!(shown.len(), 4);
        assert_eq!(shown[2]["type"], "turn");
        assert!(shown[2]["timestamp"].is_string());
        assert_eq!(shown[3]["content"][0]["text"], "it finished");
    }

    #[test]
    fn rewound_messages_are_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        let mut session =
            crate::Session::create_in(dir.path().to_path_buf(), None, "p".into(), "m".into());
        session.push(Message::user_text("keep"));
        session.push(Message::user_text("drop"));
        let target = session.head().unwrap().to_string();
        crate::rewind::rewind_conversation_to_message(&mut session, None, &target).unwrap();
        session.push(Message::user_text("after"));

        let shown = read_transcript(session.transcript_path(), None);
        let texts: Vec<&str> = shown
            .iter()
            .map(|m| m["content"][0]["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, ["keep", "after"]);
    }

    #[test]
    fn failed_turns_leave_a_marker_until_rewound() {
        let dir = tempfile::tempdir().unwrap();
        let mut session =
            crate::Session::create_in(dir.path().to_path_buf(), None, "p".into(), "m".into());
        session.push(Message::user_text("keep"));
        session.push(Message::user_text("fails"));
        let failed = session.head().unwrap().to_string();
        session.record_outcome(
            "error",
            Some(nocode_protocol::TurnFailed {
                turn_id: "t".into(),
                error: "boom".into(),
                code: Some("server_error".into()),
                retryable: true,
                user_message_id: Some(failed.clone()),
                reason: None,
                status_code: Some(503),
                retry_after_ms: None,
            }),
        );
        // 没带错误的结局不留标记
        session.record_outcome("error", None);

        let shown = read_transcript(session.transcript_path(), None);
        assert_eq!(shown.len(), 3);
        assert_eq!(shown[2]["type"], "failed");
        assert_eq!(shown[2]["error"], "boom");
        assert_eq!(shown[2]["retryable"], true);
        assert_eq!(shown[2]["status_code"], 503);
        assert_eq!(shown[2]["user_message_id"], failed.as_str());
        assert!(shown[2]["timestamp"].is_string());

        // 重试会把失败的输入回退掉，它的错误行也跟着不见
        crate::rewind::rewind_conversation_to_message(&mut session, None, &failed).unwrap();
        session.push(Message::user_text("fails"));
        let shown = read_transcript(session.transcript_path(), None);
        assert_eq!(shown.len(), 2);
        assert!(shown.iter().all(|m| m["type"] != "failed"));
    }

    #[test]
    fn fork_notice_becomes_a_marker_after_the_copied_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut session =
            crate::Session::create_in(dir.path().to_path_buf(), None, "p".into(), "m".into());
        session.push(Message::user_text("copied"));
        session.push(Message::assistant_text("copied reply"));
        session.push(crate::reminders::reminder_message(
            crate::reminders::SOURCE_CONVERSATION_FORK,
            "forked",
        ));
        session.push(Message::user_text("new question"));

        let shown = read_transcript(session.transcript_path(), None);
        assert_eq!(shown.len(), 4);
        assert_eq!(shown[2], json!({ "type": "fork" }));
        assert_eq!(shown[3]["content"][0]["text"], "new question");
    }

    #[test]
    fn side_chats_hide_the_inherited_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut parent =
            crate::Session::create_in(dir.path().to_path_buf(), None, "p".into(), "m".into());
        parent.push(Message::user_text("parent question"));
        parent.push(Message::assistant_text("parent answer"));
        let mut child = crate::session_fork::selection_side_chat(&parent, false, None)
            .unwrap()
            .session;
        assert!(read_transcript(child.transcript_path(), None).is_empty());

        child.push(Message::user_text("side question"));
        let shown = read_transcript(child.transcript_path(), None);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0]["content"][0]["text"], "side question");
    }

    #[test]
    fn missing_file_is_empty() {
        assert!(read_transcript(Path::new("/nonexistent/nocode.jsonl"), None).is_empty());
    }
}
