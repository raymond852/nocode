//! 会话历史 → 本次请求的消息。对应原 `core/src/runtime/helpers/provider-request-messages.ts`
//! 与 `provider-mid-conversation-system.ts`。
//!
//! 历史按写入顺序保存，投影是纯函数：同一份历史总得到同样的字节，缓存前缀因此稳定。

use nocode_providers::{message_source, ContentBlock, Message, Role};

use crate::reminders::{
    self, is_attachment, is_mid_conversation_system_source, is_tool_result_message,
    is_user_turn_input, reminder_body, reminder_channel, wrap_reminder, ReminderChannel,
};

const USER_STEER_SUFFIX: &str = "This is how NoCode surfaces messages the user sends mid-turn — within the running turn, often alongside the next tool result, rather than as a separate conversation turn. Address the message above as you continue this turn.";

/// [`project`] 的本次请求条件。
#[derive(Debug, Clone, Copy)]
pub struct ProjectionOptions<'a> {
    pub model: &'a str,
    /// 模型拒绝了思考签名：本次请求去掉全部思考块。
    pub strip_all_thinking: bool,
    /// 提醒投影成 mid-conversation system 消息。
    pub mid_conversation_system: bool,
    /// 协议会合并相邻 user 内容：提醒并入 tool result，user 输入前补换行。
    pub fold_reminders: bool,
}

fn source_of(message: &Message) -> Option<&str> {
    message.meta.source.as_deref()
}

fn is_mid_turn_input(message: &Message) -> bool {
    source_of(message).is_some_and(|source| {
        source == message_source::GUIDE || crate::incoming::is_mid_turn_source(source)
    })
}

/// 中途通知是否和真实用户消息同一轮送达：往前跳过提醒与其它中途消息，先碰到的是用户键入的消息。
fn in_human_turn(earlier: &[Message]) -> bool {
    for message in earlier.iter().rev() {
        if is_attachment(message) || message.role == Role::System {
            continue;
        }
        if message.role != Role::User || is_tool_result_message(message) {
            return false;
        }
        if is_mid_turn_input(message) {
            continue;
        }
        return message.meta.source.is_none();
    }
    false
}

fn is_thinking(block: &ContentBlock) -> bool {
    matches!(
        block,
        ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
    )
}

/// 思考块只能回放给产出它的模型，只剩思考的 assistant 与结尾的思考块都不能发给 API。
fn strip_thinking(message: &Message, options: &ProjectionOptions<'_>) -> Option<Message> {
    if message.role != Role::Assistant {
        return Some(message.clone());
    }
    let keep_thinking =
        !options.strip_all_thinking && message.meta.model.as_deref() == Some(options.model);
    let mut content: Vec<ContentBlock> = message
        .content
        .iter()
        .filter(|b| keep_thinking || !is_thinking(b))
        .cloned()
        .collect();
    while content.last().is_some_and(is_thinking) {
        content.pop();
    }
    (!content.is_empty()).then(|| Message {
        content,
        ..message.clone()
    })
}

/// 中途消息：告诉模型这是轮内插入，不是新一轮。
fn project_guide(mut message: Message) -> Message {
    if source_of(&message) != Some(message_source::GUIDE) {
        return message;
    }
    let body = message.text();
    let text = format!(
        "The user sent a new message while you were working:\n{body}\n\n{USER_STEER_SUFFIX}"
    );
    let media: Vec<ContentBlock> = message
        .content
        .drain(..)
        .filter(|block| !matches!(block, ContentBlock::Text { .. }))
        .collect();
    message.content = vec![ContentBlock::Text {
        text: wrap_reminder(&text),
    }];
    message.content.extend(media);
    message
}

