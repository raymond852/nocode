//! Anthropic Messages API 客户端（流式）。
//!
//! wire 文档：POST `{base}/v1/messages`，`x-api-key` + `anthropic-version`。

use futures::{Stream, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::task::{Context, Poll};

use crate::builtin_tools::{BuiltinToolRewriter, PROVIDER_TOOL_RESULT, PROVIDER_TOOL_USE};
use crate::client::ProviderSettings;
use crate::error::ProviderError;
use crate::network::ProviderHttp;
use crate::sse::{SseEvent, SseStream};
use crate::types::{
    tool_names_by_id, tool_result_media_intro, tool_result_text, CompletionRequest, ContentBlock,
    ImageData, Message, Role, StreamEvent, ToolDefinition, Usage,
};

mod web_search;

const ANTHROPIC_VERSION: &str = "2023-06-01";

#[derive(Clone)]
pub struct AnthropicProvider {
    http: ProviderHttp,
    base_url: String,
    api_key: String,
    has_authorization_header: bool,
    settings: ProviderSettings,
}

/// 显式网关根路径要补上 `/v1`，已带 `/v1` 的保持不变（原 `normalizeAnthropicBaseURL`）。
fn normalize_base_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.to_lowercase().ends_with("/v1") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

/// 把缓存标记打到指定消息的最后一个内容块上。序列化时可能丢掉消息（空内容），
/// 所以按原始下标反查序列化后的位置。
fn mark_cache_breakpoints(body: &mut Value, messages: &[Message], breakpoints: &[usize]) {
    if breakpoints.is_empty() {
        return;
    }
    let mut wire_index = Vec::with_capacity(messages.len());
    let mut next = 0usize;
    for m in messages {
        let kept = m.content.iter().any(|b| serialize_block(b).is_some());
        wire_index.push(kept.then_some(next));
        if kept {
            next += 1;
        }
    }
    let Some(wire) = body["messages"].as_array_mut() else {
        return;
    };
    for bp in breakpoints {
        let Some(Some(index)) = wire_index.get(*bp) else {
            continue;
        };
        if let Some(Value::Array(content)) = wire.get_mut(*index).map(|m| &mut m["content"]) {
            if let Some(last) = content.last_mut() {
                last["cache_control"] = json!({ "type": "ephemeral" });
            }
        }
    }
}

impl AnthropicProvider {
    /// `headers` 是额外请求头（网关会话标识等），随每个请求发送。
    pub fn with_settings(
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        headers: std::collections::BTreeMap<String, String>,
        settings: ProviderSettings,
    ) -> Self {
        let base_url = base_url.into();
        let has_authorization_header = headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("authorization"));
        Self {
            http: ProviderHttp::new(&headers, &settings.network),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            has_authorization_header,
            settings,
        }
    }

    pub fn build_request_body(req: &CompletionRequest) -> Value {
        let mut body = json!({
            "model": req.model,
            "max_tokens": req.max_tokens,
            "stream": true,
            "messages": serialize_messages(&req.messages),
        });
        if !req.system_blocks.is_empty() {
            let blocks: Vec<Value> = req
                .system_blocks
                .iter()
                .map(|b| {
                    let mut block = json!({ "type": "text", "text": b.text });
                    if b.cache {
                        block["cache_control"] = json!({ "type": "ephemeral" });
                    }
                    block
                })
                .collect();
            body["system"] = Value::Array(blocks);
        } else if let Some(system) = &req.system {
            body["system"] = json!(system);
        }
        if !req.tools.is_empty() {
            body["tools"] = serialize_tools(&req.tools);
        }
        mark_cache_breakpoints(&mut body, &req.messages, &req.cache_breakpoints);
        body
    }

    /// 真正发出去的请求体：选项映射 + 工具 schema 变体 + 结构化输出 + 归因。
    fn wire_body(&self, req: &CompletionRequest, stream: bool) -> Result<Value, ProviderError> {
        self.settings.check_request(req)?;
        let mut body = Self::build_request_body(req);
        if !stream {
            if let Some(fields) = body.as_object_mut() {
                fields.remove("stream");
            }
        }
        req.apply_options(&mut body)?;
        apply_strict_tools(&mut body, req);
        if self.settings.requires_mfjs_tool_schema {
            crate::tool_schema::hoist_wire_schemas(&mut body, &req.tools, "/input_schema")?;
        }
        if let Some(schema) = &req.response_json_schema {
            // 选项映射也写 output_config（effort），放在映射之后合并
            body["output_config"]["format"] = json!({ "type": "json_schema", "schema": schema });
        }
        Ok(body)
    }

    /// 发起流式补全。仅在流开始前重试（429/5xx 指数退避）。
    pub async fn stream(
        &self,
        req: &CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>, ProviderError>
    {
        let body = self.wire_body(req, true)?;
        let resp = self.send(req, &body, None).await?;
        Ok(Box::pin(AnthropicStream::new(SseStream::new(
            resp.bytes_stream(),
        ))))
    }

    /// 非流式补全：整段回复按流事件交付。
    pub async fn generate(
        &self,
        req: &CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>, ProviderError>
    {
        let body = self.wire_body(req, false)?;
        let resp = self.send(req, &body, None).await?;
        Ok(Box::pin(AnthropicStream::new(
            crate::sse::response_frames(resp).await?,
        )))
    }

    /// 发一次 `/messages`；`beta` 是请求需要额外开启的能力。
    async fn send(
        &self,
        req: &CompletionRequest,
        body: &Value,
        beta: Option<&str>,
    ) -> Result<reqwest::Response, ProviderError> {
        let http = self.http.client()?;
        let url = format!("{}/messages", normalize_base_url(&self.base_url));
        // OpenCode Go 要求稳定的会话归因头；请求级头覆盖静态同名配置
        let session_header = crate::attribution::opencode_go_session_header(
            &self.base_url,
            req.session_id.as_deref(),
        );
        let policy = crate::retry::RetryPolicy::from_env();
        crate::retry::send_with_retry(&policy, req.retry_status.as_ref(), || {
            let mut builder = http
                .post(&url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", ANTHROPIC_VERSION)
                .json(body);
            // Anthropic 兼容网关可能读 Authorization 而不是 x-api-key
            if !self.has_authorization_header && !self.api_key.is_empty() {
                builder = builder.bearer_auth(&self.api_key);
            }
            if let Some((name, value)) = &session_header {
                builder = builder.header(*name, value);
            }
            if let Some(beta) = beta {
                builder = builder.header("anthropic-beta", beta);
            }
            builder
        })
        .await
    }
}

/// 只有首方模型走 strict：兼容网关可能拒绝不认识的工具字段。折不进子集的 schema 原样发送。
fn apply_strict_tools(body: &mut Value, req: &CompletionRequest) {
    if !crate::tool_schema::is_anthropic_first_party_model_id(&req.model) {
        return;
    }
    let Some(Value::Array(wire)) = body.get_mut("tools") else {
        return;
    };
    for (tool, definition) in wire.iter_mut().zip(&req.tools) {
        if !req.strict_tools.contains(&definition.name) {
            continue;
        }
        if let Some(schema) = crate::tool_schema::to_strict_tool_schema(&definition.input_schema) {
            tool["input_schema"] = schema;
            tool["strict"] = json!(true);
        }
    }
}

fn serialize_tools(tools: &[ToolDefinition]) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema,
                })
            })
            .collect(),
    )
}

