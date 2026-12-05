//! 上下文占用分解：把一次请求的内容按来源归类，给界面的占用面板用。
//!
//! 对应原 `core/src/runtime/methods/context-usage.ts`。数字全部是本地估算，
//! 不是 provider 的计数。原版的 `meta_user_context` 来自 ContextBuilder 分段，
//! 这边公告和提醒都是历史里的隐藏消息，所以按消息来源归类。

use std::collections::BTreeMap;

use nocode_providers::{ContentBlock, Message, Role, SystemBlock, ToolDefinition};
use serde::Serialize;

use crate::compact::block_chars;
use crate::post_compact::estimate_text_tokens;
use crate::reminders::{self, SOURCE_SKILLS_LISTING};

const TOKENIZER: &str = "nocode.estimateTokens.v1";
const ESTIMATED_TOKEN_CHAR_DIVISOR: u64 = 3;
const WARNINGS: [&str; 2] = [
    "当前 token 来自本地估算，不是 provider count；tool schema 的真实 token 取决于 provider 序列化。",
    "Messages 分类不重复计算 system role 或 meta user context，因为它们已按 sections 单独统计。",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ContextUsageMetric {
    pub chars: u64,
    pub tokens: u64,
}

impl ContextUsageMetric {
    fn of_text(text: &str) -> Self {
        Self {
            chars: text.encode_utf16().count() as u64,
            tokens: estimate_text_tokens(text),
        }
    }

    fn add(&mut self, other: Self) {
        self.chars += other.chars;
        self.tokens += other.tokens;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsageCategory {
    pub name: &'static str,
    pub source: &'static str,
    pub chars: u64,
    pub tokens: u64,
    pub percent_tokens: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsageTool {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    pub chars: u64,
    pub tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextUsageRole {
    pub role: &'static str,
    pub count: u64,
    pub chars: u64,
    pub tokens: u64,
}

/// 一次请求的占用快照。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsageSnapshot {
    pub token_method: &'static str,
    pub confidence: &'static str,
    pub tokenizer: &'static str,
    pub model: String,
    pub total_chars: u64,
    pub total_tokens: u64,
    pub categories: Vec<ContextUsageCategory>,
    pub system_tools: Vec<ContextUsageTool>,
    pub mcp_tools: Vec<ContextUsageTool>,
    pub messages: Vec<ContextUsageRole>,
    pub warnings: Vec<&'static str>,
}

impl ContextUsageSnapshot {
    /// 随用量事件下发的精简形式。
    pub fn breakdown(&self) -> Vec<nocode_protocol::ContextUsageBreakdownItem> {
        self.categories
            .iter()
            .filter(|category| category.chars > 0)
            .map(|category| nocode_protocol::ContextUsageBreakdownItem {
                source: category.source.to_string(),
                chars: category.chars,
            })
            .collect()
    }
}

fn tool_detail(tool: &ToolDefinition) -> (ContextUsageTool, bool) {
    let content = serde_json::json!({
        "name": tool.name,
        "description": tool.description,
        "inputSchema": tool.input_schema,
    })
    .to_string();
    let metric = ContextUsageMetric::of_text(&content);
    let server = tool
        .name
        .strip_prefix(crate::mcp::TOOL_PREFIX)
        .and_then(|rest| rest.split_once("__"))
        .map(|(server, _)| server.to_string());
    let is_mcp = server.is_some();
    let detail = ContextUsageTool {
        name: tool.name.clone(),
        server_name: server,
        chars: metric.chars,
        tokens: metric.tokens,
    };
    (detail, is_mcp)
}

/// 图片和附件按固定字符量估算，避免把 base64 算进去。
fn message_metric(message: &Message) -> ContextUsageMetric {
    let mut metric = ContextUsageMetric::default();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } => metric.add(ContextUsageMetric::of_text(text)),
            ContentBlock::Thinking { thinking, .. } => {
                metric.add(ContextUsageMetric::of_text(thinking))
            }
            ContentBlock::ToolResult { content, .. } => {
                metric.add(ContextUsageMetric::of_text(content));
                metric.add(fixed_metric(
                    (block_chars(block) - content.chars().count()) as u64,
                ));
            }
            ContentBlock::ToolUse { name, input, .. } => {
                metric.add(ContextUsageMetric::of_text(name));
                metric.add(ContextUsageMetric::of_text(&input.to_string()));
            }
            ContentBlock::RedactedThinking { .. }
            | ContentBlock::Image { .. }
            | ContentBlock::File { .. } => metric.add(fixed_metric(block_chars(block) as u64)),
        }
    }
    metric
}

fn fixed_metric(chars: u64) -> ContextUsageMetric {
    ContextUsageMetric {
        chars,
        tokens: chars.div_ceil(ESTIMATED_TOKEN_CHAR_DIVISOR),
    }
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
    }
}

fn category(
    name: &'static str,
    source: &'static str,
    metric: ContextUsageMetric,
) -> ContextUsageCategory {
    ContextUsageCategory {
        name,
        source,
        chars: metric.chars,
        tokens: metric.tokens,
        percent_tokens: 0.0,
    }
}

fn sum_tools(tools: &[ContextUsageTool]) -> ContextUsageMetric {
    let mut metric = ContextUsageMetric::default();
    for tool in tools {
        metric.add(ContextUsageMetric {
            chars: tool.chars,
            tokens: tool.tokens,
        });
    }
    metric
}

