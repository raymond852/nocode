//! OpenAI Responses API：`POST {base}/responses`，Bearer 鉴权，SSE。
//!
//! 原版通过 AI SDK 的 `provider.responses` 使用（openai、xai、opencode-*-responses
//! 模板）。历史全部随请求发送：不用 `previous_response_id`，所以推理内容不回放。

use std::collections::{HashMap, VecDeque};
use std::pin::Pin;

use futures::{Stream, StreamExt};
use serde_json::{json, Value};

use crate::client::ProviderSettings;
use crate::error::ProviderError;
use crate::network::ProviderHttp;
use crate::sse::{SseEvent, SseStream};
use crate::types::{
    map_stop_reason, tool_result_text, CompletionRequest, ContentBlock, ImageData, Message, Role,
    StopReason, StreamEvent, ToolDefinition, Usage,
};

#[derive(Clone)]
pub struct ResponsesProvider {
    http: ProviderHttp,
    base_url: String,
    api_key: String,
    settings: ProviderSettings,
}

impl ResponsesProvider {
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
        let mut input = Vec::new();
        if let Some(system) = req.system_text() {
            input.push(json!({ "role": "system", "content": system }));
        }
        serialize_input(&req.messages, &mut input);
        let mut body = json!({
            "model": req.model,
            "stream": true,
            "input": input,
        });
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
            }
        }
        req.apply_options(&mut body)?;
        if self.settings.requires_mfjs_tool_schema {
            crate::tool_schema::hoist_wire_schemas(&mut body, &req.tools, "/parameters")?;
        }
        if let Some(schema) = &req.response_json_schema {
            body["text"]["format"] = json!({
                "type": "json_schema",
                "name": "response",
                "strict": true,
                "schema": schema,
            });
        }
        Ok(body)
    }

    pub async fn stream(
        &self,
        req: &CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>, ProviderError>
    {
        let body = self.wire_body(req, true)?;
        let resp = self.send(req, &body).await?;
        Ok(Box::pin(map_stream(SseStream::new(resp.bytes_stream()))))
    }

    /// 非流式补全：整段回复按流事件交付。
    pub async fn generate(
        &self,
        req: &CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>, ProviderError>
    {
        let body = self.wire_body(req, false)?;
        let resp = self.send(req, &body).await?;
        Ok(Box::pin(map_stream(
            crate::sse::response_frames(resp).await?,
        )))
    }

    async fn send(
        &self,
        req: &CompletionRequest,
        body: &Value,
    ) -> Result<reqwest::Response, ProviderError> {
        let http = self.http.client()?;
        let url = format!("{}/responses", self.base_url);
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
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema,
                })
            })
            .collect(),
    )
}

fn input_image(image: &ImageData) -> Value {
    // Read 的 PDF 也走工具图片字段
    if image.media_type == "application/pdf" {
        return json!({
            "type": "input_file",
            "filename": "document.pdf",
            "file_data": image.data_url(),
        });
    }
    json!({ "type": "input_image", "image_url": image.data_url() })
}

fn input_file(media_type: &str, data: &str, name: Option<&str>) -> Value {
    json!({
        "type": "input_file",
        "filename": name.unwrap_or("data"),
        "file_data": format!("data:{media_type};base64,{data}"),
    })
}

fn serialize_input(messages: &[Message], out: &mut Vec<Value>) {
    for message in messages {
        match message.role {
            Role::System => out.push(json!({ "role": "system", "content": message.text() })),
            Role::User => serialize_user(message, out),
            Role::Assistant => serialize_assistant(message, out),
        }
    }
}

fn serialize_user(message: &Message, out: &mut Vec<Value>) {
    let mut parts = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } => {
                parts.push(json!({ "type": "input_text", "text": text }));
            }
            ContentBlock::Image {
                media_type, data, ..
            } => {
                parts.push(input_image(&ImageData {
                    media_type: media_type.clone(),
                    data: data.clone(),
                }));
            }
            ContentBlock::File {
                media_type,
                data,
                name,
            } => {
                parts.push(input_file(media_type, data, name.as_deref()));
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                images,
            } => {
                let output = if *is_error {
                    json!(format!("[error] {}", tool_result_text(content, images)))
                } else if images.is_empty() {
                    json!(content)
                } else {
                    // Responses 的 function_call_output 可以直接带结构化媒体
                    let mut output = vec![json!({ "type": "input_text", "text": content })];
                    output.extend(images.iter().map(|image| {
                        if image.is_video() {
                            input_file(&image.media_type, &image.data, None)
                        } else {
                            input_image(image)
                        }
                    }));
                    Value::Array(output)
                };
                out.push(json!({
                    "type": "function_call_output",
                    "call_id": tool_use_id,
                    "output": output,
                }));
            }
            ContentBlock::ToolUse { .. }
            | ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. } => {}
        }
    }
    if !parts.is_empty() {
        out.push(json!({ "role": "user", "content": parts }));
    }
}