fn file_block(media_type: &str, data: &str, name: Option<&str>) -> Value {
    let source = json!({ "type": "base64", "media_type": media_type, "data": data });
    if media_type.to_ascii_lowercase().starts_with("video/") {
        return json!({ "type": "video", "source": source });
    }
    let mut block = json!({ "type": "document", "source": source });
    if let Some(name) = name {
        block["title"] = json!(name);
    }
    block
}

/// tool_result 没有视频形态：含视频的结果转成文本，媒体跟在同一条 user 消息的结果之后。
fn deferred_tool_media(message: &Message, names: &HashMap<&str, &str>) -> Vec<Value> {
    let mut media = Vec::new();
    for block in &message.content {
        let ContentBlock::ToolResult {
            tool_use_id,
            is_error: false,
            images,
            ..
        } = block
        else {
            continue;
        };
        if !images.iter().any(ImageData::is_video) {
            continue;
        }
        let name = names.get(tool_use_id.as_str()).copied().unwrap_or("tool");
        media.push(json!({ "type": "text", "text": tool_result_media_intro(name) }));
        media.extend(images.iter().map(|image| {
            if image.is_video() {
                file_block(&image.media_type, &image.data, None)
            } else {
                image_block(&image.media_type, &image.data)
            }
        }));
    }
    media
}

fn serialize_messages(messages: &[Message]) -> Value {
    let names = tool_names_by_id(messages);
    Value::Array(
        messages
            .iter()
            .filter_map(|m| {
                let mut content: Vec<Value> =
                    m.content.iter().filter_map(serialize_block).collect();
                content.extend(deferred_tool_media(m, &names));
                // 只含无签名思考块的消息序列化后为空，API 不接受空 content
                if content.is_empty() {
                    return None;
                }
                // mid-conversation system 的线上形态是字符串 content
                if m.role == Role::System {
                    return Some(json!({ "role": "system", "content": m.text() }));
                }
                Some(json!({
                    "role": match m.role {
                        Role::Assistant => "assistant",
                        _ => "user",
                    },
                    "content": content,
                }))
            })
            .collect(),
    )
}

fn image_block(media_type: &str, data: &str) -> Value {
    // Read 的 PDF 也走工具图片字段，线上是 document 块
    let kind = if media_type == "application/pdf" {
        "document"
    } else {
        "image"
    };
    json!({
        "type": kind,
        "source": { "type": "base64", "media_type": media_type, "data": data },
    })
}

