//! 运行时提醒：模型每次请求前按节奏写进历史的隐藏消息。
//!
//! 对应原 `core/src/runtime/helpers/runtime-reminders.ts` 与
//! `core/src/system-reminder/source.ts`。节奏全部由历史推导
//! （靠 [`nocode_providers::MessageMeta::source`] 区分提醒种类），恢复会话后不用
//! 另存计数器。文案保持与原版一致。

use std::sync::OnceLock;

use nocode_providers::{message_source, ContentBlock, Message, Role};
use regex::Regex;

pub const SOURCE_RUNTIME_MODE: &str = "runtime_mode";
pub const SOURCE_PLAN_MODE_EXIT: &str = "plan_mode_exit";
pub const SOURCE_TODO: &str = "todo_reminder";
pub const SOURCE_SILENT_TURN: &str = "silent_turn_reminder";
pub const SOURCE_MODEL_ANOMALY: &str = "model_anomaly";
pub const SOURCE_CONTEXT_PREFIX: &str = "context_prefix";
pub const SOURCE_SESSION_CONTEXT: &str = "session_context";
pub const SOURCE_ENVIRONMENT: &str = "environment";
pub const SOURCE_MODEL: &str = "model";
pub const SOURCE_OUTPUT_STYLE_INSTRUCTIONS: &str = "output_style_instructions";
pub const SOURCE_OUTPUT_STYLE: &str = "output_style";
pub const SOURCE_DATE: &str = "date";
pub const SOURCE_SKILLS_LISTING: &str = "skills_listing";
pub const SOURCE_AGENT_LISTING: &str = "agent_listing_delta";
pub const SOURCE_FILE_RESTORE: &str = "resume_referenced_session_context";
pub const SOURCE_PLAN_FILE_REFERENCE: &str = "plan_file_reference";
pub const SOURCE_PROMPT_ATTACHMENT: &str = "prompt_attachment";
pub const SOURCE_REFERENCED_SESSION: &str = "referenced_session_context";
pub const SOURCE_REWIND_NOTICE: &str = "rewind_notice";
pub const SOURCE_CONVERSATION_FORK: &str = "conversation_fork";
pub const SOURCE_SELECTION_SIDE_CHAT: &str = "selection_side_chat";
pub const SOURCE_RESUME_GOAL_STATE: &str = "resume_goal_state";
pub const SOURCE_GOAL_STATE_CHANGE: &str = "goal_state_change";
pub const SOURCE_TARGET_CONTINUATION: &str = "target_continuation";
pub const SOURCE_GOAL_VERIFICATION: &str = "goal_completion_verification";
/// 交互视图的 widget 状态（不可信页面数据，随下一条用户输入交给模型）。
pub const SOURCE_GEN_UI_STATE: &str = "gen_ui_state";
/// 旧版本写入的日期变化提醒来源；新提醒统一走 [`SOURCE_DATE`]。
const LEGACY_SOURCE_DATE_CHANGE: &str = "date_change";

/// 提醒的送达通道，决定它在请求投影里能不能移动。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReminderChannel {
    CurrentTurn,
    ToolResult,
    HistoryContinuity,
    MidTurnEvent,
    RealUser,
}

/// 来源 → 通道。未登记的来源不是提醒。
pub fn reminder_channel(source: &str) -> Option<ReminderChannel> {
    Some(match source {
        SOURCE_GEN_UI_STATE
        | SOURCE_SESSION_CONTEXT
        | SOURCE_ENVIRONMENT
        | SOURCE_MODEL
        | SOURCE_OUTPUT_STYLE_INSTRUCTIONS
        | SOURCE_DATE
        | SOURCE_AGENT_LISTING
        | SOURCE_CONTEXT_PREFIX
        | SOURCE_SKILLS_LISTING
        | SOURCE_RUNTIME_MODE
        | SOURCE_PLAN_MODE_EXIT
        | SOURCE_OUTPUT_STYLE
        | SOURCE_REFERENCED_SESSION
        | SOURCE_TODO
        | SOURCE_SILENT_TURN
        | SOURCE_FILE_RESTORE
        | SOURCE_PLAN_FILE_REFERENCE
        | SOURCE_PROMPT_ATTACHMENT
        | LEGACY_SOURCE_DATE_CHANGE
        | message_source::REMINDER => ReminderChannel::CurrentTurn,
        SOURCE_GOAL_STATE_CHANGE | SOURCE_MODEL_ANOMALY => ReminderChannel::MidTurnEvent,
        SOURCE_RESUME_GOAL_STATE
        | SOURCE_REWIND_NOTICE
        | SOURCE_CONVERSATION_FORK
        | SOURCE_SELECTION_SIDE_CHAT => ReminderChannel::HistoryContinuity,
        SOURCE_GOAL_VERIFICATION => ReminderChannel::ToolResult,
        SOURCE_TARGET_CONTINUATION => ReminderChannel::RealUser,
        _ => return None,
    })
}