pub fn build_context_usage(
    model: &str,
    system: &[SystemBlock],
    tools: &[ToolDefinition],
    messages: &[Message],
) -> ContextUsageSnapshot {
    let mut system_prompt = ContextUsageMetric::default();
    for block in system {
        system_prompt.add(ContextUsageMetric::of_text(&block.text));
    }
    let (mut system_tools, mut mcp_tools) = (Vec::new(), Vec::new());
    for tool in tools {
        let (detail, is_mcp) = tool_detail(tool);
        if is_mcp {
            mcp_tools.push(detail);
        } else {
            system_tools.push(detail);
        }
    }

    let mut meta_user = ContextUsageMetric::default();
    let mut skills = ContextUsageMetric::default();
    let mut conversation = ContextUsageMetric::default();
    let mut roles: BTreeMap<&'static str, ContextUsageRole> = BTreeMap::new();
    for message in messages {
        let metric = message_metric(message);
        let role = role_name(message.role);
        let entry = roles.entry(role).or_insert(ContextUsageRole {
            role,
            count: 0,
            chars: 0,
            tokens: 0,
        });
        entry.count += 1;
        entry.chars += metric.chars;
        entry.tokens += metric.tokens;
        if message.role == Role::System {
            system_prompt.add(metric);
        } else if message.meta.source.as_deref() == Some(SOURCE_SKILLS_LISTING) {
            skills.add(metric);
        } else if reminders::is_attachment(message) {
            meta_user.add(metric);
        } else {
            conversation.add(metric);
        }
    }

    let mut categories: Vec<ContextUsageCategory> = [
        category("System prompt", "system_prompt", system_prompt),
        category("Meta user context", "meta_user_context", meta_user),
        category("Skills", "skills", skills),
        category(
            "System tool schemas",
            "system_tool_schemas",
            sum_tools(&system_tools),
        ),
        category(
            "MCP tool schemas",
            "mcp_tool_schemas",
            sum_tools(&mcp_tools),
        ),
        category("Messages", "messages", conversation),
    ]
    .into_iter()
    .filter(|category| category.tokens > 0)
    .collect();
    let total_tokens: u64 = categories.iter().map(|category| category.tokens).sum();
    let total_chars: u64 = categories.iter().map(|category| category.chars).sum();
    for category in &mut categories {
        category.percent_tokens = if total_tokens > 0 {
            category.tokens as f64 / total_tokens as f64
        } else {
            0.0
        };
    }
    ContextUsageSnapshot {
        token_method: "estimated",
        confidence: "low",
        tokenizer: TOKENIZER,
        model: model.to_string(),
        total_chars,
        total_tokens,
        categories,
        system_tools,
        mcp_tools,
        messages: roles.into_values().collect(),
        warnings: WARNINGS.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reminders::{reminder_message, SOURCE_DATE};
    use serde_json::json;

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: "d".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn sources(snapshot: &ContextUsageSnapshot) -> Vec<&'static str> {
        snapshot
            .categories
            .iter()
            .map(|category| category.source)
            .collect()
    }

    #[test]
    fn content_lands_in_its_own_category() {
        let system = [SystemBlock {
            text: "you are".into(),
            cache: true,
        }];
        let tools = [tool("Read"), tool("mcp__fetch__get")];
        let messages = vec![
            reminder_message(SOURCE_DATE, "Today is Monday."),
            reminder_message(SOURCE_SKILLS_LISTING, "- skill"),
            Message::user_text("hello"),
            Message::assistant_text("hi"),
        ];
        let snapshot = build_context_usage("m", &system, &tools, &messages);
        assert_eq!(
            sources(&snapshot),
            [
                "system_prompt",
                "meta_user_context",
                "skills",
                "system_tool_schemas",
                "mcp_tool_schemas",
                "messages"
            ]
        );
        assert_eq!(snapshot.mcp_tools[0].server_name.as_deref(), Some("fetch"));
        assert_eq!(snapshot.system_tools[0].server_name, None);
        let messages_category = snapshot.categories.last().unwrap();
        assert_eq!(messages_category.chars, 7);
        let total: f64 = snapshot.categories.iter().map(|c| c.percent_tokens).sum();
        assert!((total - 1.0).abs() < 1e-9);
    }

    #[test]
    fn empty_categories_are_left_out_of_the_breakdown() {
        let snapshot = build_context_usage("m", &[], &[], &[Message::user_text("你好")]);
        assert_eq!(sources(&snapshot), ["messages"]);
        // 中文按 JS 字符串长度算字符，token 权重翻倍
        assert_eq!(snapshot.categories[0].chars, 2);
        assert_eq!(snapshot.categories[0].tokens, 2);
        let breakdown = snapshot.breakdown();
        assert_eq!(breakdown.len(), 1);
        assert_eq!(breakdown[0].source, "messages");
        assert_eq!(breakdown[0].chars, 2);
    }

    #[test]
    fn base64_media_is_counted_at_a_fixed_size() {
        let image = ContentBlock::Image {
            media_type: "image/png".into(),
            data: "A".repeat(100_000),
            name: None,
        };
        let snapshot = build_context_usage(
            "m",
            &[],
            &[],
            &[Message::new(Role::User, vec![image.clone()])],
        );
        assert_eq!(snapshot.categories[0].chars, block_chars(&image) as u64);
        assert!(snapshot.categories[0].chars < 100_000);
    }

    #[test]
    fn tool_results_count_their_text_and_images() {
        let result = ContentBlock::ToolResult {
            tool_use_id: "t".into(),
            content: "output".into(),
            is_error: false,
            images: vec![nocode_providers::ImageData {
                media_type: "image/png".into(),
                data: "A".into(),
            }],
        };
        let expected = block_chars(&result) as u64;
        let snapshot = build_context_usage("m", &[], &[], &[Message::tool_results(vec![result])]);
        assert_eq!(snapshot.categories[0].chars, expected);
    }
}