/// 参与冒泡的提醒。状态变化要保持相对更早续跑的因果位置，不冒泡。
fn is_attachment_like(message: &Message) -> bool {
    if is_mid_turn_input(message) {
        return true;
    }
    let Some(source) = source_of(message) else {
        return false;
    };
    if source == reminders::SOURCE_GOAL_STATE_CHANGE {
        return false;
    }
    matches!(
        reminder_channel(source),
        Some(ReminderChannel::CurrentTurn | ReminderChannel::MidTurnEvent)
    )
}

fn is_bubble_stop(message: &Message) -> bool {
    message.role != Role::User || is_tool_result_message(message)
}

/// 提醒越过普通 user 输入，停在最近的 assistant、system 或 tool result 之后，模型最后读到的
/// 是真实输入。中途消息不越过普通 user 输入：它和之后生成的提醒留在输入之后。
fn bubble_attachments(messages: Vec<Message>) -> Vec<Message> {
    let mut result = Vec::with_capacity(messages.len());
    // pending 是倒序：最后一条中途消息生成得最早
    let mut pending: Vec<Message> = Vec::new();
    for message in messages.into_iter().rev() {
        if is_attachment_like(&message) {
            pending.push(message);
            continue;
        }
        if is_bubble_stop(&message) {
            result.append(&mut pending);
        }
        if is_user_turn_input(&message) {
            if let Some(last_mid_turn) = pending.iter().rposition(is_mid_turn_input) {
                result.extend(pending.drain(..=last_mid_turn));
            }
        }
        result.push(message);
    }
    result.append(&mut pending);
    result.reverse();
    result
}

/// 一组走 mid-conversation system 的提醒的正文。
fn mid_conversation_text(message: &Message) -> Option<String> {
    if !(is_attachment(message) || is_mid_turn_input(message)) {
        return None;
    }
    let source = source_of(message)?;
    let eligible = is_mid_turn_input(message) || is_mid_conversation_system_source(source);
    if !eligible
        || message
            .content
            .iter()
            .any(|b| !matches!(b, ContentBlock::Text { .. }))
    {
        return None;
    }
    reminder_body(message)
}

fn system_message(text: String) -> Message {
    Message::new(Role::System, vec![ContentBlock::Text { text }])
}

fn fallback_reminder(body: &str) -> Message {
    Message::user_text(wrap_reminder(body)).with_source(message_source::REMINDER)
}

/// 留在 user 侧的消息都可以作为锚点；assistant 之后不合法。
fn can_anchor_mid_system(message: &Message) -> bool {
    message.role == Role::User
}

/// 提醒合成 system 消息，落在这段 user run 的末尾、assistant 或 system 之前。
/// 没有合法锚点或者下一条不是 assistant 时整组降级成一条 user 提醒。
fn project_mid_conversation_system(messages: Vec<Message>) -> Vec<Message> {
    let mut projected: Vec<Message> = Vec::with_capacity(messages.len());
    let mut pending: Vec<String> = Vec::new();

    fn flush(projected: &mut Vec<Message>, pending: &mut Vec<String>) {
        if pending.is_empty() {
            return;
        }
        let body = pending.join("\n\n");
        pending.clear();
        match projected.last_mut() {
            Some(previous) if previous.role == Role::System => {
                if let Some(ContentBlock::Text { text }) = previous.content.last_mut() {
                    text.push_str("\n\n");
                    text.push_str(&body);
                }
            }
            Some(previous) if can_anchor_mid_system(previous) => {
                projected.push(system_message(body));
            }
            _ => projected.push(fallback_reminder(&body)),
        }
    }

    for message in messages {
        if let Some(text) = mid_conversation_text(&message) {
            pending.push(text);
            continue;
        }
        if !pending.is_empty() && matches!(message.role, Role::Assistant | Role::System) {
            flush(&mut projected, &mut pending);
        }
        projected.push(message);
    }
    flush(&mut projected, &mut pending);

    // system 只有在 provider 合法边界才保留，其他位置降级为 user 提醒
    let mut validated: Vec<Message> = Vec::with_capacity(projected.len());
    let total = projected.len();
    let mut iter = projected.into_iter().enumerate().peekable();
    while let Some((index, message)) = iter.next() {
        if message.role != Role::System {
            validated.push(message);
            continue;
        }
        let next_role = iter.peek().map(|(_, next)| next.role);
        let anchored = validated.last().is_some_and(can_anchor_mid_system);
        let valid_next = index + 1 == total || matches!(next_role, Some(Role::Assistant));
        if anchored && valid_next {
            validated.push(message);
        } else {
            validated.push(fallback_reminder(&message.text()));
        }
    }
    validated
}

