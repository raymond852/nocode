//! 统一内部表示：消息、内容块、工具定义与流事件。
//!
//! 各提供商的 wire 格式在此层归一（对齐原版 `@zcode/contracts` 的
//! `ModelMessageContent` 思路）。

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

/// 一条对话消息。工具调用/结果作为内容块挂在 User/Assistant 上。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
    /// 消息身份与来源；旧会话文件里没有这一段。
    #[serde(default, skip_serializing_if = "MessageMeta::is_empty")]
    pub meta: MessageMeta,
}

/// 不发给模型的消息元数据。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MessageMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// 产出这条 assistant 消息的模型（思考块只能回放给同一模型）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// 非用户直接输入的来源，见 [`message_source`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// 会话链上的前一节点；回退和分叉沿它重建历史。旧会话文件里没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// 提醒的结构化元数据（环境快照、agent 列表增量等），只用于去重，不发给模型。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// 同一次回复被服务端工具轮拆成多条 assistant 时，它们共用的标识；压缩时算一组
    /// （原版 `compactGroupKey`）。只有一条的回复和旧会话里没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_id: Option<String>,
}

impl MessageMeta {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// [`MessageMeta::source`] 的取值。
pub mod message_source {
    pub const REMINDER: &str = "reminder";
    pub const COMPACT_SUMMARY: &str = "compact_summary";
    pub const INTERRUPT: &str = "interrupt";
    pub const GUIDE: &str = "guide";
}

impl Message {
    pub fn new(role: Role, content: Vec<ContentBlock>) -> Self {
        Self {
            role,
            content,
            meta: MessageMeta::default(),
        }
    }

    pub fn user_text(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![ContentBlock::Text { text: text.into() }])
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self::new(
            Role::Assistant,
            vec![ContentBlock::Text { text: text.into() }],
        )
    }

    pub fn tool_results(results: Vec<ContentBlock>) -> Self {
        Self::new(Role::User, results)
    }

    pub fn with_source(mut self, source: &str) -> Self {
        self.meta.source = Some(source.to_string());
        self
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.meta.data = Some(data);
        self
    }

    /// 用户看不到的系统注入消息（提醒、压缩摘要、打断标记等）。
    pub fn is_synthetic(&self) -> bool {
        self.meta
            .source
            .as_deref()
            .is_some_and(|s| s != message_source::GUIDE)
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        for block in &self.content {
            if let ContentBlock::Text { text: t } = block {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
        out
    }
}

/// 内联图片（base64 原文，不含 `data:` 前缀）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImageData {
    pub media_type: String,
    pub data: String,
}

impl ImageData {
    /// `data:<media_type>;base64,<data>` 形式（OpenAI 兼容端点用）。
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data)
    }

    /// 工具产出的视频也走这个字段；tool result 没有视频形态，只能放到后续 user 消息。
    pub fn is_video(&self) -> bool {
        self.media_type.to_ascii_lowercase().starts_with("video/")
    }
}

/// 媒体被文本替代时的占位。
pub fn attachment_placeholder(media_type: &str, name: Option<&str>) -> String {
    match name.filter(|name| !name.is_empty()) {
        Some(name) => format!("[Attached {media_type}: {name}]"),
        None => format!("[Attached {media_type}]"),
    }
}

/// tool result 的纯文本形态：正文后面跟媒体占位。
pub fn tool_result_text(content: &str, images: &[ImageData]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !content.is_empty() {
        parts.push(content.to_string());
    }
    parts.extend(
        images
            .iter()
            .map(|image| attachment_placeholder(&image.media_type, None)),
    );
    parts.join("\n\n")
}

/// 工具媒体放到后续 user 消息时的说明。
pub fn tool_result_media_intro(tool_name: &str) -> String {
    format!("Tool result media from {tool_name}:")
}

/// 历史里工具调用 id 到工具名的映射。
pub fn tool_names_by_id(messages: &[Message]) -> std::collections::HashMap<&str, &str> {
    let mut names = std::collections::HashMap::new();
    for message in messages {
        for block in &message.content {
            if let ContentBlock::ToolUse { id, name, .. } = block {
                names.insert(id.as_str(), name.as_str());
            }
        }
    }
    names
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        data: String,
        /// 媒体降级时占位里显示的名字（附件路径）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// 用户附件里的 PDF 或视频（base64）。
    File {
        media_type: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// 模型思考过程。`signature` 由 Anthropic 下发，回传时必须原样带上；
    /// OpenAI 兼容端点没有签名，只用于展示与 `reasoning_content` 回传。
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// 被安全系统加密的思考块，只需原样回传。
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
        /// 工具产出的图片（read 图片 / MCP image 内容）；旧会话文件无此字段。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageData>,
    },
}

/// 工具定义：JSON Schema 描述入参。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// 命中缓存的输入 token（provider 返回才有，缺失为 None）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    /// 写入缓存的输入 token（provider 返回才有，缺失为 None）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    /// 输出里的思考 token，已含在 `output_tokens` 内（provider 返回才有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

