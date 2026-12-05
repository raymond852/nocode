//! 上下文压缩：摘要压缩（自动 / 手动 `/compact`）。
//!
//! 对应原 `core/src/compact/*`。本模块只放策略与纯函数，模型调用由
//! [`crate::agent::AgentHandle`] 负责。常量与提示词保持与原版一致，
//! 压缩行为才能和原版会话对上。

use std::sync::OnceLock;

use nocode_providers::{ContentBlock, FailureKind, Message, ProviderError, Role, Usage};
use regex::Regex;

pub const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;
pub const DEFAULT_OUTPUT_RESERVE_TOKENS: u64 = 32_000;
pub const PREFLIGHT_OUTPUT_RESERVE_TOKENS: u64 = 21_000;
pub const MAX_OUTPUT_TOKENS_FOR_SUMMARY: u32 = 20_000;
pub const AUTOCOMPACT_BUFFER_TOKENS: u64 = 13_000;
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;
pub const MAX_PROMPT_TOO_LONG_RETRIES: u32 = 3;
pub const PROMPT_TOO_LONG_RETRY_MARKER: &str =
    "[earlier conversation truncated for compaction retry]";
pub const PROMPT_TOO_LONG_USER_MESSAGE: &str =
    "Conversation too long to compact automatically. Try /compact again after narrowing the active context.";

/// 原版 `ESTIMATED_TOKEN_CHAR_DIVISOR`：无 provider 用量时按字符数估算。
const TOKEN_CHAR_DIVISOR: usize = 3;

/// 单模型的压缩窗口配置。
#[derive(Debug, Clone, Copy)]
pub struct CompactPolicy {
    pub enabled: bool,
    pub context_window: u64,
    pub max_output_tokens: Option<u64>,
}

impl Default for CompactPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            context_window: DEFAULT_CONTEXT_WINDOW,
            max_output_tokens: None,
        }
    }
}

impl CompactPolicy {
    /// provider 的窗口是输入输出共享的，阈值分母要先扣掉输出预留，至多 21K。
    pub fn output_reserve(&self) -> u64 {
        self.max_output_tokens
            .unwrap_or(DEFAULT_OUTPUT_RESERVE_TOKENS)
            .min(PREFLIGHT_OUTPUT_RESERVE_TOKENS)
            .min(self.context_window)
    }

    pub fn effective_window(&self) -> u64 {
        self.context_window.saturating_sub(self.output_reserve())
    }

    pub fn threshold(&self) -> u64 {
        self.effective_window()
            .saturating_sub(AUTOCOMPACT_BUFFER_TOKENS)
    }
}

/// 这次请求送进窗口的输入（含缓存读写）。
fn usage_input_tokens(usage: &Usage) -> u64 {
    usage.input_tokens
        + usage.cache_read_input_tokens.unwrap_or(0)
        + usage.cache_creation_input_tokens.unwrap_or(0)
}

pub(crate) fn block_chars(block: &ContentBlock) -> usize {
    match block {
        // 原版按 JS 字符串长度算：一个 CJK 字符算 1，不是 UTF-8 的 3 字节
        ContentBlock::Text { text } => text.chars().count(),
        ContentBlock::Thinking { thinking, .. } => thinking.chars().count(),
        ContentBlock::RedactedThinking { data } => data.len(),
        ContentBlock::ToolUse { name, input, .. } => {
            name.chars().count() + input.to_string().chars().count()
        }
        ContentBlock::ToolResult {
            content, images, ..
        } => content.chars().count() + images.len() * IMAGE_ESTIMATE_CHARS,
        ContentBlock::Image { .. } | ContentBlock::File { .. } => IMAGE_ESTIMATE_CHARS,
    }
}

/// 图片按固定 token 量估算：base64 长度与模型实际计费无关。
const IMAGE_ESTIMATE_CHARS: usize = 2_000 * TOKEN_CHAR_DIVISOR;

pub fn estimate_tokens(messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(|m| {
            let chars: usize = m.content.iter().map(block_chars).sum();
            chars.div_ceil(TOKEN_CHAR_DIVISOR) as u64
        })
        .sum()
}

/// 摘要流失败后能否改走非流式。流式输出没进 session 也没进界面，可以安全丢弃；
/// 超限与媒体过大各有处理，配置错误和 HTTP 的明确拒绝属于请求本身，换线路只是掩盖，
/// 只有 404 说明端点不支持流式。TLS 校验失败这类致命的连接错误换线路也一样。
pub(crate) fn stream_failure_allows_fallback(error: &ProviderError) -> bool {
    if error.kind() == FailureKind::ContextExceeded || crate::media::is_media_too_large_error(error)
    {
        return false;
    }
    match error {
        ProviderError::MissingApiKey(_)
        | ProviderError::UnknownProvider(_)
        | ProviderError::InvalidOption(_)
        | ProviderError::InvalidToolInput(_) => false,
        ProviderError::Http { status, .. } | ProviderError::RetryableHttp { status, .. } => {
            *status == 404
        }
        ProviderError::Network(_) => error.kind() == FailureKind::Transient,
        _ => true,
    }
}