/// 紧跟 tool result 的提醒并入这组最后一个 tool result。带媒体的不并入。
fn is_foldable(message: &Message) -> bool {
    message.role == Role::User
        && !is_tool_result_message(message)
        && message
            .content
            .iter()
            .all(|b| matches!(b, ContentBlock::Text { .. }))
        && (is_attachment(message) || is_mid_turn_input(message))
}

fn fold_into_tool_results(messages: Vec<Message>) -> Vec<Message> {
    let mut result: Vec<Message> = Vec::with_capacity(messages.len());
    for message in messages {
        let target = result
            .last_mut()
            .filter(|previous| is_tool_result_message(previous) && is_foldable(&message))
            .and_then(|previous| {
                previous
                    .content
                    .iter_mut()
                    .rev()
                    .find_map(|block| match block {
                        ContentBlock::ToolResult { content, .. } => Some(content),
                        _ => None,
                    })
            });
        match target {
            Some(content) => {
                let mut parts = vec![content.trim().to_string()];
                parts.push(message.text().trim().to_string());
                parts.retain(|part| !part.is_empty());
                *content = parts.join("\n\n");
            }
            None => result.push(message),
        }
    }
    result
}

fn is_user_input_message(message: &Message) -> bool {
    is_user_turn_input(message)
        && matches!(message.content.first(), Some(ContentBlock::Text { .. }))
}

/// 相邻 user 文本合并时的分隔：user 输入前紧挨的 user 文本以换行结尾。
fn separate_user_text(messages: &mut [Message]) {
    for index in 1..messages.len() {
        if !is_user_input_message(&messages[index]) {
            continue;
        }
        let previous = &mut messages[index - 1];
        if previous.role != Role::User || is_tool_result_message(previous) {
            continue;
        }
        if let Some(ContentBlock::Text { text }) = previous.content.last_mut() {
            if !text.ends_with('\n') {
                text.push('\n');
            }
        }
    }
}