/// 走 mid-conversation system 的来源：除这几种外全部可以。
pub fn is_mid_conversation_system_source(source: &str) -> bool {
    reminder_channel(source).is_some()
        && !matches!(
            source,
            // 页面状态是不可信数据，必须留在 user 侧
            SOURCE_GEN_UI_STATE
                | SOURCE_SESSION_CONTEXT
                | SOURCE_CONTEXT_PREFIX
                // Fork 边界必须位于新问题之前
                | SOURCE_CONVERSATION_FORK
                | SOURCE_SELECTION_SIDE_CHAT
                | SOURCE_TARGET_CONTINUATION
                | SOURCE_GOAL_VERIFICATION
        )
}

const MODE_TURNS_BETWEEN_ATTACHMENTS: u32 = 5;
const MODE_FULL_EVERY_N_ATTACHMENTS: u32 = 5;
const TODO_TURNS_SINCE_WRITE: u32 = 10;
const TODO_TURNS_BETWEEN_REMINDERS: u32 = 10;
const SILENT_TURNS_BETWEEN_REMINDERS: u32 = 5;
const SILENT_MAX_REMINDERS_PER_STRETCH: u32 = 3;

const ASK_USER_QUESTION: &str = "AskUserQuestion";
const EXIT_PLAN_MODE: &str = "ExitPlanMode";

const SILENT_TURN_BODY: &str = "The user hasn't heard from you in a while. As you continue, keep them updated when there's something to tell — a finding, a change of plan.";
const SILENT_PLACEHOLDERS: &[&str] = &["(no content)", "No response requested."];

const PLAN_MODE_FULL: &str = "Plan mode is active. The user indicated that they do not want you to execute yet -- you MUST NOT make any edits, run any non-readonly tools (including changing configs or making commits), or otherwise make any changes to the system. This supercedes any other instructions you have received.";

const PLAN_WORKFLOW: &str = r#"## Plan Workflow

### Phase 1: Initial Understanding
Goal: Gain a comprehensive understanding of the user's request by reading through code and asking them questions. Critical: In this phase you should only use the Explore subagent type.

1. Focus on understanding the user's request and the code associated with their request. Actively search for existing functions, utilities, and patterns that can be reused — avoid proposing new code when suitable implementations already exist.

2. **Launch up to 3 Explore agents IN PARALLEL** (single message, multiple tool calls) to efficiently explore the codebase.
   - Use 1 agent when the task is isolated to known files, the user provided specific file paths, or you're making a small targeted change.
   - Use multiple agents when: the scope is uncertain, multiple areas of the codebase are involved, or you need to understand existing patterns before planning.
   - Quality over quantity - 3 agents maximum, but you should try to use the minimum number of agents necessary (usually just 1)
   - If using multiple agents: Provide each agent with a specific search focus or area to explore. Example: One agent searches for existing implementations, another explores related components, a third investigating testing patterns

### Phase 2: Design
Goal: Design an implementation approach based on the user's intent and your exploration results from Phase 1.

- Provide comprehensive background context from Phase 1 exploration including filenames and code path traces
- Describe requirements and constraints
- Produce a detailed implementation plan

### Phase 3: Review
Goal: Review the plan(s) from Phase 2 and ensure alignment with the user's intentions.
1. Read the critical files you identified during exploration to deepen your understanding
2. Ensure that the plans align with the user's original request
3. Use AskUserQuestion to clarify any remaining questions with the user

### Phase 4: Final Plan
Goal: Prepare your complete final plan for the `plan` parameter of ExitPlanMode.
- Begin with a **Context** section: explain why this change is being made — the problem or need it addresses, what prompted it, and the intended outcome
- Include only your recommended approach, not all alternatives
- Ensure that the final plan is concise enough to scan quickly, but detailed enough to execute effectively
- Name the critical files to be modified. For changes that repeat a pattern across many files, describe the pattern once and list a few representative paths — do not enumerate every file or line number
- Reference existing functions and utilities you found that should be reused, with their file paths
- Include a verification section describing how to test the changes end-to-end (run the code, use MCP tools, run tests)