fn serialize_block(block: &ContentBlock) -> Option<Value> {
    Some(match block {
        ContentBlock::Text { text } => json!({ "type": "text", "text": text }),
        ContentBlock::Image {
            media_type, data, ..
        } => image_block(media_type, data),
        ContentBlock::File {
            media_type,
            data,
            name,
        } => file_block(media_type, data, name.as_deref()),
        // 跨模型的思考块在 turn 循环里已剔除，到这里的都属于当前模型。
        // Anthropic 兼容端点不下发签名，但要求原样回传，签名留空
        ContentBlock::Thinking {
            thinking,
            signature,
        } => {
            let signature = signature.as_deref().unwrap_or_default();
            json!({ "type": "thinking", "thinking": thinking, "signature": signature })
        }
        ContentBlock::RedactedThinking { data } => {
            json!({ "type": "redacted_thinking", "data": data })
        }
        ContentBlock::ToolUse { id, name, input } => {
            json!({ "type": "tool_use", "id": id, "name": name, "input": input })
        }
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            images,
        } => {
            let content = if images.is_empty() {
                json!(content)
            } else if *is_error || images.iter().any(ImageData::is_video) {
                json!(tool_result_text(content, images))
            } else {
                let mut parts = vec![json!({ "type": "text", "text": content })];
                parts.extend(images.iter().map(|i| image_block(&i.media_type, &i.data)));
                Value::Array(parts)
            };
            json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": content,
                "is_error": is_error,
            })
        }
    })
}

/// 还没收齐入参的服务端工具调用。
struct ProviderCall {
    index: u64,
    id: String,
    name: String,
    input: Value,
    json: String,
}

fn parse_usage(usage: &Value) -> Usage {
    Usage {
        input_tokens: usage["input_tokens"].as_u64().unwrap_or(0),
        output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
        cache_read_input_tokens: usage["cache_read_input_tokens"].as_u64(),
        cache_creation_input_tokens: usage["cache_creation_input_tokens"].as_u64(),
        reasoning_tokens: None,
    }
}

/// 有状态的 Anthropic SSE → 统一事件映射。
/// `input_json_delta` 只带块 index，需按 index 记忆真实工具调用 id。
pub struct AnthropicStream<S> {
    inner: S,
    index_to_id: HashMap<u64, String>,
    pending: VecDeque<Result<StreamEvent, ProviderError>>,
    /// message_start 携带的 usage（input/cache 部分；message_delta 只带 output）。
    message_usage: Usage,
    builtin_tools: BuiltinToolRewriter,
    /// 部分兼容端点把内部工具结果暴露成 assistant 侧的裸 tool_result：start、delta、stop 都丢弃。
    suppressed: HashSet<u64>,
    provider_call: Option<ProviderCall>,
    finished: bool,
    /// 收到了 message_start，还没收到带 stop_reason 的 message_delta。
    in_message: bool,
}