/// 当前上下文占用：最近一次输入用量为正的 assistant 为基准，其后消息用估算补齐。
/// 不回 usage 的 OpenAI 兼容端点记下的是全零用量，不能当基准；只有输入没有输出时，
/// 这条回复本身没被用量覆盖，也交给估算（与原版 `persistedTokenUsageBaseline` 一致）。
pub fn context_tokens(messages: &[Message]) -> u64 {
    for (index, message) in messages.iter().enumerate().rev() {
        if message.role != Role::Assistant {
            continue;
        }
        let Some(usage) = &message.meta.usage else {
            continue;
        };
        let input = usage_input_tokens(usage);
        if input == 0 {
            continue;
        }
        return if usage.output_tokens > 0 {
            input + usage.output_tokens + estimate_tokens(&messages[index + 1..])
        } else {
            input + estimate_tokens(&messages[index..])
        };
    }
    estimate_tokens(messages)
}

fn is_context_prefix(message: &Message) -> bool {
    message.role == Role::System
        || message.meta.source.as_deref() == Some(nocode_providers::message_source::REMINDER)
        || (message.role == Role::User
            && message.text().trim_start().starts_with("<system-reminder>"))
}

/// 开头那段上下文前缀的长度：压缩时原样留在最前面，不参与分组。
fn prefix_len(messages: &[Message]) -> usize {
    messages.iter().take_while(|m| is_context_prefix(m)).count()
}

/// 按回复分组后每组的起点（原版 `groupByAssistantStartedRounds`）：assistant 开始新的一组，
/// 开头不是 assistant 的消息自成一组；同一次回复被服务端工具轮拆成的几条 assistant
/// （`reply_id` 相同）算一组。
fn group_starts<'a>(messages: impl IntoIterator<Item = &'a Message>) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut last_reply = None;
    for (index, message) in messages.into_iter().enumerate() {
        if index == 0 {
            starts.push(0);
        }
        if message.role != Role::Assistant {
            continue;
        }
        let reply = message.meta.reply_id.as_deref();
        if index > 0 && (reply.is_none() || reply != last_reply) {
            starts.push(index);
        }
        last_reply = reply;
    }
    starts
}

fn reply_groups(messages: &[Message]) -> Vec<&[Message]> {
    let starts = group_starts(messages);
    starts
        .iter()
        .enumerate()
        .map(|(i, &start)| &messages[start..starts.get(i + 1).copied().unwrap_or(messages.len())])
        .collect()
}

fn group_tokens(groups: &[&[Message]]) -> Vec<u64> {
    groups.iter().map(|group| estimate_tokens(group)).collect()
}

fn token_gap_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(\d[\d,]*)\s*tokens?\s*>\s*(\d[\d,]*)").expect("valid regex")
    })
}

/// 从「N tokens > M」的错误里取超出量，只在 N > M 时有。
pub fn prompt_too_long_gap(error: &str) -> Option<u64> {
    let captures = token_gap_re().captures(error)?;
    let number = |i: usize| captures[i].replace(',', "").parse::<u64>().ok();
    number(1)?.checked_sub(number(2)?).filter(|gap| *gap > 0)
}

/// 至少两组且含 assistant 才值得压缩（原版 `hasEnoughRuntimeEntriesToCompact`）。
pub fn has_enough_messages(messages: &[Message]) -> bool {
    let candidates = || messages.iter().filter(|m| !is_context_prefix(m));
    group_starts(candidates()).len() >= 2 && candidates().any(|m| m.role == Role::Assistant)
}

/// 一次压缩总结哪些消息、原样保留哪些（原版 `CompactEntrySelection`）。
#[derive(Debug, Clone)]
pub struct CompactSelection {
    /// 开头的上下文前缀加上要总结的组。
    pub for_summary: Vec<Message>,
    /// 原样接在摘要后面的最近几组。
    pub preserved: Vec<Message>,
    pub groups_preserved: usize,
}

/// 按组切开（原版 `selectCompactEntries`）。`preserve_recent`（自动、反应式）时至少保留最后一组、
/// 最少保留 `minimum` 组，但至少留一组去总结；手动压缩全部总结。
pub fn select(messages: &[Message], preserve_recent: bool, minimum: usize) -> CompactSelection {
    let prefix = prefix_len(messages);
    let body = &messages[prefix..];
    let starts = group_starts(body);
    let groups = starts.len();
    let keep = if preserve_recent {
        let base = usize::from(groups > 1);
        base.max(minimum).min(groups.saturating_sub(1))
    } else {
        0
    };
    let split = prefix + starts.get(groups - keep).copied().unwrap_or(body.len());
    CompactSelection {
        for_summary: messages[..split].to_vec(),
        preserved: messages[split..].to_vec(),
        groups_preserved: keep,
    }
}

