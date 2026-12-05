//! OpenAI Chat Completions 客户端（流式）。
//!
//! 同一实现覆盖一切 OpenAI-compatible 服务（GLM / bigmodel / DeepSeek /
//! Ollama / vLLM…），差异只在 `base_url` 与鉴权头。

use futures::{Stream, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::pin::Pin;
use std::task::{Context, Poll};

use crate::client::ProviderSettings;
use crate::error::ProviderError;
use crate::network::ProviderHttp;
use crate::sse::SseStream;
use crate::types::{
    tool_names_by_id, tool_result_media_intro, tool_result_text, CompletionRequest, ContentBlock,
    ImageData, Message, Role, StopReason, StreamEvent, ToolDefinition, Usage,
};

#[derive(Clone)]
pub struct OpenAiProvider {
    http: ProviderHttp,
    base_url: String,
    api_key: String,
    settings: ProviderSettings,
}

impl OpenAiProvider {
    /// `headers` 是额外请求头（网关会话标识等），随每个请求发送。
    pub fn with_settings(
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        headers: std::collections::BTreeMap<String, String>,
        settings: ProviderSettings,
    ) -> Self {
        let base_url = base_url.into();
        Self {
            http: ProviderHttp::new(&headers, &settings.network),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            settings,
        }
    }

    pub fn build_request_body(req: &CompletionRequest) -> Value {
        let mut body = json!({
            "model": req.model,
            "stream": true,
            "stream_options": { "include_usage": true },
            "messages": serialize_messages(&req.messages),
        });
        if let Some(system) = req.system_text() {
            body["messages"] = {
                let mut msgs = vec![json!({"role": "system", "content": system})];
                if let Value::Array(arr) = &body["messages"] {
                    msgs.extend(arr.iter().cloned());
                }
                Value::Array(msgs)
            };
        }
        if !req.tools.is_empty() {
            body["tools"] = serialize_tools(&req.tools);
        }
        body
    }

    /// 真正发出去的请求体：选项映射 + 工具 schema 变体 + 结构化输出。
    fn wire_body(&self, req: &CompletionRequest, stream: bool) -> Result<Value, ProviderError> {
        self.settings.check_request(req)?;
        let mut body = Self::build_request_body(req);
        if !stream {
            if let Some(fields) = body.as_object_mut() {
                fields.remove("stream");
                fields.remove("stream_options");
            }
        }
        req.apply_options(&mut body)?;
        if self.settings.requires_mfjs_tool_schema {
            crate::tool_schema::hoist_wire_schemas(&mut body, &req.tools, "/function/parameters")?;
        }
        if let Some(schema) = &req.response_json_schema {
            body["response_format"] = json!({
                "type": "json_schema",
                "json_schema": { "name": "response", "schema": schema },
            });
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
        let resp = self.send(req, &body).await?;
        Ok(Box::pin(OpenAiStream::new(SseStream::new(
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
        let resp = self.send(req, &body).await?;
        Ok(Box::pin(OpenAiStream::new(
            crate::sse::response_frames(resp).await?,
        )))
    }

    async fn send(
        &self,
        req: &CompletionRequest,
        body: &Value,
    ) -> Result<reqwest::Response, ProviderError> {
        let http = self.http.client()?;
        let url = format!("{}/chat/completions", self.base_url);
        // OpenCode Go 要求稳定的会话归因头；请求级头覆盖静态同名配置
        let session_header = crate::attribution::opencode_go_session_header(
            &self.base_url,
            req.session_id.as_deref(),
        );
        let policy = crate::retry::RetryPolicy::from_env();
        crate::retry::send_with_retry(&policy, req.retry_status.as_ref(), || {
            let mut builder = http.post(&url).bearer_auth(&self.api_key).json(body);
            if let Some((name, value)) = &session_header {
                builder = builder.header(*name, value);
            }
            builder
        })
        .await
    }
}

fn serialize_tools(tools: &[ToolDefinition]) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    },
                })
            })
            .collect(),
    )
}