### Phase 5: Call ExitPlanMode
At the very end of your turn, once you have asked the user questions and are happy with your final plan - you should always call ExitPlanMode to indicate to the user that you are done planning. When calling ExitPlanMode, pass the complete final plan in its `plan` parameter.
This is critical - your turn should only end with either using the AskUserQuestion tool OR calling ExitPlanMode. Do not stop unless it's for these 2 reasons

**Important:** Use AskUserQuestion ONLY to clarify requirements or choose between approaches. Use ExitPlanMode to request plan approval. Do NOT ask about plan approval in any other way - no text questions, no AskUserQuestion. Phrases like "Is this plan okay?", "Should I proceed?", "How does this plan look?", "Any changes before we start?", or similar MUST use ExitPlanMode.

NOTE: At any point in time through this workflow you should feel free to ask the user questions or clarifications using the AskUserQuestion tool. Don't make large assumptions about user intent. The goal is to present a well researched plan to the user, and tie any loose ends before implementation begins."#;

const PLAN_MODE_SPARSE: &str = "Plan mode still active (see full instructions earlier in conversation). Read-only. Follow 5-phase workflow. End turns with AskUserQuestion (for clarifications) or ExitPlanMode (for plan approval). Never ask about plan approval via text or AskUserQuestion.";

const PLAN_MODE_EXIT: &str = "## Exited Plan Mode\n\nYou have exited plan mode. You can now make edits, run tools, and take actions.";

const TODO_BODY: &str = "The TodoWrite tool hasn't been used recently. If you're working on tasks that would benefit from tracking progress, consider using the TodoWrite tool to track progress. Also consider cleaning up the todo list if has become stale and no longer matches what you are working on. Only use it if it's relevant to the current work. This is just a gentle reminder - ignore if not applicable.\n";

const REMINDER_OPEN: &str = "<system-reminder>\n";
const REMINDER_CLOSE: &str = "\n</system-reminder>";

fn nested_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<(/?system-reminder\b)").expect("valid regex"))
}

/// 中和正文里的提醒标签：含大小写变体的标签只转义起始 `<`。
pub fn sanitize_reminder_body(body: &str) -> String {
    nested_tag_re().replace_all(body, "&lt;$1").into_owned()
}

/// 把正文包成模型看到的提醒。
pub fn wrap_reminder(body: &str) -> String {
    format!(
        "{REMINDER_OPEN}{}{REMINDER_CLOSE}",
        sanitize_reminder_body(body)
    )
}

/// 提醒消息的正文（去掉包装）；不是包装好的提醒时返回 None。
pub fn reminder_body(message: &Message) -> Option<String> {
    let text = message.text();
    text.strip_prefix(REMINDER_OPEN)?
        .strip_suffix(REMINDER_CLOSE)
        .map(str::to_string)
}

/// 带来源标记的提醒消息。
pub fn reminder_message(source: &str, body: &str) -> Message {
    Message::user_text(wrap_reminder(body)).with_source(source)
}

fn source_of(message: &Message) -> Option<&str> {
    message.meta.source.as_deref()
}

/// 提醒类消息不算对话内容（与原版 runtime attachment 同义）。
pub fn is_attachment(message: &Message) -> bool {
    source_of(message)
        .and_then(reminder_channel)
        .is_some_and(|channel| channel != ReminderChannel::RealUser)
}

/// 含工具结果的 user 消息。
pub fn is_tool_result_message(message: &Message) -> bool {
    message.role == Role::User
        && message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
}

/// 新一轮用户输入：真实输入、打断标记、压缩摘要；中途引导不算。
pub fn is_user_turn_input(message: &Message) -> bool {
    if message.role != Role::User || is_tool_result_message(message) || is_attachment(message) {
        return false;
    }
    !source_of(message).is_some_and(|source| {
        source == message_source::GUIDE || crate::incoming::is_mid_turn_source(source)
    })
}

fn is_visible_text(text: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty() && !SILENT_PLACEHOLDERS.contains(&trimmed)
}

fn calls_tool(message: &Message, names: &[&str]) -> bool {
    message.content.iter().any(|b| match b {
        ContentBlock::ToolUse { name, .. } => names.iter().any(|n| name.eq_ignore_ascii_case(n)),
        _ => false,
    })
}

fn is_reasoning_only(message: &Message) -> bool {
    !message.content.is_empty()
        && message.content.iter().all(|b| {
            matches!(
                b,
                ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
            )
        })
}