/// 第一次选择（原版 `selectInitialCompactEntriesForActiveConversation`）。反应式压缩带着主请求
/// 超出的 token 数时，一开始就把盖住缺口的最近几组留下，摘要请求本身才放得下。
pub fn select_initial(
    messages: &[Message],
    preserve_recent: bool,
    cause: Option<&str>,
) -> CompactSelection {
    cause
        .and_then(|cause| select_for_initial_gap(messages, preserve_recent, cause))
        .unwrap_or_else(|| select(messages, preserve_recent, 0))
}

fn select_for_initial_gap(
    messages: &[Message],
    preserve_recent: bool,
    cause: &str,
) -> Option<CompactSelection> {
    let groups = reply_groups(&messages[prefix_len(messages)..]);
    if !preserve_recent || groups.len() <= 3 {
        return None;
    }
    let gap = prompt_too_long_gap(cause)?;
    let tokens = group_tokens(&groups);
    // 最后一组本来就保留，它盖不住的部分才要多留
    let remaining = gap.checked_sub(*tokens.last()?).filter(|gap| *gap > 0)?;
    let additional = cover_gap(&tokens, groups.len() - 1, remaining);
    let selection = select(messages, preserve_recent, 1 + additional);
    has_enough_messages(&selection.for_summary).then_some(selection)
}

/// 摘要请求超限后，把更多最近的组移进保留尾（原版 `selectCompactEntriesAfterPromptTooLong`）。
/// 知道超出多少就按估算移够，否则移一组；移不动或剩下的不够压缩时返回 None。
pub fn reselect_after_prompt_too_long(
    messages: &[Message],
    preserve_recent: bool,
    cause: &str,
    groups_preserved: usize,
) -> Option<CompactSelection> {
    let groups = reply_groups(&messages[prefix_len(messages)..]);
    if !preserve_recent || groups.len() < 2 || groups_preserved >= groups.len() - 1 {
        return None;
    }
    let summarized = &groups[..groups.len() - groups_preserved];
    let to_move = match prompt_too_long_gap(cause) {
        Some(gap) => cover_gap(&group_tokens(summarized), summarized.len(), gap),
        None => 1,
    };
    let next = (groups_preserved + to_move).min(groups.len() - 1);
    if next <= groups_preserved {
        return None;
    }
    let selection = select(messages, preserve_recent, next);
    has_enough_messages(&selection.for_summary).then_some(selection)
}

/// 从第 `count` 组往前数，盖住 `gap` 个 token 要几组；差不多要全部时只取一半（至少一组）。
fn cover_gap(tokens: &[u64], count: usize, gap: u64) -> usize {
    if gap == 0 || count == 0 {
        return 0;
    }
    let mut covered = 0;
    let mut groups = 0;
    for index in (0..count).rev() {
        covered += tokens.get(index).copied().unwrap_or(0);
        groups += 1;
        if covered >= gap {
            break;
        }
    }
    if groups >= count - 1 {
        (count / 2).max(1)
    } else {
        groups.max(1)
    }
}

/// 手动压缩的摘要请求超限时截掉最旧的组（原版 `truncateRuntimeEntriesForCompactRetry`）：
/// 知道超出多少就截到够，否则截 20%（至少一组），最多截到只剩一组；剩下的以 assistant 开头时
/// 补一条标记。`attempt` 是这次已经缩短过几次，到 [`MAX_PROMPT_TOO_LONG_RETRIES`] 就不再截。
pub fn truncate_after_prompt_too_long(
    messages: &[Message],
    cause: &str,
    attempt: u32,
) -> Option<Vec<Message>> {
    if attempt >= MAX_PROMPT_TOO_LONG_RETRIES {
        return None;
    }
    let prefix = prefix_len(messages);
    let mut body = &messages[prefix..];
    if body.first().is_some_and(is_retry_marker) {
        body = &body[1..];
    }
    let groups = reply_groups(body);
    if groups.len() < 2 {
        return None;
    }
    let drop = match prompt_too_long_gap(cause) {
        Some(gap) => {
            let mut dropped = 0;
            groups
                .iter()
                .position(|group| {
                    dropped += estimate_tokens(group);
                    dropped >= gap
                })
                .map_or(groups.len(), |index| index + 1)
        }
        None => (groups.len() / 5).max(1),
    }
    .min(groups.len() - 1);
    let kept = &body[groups[..drop]
        .iter()
        .map(|group| group.len())
        .sum::<usize>()..];
    let mut truncated = messages[..prefix].to_vec();
    if kept.first().is_some_and(|m| m.role == Role::Assistant) {
        truncated.push(Message::user_text(PROMPT_TOO_LONG_RETRY_MARKER));
    }
    truncated.extend_from_slice(kept);
    Some(truncated)
}