fn image_part(url: &str) -> Value {
    // Read 的 PDF 也走工具图片字段
    if url.starts_with("data:application/pdf;") {
        return json!({ "type": "file", "file": { "filename": "document.pdf", "file_data": url } });
    }
    json!({ "type": "image_url", "image_url": { "url": url } })
}

fn file_part(media_type: &str, data: &str, name: Option<&str>) -> Value {
    let url = format!("data:{media_type};base64,{data}");
    if media_type.to_ascii_lowercase().starts_with("video/") {
        return json!({ "type": "video_url", "video_url": { "url": url } });
    }
    json!({
        "type": "file",
        "file": { "filename": name.unwrap_or("document.pdf"), "file_data": url },
    })
}

fn tool_media_part(image: &ImageData) -> Value {
    if image.is_video() {
        file_part(&image.media_type, &image.data, None)
    } else {
        image_part(&image.data_url())
    }
}

/// `role:"tool"` 不能带媒体：媒体攒到紧随的 user 消息，不插在同批 tool 消息之间。
fn flush_tool_media(out: &mut Vec<Value>, pending: &mut Vec<Value>) {
    if !pending.is_empty() {
        out.push(json!({ "role": "user", "content": std::mem::take(pending) }));
    }
}

/// 统一消息 → OpenAI messages 数组。
/// 约定：User 消息中的 ToolResult 块展开为独立的 `role:"tool"` 消息。
pub fn serialize_messages(messages: &[Message]) -> Value {
    let names = tool_names_by_id(messages);
    let mut out: Vec<Value> = Vec::new();
    let mut pending_tool_media: Vec<Value> = Vec::new();
    for m in messages {
        let only_tool_results = m.role == Role::User
            && m.content
                .iter()
                .all(|block| matches!(block, ContentBlock::ToolResult { .. }));
        if !only_tool_results {
            flush_tool_media(&mut out, &mut pending_tool_media);
        }
        match m.role {
            Role::System => {
                out.push(json!({ "role": "system", "content": m.text() }));
            }
            Role::User => {
                let mut texts: Vec<String> = Vec::new();
                let mut images: Vec<Value> = Vec::new();
                for block in &m.content {
                    match block {
                        ContentBlock::Text { text } => texts.push(text.clone()),
                        ContentBlock::Image {
                            media_type, data, ..
                        } => {
                            images.push(image_part(&format!("data:{media_type};base64,{data}")));
                        }
                        ContentBlock::File {
                            media_type,
                            data,
                            name,
                        } => {
                            images.push(file_part(media_type, data, name.as_deref()));
                        }
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            images: result_images,
                        } => {
                            let text = tool_result_text(content, result_images);
                            let payload = if *is_error {
                                format!("[error] {text}")
                            } else {
                                text
                            };
                            out.push(json!({
                                "role": "tool",
                                "tool_call_id": tool_use_id,
                                "content": payload,
                            }));
                            if !*is_error && !result_images.is_empty() {
                                let name =
                                    names.get(tool_use_id.as_str()).copied().unwrap_or("tool");
                                pending_tool_media.push(json!({
                                    "type": "text",
                                    "text": tool_result_media_intro(name),
                                }));
                                pending_tool_media
                                    .extend(result_images.iter().map(tool_media_part));
                            }
                        }
                        ContentBlock::ToolUse { .. }
                        | ContentBlock::Thinking { .. }
                        | ContentBlock::RedactedThinking { .. } => {
                            tracing::warn!(
                                "non-user block in user message dropped (openai mapping)"
                            );
                        }
                    }
                }
                if images.is_empty() {
                    if !texts.is_empty() {
                        out.push(json!({ "role": "user", "content": texts.join("\n") }));
                    }
                } else {
                    let mut parts = Vec::new();
                    if !texts.is_empty() {
                        parts.push(json!({ "type": "text", "text": texts.join("\n") }));
                    }
                    parts.extend(images);
                    out.push(json!({ "role": "user", "content": parts }));
                }
            }
            Role::Assistant => {
                let mut tool_calls: Vec<Value> = Vec::new();
                let mut texts: Vec<String> = Vec::new();
                let mut reasoning = String::new();
                for block in &m.content {
                    match block {
                        ContentBlock::Text { text } => texts.push(text.clone()),
                        ContentBlock::ToolUse { id, name, input } => {
                            tool_calls.push(json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": input.to_string(),
                                },
                            }));
                        }
                        ContentBlock::Thinking { thinking, .. } => reasoning.push_str(thinking),
                        ContentBlock::RedactedThinking { .. } => {}
                        ContentBlock::Image { .. }
                        | ContentBlock::File { .. }
                        | ContentBlock::ToolResult { .. } => {
                            tracing::warn!(
                                "non-assistant block in assistant message dropped (openai mapping)"
                            );
                        }
                    }
                }
                let content = if texts.is_empty() {
                    Value::Null
                } else {
                    json!(texts.join("\n"))
                };
                let mut msg = json!({ "role": "assistant", "content": content });
                if !tool_calls.is_empty() {
                    msg["tool_calls"] = Value::Array(tool_calls);
                }
                if !reasoning.is_empty() {
                    msg["reasoning_content"] = json!(reasoning);
                }
                out.push(msg);
            }
        }
    }
    Value::Array(out)
}