/// 连续多次模型响应都没有对用户说话时提醒一下。
pub fn silent_turn_reminder(messages: &[Message]) -> Option<&'static str> {
    let mut silent_turns = 0;
    let mut reminders = 0;
    for message in messages.iter().rev() {
        if source_of(message) == Some(SOURCE_SILENT_TURN) {
            reminders += 1;
            if reminders >= SILENT_MAX_REMINDERS_PER_STRETCH {
                return None;
            }
            continue;
        }
        if is_attachment(message) {
            continue;
        }
        if is_user_turn_input(message) {
            break;
        }
        if message.role != Role::Assistant {
            continue;
        }
        let communicated = message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if is_visible_text(text)));
        if communicated || calls_tool(message, &[ASK_USER_QUESTION, EXIT_PLAN_MODE]) {
            break;
        }
        if reminders == 0 {
            silent_turns += 1;
        }
    }
    (silent_turns >= SILENT_TURNS_BETWEEN_REMINDERS).then_some(SILENT_TURN_BODY)
}

pub fn is_todo_write(name: &str) -> bool {
    name.eq_ignore_ascii_case("TodoWrite") || name.eq_ignore_ascii_case("todo")
}

/// (距上次 TodoWrite 的响应数, 距上次提醒的响应数)
fn todo_turn_counts(messages: &[Message]) -> (u32, u32) {
    let mut after = 0;
    let mut since_write = None;
    let mut since_reminder = None;
    for message in messages.iter().rev() {
        if since_reminder.is_none() && source_of(message) == Some(SOURCE_TODO) {
            since_reminder = Some(after);
        }
        if since_write.is_some() && since_reminder.is_some() {
            break;
        }
        if is_attachment(message) || message.role != Role::Assistant {
            continue;
        }
        if is_reasoning_only(message) {
            continue;
        }
        if since_write.is_none()
            && message
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse { name, .. } if is_todo_write(name)))
        {
            since_write = Some(after);
        }
        after += 1;
    }
    (
        since_write.unwrap_or(after),
        since_reminder.unwrap_or(after),
    )
}

/// 最近一次 TodoWrite 写下的清单：`1. [status] content`。
fn current_todos(messages: &[Message]) -> Vec<String> {
    for message in messages.iter().rev() {
        for block in message.content.iter().rev() {
            let ContentBlock::ToolUse { name, input, .. } = block else {
                continue;
            };
            if !is_todo_write(name) {
                continue;
            }
            let Some(items) = input["todos"].as_array() else {
                return Vec::new();
            };
            return items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    format!(
                        "{}. [{}] {}",
                        i + 1,
                        item["status"].as_str().unwrap_or("pending"),
                        item["content"].as_str().unwrap_or_default()
                    )
                })
                .collect();
        }
    }
    Vec::new()
}

pub fn todo_reminder(messages: &[Message]) -> Option<String> {
    let (since_write, since_reminder) = todo_turn_counts(messages);
    if since_write < TODO_TURNS_SINCE_WRITE || since_reminder < TODO_TURNS_BETWEEN_REMINDERS {
        return None;
    }
    let mut body = TODO_BODY.to_string();
    let todos = current_todos(messages);
    if !todos.is_empty() {
        body.push_str(&format!(
            "\n\nHere are the existing contents of your todo list:\n\n[{}]",
            todos.join("\n")
        ));
    }
    Some(body)
}

/// 本计划段内：(是否已有模式提醒, 其后的用户轮数, 已发提醒数)。
fn mode_reminder_counts(messages: &[Message]) -> (bool, u32, u32) {
    let mut found = false;
    let mut turns = 0;
    let mut count = 0;
    // 本轮 prompt 在模型回应之前不计入，否则提醒比应有的早一轮
    let mut skip_unanswered = true;
    for message in messages.iter().rev() {
        match source_of(message) {
            Some(SOURCE_PLAN_MODE_EXIT) => break,
            Some(SOURCE_RUNTIME_MODE) => {
                found = true;
                count += 1;
                continue;
            }
            _ => {}
        }
        if found || is_attachment(message) {
            continue;
        }
        if message.role == Role::Assistant {
            skip_unanswered = false;
        }
        if is_user_turn_input(message) {
            if skip_unanswered {
                skip_unanswered = false;
            } else {
                turns += 1;
            }
        }
    }
    (found, turns, count)
}