fn is_retry_marker(message: &Message) -> bool {
    message.role == Role::User && message.text() == PROMPT_TOO_LONG_RETRY_MARKER
}

/// 自动压缩判定。`token_count` 优先用 provider 用量，缺失时回退估算。
pub fn should_auto_compact(
    messages: &[Message],
    policy: &CompactPolicy,
    consecutive_failures: u32,
    token_count: Option<u64>,
) -> bool {
    if !policy.enabled || !has_enough_messages(messages) {
        return false;
    }
    if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
        return false;
    }
    token_count.unwrap_or_else(|| estimate_tokens(messages)) >= policy.threshold()
}

const NO_TOOLS_PREAMBLE: &str = "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.

- Do NOT use Read, Bash, Grep, Glob, Edit, Write, or ANY other tool.
- You already have all the context you need in the conversation above.
- Tool calls will be REJECTED and will waste your only turn — you will fail the task.
- Your entire response must be plain text: an <analysis> block followed by a <summary> block.

";

const NO_TOOLS_TRAILER: &str = "\n\nREMINDER: Do NOT call any tools. Respond with plain text only — an <analysis> block followed by a <summary> block. Tool calls will be rejected and you will fail the task.";

const BASE_COMPACT_PROMPT: &str = r#"Your task is to create a detailed summary of the conversation so far, paying close attention to the user's explicit requests and your previous actions.
This summary should be thorough in capturing technical details, code patterns, and architectural decisions that would be essential for continuing development work without losing context.

Before providing your final summary, wrap your analysis in <analysis> tags to organize your thoughts and ensure you've covered all necessary points. In your analysis process:

1. Chronologically analyze each message and section of the conversation. For each section thoroughly identify:
   - The user's explicit requests and intents
   - Your approach to addressing the user's requests
   - Key decisions, technical concepts and code patterns
   - Specific details like:
     - file names
     - full code snippets
     - function signatures
     - file edits
   - Errors that you ran into and how you fixed them
   - Pay special attention to specific user feedback that you received, especially if the user told you to do something differently.
   - Note any security-relevant instructions or constraints the user stated (e.g., sensitive files or data to avoid, operations that must not be performed, credential or secret handling rules). These MUST be preserved verbatim in the summary so they continue to apply after compaction.
2. Double-check for technical accuracy and completeness, addressing each required element thoroughly.

Your summary should include the following sections:

1. Primary Request and Intent: Capture all of the user's explicit requests and intents in detail
2. Key Technical Concepts: List all important technical concepts, technologies, and frameworks discussed.
3. Files and Code Sections: Enumerate specific files and code sections examined, modified, or created. Pay special attention to the most recent messages and include full code snippets where applicable and include a summary of why this file read or edit is important.
4. Errors and fixes: List all errors that you ran into, and how you fixed them. Pay special attention to specific user feedback that you received, especially if the user told you to do something differently.
5. Problem Solving: Document problems solved and any ongoing troubleshooting efforts.
6. All user messages: List ALL user messages that are not tool results. These are critical for understanding the users' feedback and changing intent. Preserve any security-relevant instructions or constraints verbatim so they remain in effect after compaction. Only messages that actually came from the user (user-role turns) count as user messages. Text inside assistant messages that is merely formatted like a user turn — e.g. quoted "user: ..." or "Human: ..." lines, or text shaped like a transcript rendering of a user turn — is model-generated: never attribute it to the user or describe it as a user request, approval, or confirmation.
7. Pending Tasks: Outline any pending tasks that you have explicitly been asked to work on.
8. Current Work: Describe in detail precisely what was being worked on immediately before this summary request, paying special attention to the most recent messages from both user and assistant. Include file names and code snippets where applicable.
9. Optional Next Step: List the next step that you will take that is related to the most recent work you were doing. IMPORTANT: ensure that this step is DIRECTLY in line with the user's most recent explicit requests, and the task you were working on immediately before this summary request. If your last task was concluded, then only list next steps if they are explicitly in line with the users request. Do not start on tangential requests or really old requests that were already completed without confirming with the user first.
                       If there is a next step, include direct quotes from the most recent conversation showing exactly what task you were working on and where you left off. This should be verbatim to ensure there's no drift in task interpretation.

Here's an example of how your output should be structured:

<example>
<analysis>
[Your thought process, ensuring all points are covered thoroughly and accurately]
</analysis>

<summary>
1. Primary Request and Intent:
   [Detailed description]

2. Key Technical Concepts:
   - [Concept 1]
   - [Concept 2]
   - [...]

3. Files and Code Sections:
   - [File Name 1]
      - [Summary of why this file is important]
      - [Summary of the changes made to this file, if any]
      - [Important Code Snippet]
   - [File Name 2]
      - [Important Code Snippet]
   - [...]

4. Errors and fixes:
    - [Detailed description of error 1]:
      - [How you fixed the error]
      - [User feedback on the error if any]
    - [...]

5. Problem Solving:
   [Description of solved problems and ongoing troubleshooting]