/// 有状态的 OpenAI SSE → 统一事件映射。
/// `tool_calls[index]` 的 id 只在首块出现，需按 index 记忆。
pub struct OpenAiStream<S> {
    inner: S,
    index_to_id: HashMap<u64, String>,
    finish_reason: Option<StopReason>,
    usage: Usage,
    stopped: bool,
    done: bool,
    pending: std::collections::VecDeque<Result<StreamEvent, ProviderError>>,
}

impl<S> OpenAiStream<S>
where
    S: Stream<Item = Result<crate::sse::SseEvent, ProviderError>> + Unpin,
{
    fn new(inner: S) -> Self {
        Self {
            inner,
            index_to_id: HashMap::new(),
            finish_reason: None,
            usage: Usage::default(),
            stopped: false,
            done: false,
            pending: std::collections::VecDeque::new(),
        }
    }

    /// 处理一条 SSE data 载荷，产出 0..n 个统一事件。
    fn map_chunk(
        &mut self,
        data: &str,
        event: Option<&str>,
    ) -> Vec<Result<StreamEvent, ProviderError>> {
        if data.trim() == "[DONE]" {
            self.done = true;
            return vec![];
        }
        let parsed: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(e) => {
                return vec![Err(ProviderError::Stream(format!(
                    "bad openai chunk json: {e}"
                )))]
            }
        };

        // 部分 provider 只在 HTTP 200 的 chunk 或错误帧里报告业务错误
        if let Some(error) = crate::business::stream_failure(&parsed, event) {
            self.done = true;
            self.stopped = true;
            return vec![Err(error)];
        }

        let mut out = Vec::new();
        if let Some(choice) = parsed["choices"].get(0) {
            // 非流式响应（或不理会 stream 的网关）把整段回复放在 message 里
            if let Some(delta) = choice.get("delta").or_else(|| choice.get("message")) {
                // DeepSeek / GLM 等把思考放在 reasoning_content，部分网关用 reasoning
                let reasoning = delta["reasoning_content"]
                    .as_str()
                    .or_else(|| delta["reasoning"].as_str());
                if let Some(text) = reasoning.filter(|t| !t.is_empty()) {
                    out.push(Ok(StreamEvent::ThinkingDelta(text.to_string())));
                }
                if let Some(text) = delta["content"].as_str() {
                    if !text.is_empty() {
                        out.push(Ok(StreamEvent::TextDelta(text.to_string())));
                    }
                }
                if let Some(calls) = delta["tool_calls"].as_array() {
                    for call in calls {
                        let index = call["index"].as_u64().unwrap_or(0);
                        if let Some(id) = call["id"].as_str() {
                            self.index_to_id.insert(index, id.to_string());
                            let name = call["function"]["name"].as_str().unwrap_or_default();
                            out.push(Ok(StreamEvent::ToolUseStart {
                                id: id.to_string(),
                                name: name.to_string(),
                            }));
                        }
                        if let Some(args) = call["function"]["arguments"].as_str() {
                            if !args.is_empty() {
                                let id = self
                                    .index_to_id
                                    .get(&index)
                                    .cloned()
                                    .unwrap_or_else(|| format!("idx:{index}"));
                                out.push(Ok(StreamEvent::ToolInputDelta {
                                    id,
                                    json: args.to_string(),
                                }));
                            }
                        }
                    }
                }
            }
            match choice["finish_reason"].as_str() {
                reason @ Some(_) => {
                    self.finish_reason = Some(crate::types::map_stop_reason(reason));
                }
                None => {}
            }
        }
        if let Some(usage) = parsed.get("usage") {
            if !usage.is_null() {
                // OpenAI 风格：prompt_tokens_details.cached_tokens；DeepSeek 用 prompt_cache_hit_tokens
                let cached = usage["prompt_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .or_else(|| usage["prompt_cache_hit_tokens"].as_u64());
                let prompt = usage["prompt_tokens"].as_u64().unwrap_or(0);
                self.usage = Usage {
                    // prompt_tokens 含缓存命中；归一到 Anthropic 口径（input 不含缓存），
                    // 否则上下文用量会重复计算缓存，导致过早自动压缩
                    input_tokens: prompt.saturating_sub(cached.unwrap_or(0)),
                    output_tokens: usage["completion_tokens"].as_u64().unwrap_or(0),
                    cache_read_input_tokens: cached,
                    cache_creation_input_tokens: None,
                    reasoning_tokens: usage["completion_tokens_details"]["reasoning_tokens"]
                        .as_u64(),
                };
            }
        }
        out
    }

    fn finish(&mut self) -> Result<StreamEvent, ProviderError> {
        self.stopped = true;
        Ok(StreamEvent::MessageStop {
            stop_reason: self.finish_reason.unwrap_or(StopReason::EndTurn),
            usage: self.usage,
        })
    }
}