pub fn mode_reminder(messages: &[Message], plan_active: bool) -> Option<String> {
    if !plan_active {
        return None;
    }
    let (found, turns, count) = mode_reminder_counts(messages);
    if found && turns < MODE_TURNS_BETWEEN_ATTACHMENTS {
        return None;
    }
    Some(if (count + 1) % MODE_FULL_EVERY_N_ATTACHMENTS == 1 {
        format!("{PLAN_MODE_FULL}\n\n{PLAN_WORKFLOW}")
    } else {
        PLAN_MODE_SPARSE.to_string()
    })
}

/// 历史里有完整的 plan 提醒（简短提醒不算）。
pub fn has_full_mode_reminder(messages: &[Message]) -> bool {
    messages.iter().any(|message| {
        source_of(message) == Some(SOURCE_RUNTIME_MODE)
            && reminder_body(message).is_some_and(|body| body != PLAN_MODE_SPARSE)
    })
}

/// 离开 plan 模式后补一条退出提醒（每段计划只发一次）。
pub fn plan_exit_reminder(messages: &[Message], plan_active: bool) -> Option<&'static str> {
    if plan_active {
        return None;
    }
    for message in messages.iter().rev() {
        match source_of(message) {
            Some(SOURCE_PLAN_MODE_EXIT) => return None,
            Some(SOURCE_RUNTIME_MODE) => return Some(PLAN_MODE_EXIT),
            _ => {}
        }
    }
    None
}

pub fn date_change_reminder(date: &str) -> String {
    format!(
        "The date has changed. Today's date is now {date}. No need to announce the new date — the user's own clock shows it."
    )
}

/// [`collect`] 的本次收集条件。
#[derive(Debug, Clone, Default)]
pub struct CollectOptions {
    pub plan_active: bool,
    /// 工具集里有 TodoWrite。
    pub todo_tool: bool,
    /// 主 agent 且本轮已经请求过模型。
    pub silent_turns: bool,
}