fn serialize_assistant(message: &Message, out: &mut Vec<Value>) {
    for block in &message.content {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => {
                out.push(json!({
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": text }],
                }));
            }
            ContentBlock::ToolUse { id, name, input } => {
                out.push(json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": name,
                    "arguments": input.to_string(),
                }));
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct ResponsesState {
    /// output item id → call_id：参数增量只带 item id。
    calls: HashMap<String, String>,
    started: bool,
    saw_tool_call: bool,
    finished: bool,
}

impl ResponsesState {
    fn map_frame(&mut self, data: &str, out: &mut VecDeque<Result<StreamEvent, ProviderError>>) {
        if data.trim() == "[DONE]" {
            return;
        }
        let event: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(e) => {
                out.push_back(Err(ProviderError::Stream(format!(
                    "bad responses event json: {e}"
                ))));
                return;
            }
        };
        if !self.started {
            self.started = true;
            out.push_back(Ok(StreamEvent::MessageStart));
        }
        match event["type"].as_str().unwrap_or_default() {
            "response.output_text.delta" => {
                if let Some(text) = event["delta"].as_str().filter(|t| !t.is_empty()) {
                    out.push_back(Ok(StreamEvent::TextDelta(text.to_string())));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(text) = event["delta"].as_str().filter(|t| !t.is_empty()) {
                    out.push_back(Ok(StreamEvent::ThinkingDelta(text.to_string())));
                }
            }
            "response.output_item.added" => {
                let item = &event["item"];
                if item["type"].as_str() == Some("function_call") {
                    self.start_call(item, out);
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = event["item_id"].as_str().unwrap_or_default();
                let id = self
                    .calls
                    .get(item_id)
                    .cloned()
                    .unwrap_or_else(|| item_id.to_string());
                if let Some(json) = event["delta"].as_str().filter(|d| !d.is_empty()) {
                    out.push_back(Ok(StreamEvent::ToolInputDelta {
                        id,
                        json: json.to_string(),
                    }));
                }
            }
            // 有的网关不发增量，只在 done 里给完整调用
            "response.output_item.done" => {
                let item = &event["item"];
                let item_id = item["id"].as_str().unwrap_or_default();
                if item["type"].as_str() == Some("function_call")
                    && !self.calls.contains_key(item_id)
                {
                    let id = self.start_call(item, out);
                    if let Some(json) = item["arguments"].as_str().filter(|a| !a.is_empty()) {
                        out.push_back(Ok(StreamEvent::ToolInputDelta {
                            id,
                            json: json.to_string(),
                        }));
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                self.finished = true;
                let response = &event["response"];
                out.push_back(Ok(StreamEvent::MessageStop {
                    stop_reason: self.stop_reason(response),
                    usage: parse_usage(&response["usage"]),
                }));
            }
            "response.failed" => {
                self.finished = true;
                let error = &event["response"]["error"];
                out.push_back(Err(ProviderError::Provider {
                    code: error["code"].as_str().map(str::to_string),
                    message: error["message"]
                        .as_str()
                        .unwrap_or("response failed")
                        .to_string(),
                }));
            }
            "error" => {
                self.finished = true;
                out.push_back(Err(ProviderError::Provider {
                    code: event["code"].as_str().map(str::to_string),
                    message: event["message"].as_str().unwrap_or("unknown").to_string(),
                }));
            }
            // 非流式响应（或不理会 stream 的网关）是完整的 response 对象
            _ if event["object"] == "response" => self.map_response(&event, out),
            // HTTP 200 的业务错误没有事件类型
            _ => {
                if let Some(error) = crate::business::stream_failure(&event, None) {
                    self.finished = true;
                    out.push_back(Err(error));
                }
            }
        }
    }

    fn map_response(
        &mut self,
        response: &Value,
        out: &mut VecDeque<Result<StreamEvent, ProviderError>>,
    ) {
        self.finished = true;
        if response["status"] == "failed" || response["error"].is_object() {
            let error = &response["error"];
            out.push_back(Err(ProviderError::Provider {
                code: error["code"].as_str().map(str::to_string),
                message: error["message"]
                    .as_str()
                    .unwrap_or("response failed")
                    .to_string(),
            }));
            return;
        }
        for item in response["output"].as_array().map_or(&[][..], Vec::as_slice) {
            match item["type"].as_str() {
                Some("message") => {
                    for part in item["content"].as_array().map_or(&[][..], Vec::as_slice) {
                        if let Some(text) = part["text"].as_str().filter(|t| !t.is_empty()) {
                            out.push_back(Ok(StreamEvent::TextDelta(text.to_string())));
                        }
                    }
                }
                Some("reasoning") => {
                    for part in item["summary"].as_array().map_or(&[][..], Vec::as_slice) {
                        if let Some(text) = part["text"].as_str().filter(|t| !t.is_empty()) {
                            out.push_back(Ok(StreamEvent::ThinkingDelta(text.to_string())));
                        }
                    }
                }
                Some("function_call") => {
                    let id = self.start_call(item, out);
                    if let Some(json) = item["arguments"].as_str().filter(|a| !a.is_empty()) {
                        let json = json.to_string();
                        out.push_back(Ok(StreamEvent::ToolInputDelta { id, json }));
                    }
                }
                _ => {}
            }
        }
        out.push_back(Ok(StreamEvent::MessageStop {
            stop_reason: self.stop_reason(response),
            usage: parse_usage(&response["usage"]),
        }));
    }

    fn start_call(
        &mut self,
        item: &Value,
        out: &mut VecDeque<Result<StreamEvent, ProviderError>>,
    ) -> String {
        let item_id = item["id"].as_str().unwrap_or_default().to_string();
        let call_id = item["call_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .unwrap_or(&item_id)
            .to_string();
        self.calls.insert(item_id, call_id.clone());
        self.saw_tool_call = true;
        out.push_back(Ok(StreamEvent::ToolUseStart {
            id: call_id.clone(),
            name: item["name"].as_str().unwrap_or_default().to_string(),
        }));
        call_id
    }

    fn stop_reason(&self, response: &Value) -> StopReason {
        if self.saw_tool_call {
            return StopReason::ToolUse;
        }
        map_stop_reason(response["incomplete_details"]["reason"].as_str())
    }
}

/// `input_tokens` 含缓存命中；统一成 Anthropic 口径（不含缓存）。
fn parse_usage(usage: &Value) -> Usage {
    let input = usage["input_tokens"].as_u64().unwrap_or(0);
    let cached = usage["input_tokens_details"]["cached_tokens"].as_u64();
    Usage {
        input_tokens: input.saturating_sub(cached.unwrap_or(0)),
        output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
        cache_read_input_tokens: cached,
        cache_creation_input_tokens: None,
        reasoning_tokens: usage["output_tokens_details"]["reasoning_tokens"].as_u64(),
    }
}

fn map_stream<S>(inner: S) -> impl Stream<Item = Result<StreamEvent, ProviderError>> + Send
where
    S: Stream<Item = Result<SseEvent, ProviderError>> + Unpin + Send,
{
    let seed = (inner, ResponsesState::default(), VecDeque::new());
    futures::stream::unfold(seed, |(mut inner, mut state, mut pending)| async move {
        loop {
            if let Some(event) = pending.pop_front() {
                return Some((event, (inner, state, pending)));
            }
            if state.finished {
                return None;
            }
            match inner.next().await {
                Some(Ok(frame)) => state.map_frame(&frame.data, &mut pending),
                Some(Err(e)) => {
                    state.finished = true;
                    pending.push_back(Err(e));
                }
                None => {
                    state.finished = true;
                    pending.push_back(Err(ProviderError::Stream(
                        "unexpected eof: response stream ended before completion".to_string(),
                    )));
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(frames: &[&str]) -> Vec<Result<StreamEvent, ProviderError>> {
        let mut state = ResponsesState::default();
        let mut out = VecDeque::new();
        for frame in frames {
            state.map_frame(frame, &mut out);
        }
        out.into_iter().collect()
    }

    #[test]
    fn body_uses_input_items_and_function_tools() {
        let mut req = CompletionRequest::new("gpt-5");
        req.system = Some("sys".into());
        req.tools = vec![ToolDefinition {
            name: "Read".into(),
            description: "read".into(),
            input_schema: json!({"type":"object"}),
        }];
        req.messages = vec![
            Message::user_text("hi"),
            Message {
                meta: Default::default(),
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text { text: "ok".into() },
                    ContentBlock::Thinking {
                        thinking: "hmm".into(),
                        signature: None,
                    },
                    ContentBlock::ToolUse {
                        id: "c1".into(),
                        name: "Read".into(),
                        input: json!({"path":"a"}),
                    },
                ],
            },
            Message {
                meta: Default::default(),
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "c1".into(),
                    content: "boom".into(),
                    is_error: true,
                    images: vec![ImageData {
                        media_type: "image/png".into(),
                        data: "QQ==".into(),
                    }],
                }],
            },
        ];
        let body = ResponsesProvider::build_request_body(&req);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0], json!({"role":"system","content":"sys"}));
        assert_eq!(input[1]["content"][0]["type"], "input_text");
        assert_eq!(input[2]["content"][0]["type"], "output_text");
        assert_eq!(input[3]["type"], "function_call");
        assert_eq!(input[3]["arguments"], r#"{"path":"a"}"#);
        // 错误结果不带媒体，图片留下占位
        assert_eq!(input[4]["output"], "[error] boom\n\n[Attached image/png]");
        assert_eq!(input.len(), 5, "reasoning is not replayed");
        assert_eq!(body["tools"][0]["parameters"]["type"], "object");
        assert!(body.get("max_output_tokens").is_none());
    }

    #[test]
    fn tool_media_stays_inside_the_function_call_output() {
        let messages = vec![Message::new(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "c1".into(),
                content: "shot".into(),
                is_error: false,
                images: vec![ImageData {
                    media_type: "image/png".into(),
                    data: "QQ==".into(),
                }],
            }],
        )];
        let mut out = Vec::new();
        serialize_input(&messages, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0]["output"][0],
            json!({ "type": "input_text", "text": "shot" })
        );
        assert_eq!(out[0]["output"][1]["type"], "input_image");
    }

    #[test]
    fn pdf_attachment_uses_input_file() {
        let messages = vec![Message::new(
            Role::User,
            vec![ContentBlock::File {
                media_type: "application/pdf".into(),
                data: "QQ==".into(),
                name: Some("a.pdf".into()),
            }],
        )];
        let mut out = Vec::new();
        serialize_input(&messages, &mut out);
        assert_eq!(
            out[0]["content"][0],
            json!({
                "type": "input_file",
                "filename": "a.pdf",
                "file_data": "data:application/pdf;base64,QQ==",
            })
        );
    }

    #[test]
    fn a_complete_response_object_replays_as_events() {
        let out = run(&[r#"{"object":"response","status":"completed","output":[
            {"type":"reasoning","summary":[{"type":"summary_text","text":"hm"}]},
            {"type":"message","content":[{"type":"output_text","text":"done"}]},
            {"type":"function_call","id":"fc","call_id":"c1","name":"Read","arguments":"{\"a\":1}"}
        ],"usage":{"input_tokens":9,"output_tokens":1}}"#]);
        let events: Vec<StreamEvent> = out.into_iter().map(Result::unwrap).collect();
        assert!(matches!(events[0], StreamEvent::MessageStart));
        assert!(matches!(&events[1], StreamEvent::ThinkingDelta(t) if t == "hm"));
        assert!(matches!(&events[2], StreamEvent::TextDelta(t) if t == "done"));
        assert!(matches!(&events[3], StreamEvent::ToolUseStart { id, .. } if id == "c1"));
        assert!(
            matches!(&events[4], StreamEvent::ToolInputDelta { json, .. } if json == "{\"a\":1}")
        );
        match &events[5] {
            StreamEvent::MessageStop { stop_reason, usage } => {
                assert_eq!(*stop_reason, StopReason::ToolUse);
                assert_eq!(usage.output_tokens, 1);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn a_failed_response_object_is_an_error() {
        let out = run(&[
            r#"{"object":"response","status":"failed","error":{"code":"1261","message":"long"}}"#,
        ]);
        let error = out.iter().find_map(|item| item.as_ref().err()).unwrap();
        assert_eq!(error.kind(), crate::FailureKind::ContextExceeded);
    }

    #[test]
    fn untyped_business_failures_are_errors() {
        let out = run(&[r#"{"success":false,"msg":"nope"}"#]);
        assert!(out.iter().any(|item| item.is_err()));
    }

    #[test]
    fn structured_output_sets_the_text_format() {
        let provider = ResponsesProvider::with_settings(
            "k",
            "http://x",
            Default::default(),
            ProviderSettings::default(),
        );
        let request = CompletionRequest {
            model: "gpt".into(),
            response_json_schema: Some(json!({ "type": "object" })),
            ..Default::default()
        };
        let body = provider.wire_body(&request, false).unwrap();
        assert!(body.get("stream").is_none());
        assert_eq!(body["text"]["format"]["type"], "json_schema");
        assert_eq!(body["text"]["format"]["name"], "response");
        assert_eq!(
            body["text"]["format"]["schema"],
            json!({ "type": "object" })
        );
    }

    #[test]
    fn streams_text_reasoning_and_usage() {
        let events = run(&[
            r#"{"type":"response.created","response":{}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","delta":"hm"}"#,
            r#"{"type":"response.output_text.delta","delta":"中"}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":100,"output_tokens":7,"input_tokens_details":{"cached_tokens":40}}}}"#,
        ]);
        assert!(matches!(events[0], Ok(StreamEvent::MessageStart)));
        assert!(matches!(&events[1], Ok(StreamEvent::ThinkingDelta(t)) if t == "hm"));
        assert!(matches!(&events[2], Ok(StreamEvent::TextDelta(t)) if t == "中"));
        match &events[3] {
            Ok(StreamEvent::MessageStop { stop_reason, usage }) => {
                assert_eq!(*stop_reason, StopReason::EndTurn);
                assert_eq!(usage.input_tokens, 60);
                assert_eq!(usage.cache_read_input_tokens, Some(40));
                assert_eq!(usage.output_tokens, 7);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn tool_call_deltas_use_call_id() {
        let events = run(&[
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"Read"}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"a\""}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":":1}"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"Read","arguments":"{\"a\":1}"}}"#,
            r#"{"type":"response.completed","response":{"usage":{}}}"#,
        ]);
        assert!(
            matches!(&events[1], Ok(StreamEvent::ToolUseStart{id,name}) if id=="call_1" && name=="Read")
        );
        assert!(matches!(&events[2], Ok(StreamEvent::ToolInputDelta{id,..}) if id=="call_1"));
        assert!(matches!(&events[3], Ok(StreamEvent::ToolInputDelta{json,..}) if json==":1}"));
        assert_eq!(events.len(), 5, "done must not duplicate a streamed call");
        assert!(matches!(
            &events[4],
            Ok(StreamEvent::MessageStop {
                stop_reason: StopReason::ToolUse,
                ..
            })
        ));
    }

    #[test]
    fn done_only_gateway_still_yields_call() {
        let events = run(&[
            r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"x","call_id":"c","name":"Bash","arguments":"{}"}}"#,
        ]);
        assert!(matches!(&events[1], Ok(StreamEvent::ToolUseStart{id,..}) if id=="c"));
        assert!(matches!(&events[2], Ok(StreamEvent::ToolInputDelta{json,..}) if json=="{}"));
    }

    #[test]
    fn incomplete_maps_to_max_tokens_and_failure_to_error() {
        let events = run(&[
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"},"usage":{}}}"#,
        ]);
        assert!(matches!(
            &events[1],
            Ok(StreamEvent::MessageStop {
                stop_reason: StopReason::MaxTokens,
                ..
            })
        ));
        let events = run(&[
            r#"{"type":"response.failed","response":{"error":{"code":"context_length_exceeded","message":"too long"}}}"#,
        ]);
        match &events[1] {
            Err(e) => assert_eq!(e.kind(), crate::error::FailureKind::ContextExceeded),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn stream_ending_without_completion_is_an_error() {
        let frames = vec![Ok(SseEvent {
            event: None,
            data: r#"{"type":"response.output_text.delta","delta":"x"}"#.to_string(),
        })];
        let events: Vec<_> = map_stream(futures::stream::iter(frames)).collect().await;
        let last = events.last().unwrap().as_ref().unwrap_err();
        assert_eq!(last.kind(), crate::error::FailureKind::Transient);
    }

    #[test]
    fn tool_result_pdf_is_an_input_file() {
        let image = ImageData {
            media_type: "application/pdf".into(),
            data: "QQ==".into(),
        };
        let part = input_image(&image);
        assert_eq!(part["type"], "input_file");
        assert_eq!(part["file_data"], "data:application/pdf;base64,QQ==");
    }
}
