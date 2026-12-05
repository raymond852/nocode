//! ReadSessionContext 的持久化会话端口：把落盘的会话转成工具层的转录形状。

use std::collections::HashMap;
use std::path::PathBuf;

use async_trait::async_trait;
use nocode_providers::{ContentBlock, Message, Role};
use nocode_tools::{
    SessionHistory, SessionTranscript, TranscriptMessage, TranscriptPart, TranscriptRole,
    TranscriptToolResult,
};

use crate::session::Session;
use crate::session_refs::session_title;

pub(crate) struct PersistedSessions {
    /// 会话目录（`Session::load_from` 的根）。
    pub(crate) dir: PathBuf,
}

#[async_trait]
impl SessionHistory for PersistedSessions {
    async fn load_session(&self, session_id: &str) -> Result<Option<SessionTranscript>, String> {
        let id = session_id.to_string();
        let dir = self.dir.clone();
        tokio::task::spawn_blocking(move || {
            if !dir.join(format!("{id}.jsonl")).exists() {
                return Ok(None);
            }
            Session::load_from(dir, &id).map(|session| Some(to_transcript(&session)))
        })
        .await
        .map_err(|error| format!("session read task failed: {error}"))?
    }
}

fn to_transcript(session: &Session) -> SessionTranscript {
    SessionTranscript {
        id: session.id.clone(),
        title: session_title(session),
        directory: session.workspace.clone().unwrap_or_default(),
        messages: to_messages(&session.messages),
    }
}

/// 工具结果写在下一条 user 消息里，这里按调用 id 归回发起调用的 assistant 消息。
fn to_messages(messages: &[Message]) -> Vec<TranscriptMessage> {
    let mut results: HashMap<&str, TranscriptToolResult> = HashMap::new();
    for block in messages.iter().flat_map(|message| &message.content) {
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } = block
        {
            let result = if *is_error {
                TranscriptToolResult::Failed(content.clone())
            } else {
                TranscriptToolResult::Completed(content.clone())
            };
            results.insert(tool_use_id, result);
        }
    }
    messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            let role = match message.role {
                Role::User => TranscriptRole::User,
                Role::Assistant => TranscriptRole::Assistant,
                Role::System => return None,
            };
            let parts = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(TranscriptPart::Text(text.clone())),
                    ContentBlock::Image { media_type, .. } => Some(TranscriptPart::File {
                        mime: media_type.clone(),
                    }),
                    ContentBlock::ToolUse { id, name, input } => Some(TranscriptPart::Tool {
                        tool: name.clone(),
                        input: input.to_string(),
                        result: results
                            .get(id.as_str())
                            .cloned()
                            .unwrap_or(TranscriptToolResult::Pending),
                    }),
                    _ => None,
                })
                .collect();
            Some(TranscriptMessage {
                id: message
                    .meta
                    .id
                    .clone()
                    .unwrap_or_else(|| format!("msg_{index}")),
                role,
                created: message.meta.timestamp.clone(),
                model_only: message.is_synthetic(),
                parts,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nocode_providers::message_source;
    use serde_json::json;

    #[test]
    fn tool_results_join_their_calls_and_synthetic_messages_are_marked() {
        let mut reminder = Message::user_text("注入");
        reminder.meta.source = Some(message_source::REMINDER.to_string());
        let messages = vec![
            Message::user_text("看看这个 bug"),
            reminder,
            Message {
                meta: Default::default(),
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text {
                        text: "我来检查".into(),
                    },
                    ContentBlock::ToolUse {
                        id: "t1".into(),
                        name: "Read".into(),
                        input: json!({"file_path": "a"}),
                    },
                    ContentBlock::ToolUse {
                        id: "t2".into(),
                        name: "Bash".into(),
                        input: json!({}),
                    },
                    ContentBlock::ToolUse {
                        id: "t3".into(),
                        name: "Grep".into(),
                        input: json!({}),
                    },
                ],
            },
            Message::tool_results(vec![
                ContentBlock::ToolResult {
                    tool_use_id: "t1".into(),
                    content: "file body".into(),
                    is_error: false,
                    images: vec![],
                },
                ContentBlock::ToolResult {
                    tool_use_id: "t2".into(),
                    content: "boom".into(),
                    is_error: true,
                    images: vec![],
                },
            ]),
        ];
        let converted = to_messages(&messages);
        assert_eq!(converted.len(), 4);
        assert_eq!(converted[0].role, TranscriptRole::User);
        assert_eq!(converted[0].id, "msg_0");
        assert!(!converted[0].model_only);
        assert!(converted[1].model_only);
        assert_eq!(
            converted[2].parts,
            vec![
                TranscriptPart::Text("我来检查".into()),
                TranscriptPart::Tool {
                    tool: "Read".into(),
                    input: "{\"file_path\":\"a\"}".into(),
                    result: TranscriptToolResult::Completed("file body".into()),
                },
                TranscriptPart::Tool {
                    tool: "Bash".into(),
                    input: "{}".into(),
                    result: TranscriptToolResult::Failed("boom".into()),
                },
                TranscriptPart::Tool {
                    tool: "Grep".into(),
                    input: "{}".into(),
                    result: TranscriptToolResult::Pending,
                },
            ]
        );
        assert!(
            converted[3].parts.is_empty(),
            "result messages have no parts of their own"
        );
    }

    #[tokio::test]
    async fn sessions_load_from_disk_and_unknown_ids_are_not_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(
            dir.path().to_path_buf(),
            Some("/work".into()),
            "p".into(),
            "m".into(),
        );
        session.push(Message::user_text("历史问题：接口超时"));
        let id = session.id.clone();
        let sessions = PersistedSessions {
            dir: dir.path().to_path_buf(),
        };
        assert_eq!(
            sessions.load_session("20260101-120000-abcdef").await,
            Ok(None)
        );
        let loaded = sessions.load_session(&id).await.unwrap().unwrap();
        assert_eq!(loaded.id, id);
        assert_eq!(loaded.title, "历史问题：接口超时");
        assert_eq!(loaded.directory, "/work");
        assert_eq!(
            loaded.messages[0].parts,
            vec![TranscriptPart::Text("历史问题：接口超时".into())]
        );
    }
}