/// 本次请求前要写进历史的提醒，顺序与原版一致。
/// 消息逐条写入后才影响下一条的判定，这里的判定全部基于写入前的历史，
/// 所以先退出计划再进入的情况不会同一次发两条。
pub fn collect(messages: &[Message], options: &CollectOptions) -> Vec<Message> {
    let mut out = Vec::new();
    if let Some(body) = plan_exit_reminder(messages, options.plan_active) {
        out.push(reminder_message(SOURCE_PLAN_MODE_EXIT, body));
    }
    if let Some(body) = mode_reminder(messages, options.plan_active) {
        out.push(reminder_message(SOURCE_RUNTIME_MODE, &body));
    }
    if options.todo_tool {
        if let Some(body) = todo_reminder(messages) {
            out.push(reminder_message(SOURCE_TODO, &body));
        }
    }
    if options.silent_turns {
        if let Some(body) = silent_turn_reminder(messages) {
            out.push(reminder_message(SOURCE_SILENT_TURN, body));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool_turn(name: &str) -> Message {
        Message::new(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "c".into(),
                name: name.into(),
                input: json!({}),
            }],
        )
    }

    fn silent_history(turns: usize) -> Vec<Message> {
        let mut out = vec![Message::user_text("go")];
        for _ in 0..turns {
            out.push(tool_turn("Read"));
            out.push(Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "c".into(),
                content: "ok".into(),
                is_error: false,
                images: vec![],
            }]));
        }
        out
    }

    #[test]
    fn silent_reminder_after_five_quiet_responses() {
        assert!(silent_turn_reminder(&silent_history(4)).is_none());
        assert!(silent_turn_reminder(&silent_history(5)).is_some());
    }

    #[test]
    fn visible_text_resets_silence() {
        let mut history = silent_history(5);
        history.push(Message::assistant_text("found the bug"));
        assert!(silent_turn_reminder(&history).is_none());
    }

    #[test]
    fn placeholder_text_is_not_communication() {
        let mut history = silent_history(4);
        history.push(Message::assistant_text("(no content)"));
        assert!(silent_turn_reminder(&history).is_some());
    }

    #[test]
    fn an_anomaly_warning_does_not_break_a_silent_stretch() {
        let mut history = silent_history(3);
        history.push(reminder_message(SOURCE_MODEL_ANOMALY, "stop repeating"));
        history.extend(silent_history(2).into_iter().skip(1));
        assert!(silent_turn_reminder(&history).is_some());
    }

    #[test]
    fn silent_reminders_stop_after_three_in_a_stretch() {
        let mut history = silent_history(5);
        for _ in 0..3 {
            history.push(reminder_message(SOURCE_SILENT_TURN, SILENT_TURN_BODY));
            history.extend(silent_history(5).into_iter().skip(1));
        }
        assert!(silent_turn_reminder(&history).is_none());
    }

    #[test]
    fn todo_reminder_waits_ten_turns_and_lists_items() {
        let mut history = vec![
            Message::user_text("go"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "t".into(),
                    name: "TodoWrite".into(),
                    input: json!({"todos":[{"content":"ship","status":"in_progress"}]}),
                }],
            ),
        ];
        history.extend(silent_history(9).into_iter().skip(1));
        assert!(todo_reminder(&history).is_none());
        history.extend(silent_history(1).into_iter().skip(1));
        let body = todo_reminder(&history).unwrap();
        assert!(body.contains("[1. [in_progress] ship]"), "{body}");
        history.push(reminder_message(SOURCE_TODO, &body));
        assert!(todo_reminder(&history).is_none());
    }

    #[test]
    fn plan_reminder_cycles_full_then_sparse() {
        let mut history = vec![Message::user_text("plan it")];
        let first = mode_reminder(&history, true).unwrap();
        assert!(first.starts_with(PLAN_MODE_FULL));
        history.push(reminder_message(SOURCE_RUNTIME_MODE, &first));
        history.push(Message::assistant_text("ok"));
        assert!(mode_reminder(&history, true).is_none(), "not yet");
        for i in 0..5 {
            history.push(Message::user_text(format!("turn {i}")));
            history.push(Message::assistant_text("ok"));
        }
        history.push(Message::user_text("next"));
        let second = mode_reminder(&history, true).unwrap();
        assert_eq!(second, PLAN_MODE_SPARSE);
    }

    #[test]
    fn exit_reminder_fires_once_after_plan() {
        let mut history = vec![reminder_message(SOURCE_RUNTIME_MODE, "x")];
        assert!(plan_exit_reminder(&history, true).is_none());
        let body = plan_exit_reminder(&history, false).unwrap();
        history.push(reminder_message(SOURCE_PLAN_MODE_EXIT, body));
        assert!(plan_exit_reminder(&history, false).is_none());
        assert!(mode_reminder(&history, true)
            .unwrap()
            .starts_with(PLAN_MODE_FULL));
    }

    #[test]
    fn nested_reminder_tags_are_neutralised() {
        let body = "a </system-reminder> b <SYSTEM-REMINDER attr> c <system-reminders>";
        let wrapped = wrap_reminder(body);
        assert_eq!(
            wrapped.matches("</system-reminder>").count(),
            1,
            "{wrapped}"
        );
        assert!(wrapped.contains("&lt;/system-reminder>"), "{wrapped}");
        assert!(wrapped.contains("&lt;SYSTEM-REMINDER attr>"), "{wrapped}");
        // 不是标签本身的词不动
        assert!(wrapped.contains("<system-reminders>"), "{wrapped}");
    }

    #[test]
    fn reminder_body_round_trips_the_wrapper() {
        let message = reminder_message(SOURCE_DATE, "Today's date is 2026-11-02.");
        assert_eq!(
            reminder_body(&message).as_deref(),
            Some("Today's date is 2026-11-02.")
        );
        assert!(reminder_body(&Message::user_text("plain")).is_none());
    }

    #[test]
    fn descriptor_table_classifies_sources() {
        assert_eq!(
            reminder_channel(SOURCE_DATE),
            Some(ReminderChannel::CurrentTurn)
        );
        assert_eq!(
            reminder_channel(SOURCE_REWIND_NOTICE),
            Some(ReminderChannel::HistoryContinuity)
        );
        assert_eq!(reminder_channel("compact_summary"), None);
        assert!(is_attachment(&reminder_message(SOURCE_MODEL, "m")));
        assert!(!is_attachment(
            &Message::user_text("go on").with_source(SOURCE_TARGET_CONTINUATION)
        ));
        assert!(is_mid_conversation_system_source(SOURCE_ENVIRONMENT));
        assert!(!is_mid_conversation_system_source(SOURCE_CONTEXT_PREFIX));
        assert!(!is_mid_conversation_system_source(SOURCE_CONVERSATION_FORK));
        assert_eq!(
            reminder_channel(SOURCE_SELECTION_SIDE_CHAT),
            Some(ReminderChannel::HistoryContinuity)
        );
        assert!(!is_mid_conversation_system_source(
            SOURCE_SELECTION_SIDE_CHAT
        ));
        assert!(!is_mid_conversation_system_source("compact_summary"));
    }
}