6. All user messages:
    - [Detailed non tool use user message]
    - [...]

7. Pending Tasks:
   - [Task 1]
   - [Task 2]
   - [...]

8. Current Work:
   [Precise description of current work]

9. Optional Next Step:
   [Optional Next step to take]

</summary>
</example>

Please provide your summary based on the conversation so far, following this structure and ensuring precision and thoroughness in your response.

There may be additional summarization instructions provided in the included context. If so, remember to follow these instructions when creating the above summary. Examples of instructions include:
<example>
## Compact Instructions
When summarizing the conversation focus on typescript code changes and also remember the mistakes you made and how you fixed them.
</example>

<example>
# Summary instructions
When you are using compact - please focus on test output and code changes. Include file reads verbatim.
</example>
"#;

const PRESERVED_MESSAGES_NOTE: &str = "The messages after this summary are the most recent messages from before compaction, kept verbatim. The summary was written without seeing them, so something it says has not happened yet may already have happened in them.";

pub fn build_compact_prompt(custom_instructions: Option<&str>) -> String {
    let custom = custom_instructions
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("\n\nAdditional Instructions:\n{s}"))
        .unwrap_or_default();
    format!("{NO_TOOLS_PREAMBLE}{BASE_COMPACT_PROMPT}{custom}{NO_TOOLS_TRAILER}")
}

fn analysis_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<analysis>.*?</analysis>").expect("valid regex"))
}

fn summary_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<summary>(.*?)</summary>").expect("valid regex"))
}

fn blank_lines_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n\n+").expect("valid regex"))
}

/// 去掉 `<analysis>`，把 `<summary>` 展开为 `Summary:` 段。
pub fn format_compact_summary(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let without_analysis = analysis_re().replacen(trimmed, 1, "");
    // 用回调返回替换文本：摘要里的 `$` 不能被当成替换语法
    let formatted = summary_re().replacen(&without_analysis, 1, |caps: &regex::Captures<'_>| {
        format!("Summary:\n{}", caps[1].trim())
    });
    blank_lines_re()
        .replace_all(&formatted, "\n\n")
        .trim()
        .to_string()
}

#[derive(Debug, Clone, Default)]
pub struct SummaryMessageOptions<'a> {
    pub transcript_path: Option<&'a str>,
    /// 自动压缩时无需用户再确认，直接接着干。
    pub suppress_followup: bool,
    pub preserved_messages_kept: bool,
}