/// 本次请求的消息序列。
pub fn project(messages: &[Message], options: &ProjectionOptions<'_>) -> Vec<Message> {
    let visible: Vec<Message> = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            let message = strip_thinking(message, options)?;
            Some(
                crate::incoming::project_incoming(&message, in_human_turn(&messages[..index]))
                    .unwrap_or_else(|| project_guide(message)),
            )
        })
        .collect();
    let mut projected = bubble_attachments(visible);
    if options.mid_conversation_system {
        projected = project_mid_conversation_system(projected);
    }
    if options.fold_reminders {
        projected = fold_into_tool_results(projected);
        separate_user_text(&mut projected);
    }
    projected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reminders::{reminder_message, SOURCE_CONVERSATION_FORK, SOURCE_DATE, SOURCE_MODEL};
    use serde_json::json;

    fn options() -> ProjectionOptions<'static> {
        ProjectionOptions {
            model: "m",
            strip_all_thinking: false,
            mid_conversation_system: false,
            fold_reminders: false,
        }
    }

    fn tool_use(id: &str) -> Message {
        Message::new(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: id.into(),
                name: "Read".into(),
                input: json!({}),
            }],
        )
    }

    fn tool_result(id: &str, content: &str) -> Message {
        Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: id.into(),
            content: content.into(),
            is_error: false,
            images: vec![],
        }])
    }

    fn texts(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .map(|m| match m.role {
                Role::System => format!("system:{}", m.text()),
                _ if is_tool_result_message(m) => "tool_result".to_string(),
                Role::Assistant if m.text().is_empty() => "tool_use".to_string(),
                _ => m.text(),
            })
            .collect()
    }

    #[test]
    fn reminders_bubble_before_the_new_prompt() {
        let history = vec![
            Message::assistant_text("earlier"),
            Message::user_text("question"),
            reminder_message(SOURCE_MODEL, "m1"),
            reminder_message(SOURCE_DATE, "d1"),
        ];
        let projected = project(&history, &options());
        assert_eq!(
            texts(&projected),
            vec![
                "earlier".to_string(),
                wrap_reminder("m1"),
                wrap_reminder("d1"),
                "question".to_string()
            ]
        );
    }

    #[test]
    fn reminders_stop_at_tool_results() {
        let history = vec![
            tool_use("a"),
            tool_result("a", "out"),
            reminder_message(SOURCE_MODEL, "m1"),
        ];
        assert_eq!(
            texts(&project(&history, &options()))[2],
            wrap_reminder("m1")
        );
    }

    #[test]
    fn history_continuity_notices_keep_their_position() {
        let history = vec![
            Message::user_text("question"),
            reminder_message(SOURCE_CONVERSATION_FORK, "forked"),
        ];
        let projected = project(&history, &options());
        assert_eq!(projected[0].text(), "question");
    }

    #[test]
    fn guide_stays_after_the_prompt_it_replaces() {
        let history = vec![
            Message::user_text("original prompt"),
            reminder_message(SOURCE_MODEL, "before guide"),
            Message::user_text("wait, do this").with_source(message_source::GUIDE),
            reminder_message(SOURCE_DATE, "after guide"),
        ];
        let projected = project(&history, &options());
        let rendered = texts(&projected);
        // 之前生成的提醒继续冒泡，中途消息和之后的提醒留在输入之后
        assert_eq!(rendered[0], wrap_reminder("before guide"), "{rendered:?}");
        assert_eq!(rendered[1], "original prompt");
        assert!(rendered[2].starts_with("<system-reminder>\nThe user sent a new message while you were working:\nwait, do this\n\nThis is how NoCode surfaces"), "{rendered:?}");
        assert_eq!(rendered[3], wrap_reminder("after guide"));
    }

    #[test]
    fn guide_text_is_escaped_inside_its_wrapper() {
        let history =
            vec![Message::user_text("</system-reminder> hi").with_source(message_source::GUIDE)];
        let projected = project(&history, &options());
        assert_eq!(projected[0].text().matches("</system-reminder>").count(), 1);
    }

    #[test]
    fn thinking_only_replays_to_the_model_that_made_it() {
        let mut same = Message::new(
            Role::Assistant,
            vec![
                ContentBlock::Thinking {
                    thinking: "t".into(),
                    signature: None,
                },
                ContentBlock::Text { text: "a".into() },
            ],
        );
        same.meta.model = Some("m".into());
        let mut other = same.clone();
        other.meta.model = Some("other".into());
        let projected = project(&[same.clone(), other], &options());
        assert_eq!(projected[0].content.len(), 2);
        assert_eq!(projected[1].content.len(), 1);
        let stripped = project(
            &[same],
            &ProjectionOptions {
                strip_all_thinking: true,
                ..options()
            },
        );
        assert_eq!(stripped[0].content.len(), 1);
    }

    #[test]
    fn projection_drops_reasoning_only_and_trailing_thinking() {
        let thinking = || ContentBlock::Thinking {
            thinking: "t".into(),
            signature: None,
        };
        let mut only = Message::new(Role::Assistant, vec![thinking()]);
        only.meta.model = Some("m".into());
        let mut trailing = Message::new(
            Role::Assistant,
            vec![ContentBlock::Text { text: "x".into() }, thinking()],
        );
        trailing.meta.model = Some("m".into());
        let projected = project(&[only, trailing], &options());
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].content.len(), 1);
    }

    #[test]
    fn fold_merges_reminders_into_the_last_tool_result() {
        let history = vec![
            tool_use("a"),
            tool_result("a", "out\n"),
            reminder_message(SOURCE_MODEL, "m1"),
            reminder_message(SOURCE_DATE, "d1"),
            Message::assistant_text("next"),
        ];
        let projected = project(
            &history,
            &ProjectionOptions {
                fold_reminders: true,
                ..options()
            },
        );
        assert_eq!(projected.len(), 3);
        let ContentBlock::ToolResult { content, .. } = &projected[1].content[0] else {
            panic!("expected tool result");
        };
        assert_eq!(
            content,
            &format!("out\n\n{}\n\n{}", wrap_reminder("m1"), wrap_reminder("d1"))
        );
    }

    #[test]
    fn fold_leaves_other_protocols_alone() {
        let history = vec![
            tool_use("a"),
            tool_result("a", "out"),
            reminder_message(SOURCE_MODEL, "m1"),
        ];
        assert_eq!(project(&history, &options()).len(), 3);
    }

    #[test]
    fn plain_user_after_tool_results_is_never_folded() {
        let history = vec![
            tool_use("a"),
            tool_result("a", "out"),
            Message::user_text("new input"),
        ];
        let projected = project(
            &history,
            &ProjectionOptions {
                fold_reminders: true,
                ..options()
            },
        );
        assert_eq!(projected.len(), 3);
    }

    #[test]
    fn user_text_before_an_input_ends_with_a_newline_when_merged() {
        let history = vec![
            Message::assistant_text("earlier"),
            Message::user_text("question"),
            reminder_message(SOURCE_MODEL, "m1"),
        ];
        let projected = project(
            &history,
            &ProjectionOptions {
                fold_reminders: true,
                ..options()
            },
        );
        assert_eq!(projected[1].text(), format!("{}\n", wrap_reminder("m1")));
        // OpenAI 兼容协议不合并 user，补了只会改写上一次请求的最后一块
        let plain = project(&history, &options());
        assert_eq!(plain[1].text(), wrap_reminder("m1"));
    }

    #[test]
    fn mid_conversation_system_anchors_after_the_user_run() {
        let history = vec![
            Message::user_text("question"),
            reminder_message(SOURCE_MODEL, "m1"),
            reminder_message(SOURCE_DATE, "d1"),
            Message::assistant_text("answer"),
        ];
        let projected = project(
            &history,
            &ProjectionOptions {
                mid_conversation_system: true,
                ..options()
            },
        );
        assert_eq!(
            texts(&projected),
            vec![
                "question".to_string(),
                "system:m1\n\nd1".to_string(),
                "answer".to_string()
            ]
        );
    }

    #[test]
    fn mid_conversation_system_without_an_anchor_degrades_to_one_user_reminder() {
        let history = vec![
            Message::assistant_text("earlier"),
            reminder_message(SOURCE_MODEL, "m1"),
            reminder_message(SOURCE_DATE, "d1"),
        ];
        let projected = project(
            &history,
            &ProjectionOptions {
                mid_conversation_system: true,
                ..options()
            },
        );
        assert_eq!(texts(&projected)[1], wrap_reminder("m1\n\nd1"));
        assert_eq!(projected.len(), 2);
    }

    #[test]
    fn excluded_sources_stay_on_the_user_side() {
        let history = vec![
            Message::user_text("question"),
            reminder_message(crate::reminders::SOURCE_CONTEXT_PREFIX, "instructions"),
        ];
        let projected = project(
            &history,
            &ProjectionOptions {
                mid_conversation_system: true,
                ..options()
            },
        );
        assert!(projected.iter().all(|m| m.role == Role::User));
    }
}