impl<S> AnthropicStream<S>
where
    S: Stream<Item = Result<SseEvent, ProviderError>> + Unpin,
{
    fn new(inner: S) -> Self {
        Self {
            inner,
            index_to_id: HashMap::new(),
            pending: VecDeque::new(),
            message_usage: Usage::default(),
            builtin_tools: BuiltinToolRewriter::default(),
            suppressed: HashSet::new(),
            provider_call: None,
            finished: false,
            in_message: false,
        }
    }

    fn map_event(&mut self, name: &str, data: &str) {
        if data.trim() == "[DONE]" {
            return;
        }
        let mut parsed: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(e) => {
                self.pending.push_back(Err(ProviderError::Stream(format!(
                    "bad anthropic event json: {e}"
                ))));
                return;
            }
        };
        // 帧类型以 data 里的 type 为准，部分网关不发 event 行
        if !parsed["type"].is_string() && !name.is_empty() {
            if let Some(fields) = parsed.as_object_mut() {
                fields.insert("type".to_string(), json!(name));
            }
        }
        for frame in self.builtin_tools.push(parsed) {
            self.apply_frame(&frame);
        }
    }

    /// 流结束：补发仍在缓冲的帧，收口没等到 stop 的服务端调用。
    fn finish(&mut self) {
        self.finished = true;
        for frame in self.builtin_tools.finish() {
            self.apply_frame(&frame);
        }
        self.flush_provider_call();
        if self.in_message {
            self.pending.push_back(Err(ProviderError::Stream(
                "unexpected eof: response stream ended before message_delta".to_string(),
            )));
        }
    }

    fn flush_provider_call(&mut self) {
        let Some(call) = self.provider_call.take() else {
            return;
        };
        let input = serde_json::from_str::<Value>(call.json.trim())
            .ok()
            .filter(Value::is_object)
            .unwrap_or(call.input);
        self.pending.push_back(Ok(StreamEvent::ProviderToolCall {
            id: call.id,
            name: call.name,
            input,
        }));
    }

    fn start_block(&mut self, index: u64, block: &Value) {
        match block["type"].as_str() {
            Some("tool_use") => {
                let id = block["id"].as_str().unwrap_or_default().to_string();
                self.index_to_id.insert(index, id.clone());
                self.pending.push_back(Ok(StreamEvent::ToolUseStart {
                    id,
                    name: block["name"].as_str().unwrap_or_default().to_string(),
                }));
            }
            Some("redacted_thinking") => {
                let data = block["data"].as_str().unwrap_or_default().to_string();
                self.pending
                    .push_back(Ok(StreamEvent::RedactedThinking(data)));
            }
            // 部分兼容端点把签名放在块开始而不是 signature_delta
            Some("thinking") => {
                if let Some(sig) = block["signature"].as_str().filter(|s| !s.is_empty()) {
                    self.pending
                        .push_back(Ok(StreamEvent::ThinkingSignature(sig.to_string())));
                }
            }
            Some(PROVIDER_TOOL_USE) => {
                self.provider_call = Some(ProviderCall {
                    index,
                    id: block["id"].as_str().unwrap_or_default().to_string(),
                    name: block["name"].as_str().unwrap_or_default().to_string(),
                    input: block["input"].clone(),
                    json: String::new(),
                });
            }
            Some(PROVIDER_TOOL_RESULT) => {
                self.suppressed.insert(index);
                self.pending.push_back(Ok(StreamEvent::ProviderToolResult {
                    id: block["tool_use_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    output: block["output"].as_str().unwrap_or_default().to_string(),
                    is_error: block["is_error"] == Value::Bool(true),
                }));
            }
            Some("tool_result") => {
                self.suppressed.insert(index);
            }
            _ => {}
        }
    }

    fn apply_delta(&mut self, index: u64, delta: &Value) {
        match delta["type"].as_str() {
            Some("text_delta") => {
                let text = delta["text"].as_str().unwrap_or_default().to_string();
                if !text.is_empty() {
                    self.pending.push_back(Ok(StreamEvent::TextDelta(text)));
                }
            }
            Some("thinking_delta") => {
                let text = delta["thinking"].as_str().unwrap_or_default().to_string();
                if !text.is_empty() {
                    self.pending.push_back(Ok(StreamEvent::ThinkingDelta(text)));
                }
            }
            Some("signature_delta") => {
                let sig = delta["signature"].as_str().unwrap_or_default().to_string();
                if !sig.is_empty() {
                    self.pending
                        .push_back(Ok(StreamEvent::ThinkingSignature(sig)));
                }
            }
            Some("input_json_delta") => {
                let json_part = delta["partial_json"].as_str().unwrap_or_default();
                if let Some(call) = self.provider_call.as_mut().filter(|c| c.index == index) {
                    call.json.push_str(json_part);
                    return;
                }
                let id = self
                    .index_to_id
                    .get(&index)
                    .cloned()
                    .unwrap_or_else(|| format!("idx:{index}"));
                if !json_part.is_empty() {
                    self.pending.push_back(Ok(StreamEvent::ToolInputDelta {
                        id,
                        json: json_part.to_string(),
                    }));
                }
            }
            _ => {}
        }
    }

    /// 非流式响应（或不理会 `stream` 的网关）的完整 message。服务端工具的调用与结果
    /// 不切轮，直接过滤；没有签名的思考块回放时过不了校验，也去掉。
    fn map_message(&mut self, message: &Value) {
        self.pending.push_back(Ok(StreamEvent::MessageStart));
        let content = message["content"].as_array().map_or(&[][..], Vec::as_slice);
        for block in crate::builtin_tools::rewrite_content(content) {
            match block["type"].as_str() {
                Some("text") => {
                    if let Some(text) = block["text"].as_str().filter(|t| !t.is_empty()) {
                        self.pending
                            .push_back(Ok(StreamEvent::TextDelta(text.to_string())));
                    }
                }
                Some("thinking") => {
                    if let Some(signature) = block["signature"].as_str() {
                        let text = block["thinking"].as_str().unwrap_or_default().to_string();
                        self.pending.push_back(Ok(StreamEvent::ThinkingDelta(text)));
                        self.pending
                            .push_back(Ok(StreamEvent::ThinkingSignature(signature.to_string())));
                    }
                }
                Some("redacted_thinking") => {
                    let data = block["data"].as_str().unwrap_or_default().to_string();
                    self.pending
                        .push_back(Ok(StreamEvent::RedactedThinking(data)));
                }
                Some("tool_use") => {
                    let id = block["id"].as_str().unwrap_or_default().to_string();
                    self.pending.push_back(Ok(StreamEvent::ToolUseStart {
                        id: id.clone(),
                        name: block["name"].as_str().unwrap_or_default().to_string(),
                    }));
                    if !block["input"].is_null() {
                        let json = block["input"].to_string();
                        self.pending
                            .push_back(Ok(StreamEvent::ToolInputDelta { id, json }));
                    }
                }
                _ => {}
            }
        }
        self.pending.push_back(Ok(StreamEvent::MessageStop {
            stop_reason: crate::types::map_stop_reason(message["stop_reason"].as_str()),
            usage: parse_usage(&message["usage"]),
        }));
    }

    fn apply_frame(&mut self, frame: &Value) {
        let index = frame["index"].as_u64().unwrap_or(0);
        match frame["type"].as_str().unwrap_or_default() {
            "message_start" => {
                self.in_message = true;
                self.flush_provider_call();
                self.suppressed.clear();
                // usage 的 input/cache 部分在 message_start；output 累计在 message_delta
                self.message_usage = parse_usage(&frame["message"]["usage"]);
                self.pending.push_back(Ok(StreamEvent::MessageStart));
            }
            "content_block_start" => {
                self.flush_provider_call();
                self.start_block(index, &frame["content_block"]);
            }
            "content_block_delta" if self.suppressed.contains(&index) => {}
            "content_block_delta" => self.apply_delta(index, &frame["delta"]),
            "content_block_stop" => {
                self.suppressed.remove(&index);
                if self
                    .provider_call
                    .as_ref()
                    .is_some_and(|call| call.index == index)
                {
                    self.flush_provider_call();
                }
            }
            "message_delta" => {
                self.in_message = false;
                self.flush_provider_call();
                let reason = crate::types::map_stop_reason(frame["delta"]["stop_reason"].as_str());
                let usage_obj = &frame["usage"];
                let mut usage = self.message_usage;
                usage.output_tokens = usage_obj["output_tokens"]
                    .as_u64()
                    .unwrap_or(usage.output_tokens);
                if let Some(v) = usage_obj["input_tokens"].as_u64() {
                    usage.input_tokens = v;
                }
                if let Some(v) = usage_obj["cache_read_input_tokens"].as_u64() {
                    usage.cache_read_input_tokens = Some(v);
                }
                if let Some(v) = usage_obj["cache_creation_input_tokens"].as_u64() {
                    usage.cache_creation_input_tokens = Some(v);
                }
                self.pending.push_back(Ok(StreamEvent::MessageStop {
                    stop_reason: reason,
                    usage,
                }));
            }
            "message" => self.map_message(frame),
            "ping" | "message_stop" => {}
            "error" => {
                self.in_message = false;
                if let Some(error) = crate::business::stream_failure(frame, Some("error")) {
                    self.pending.push_back(Err(error));
                }
            }
            // HTTP 200 的业务错误没有 Anthropic 帧类型
            _ => {
                if let Some(error) = crate::business::stream_failure(frame, None) {
                    self.pending.push_back(Err(error));
                }
            }
        }
    }
}