pub fn build_summary_message(
    formatted_summary: &str,
    options: &SummaryMessageOptions<'_>,
) -> String {
    let mut message = format!(
        "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n{formatted_summary}"
    );
    if let Some(path) = options.transcript_path {
        message.push_str(&format!(
            "\n\nIf you need specific details from before compaction (like exact code snippets, error messages, or content you generated), read the full transcript at: {path}"
        ));
    }
    if options.suppress_followup {
        message.push_str(
            "\nContinue the conversation from where it left off without asking the user any further questions. Resume directly — do not acknowledge the summary, do not recap what was happening, do not preface with \"I'll continue\" or similar. Pick up the last task as if the break never happened.",
        );
    }
    if options.preserved_messages_kept {
        message.push_str("\n\n");
        message.push_str(PRESERVED_MESSAGES_NOTE);
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool_round(id: &str, name: &str, output: &str) -> Vec<Message> {
        vec![
            Message {
                meta: Default::default(),
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: id.into(),
                    name: name.into(),
                    input: json!({}),
                }],
            },
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: output.into(),
                is_error: false,
                images: vec![],
            }]),
        ]
    }

    #[test]
    fn threshold_matches_original_constants() {
        let policy = CompactPolicy::default();
        assert_eq!(policy.output_reserve(), 21_000);
        assert_eq!(policy.effective_window(), 179_000);
        assert_eq!(policy.threshold(), 166_000);

        let small_output = CompactPolicy {
            max_output_tokens: Some(8_000),
            ..policy
        };
        assert_eq!(small_output.threshold(), 200_000 - 8_000 - 13_000);
    }

    #[test]
    fn window_smaller_than_reserve_saturates() {
        let policy = CompactPolicy {
            context_window: 10_000,
            ..Default::default()
        };
        assert_eq!(policy.effective_window(), 0);
        assert_eq!(policy.threshold(), 0);
    }

    #[test]
    fn estimate_counts_tool_input_and_rounds_up() {
        let messages = vec![Message {
            meta: Default::default(),
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "t".into(),
                name: "bash".into(),
                input: json!({"command": "ls"}),
            }],
        }];
        let chars = "bash".len() + json!({"command": "ls"}).to_string().len();
        assert_eq!(estimate_tokens(&messages), chars.div_ceil(3) as u64);
    }

    #[test]
    fn images_use_fixed_estimate_not_base64_length() {
        let small = Message {
            meta: Default::default(),
            role: Role::User,
            content: vec![ContentBlock::Image {
                media_type: "image/png".into(),
                data: "a".into(),
                name: None,
            }],
        };
        let large = Message {
            meta: Default::default(),
            role: Role::User,
            content: vec![ContentBlock::Image {
                media_type: "image/png".into(),
                data: "a".repeat(5_000_000),
                name: None,
            }],
        };
        assert_eq!(estimate_tokens(&[small]), 2_000);
        assert_eq!(estimate_tokens(&[large]), 2_000);
    }

    #[test]
    fn enough_messages_counts_leading_user_as_a_round() {
        assert!(!has_enough_messages(&[Message::user_text("a")]));
        assert!(!has_enough_messages(&[
            Message::user_text("a"),
            Message::user_text("b")
        ]));
        // 与原版 groupByAssistantStartedRounds 一致：开头的 user 自成一轮
        assert!(has_enough_messages(&[
            Message::user_text("a"),
            Message::assistant_text("b")
        ]));
    }

    #[test]
    fn system_reminders_do_not_count_as_a_round() {
        assert!(!has_enough_messages(&[
            Message::user_text("<system-reminder>x</system-reminder>"),
            Message::assistant_text("b"),
        ]));
    }

    #[test]
    fn auto_compact_respects_threshold_and_circuit_breaker() {
        let messages = vec![
            Message::user_text("a"),
            Message::assistant_text("b"),
            Message::user_text("c"),
            Message::assistant_text("d"),
        ];
        let policy = CompactPolicy::default();
        assert!(!should_auto_compact(&messages, &policy, 0, Some(165_999)));
        assert!(should_auto_compact(&messages, &policy, 0, Some(166_000)));
        assert!(!should_auto_compact(&messages, &policy, 3, Some(500_000)));
        let disabled = CompactPolicy {
            enabled: false,
            ..policy
        };
        assert!(!should_auto_compact(&messages, &disabled, 0, Some(500_000)));
    }

    #[test]
    fn usage_tokens_include_cache() {
        let usage = Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_input_tokens: Some(100),
            cache_creation_input_tokens: Some(20),
            reasoning_tokens: None,
        };
        assert_eq!(usage_input_tokens(&usage), 130);
    }

    #[test]
    fn zero_usage_does_not_anchor_the_context_count() {
        let replied = |text: &str, usage: Usage| {
            let mut message = Message::assistant_text(text);
            message.meta.usage = Some(usage);
            message
        };
        let real = Usage {
            input_tokens: 1_000,
            output_tokens: 50,
            ..Default::default()
        };
        // 最新一条来自不回 usage 的端点：往前找真实用量，后面的消息估算
        let messages = vec![
            Message::user_text("a"),
            replied("b", real),
            Message::user_text("ccc"),
            replied("ddd", Usage::default()),
        ];
        assert_eq!(context_tokens(&messages), 1_050 + 1 + 1);

        // 只有输入没有输出：这条回复本身也估算
        let input_only = Usage {
            output_tokens: 0,
            ..real
        };
        let messages = vec![Message::user_text("a"), replied("bbbbbb", input_only)];
        assert_eq!(context_tokens(&messages), 1_000 + 2);
    }

    #[test]
    fn prompt_includes_custom_instructions() {
        let prompt = build_compact_prompt(Some("  focus on tests  "));
        assert!(prompt.starts_with("CRITICAL: Respond with TEXT ONLY."));
        assert!(prompt.contains("Additional Instructions:\nfocus on tests"));
        assert!(prompt.ends_with("you will fail the task."));
        assert!(!build_compact_prompt(Some("  ")).contains("Additional Instructions"));
    }

    #[test]
    fn summary_strips_analysis_and_keeps_dollars() {
        let raw = "<analysis>thinking</analysis>\n\n<summary>\ncost $& and $1\n</summary>";
        assert_eq!(format_compact_summary(raw), "Summary:\ncost $& and $1");
        assert_eq!(format_compact_summary("  "), "");
        assert_eq!(format_compact_summary("no tags"), "no tags");
    }

    #[test]
    fn summary_message_options() {
        let msg = build_summary_message(
            "Summary:\nx",
            &SummaryMessageOptions {
                transcript_path: Some("/tmp/t.jsonl"),
                suppress_followup: true,
                preserved_messages_kept: true,
            },
        );
        assert!(msg.contains("read the full transcript at: /tmp/t.jsonl"));
        assert!(msg.contains("Resume directly"));
        assert!(msg.ends_with("may already have happened in them."));
    }

    fn texts(messages: &[Message]) -> Vec<String> {
        messages.iter().map(Message::text).collect()
    }

    fn reply(text: &str, reply_id: Option<&str>) -> Message {
        let mut message = Message::assistant_text(text);
        message.meta.reply_id = reply_id.map(str::to_string);
        message
    }

    /// `turns` 轮问答，分成 `turns + 1` 组：[q0] [a0 q1] [a1 q2] … [a(n-1)]。
    fn conversation(turns: usize) -> Vec<Message> {
        (0..turns)
            .flat_map(|turn| {
                [
                    Message::user_text(format!("question {turn}")),
                    Message::assistant_text(format!("answer {turn}")),
                ]
            })
            .collect()
    }

    #[test]
    fn groups_start_at_assistant_messages() {
        // 和原版 groupByAssistantStartedRounds 一样：开头的 user 自成一组，user 跟着前一条 assistant
        let messages = conversation(2);
        assert_eq!(group_starts(&messages), vec![0, 1, 3]);
        // 同一次回复拆出来的几条 assistant 算一组；没有 reply_id 的各自成组
        let mut split = vec![Message::user_text("q")];
        split.extend(tool_round("t1", "web_search", "x"));
        split[1].meta.reply_id = Some("r1".into());
        split.push(reply("done", Some("r1")));
        split.push(reply("legacy 1", None));
        split.push(reply("legacy 2", None));
        assert_eq!(group_starts(&split), vec![0, 1, 4, 5]);
        // 不同回复的 reply_id 不同，照样分开
        let two = [reply("a", Some("r1")), reply("b", Some("r2"))];
        assert_eq!(group_starts(&two), vec![0, 1]);
        assert!(!has_enough_messages(&[
            reply("a", Some("r1")),
            reply("b", Some("r1"))
        ]));
    }

    #[test]
    fn selection_keeps_recent_groups_only_when_asked() {
        let mut messages = vec![Message::user_text("<system-reminder>env</system-reminder>")];
        messages.extend(conversation(3));
        // 手动压缩全部总结
        let manual = select(&messages, false, 2);
        assert_eq!(manual.for_summary.len(), messages.len());
        assert!(manual.preserved.is_empty());
        assert_eq!(manual.groups_preserved, 0);
        // 自动压缩默认留最后一组，前缀留在摘要那边的最前面
        let auto = select(&messages, true, 0);
        assert_eq!(texts(&auto.preserved), ["answer 2"]);
        assert_eq!(auto.for_summary[0].text(), messages[0].text());
        assert_eq!(auto.groups_preserved, 1);
        // 最少保留几组，但至少留一组去总结（四组最多留三组）
        let most = select(&messages, true, 9);
        assert_eq!(most.groups_preserved, 3);
        assert_eq!(texts(&most.for_summary[1..]), ["question 0"]);
        // 只有一组时没什么可留
        let single = select(&[Message::user_text("only")], true, 1);
        assert_eq!(single.groups_preserved, 0);
        assert!(single.preserved.is_empty());
        let empty = select(&[], true, 1);
        assert!(empty.for_summary.is_empty() && empty.preserved.is_empty());
    }

    #[test]
    fn initial_selection_covers_the_reported_gap() {
        // 原版 compact-active.ts：缺口超过最后一组时，一开始就多留盖住缺口的组
        let mut messages = conversation(4);
        messages[6] = Message::user_text(format!("question 3 {}", "filler ".repeat(80)));
        let cause = "prompt is too long: 220 tokens > 120 maximum";
        let selection = select_initial(&messages, true, Some(cause));
        assert_eq!(texts(&selection.preserved)[0], "answer 2");
        assert_eq!(selection.groups_preserved, 2);
        // 没有原因、手动、没有数字、组太少时都退回基本选择
        for (preserve, cause, history) in [
            (true, None, &messages),
            (false, Some(cause), &messages),
            (true, Some("prompt is too long"), &messages),
            (true, Some(cause), &conversation(1)),
        ] {
            let base = select(history, preserve, 0);
            let initial = select_initial(history, preserve, cause);
            assert_eq!(initial.groups_preserved, base.groups_preserved);
            assert_eq!(texts(&initial.preserved), texts(&base.preserved));
        }
        // 最后一组本身就盖住了缺口
        let mut tail_heavy = conversation(4);
        tail_heavy[7] = Message::assistant_text("tail filler ".repeat(200));
        assert_eq!(
            select_initial(&tail_heavy, true, Some(cause)).groups_preserved,
            1
        );
    }

    #[test]
    fn reselection_moves_groups_into_the_tail() {
        let messages = conversation(4);
        let first = select(&messages, true, 0);
        // 不知道超出多少：每次多留一组
        let second = reselect_after_prompt_too_long(&messages, true, "prompt is too long", 1)
            .expect("moves one group");
        assert_eq!(second.groups_preserved, 2);
        assert!(second.for_summary.len() < first.for_summary.len());
        let third = reselect_after_prompt_too_long(&messages, true, "too long", 2).unwrap();
        assert_eq!(
            texts(&third.for_summary),
            ["question 0", "answer 0", "question 1"]
        );
        // 剩下的不够压缩（只剩开头那条 user），或者已经只剩一组可总结
        assert!(reselect_after_prompt_too_long(&messages, true, "too long", 3).is_none());
        assert!(reselect_after_prompt_too_long(&messages, true, "too long", 4).is_none());
        // 手动压缩不重选
        assert!(reselect_after_prompt_too_long(&messages, false, "too long", 0).is_none());
        // 缺口比要总结的全部还大：只移一半
        let huge = "prompt is too long: 100000 tokens > 10 maximum";
        let halved = reselect_after_prompt_too_long(&conversation(8), true, huge, 1).unwrap();
        assert_eq!(halved.groups_preserved, 1 + 8 / 2);
    }

    #[test]
    fn covering_a_gap_counts_back_from_the_newest_group() {
        let tokens = [10, 10, 10, 10, 10];
        assert_eq!(cover_gap(&tokens, 5, 15), 2);
        assert_eq!(cover_gap(&tokens, 5, 30), 3);
        // 差不多要全部（≥ count - 1）时取一半
        assert_eq!(cover_gap(&tokens, 5, 40), 2);
        assert_eq!(cover_gap(&tokens, 5, 1_000), 2);
        assert_eq!(cover_gap(&tokens, 1, 5), 1);
        assert_eq!(cover_gap(&tokens, 5, 0), 0);
        assert_eq!(cover_gap(&tokens, 0, 5), 0);
    }

    #[test]
    fn gap_parsing_is_case_insensitive_and_needs_an_excess() {
        assert_eq!(
            prompt_too_long_gap("prompt is too long: 220 tokens > 120 maximum"),
            Some(100)
        );
        assert_eq!(
            prompt_too_long_gap("Input: 1,234 TOKENS > 1,000"),
            Some(234)
        );
        assert_eq!(prompt_too_long_gap("1 token > 0"), Some(1));
        assert_eq!(prompt_too_long_gap("100 tokens > 100"), None);
        assert_eq!(prompt_too_long_gap("90 tokens > 100"), None);
        assert_eq!(prompt_too_long_gap("prompt is too long"), None);
    }

    #[test]
    fn truncation_drops_whole_groups_and_marks_the_start() {
        let messages = conversation(2);
        // 没有数字：删 20%（至少一组）；剩下的以 assistant 开头，补标记
        let once = truncate_after_prompt_too_long(&messages, "too long", 0).unwrap();
        assert_eq!(
            texts(&once),
            [
                PROMPT_TOO_LONG_RETRY_MARKER,
                "answer 0",
                "question 1",
                "answer 1"
            ]
        );
        // 再截一次：先去掉旧标记再分组，不会叠两层标记
        let twice = truncate_after_prompt_too_long(&once, "too long", 1).unwrap();
        assert_eq!(texts(&twice), [PROMPT_TOO_LONG_RETRY_MARKER, "answer 1"]);
        // 只剩一组，或者次数用完
        assert!(truncate_after_prompt_too_long(&twice, "too long", 2).is_none());
        assert!(
            truncate_after_prompt_too_long(&messages, "too long", MAX_PROMPT_TOO_LONG_RETRIES)
                .is_none()
        );
    }

    #[test]
    fn truncation_keeps_the_prefix_and_tool_pairs() {
        let mut messages = vec![Message::user_text("<system-reminder>env</system-reminder>")];
        messages.push(Message::user_text("q"));
        messages.extend(tool_round("t1", "Read", "x"));
        messages.push(Message::assistant_text("mid"));
        messages.push(Message::user_text("next"));
        messages.push(Message::assistant_text("end"));
        let truncated = truncate_after_prompt_too_long(&messages, "too long", 0).unwrap();
        assert_eq!(truncated[0].text(), messages[0].text());
        assert_eq!(truncated[1].text(), PROMPT_TOO_LONG_RETRY_MARKER);
        // 工具调用和它的结果在同一组，一起留下
        assert!(matches!(
            truncated[2].content[0],
            ContentBlock::ToolUse { .. }
        ));
        assert!(matches!(
            truncated[3].content[0],
            ContentBlock::ToolResult { .. }
        ));
        // 删了开头那条 user，补了一条标记
        assert_eq!(truncated.len(), messages.len());
    }

    #[test]
    fn truncation_follows_the_reported_gap() {
        let messages = conversation(5);
        let tokens = group_tokens(&reply_groups(&messages));
        // 缺口刚好是前两组的估算：删两组
        let gap = tokens[0] + tokens[1];
        let cause = format!("prompt is too long: {} tokens > 100 maximum", 100 + gap);
        let truncated = truncate_after_prompt_too_long(&messages, &cause, 0).unwrap();
        assert_eq!(truncated[1].text(), "answer 1");
        // 缺口比全部还大：最多删到剩一组
        let all = "prompt is too long: 999999 tokens > 1 maximum";
        let truncated = truncate_after_prompt_too_long(&messages, all, 0).unwrap();
        assert_eq!(
            texts(&truncated),
            [PROMPT_TOO_LONG_RETRY_MARKER, "answer 4"]
        );
    }
}