impl<S> Stream for OpenAiStream<S>
where
    S: Stream<Item = Result<crate::sse::SseEvent, ProviderError>> + Unpin,
{
    type Item = Result<StreamEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Some(item) = self.pending.pop_front() {
                return Poll::Ready(Some(item));
            }
            if self.done {
                if !self.stopped {
                    return Poll::Ready(Some(self.finish()));
                }
                return Poll::Ready(None);
            }
            match self.inner.poll_next_unpin(cx) {
                Poll::Ready(Some(Ok(ev))) => {
                    let events = self.map_chunk(&ev.data, ev.event.as_deref());
                    self.pending.extend(events);
                }
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(e))),
                Poll::Ready(None) => {
                    self.done = true;
                    if !self.stopped {
                        return Poll::Ready(Some(self.finish()));
                    }
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseStream;

    /// 网关要求会话头的 400 错误附带可执行提示。
    #[tokio::test]
    async fn missing_session_error_gets_hint() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = listener.accept().await.unwrap();
            eprintln!("[mock] accepted");
            // 读完整请求（头 + Content-Length 体）再应答，避免提前关闭打断客户端
            let mut raw: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = sock.read(&mut chunk).await.unwrap_or(0);
                eprintln!("[mock] read {n}");
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&raw);
                if let Some(headers_end) = text.find("\r\n\r\n") {
                    let declared = text
                        .to_lowercase()
                        .split("\r\n")
                        .find(|l| l.starts_with("content-length:"))
                        .and_then(|l| l.split(':').nth(1))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if raw.len() >= headers_end + 4 + declared {
                        break;
                    }
                }
            }
            eprintln!("[mock] total {} bytes; responding", raw.len());
            let body = concat!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                "{\"type\":\"error\",\"error\":{\"type\":\"MissingSessionID\",\"message\":\"Request is missing x-opencode-session\"}}"
            );
            let _ = sock.write_all(body.as_bytes()).await;
            // 留出客户端读取响应的时间，避免关闭触发 RST
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        });
        let provider = OpenAiProvider::with_settings(
            "k",
            format!("http://127.0.0.1:{port}/v1"),
            Default::default(),
            ProviderSettings::default(),
        );
        let req = CompletionRequest {
            model: "m".into(),
            system: None,
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            max_tokens: 16,
            session_id: None,
            ..Default::default()
        };
        let err = match provider.stream(&req).await {
            Err(e) => e,
            Ok(_) => panic!("expected error"),
        };
        let text = err.to_string();
        assert!(text.contains("x-opencode-session"), "{text}");
        assert!(text.contains("提示"), "{text}");
        server.await.unwrap();
    }

    /// 自定义请求头随每个请求发送（网关会话标识场景）。
    #[tokio::test]
    async fn custom_headers_sent_with_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            assert!(
                req.contains("x-opencode-session: sess-1"),
                "header missing: {req}"
            );
            assert!(req.contains("authorization: bearer k-1"), "{req}");
            let body = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"}}]}\r\n\r\n\
                data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\r\n\r\n\
                data: [DONE]\r\n\r\n";
            let _ = sock.write_all(body.as_bytes()).await;
        });

        let mut headers = std::collections::BTreeMap::new();
        headers.insert("x-opencode-session".to_string(), "sess-1".to_string());
        let provider = OpenAiProvider::with_settings(
            "k-1",
            format!("http://127.0.0.1:{port}/v1"),
            headers,
            ProviderSettings::default(),
        );
        let req = CompletionRequest {
            model: "m".into(),
            system: None,
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            max_tokens: 16,
            session_id: None,
            ..Default::default()
        };
        let mut stream = provider.stream(&req).await.unwrap();
        let mut got = Vec::new();
        {
            use futures::StreamExt;
            while let Some(item) = stream.next().await {
                got.push(item.unwrap());
            }
        }
        assert!(!got.is_empty());
        server.await.unwrap();
    }

    fn chunk(json_body: &str) -> String {
        format!("data: {json_body}\n\n")
    }

    fn drive(chunks: Vec<String>) -> Vec<StreamEvent> {
        let sse = SseStream::new(futures::stream::iter(
            chunks.into_iter().map(|c| Ok(bytes::Bytes::from(c))),
        ));
        let mut stream = OpenAiStream::new(sse);
        let mut out = Vec::new();
        futures::executor::block_on(async {
            use futures::StreamExt;
            while let Some(item) = stream.next().await {
                out.push(item.unwrap());
            }
        });
        out
    }

    fn tool_result(id: &str, images: Vec<ImageData>, is_error: bool) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_use_id: id.into(),
            content: "done".into(),
            is_error,
            images,
        }
    }

    fn png() -> ImageData {
        ImageData {
            media_type: "image/png".into(),
            data: "QQ==".into(),
        }
    }

    #[test]
    fn tool_media_follows_the_whole_tool_batch_with_an_intro() {
        let messages = vec![
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::ToolUse {
                        id: "a".into(),
                        name: "Read".into(),
                        input: json!({}),
                    },
                    ContentBlock::ToolUse {
                        id: "b".into(),
                        name: "Shot".into(),
                        input: json!({}),
                    },
                ],
            ),
            Message::tool_results(vec![
                tool_result("a", vec![png()], false),
                tool_result("b", vec![png()], false),
            ]),
            Message::user_text("next"),
        ];
        let wire = serialize_messages(&messages);
        assert_eq!(wire[1]["role"], "tool");
        assert_eq!(wire[1]["content"], "done\n\n[Attached image/png]");
        assert_eq!(wire[2]["role"], "tool");
        assert_eq!(wire[3]["role"], "user");
        assert_eq!(
            wire[3]["content"][0],
            json!({ "type": "text", "text": "Tool result media from Read:" })
        );
        assert_eq!(wire[3]["content"][1]["type"], "image_url");
        assert_eq!(
            wire[3]["content"][2],
            json!({ "type": "text", "text": "Tool result media from Shot:" })
        );
        assert_eq!(wire[4], json!({ "role": "user", "content": "next" }));
    }

    #[test]
    fn failed_tool_results_do_not_send_media() {
        let messages = vec![Message::tool_results(vec![tool_result(
            "a",
            vec![png()],
            true,
        )])];
        let wire = serialize_messages(&messages);
        assert_eq!(wire.as_array().unwrap().len(), 1);
        assert_eq!(wire[0]["content"], "[error] done\n\n[Attached image/png]");
    }

    #[test]
    fn pdf_and_video_attachments_have_their_own_parts() {
        let messages = vec![Message::new(
            Role::User,
            vec![
                ContentBlock::Text { text: "see".into() },
                ContentBlock::File {
                    media_type: "application/pdf".into(),
                    data: "QQ==".into(),
                    name: Some("a.pdf".into()),
                },
                ContentBlock::File {
                    media_type: "video/mp4".into(),
                    data: "QQ==".into(),
                    name: None,
                },
            ],
        )];
        let wire = serialize_messages(&messages);
        assert_eq!(
            wire[0]["content"][1],
            json!({
                "type": "file",
                "file": { "filename": "a.pdf", "file_data": "data:application/pdf;base64,QQ==" },
            })
        );
        assert_eq!(
            wire[0]["content"][2],
            json!({ "type": "video_url", "video_url": { "url": "data:video/mp4;base64,QQ==" } })
        );
    }

    #[test]
    fn request_body_shape() {
        let req = CompletionRequest {
            model: "glm-4.7".into(),
            system: Some("be brief".into()),
            messages: vec![
                Message::user_text("hi"),
                Message {
                    meta: Default::default(),
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "call_1".into(),
                        name: "read".into(),
                        input: json!({"path": "a.rs"}),
                    }],
                },
                Message {
                    meta: Default::default(),
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call_1".into(),
                        content: "content".into(),
                        is_error: true,
                        images: vec![],
                    }],
                },
            ],
            tools: vec![ToolDefinition {
                name: "read".into(),
                description: "read a file".into(),
                input_schema: json!({"type": "object"}),
            }],
            max_tokens: 100,
            session_id: None,
            ..Default::default()
        };
        let body = OpenAiProvider::build_request_body(&req);
        let msgs = body["messages"].as_array().unwrap();
        // system + user + assistant(tool_calls) + tool
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["content"], "[error] content");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["stream_options"]["include_usage"], true);
    }

    #[test]
    fn stream_text_and_tool_calls() {
        let events = drive(vec![
            chunk(r#"{"choices":[{"delta":{"role":"assistant","content":"Hel"}}]}"#),
            chunk(r#"{"choices":[{"delta":{"content":"lo"}}]}"#),
            chunk(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":""}}]}}]}"#,
            ),
            chunk(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]}}]}"#,
            ),
            chunk(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]}}]}"#,
            ),
            chunk(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#),
            chunk(r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#),
            "data: [DONE]\n\n".to_string(),
        ]);
        assert!(matches!(events[0], StreamEvent::TextDelta(ref t) if t == "Hel"));
        assert!(matches!(events[1], StreamEvent::TextDelta(ref t) if t == "lo"));
        assert!(
            matches!(&events[2], StreamEvent::ToolUseStart { id, name } if id == "call_1" && name == "read")
        );
        assert!(
            matches!(&events[3], StreamEvent::ToolInputDelta { id, json } if id == "call_1" && json == "{\"path\":")
        );
        assert!(
            matches!(&events[4], StreamEvent::ToolInputDelta { id, json } if id == "call_1" && json == "\"a.rs\"}")
        );
        match events.last().unwrap() {
            StreamEvent::MessageStop { stop_reason, usage } => {
                assert_eq!(*stop_reason, StopReason::ToolUse);
                assert_eq!(usage.input_tokens, 10);
                assert_eq!(usage.output_tokens, 5);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    fn drive_results(chunks: Vec<String>) -> Vec<Result<StreamEvent, ProviderError>> {
        let sse = SseStream::new(futures::stream::iter(
            chunks.into_iter().map(|c| Ok(bytes::Bytes::from(c))),
        ));
        futures::executor::block_on(OpenAiStream::new(sse).collect::<Vec<_>>())
    }

    #[test]
    fn business_errors_in_chunks_fail_the_stream() {
        let out = drive_results(vec![
            chunk(r#"{"choices":[{"delta":{"content":"x"}}]}"#),
            chunk(r#"{"error":{"code":"1234","message":"Network error"}}"#),
            chunk(r#"{"choices":[{"delta":{"content":"late"}}]}"#),
        ]);
        assert_eq!(out.len(), 2, "失败后不再产出，也不补 MessageStop");
        let error = out[1].as_ref().unwrap_err();
        assert_eq!(error.code(), "network_error");
        assert_eq!(error.kind(), crate::FailureKind::Transient);
    }

    #[test]
    fn reasoning_tokens_are_read_from_the_usage_details() {
        let events = drive(vec![chunk(
            r#"{"choices":[{"delta":{"content":"x"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":9,"completion_tokens_details":{"reasoning_tokens":4}}}"#,
        )]);
        match events.last().unwrap() {
            StreamEvent::MessageStop { usage, .. } => assert_eq!(usage.reasoning_tokens, Some(4)),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn plain_json_bodies_report_business_failures() {
        let out = drive_results(vec![
            r#"{"success":false,"code":1261,"msg":"too long"}"#.to_string()
        ]);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].as_ref().unwrap_err().kind(),
            crate::FailureKind::ContextExceeded
        );
    }

    #[test]
    fn error_events_without_a_code_fail_the_stream() {
        let out = drive_results(vec![
            "event: error\ndata: {\"detail\":\"x\"}\n\n".to_string()
        ]);
        assert!(out[0]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("business error"));
    }

    #[test]
    fn zero_codes_are_not_failures() {
        let events = drive(vec![chunk(
            r#"{"code":0,"msg":"ok","choices":[{"delta":{"content":"x"},"finish_reason":"stop"}]}"#,
        )]);
        assert!(matches!(&events[0], StreamEvent::TextDelta(t) if t == "x"));
    }

    #[test]
    fn a_full_message_replays_as_stream_events() {
        let body = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_content": "hm",
                    "content": "done",
                    "tool_calls": [
                        { "id": "a", "function": { "name": "Read", "arguments": "{\"p\":1}" } },
                        { "id": "b", "function": { "name": "Grep", "arguments": "{}" } },
                    ],
                },
                "finish_reason": "tool_calls",
            }],
            "usage": { "prompt_tokens": 5, "completion_tokens": 2 },
        });
        let events = drive(vec![body.to_string()]);
        assert!(matches!(&events[0], StreamEvent::ThinkingDelta(t) if t == "hm"));
        assert!(matches!(&events[1], StreamEvent::TextDelta(t) if t == "done"));
        assert!(matches!(&events[2], StreamEvent::ToolUseStart { id, .. } if id == "a"));
        assert!(matches!(&events[3], StreamEvent::ToolInputDelta { id, .. } if id == "a"));
        assert!(matches!(&events[4], StreamEvent::ToolUseStart { id, .. } if id == "b"));
        assert!(matches!(&events[5], StreamEvent::ToolInputDelta { id, .. } if id == "b"));
        match events.last().unwrap() {
            StreamEvent::MessageStop { stop_reason, usage } => {
                assert_eq!(*stop_reason, StopReason::ToolUse);
                assert_eq!(usage.input_tokens, 5);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// 单连接的假服务：记下请求体，回固定响应。
    async fn serve_once(reply: &'static str) -> (u16, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let body = loop {
                let read = socket.read(&mut chunk).await.unwrap_or(0);
                if read == 0 {
                    break String::new();
                }
                raw.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&raw).to_string();
                let Some(end) = text.find("\r\n\r\n") else {
                    continue;
                };
                let length = text
                    .to_lowercase()
                    .split("\r\n")
                    .find_map(|line| line.strip_prefix("content-length:").map(str::to_string))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if raw.len() >= end + 4 + length {
                    break text[end + 4..].to_string();
                }
            };
            let _ = socket.write_all(reply.as_bytes()).await;
            body
        });
        (port, task)
    }

    async fn generate_against(
        reply: &'static str,
        request: CompletionRequest,
    ) -> (Vec<Result<StreamEvent, ProviderError>>, Value) {
        let (port, server) = serve_once(reply).await;
        let provider = OpenAiProvider::with_settings(
            "k",
            format!("http://127.0.0.1:{port}/v1"),
            Default::default(),
            ProviderSettings::default(),
        );
        let stream = provider.generate(&request).await.unwrap();
        let events = stream.collect::<Vec<_>>().await;
        (
            events,
            serde_json::from_str(&server.await.unwrap()).unwrap(),
        )
    }

    #[tokio::test]
    async fn generate_sends_a_plain_request_and_reads_the_json_reply() {
        let reply =
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n\
            {\"choices\":[{\"message\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}";
        let request = CompletionRequest {
            model: "m".into(),
            messages: vec![Message::user_text("hi")],
            response_json_schema: Some(json!({ "type": "object" })),
            ..Default::default()
        };
        let (events, body) = generate_against(reply, request).await;
        assert!(body.get("stream").is_none());
        assert!(body.get("stream_options").is_none());
        assert_eq!(body["response_format"]["type"], "json_schema");
        assert_eq!(body["response_format"]["json_schema"]["name"], "response");
        assert_eq!(
            body["response_format"]["json_schema"]["schema"],
            json!({ "type": "object" })
        );
        assert!(matches!(&events[0], Ok(StreamEvent::TextDelta(t)) if t == "hello"));
        assert!(matches!(
            events.last(),
            Some(Ok(StreamEvent::MessageStop { .. }))
        ));
    }

    #[tokio::test]
    async fn generate_tolerates_endpoints_that_always_stream() {
        let reply =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
            data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n\
            data: [DONE]\n\n";
        let request = CompletionRequest {
            model: "m".into(),
            ..Default::default()
        };
        let (events, _) = generate_against(reply, request).await;
        assert!(matches!(&events[0], Ok(StreamEvent::TextDelta(t)) if t == "hi"));
    }

    #[tokio::test]
    async fn broken_network_settings_fail_before_sending() {
        let settings = ProviderSettings {
            network: crate::NetworkConfig {
                ca_cert_file: Some("/nonexistent/ca.pem".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let provider = OpenAiProvider::with_settings(
            "k",
            "http://127.0.0.1:9/v1",
            Default::default(),
            settings,
        );
        let request = CompletionRequest {
            model: "m".into(),
            ..Default::default()
        };
        let error = provider.stream(&request).await.err().unwrap();
        assert_eq!(error.code(), "invalid_request");
        assert!(error.to_string().contains("Failed to read CA certificates"));
    }

    #[test]
    fn mfjs_schemas_are_hoisted_for_function_tools() {
        let settings = ProviderSettings {
            requires_mfjs_tool_schema: true,
            ..Default::default()
        };
        let provider = OpenAiProvider::with_settings(
            "k",
            "https://api.openai.com/v1",
            Default::default(),
            settings,
        );
        let request = CompletionRequest {
            model: "kimi-k3".into(),
            tools: vec![ToolDefinition {
                name: "t".into(),
                description: "t".into(),
                input_schema: json!({
                    "properties": { "a": { "type": "string" }, "b": { "$ref": "#/properties/a" } },
                }),
            }],
            ..Default::default()
        };
        let body = provider.wire_body(&request, true).unwrap();
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["properties"]["b"]["$ref"],
            "#/$defs/ref_0"
        );
    }

    #[test]
    fn done_without_usage_chunk_still_stops() {
        let events = drive(vec![
            chunk(r#"{"choices":[{"delta":{"content":"x"},"finish_reason":"stop"}]}"#),
            "data: [DONE]\n\n".to_string(),
        ]);
        match events.last().unwrap() {
            StreamEvent::MessageStop { stop_reason, .. } => {
                assert_eq!(*stop_reason, StopReason::EndTurn);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn tool_result_pdf_is_a_file_part() {
        let part = image_part("data:application/pdf;base64,QQ==");
        assert_eq!(part["type"], "file");
        assert_eq!(
            part["file"]["file_data"],
            "data:application/pdf;base64,QQ=="
        );
        assert_eq!(
            image_part("data:image/png;base64,QQ==")["type"],
            "image_url"
        );
    }
}