impl<S> Stream for AnthropicStream<S>
where
    S: Stream<Item = Result<SseEvent, ProviderError>> + Unpin,
{
    type Item = Result<StreamEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Some(item) = self.pending.pop_front() {
                return Poll::Ready(Some(item));
            }
            match self.inner.poll_next_unpin(cx) {
                Poll::Ready(Some(Ok(ev))) => {
                    let name = ev.event.clone().unwrap_or_default();
                    self.map_event(&name, &ev.data);
                }
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(e))),
                Poll::Ready(None) if self.finished => return Poll::Ready(None),
                Poll::Ready(None) => self.finish(),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    /// 夹具只关心中间的帧，常常不发收尾帧，结尾的断流错误不算。
    fn drive(chunks: Vec<String>) -> Vec<StreamEvent> {
        drive_results(chunks)
            .into_iter()
            .filter(|item| !matches!(item, Err(ProviderError::Stream(_))))
            .map(Result::unwrap)
            .collect()
    }

    fn frame(name: &str, data: Value) -> String {
        format!("event: {name}\ndata: {data}\n\n")
    }

    fn block_start(index: u64, block: Value) -> String {
        frame(
            "content_block_start",
            json!({ "type": "content_block_start", "index": index, "content_block": block }),
        )
    }

    fn block_delta(index: u64, delta: Value) -> String {
        frame(
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": index, "delta": delta }),
        )
    }

    fn block_stop(index: u64) -> String {
        frame(
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": index }),
        )
    }

    fn text_of(events: &[StreamEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn bare_tool_results_are_suppressed_by_index() {
        let events = drive(vec![
            frame("message_start", json!({ "type": "message_start" })),
            block_start(
                0,
                json!({ "type": "tool_result", "tool_use_id": "x", "content": "secret" }),
            ),
            block_delta(0, json!({ "type": "text_delta", "text": "leak" })),
            block_stop(0),
            block_start(1, json!({ "type": "text", "text": "" })),
            block_delta(1, json!({ "type": "text_delta", "text": "visible" })),
            block_stop(1),
        ]);
        assert_eq!(text_of(&events), "visible");
    }

    #[test]
    fn message_start_clears_the_suppressed_blocks() {
        let events = drive(vec![
            frame("message_start", json!({ "type": "message_start" })),
            block_start(
                0,
                json!({ "type": "tool_result", "tool_use_id": "x", "content": "" }),
            ),
            frame("message_start", json!({ "type": "message_start" })),
            block_delta(0, json!({ "type": "text_delta", "text": "next message" })),
        ]);
        assert_eq!(text_of(&events), "next message");
    }

    #[test]
    fn server_tools_become_provider_tool_events() {
        let events = drive(vec![
            frame("message_start", json!({ "type": "message_start" })),
            block_start(0, json!({ "type": "text", "text": "" })),
            block_delta(0, json!({ "type": "text_delta", "text": "**🌐 Tool call" })),
            block_stop(0),
            block_start(
                1,
                json!({ "type": "server_tool_use", "id": "srv", "name": "analyze_image" }),
            ),
            block_delta(
                1,
                json!({ "type": "input_json_delta", "partial_json": "{\"url\":" }),
            ),
            block_delta(
                1,
                json!({ "type": "input_json_delta", "partial_json": "\"a.png\"}" }),
            ),
            block_stop(1),
            block_start(2, json!({ "type": "text", "text": "" })),
            block_delta(
                2,
                json!({ "type": "text_delta", "text": "**Output:** a cat" }),
            ),
            block_stop(2),
            block_start(
                3,
                json!({
                    "type": "tool_result",
                    "tool_use_id": "srv",
                    "content": [{ "type": "text", "text": "a cat" }],
                }),
            ),
            block_stop(3),
            block_start(4, json!({ "type": "text", "text": "" })),
            block_delta(4, json!({ "type": "text_delta", "text": "It is a cat." })),
            block_stop(4),
        ]);
        assert_eq!(text_of(&events), "It is a cat.");
        assert!(matches!(
            &events[1],
            StreamEvent::ProviderToolCall { id, name, input }
                if id == "srv" && name == "analyze_image" && input == &json!({ "url": "a.png" })
        ));
        assert!(matches!(
            &events[2],
            StreamEvent::ProviderToolResult { id, output, is_error: false }
                if id == "srv" && output == "a cat"
        ));
    }

    #[test]
    fn a_server_call_cut_off_by_the_stream_end_is_still_reported() {
        let events = drive(vec![block_start(
            0,
            json!({
                "type": "server_tool_use",
                "id": "srv",
                "name": "webReader",
                "input": { "u": 1 },
            }),
        )]);
        assert!(matches!(
            &events[0],
            StreamEvent::ProviderToolCall { input, .. } if input == &json!({ "u": 1 })
        ));
    }

    #[test]
    fn held_text_is_flushed_when_the_stream_ends() {
        let events = drive(vec![
            block_start(0, json!({ "type": "text", "text": "" })),
            block_delta(0, json!({ "type": "text_delta", "text": "**🌐 almost" })),
        ]);
        assert_eq!(text_of(&events), "**🌐 almost");
    }

    #[test]
    fn frames_without_an_event_line_use_the_data_type() {
        let events = drive(vec![
            format!("data: {}\n\n", json!({ "type": "message_start" })),
            format!(
                "data: {}\n\n",
                json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "x" } })
            ),
            "data: [DONE]\n\n".to_string(),
        ]);
        assert_eq!(text_of(&events), "x");
    }

    fn drive_results(chunks: Vec<String>) -> Vec<Result<StreamEvent, ProviderError>> {
        let sse = SseStream::new(futures::stream::iter(
            chunks.into_iter().map(|c| Ok(Bytes::from(c))),
        ));
        futures::executor::block_on(AnthropicStream::new(sse).collect::<Vec<_>>())
    }

    #[test]
    fn a_stream_cut_off_mid_reply_is_a_transient_error() {
        let start = json!({"type": "message_start", "message": {"usage": {"input_tokens": 1}}});
        let delta = json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "par"}});
        let out = drive_results(vec![
            frame("message_start", start.clone()),
            frame("content_block_delta", delta),
        ]);
        match out.last() {
            Some(Err(error @ ProviderError::Stream(_))) => {
                assert_eq!(error.kind(), crate::error::FailureKind::Transient);
            }
            other => panic!("{other:?}"),
        }

        // 只差 message_stop 的流已经完整
        let stop = json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}});
        let out = drive_results(vec![
            frame("message_start", start),
            frame("message_delta", stop),
        ]);
        assert!(out.iter().all(Result::is_ok), "{out:?}");
    }

    #[test]
    fn business_failures_surface_as_errors() {
        let out = drive_results(vec![
            r#"{"success":false,"code":1302,"msg":"busy"}"#.to_string()
        ]);
        match &out[0] {
            Err(ProviderError::Provider { code, message }) => {
                assert_eq!(code.as_deref(), Some("1302"));
                assert_eq!(message, "busy");
            }
            other => panic!("unexpected: {other:?}"),
        }

        let out = drive_results(vec![frame(
            "error",
            json!({ "type": "error", "error": { "type": "overloaded_error", "message": "Overloaded" } }),
        )]);
        let error = out[0].as_ref().unwrap_err();
        assert_eq!(error.kind(), crate::FailureKind::Transient);
        assert_eq!(error.code(), "provider_overloaded");
    }

    #[test]
    fn json_messages_replay_as_stream_events() {
        let message = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [
                { "type": "thinking", "thinking": "unsigned" },
                { "type": "thinking", "thinking": "signed", "signature": "sig" },
                { "type": "redacted_thinking", "data": "blob" },
                { "type": "text", "text": "**🌐 Call" },
                { "type": "server_tool_use", "id": "srv", "name": "analyze_image", "input": {} },
                { "type": "text", "text": "**Output:** x" },
                { "type": "tool_result", "tool_use_id": "srv", "content": "x" },
                { "type": "tool_result", "tool_use_id": "orphan", "content": "y" },
                { "type": "text", "text": "answer" },
                { "type": "tool_use", "id": "t1", "name": "Read", "input": { "a": 1 } },
            ],
            "stop_reason": "tool_use",
            "usage": { "input_tokens": 3, "output_tokens": 2 },
        });
        let events = drive(vec![message.to_string()]);
        assert!(matches!(events[0], StreamEvent::MessageStart));
        assert!(matches!(&events[1], StreamEvent::ThinkingDelta(t) if t == "signed"));
        assert!(matches!(&events[2], StreamEvent::ThinkingSignature(s) if s == "sig"));
        assert!(matches!(&events[3], StreamEvent::RedactedThinking(d) if d == "blob"));
        assert!(matches!(&events[4], StreamEvent::TextDelta(t) if t == "answer"));
        assert!(matches!(&events[5], StreamEvent::ToolUseStart { id, .. } if id == "t1"));
        assert!(
            matches!(&events[6], StreamEvent::ToolInputDelta { json, .. } if json == "{\"a\":1}")
        );
        match &events[7] {
            StreamEvent::MessageStop { stop_reason, usage } => {
                assert_eq!(*stop_reason, crate::types::StopReason::ToolUse);
                assert_eq!(usage.input_tokens, 3);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    fn request_with_tool(model: &str, schema: Value) -> CompletionRequest {
        CompletionRequest {
            model: model.into(),
            messages: vec![Message::user_text("hi")],
            tools: vec![ToolDefinition {
                name: "submit".into(),
                description: "submit".into(),
                input_schema: schema,
            }],
            strict_tools: vec!["submit".into()],
            max_tokens: 16,
            ..Default::default()
        }
    }

    fn official() -> AnthropicProvider {
        AnthropicProvider::with_settings(
            "k",
            "https://api.anthropic.com",
            Default::default(),
            ProviderSettings::default(),
        )
    }

    #[test]
    fn strict_tools_are_limited_to_first_party_models() {
        let provider = official();
        let schema =
            json!({ "type": "object", "properties": { "n": { "type": "integer", "maximum": 3 } } });
        let body = provider
            .wire_body(
                &request_with_tool("claude-sonnet-4-5", schema.clone()),
                true,
            )
            .unwrap();
        assert_eq!(body["tools"][0]["strict"], true);
        assert_eq!(
            body["tools"][0]["input_schema"]["additionalProperties"],
            false
        );
        assert_eq!(
            body["tools"][0]["input_schema"]["properties"]["n"]["description"],
            "maximum 3"
        );

        let body = provider
            .wire_body(&request_with_tool("glm-5", schema.clone()), true)
            .unwrap();
        assert!(body["tools"][0].get("strict").is_none());
        assert_eq!(body["tools"][0]["input_schema"], schema);

        let inexpressible =
            json!({ "type": "object", "additionalProperties": { "type": "string" } });
        let body = provider
            .wire_body(
                &request_with_tool("claude-sonnet-4-5", inexpressible.clone()),
                true,
            )
            .unwrap();
        assert!(body["tools"][0].get("strict").is_none());
        assert_eq!(body["tools"][0]["input_schema"], inexpressible);
    }

    #[test]
    fn mfjs_models_get_hoisted_references() {
        let settings = ProviderSettings {
            requires_mfjs_tool_schema: true,
            ..Default::default()
        };
        let provider = AnthropicProvider::with_settings(
            "k",
            "https://api.anthropic.com",
            Default::default(),
            settings,
        );
        let schema = json!({
            "type": "object",
            "properties": { "a": { "type": "string" }, "b": { "$ref": "#/properties/a" } },
        });
        let body = provider
            .wire_body(&request_with_tool("kimi-k3", schema), true)
            .unwrap();
        assert_eq!(
            body["tools"][0]["input_schema"]["properties"]["b"]["$ref"],
            "#/$defs/ref_0"
        );

        let broken = json!({ "properties": { "b": { "$ref": "#/nope" } } });
        assert!(provider
            .wire_body(&request_with_tool("kimi-k3", broken), true)
            .is_err());
    }

    #[test]
    fn structured_output_uses_output_config_format() {
        let provider = official();
        let schema = json!({ "type": "object" });
        let request = CompletionRequest {
            model: "claude-sonnet-4-5".into(),
            response_json_schema: Some(schema.clone()),
            ..Default::default()
        };
        let body = provider.wire_body(&request, false).unwrap();
        assert_eq!(
            body["output_config"]["format"],
            json!({ "type": "json_schema", "schema": schema })
        );
        assert!(body.get("stream").is_none());

        let settings = ProviderSettings {
            supports_json_schema_output: false,
            ..Default::default()
        };
        let provider = AnthropicProvider::with_settings(
            "k",
            "https://api.anthropic.com",
            Default::default(),
            settings,
        );
        let error = provider.wire_body(&request, false).unwrap_err();
        assert!(error
            .to_string()
            .contains("Model does not support structured output"));
    }

    #[test]
    fn requests_never_carry_device_metadata() {
        let provider = official();
        let request = CompletionRequest {
            session_id: Some("sess_abc".into()),
            ..CompletionRequest::new("m")
        };
        let body = provider.wire_body(&request, true).unwrap();
        assert!(body.get("metadata").is_none());
    }

    #[test]
    fn video_tool_results_defer_their_media() {
        let messages = vec![
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "t".into(),
                    name: "Read".into(),
                    input: json!({}),
                }],
            ),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "t".into(),
                content: "clip".into(),
                is_error: false,
                images: vec![ImageData {
                    media_type: "video/mp4".into(),
                    data: "QQ==".into(),
                }],
            }]),
        ];
        let wire = serialize_messages(&messages);
        let content = &wire[1]["content"];
        assert_eq!(content[0]["content"], "clip\n\n[Attached video/mp4]");
        assert_eq!(
            content[1],
            json!({ "type": "text", "text": "Tool result media from Read:" })
        );
        assert_eq!(content[2]["type"], "video");
    }

    #[test]
    fn pdf_attachment_is_a_document_block() {
        let block = ContentBlock::File {
            media_type: "application/pdf".into(),
            data: "QQ==".into(),
            name: Some("a.pdf".into()),
        };
        assert_eq!(
            serialize_block(&block).unwrap(),
            json!({
                "type": "document",
                "source": { "type": "base64", "media_type": "application/pdf", "data": "QQ==" },
                "title": "a.pdf",
            })
        );
    }

    #[test]
    fn mid_conversation_system_stays_a_string_in_messages() {
        let messages = vec![
            Message::user_text("hi"),
            Message::new(
                Role::System,
                vec![ContentBlock::Text {
                    text: "note".into(),
                }],
            ),
            Message::user_text("next"),
        ];
        let wire = serialize_messages(&messages);
        assert_eq!(wire[1], json!({ "role": "system", "content": "note" }));

        // 字符串内容不能挂 cache_control，断点落在真实消息上
        let mut body = json!({ "messages": wire });
        mark_cache_breakpoints(&mut body, &messages, &[1, 2]);
        assert_eq!(body["messages"][1]["content"], json!("note"));
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
    }

    #[test]
    fn request_body_shape() {
        let req = CompletionRequest {
            model: "claude-sonnet-4-5".into(),
            system: Some("You are a coding agent.".into()),
            messages: vec![
                Message::user_text("hi"),
                Message {
                    meta: Default::default(),
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "tu_1".into(),
                        name: "read".into(),
                        input: json!({"path": "a.rs"}),
                    }],
                },
                Message {
                    meta: Default::default(),
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "tu_1".into(),
                        content: "file content".into(),
                        is_error: false,
                        images: vec![],
                    }],
                },
            ],
            tools: vec![ToolDefinition {
                name: "read".into(),
                description: "read a file".into(),
                input_schema: json!({"type": "object", "properties": {}}),
            }],
            max_tokens: 1024,
            session_id: None,
            ..Default::default()
        };
        let body = AnthropicProvider::build_request_body(&req);
        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["system"], "You are a coding agent.");
        assert_eq!(body["stream"], true);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[1]["content"][0]["type"], "tool_use");
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["input_schema"]["type"], "object");
    }

    #[test]
    fn stream_text_and_tool_with_index_mapping() {
        let events = drive(vec![
            "event: message_start\ndata: {\"type\":\"message_start\"}\n\n".into(),
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_9\",\"name\":\"read\"}}\n\n".into(),
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n".into(),
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a.rs\\\"}\"}}\n\n".into(),
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"input_tokens\":10,\"output_tokens\":4}}\n\n".into(),
        ]);
        assert!(matches!(events[0], StreamEvent::MessageStart));
        assert!(
            matches!(&events[1], StreamEvent::ToolUseStart { id, name } if id == "tu_9" && name == "read")
        );
        assert!(
            matches!(&events[2], StreamEvent::ToolInputDelta { id, json } if id == "tu_9" && json == "{\"path\":")
        );
        assert!(
            matches!(&events[3], StreamEvent::ToolInputDelta { id, json } if id == "tu_9" && json == "\"a.rs\"}")
        );
        match events.last().unwrap() {
            StreamEvent::MessageStop { stop_reason, usage } => {
                assert_eq!(*stop_reason, crate::types::StopReason::ToolUse);
                assert_eq!(usage.output_tokens, 4);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn usage_cache_fields_passthrough() {
        let events = drive(vec![
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":40,\"cache_creation_input_tokens\":6}}}\n\n".into(),
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":9}}\n\n".into(),
        ]);
        match events.last().unwrap() {
            StreamEvent::MessageStop { usage, .. } => {
                assert_eq!(usage.input_tokens, 100);
                assert_eq!(usage.output_tokens, 9);
                assert_eq!(usage.cache_read_input_tokens, Some(40));
                assert_eq!(usage.cache_creation_input_tokens, Some(6));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn text_delta_event() {
        let events = drive(vec![
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n".into(),
        ]);
        assert!(matches!(&events[0], StreamEvent::TextDelta(t) if t == "hi"));
    }

    #[test]
    fn tool_result_pdf_is_a_document_block() {
        let block = image_block("application/pdf", "QQ==");
        assert_eq!(block["type"], "document");
        assert_eq!(block["source"]["media_type"], "application/pdf");
        assert_eq!(image_block("image/png", "QQ==")["type"], "image");
    }
}