fn add_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (None, None) => None,
        (x, y) => Some(x.unwrap_or(0) + y.unwrap_or(0)),
    }
}

impl Usage {
    /// 累加一轮模型调用的用量（turn 内多轮模型调用求和；cache 任一非 None 即保留 Some）。
    pub fn accumulate(&mut self, other: &Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_input_tokens =
            add_opt(self.cache_read_input_tokens, other.cache_read_input_tokens);
        self.cache_creation_input_tokens = add_opt(
            self.cache_creation_input_tokens,
            other.cache_creation_input_tokens,
        );
        self.reasoning_tokens = add_opt(self.reasoning_tokens, other.reasoning_tokens);
    }
}

/// 停止原因（归一后）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    /// 内容安全拦截：不是成功结束，也不可重试。
    ContentFilter,
    /// 模型以上下文超限收尾：走反应式压缩。
    ContextWindowExceeded,
}

/// 各家 finish reason → 统一停止原因。
pub fn map_stop_reason(raw: Option<&str>) -> StopReason {
    match raw.unwrap_or_default() {
        "tool_use" | "tool_calls" | "function_call" => StopReason::ToolUse,
        "max_tokens" | "max_output_tokens" | "length" => StopReason::MaxTokens,
        "model_context_window_exceeded" => StopReason::ContextWindowExceeded,
        "content_filter" | "content-filter" | "sensitive" | "refusal" => StopReason::ContentFilter,
        _ => StopReason::EndTurn,
    }
}

/// 流事件。提供商各自 SSE 事件在此归一。
#[derive(Debug, Clone)]
pub enum StreamEvent {
    MessageStart,
    TextDelta(String),
    /// 思考增量（Anthropic `thinking_delta` / OpenAI 兼容 `reasoning_content`）。
    ThinkingDelta(String),
    /// 当前思考块的签名（Anthropic `signature_delta`）。
    ThinkingSignature(String),
    /// 加密思考块（Anthropic `redacted_thinking`）。
    RedactedThinking(String),
    /// 工具调用块开始（id、名称先于入参 JSON 流）。
    ToolUseStart {
        id: String,
        name: String,
    },
    /// 工具入参的部分 JSON 文本。
    ToolInputDelta {
        id: String,
        json: String,
    },
    /// Provider 在服务端执行的工具调用：不进本地调度，把此前的思考与正文收成一轮。
    ProviderToolCall {
        id: String,
        name: String,
        input: Value,
    },
    /// 服务端工具的结果。
    ProviderToolResult {
        id: String,
        output: String,
        is_error: bool,
    },
    MessageStop {
        stop_reason: StopReason,
        usage: Usage,
    },
}

/// 一次补全请求。
#[derive(Debug, Clone, Default)]
pub struct CompletionRequest {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub max_tokens: u32,
    /// 当前会话 id（归因头用，如 OpenCode Go 的 `x-opencode-session`）。
    pub session_id: Option<String>,
    /// 接收重试通知（界面显示“正在重试”）；None 时只写日志。
    pub retry_status: Option<tokio::sync::mpsc::UnboundedSender<crate::retry::RetryNotice>>,
    /// 分段 system，带缓存标记；非空时优先于 `system`。
    pub system_blocks: Vec<SystemBlock>,
    /// 在第 n 条消息的最后一个块上打缓存标记（Anthropic）。
    pub cache_breakpoints: Vec<usize>,
    /// 模型选项映射：把 reasoning 档位和最大输出写进请求体。
    pub option_maps: Option<std::sync::Arc<crate::option_map::CompiledOptionMaps>>,
    pub reasoning_level: Option<String>,
    /// 要求回复满足这个 JSON Schema。
    pub response_json_schema: Option<serde_json::Value>,
    /// 声明 strict 的工具名：只在首方 Claude 模型且 schema 可表达时生效。
    pub strict_tools: Vec<String>,
}

/// 一段 system 文本；`cache` 表示在此段末尾打缓存标记。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemBlock {
    pub text: String,
    pub cache: bool,
}

impl CompletionRequest {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            system: None,
            messages: Vec::new(),
            tools: Vec::new(),
            max_tokens: 8192,
            ..Default::default()
        }
    }

    /// 合并后的 system 文本（不支持分段 system 的 API 用）。
    pub fn system_text(&self) -> Option<String> {
        if self.system_blocks.is_empty() {
            return self.system.clone();
        }
        Some(
            self.system_blocks
                .iter()
                .map(|b| b.text.as_str())
                .collect::<String>(),
        )
    }

    /// 选项映射是请求字段的唯一权威；映射本身有错时拒绝发送，而不是静默丢选项。
    pub fn apply_options(&self, body: &mut serde_json::Value) -> Result<(), crate::ProviderError> {
        let Some(maps) = &self.option_maps else {
            return Ok(());
        };
        maps.apply(
            body,
            self.reasoning_level.as_deref(),
            Some(u64::from(self.max_tokens)),
        )
        .map_err(|e| crate::ProviderError::InvalidOption(e.to_string()))
    }
}
