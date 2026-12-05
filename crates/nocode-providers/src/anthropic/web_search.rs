//! Anthropic 原生网页搜索。对应原 `handlers/websearch.ts` 的请求与
//! `adapters/src/model/tool-transform.ts` 的编码。
//!
//! 必须走流式：BigModel 的 Anthropic 兼容端点在非流式 JSON 里把内部结果写成 assistant 侧的
//! 裸 tool_result，解析不了。它也会拒绝强制指定 `web_search` 的 tool_choice，这里靠单工具
//! 请求和提示词触发搜索。

use futures::{Stream, StreamExt};
use serde_json::{json, Value};

use super::AnthropicProvider;
use crate::client::{NativeWebSearch, NativeWebSearchResult, NativeWebSearchSource};
use crate::error::ProviderError;
use crate::sse::{SseEvent, SseStream};
use crate::types::CompletionRequest;

const WEB_SEARCH_TOOL_TYPE: &str = "web_search_20260209";
const WEB_SEARCH_TOOL_NAME: &str = "web_search";
/// 这个版本的搜索工具要开的 beta；原版由 AI SDK 自动补上。
const WEB_SEARCH_BETA: &str = "code-execution-web-tools-2026-02-09";

fn tool_definition(search: &NativeWebSearch) -> Value {
    let mut tool = json!({
        "type": WEB_SEARCH_TOOL_TYPE,
        "name": WEB_SEARCH_TOOL_NAME,
        "max_uses": search.max_uses,
    });
    if !search.allowed_domains.is_empty() {
        tool["allowed_domains"] = json!(search.allowed_domains);
    }
    if !search.blocked_domains.is_empty() {
        tool["blocked_domains"] = json!(search.blocked_domains);
    }
    tool
}

fn result_source(item: &Value) -> Option<NativeWebSearchSource> {
    let url = item["url"].as_str().filter(|url| !url.is_empty())?;
    let title = item["title"].as_str().filter(|title| !title.is_empty());
    Some(NativeWebSearchSource {
        url: url.to_string(),
        title: title.map(str::to_string),
    })
}

/// 消费流：正文来自 text 块，来源来自 `web_search_tool_result` 与引用增量。
async fn collect<S>(mut events: S) -> Result<NativeWebSearchResult, ProviderError>
where
    S: Stream<Item = Result<SseEvent, ProviderError>> + Unpin,
{
    let mut result = NativeWebSearchResult::default();
    while let Some(event) = events.next().await {
        let event = event?;
        let name = event.event.unwrap_or_default();
        let parsed: Value = serde_json::from_str(&event.data)
            .map_err(|error| ProviderError::Stream(format!("bad anthropic event json: {error}")))?;
        match name.as_str() {
            "content_block_start" => {
                let block = &parsed["content_block"];
                match block["type"].as_str() {
                    Some("text") => result
                        .text
                        .push_str(block["text"].as_str().unwrap_or_default()),
                    Some("web_search_tool_result") => {
                        let items = block["content"]
                            .as_array()
                            .map(Vec::as_slice)
                            .unwrap_or_default();
                        result
                            .sources
                            .extend(items.iter().filter_map(result_source));
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let delta = &parsed["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => result
                        .text
                        .push_str(delta["text"].as_str().unwrap_or_default()),
                    Some("citations_delta") => {
                        result.sources.extend(result_source(&delta["citation"]))
                    }
                    _ => {}
                }
            }
            "error" => {
                let error = &parsed["error"];
                return Err(ProviderError::Provider {
                    code: error["type"].as_str().map(str::to_string),
                    message: error["message"].as_str().unwrap_or("unknown").to_string(),
                });
            }
            _ => {}
        }
    }
    Ok(result)
}

impl AnthropicProvider {
    pub async fn native_web_search(
        &self,
        req: &CompletionRequest,
        search: &NativeWebSearch,
    ) -> Result<NativeWebSearchResult, ProviderError> {
        let mut body = Self::build_request_body(req);
        body["tools"] = json!([tool_definition(search)]);
        req.apply_options(&mut body)?;
        let resp = self.send(req, &body, Some(WEB_SEARCH_BETA)).await?;
        collect(SseStream::new(resp.bytes_stream())).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn frame(event: &str, data: Value) -> String {
        format!("event: {event}\ndata: {data}\n\n")
    }

    fn run(frames: Vec<String>) -> Result<NativeWebSearchResult, ProviderError> {
        let sse = SseStream::new(futures::stream::iter(
            frames.into_iter().map(|f| Ok(Bytes::from(f))),
        ));
        futures::executor::block_on(collect(sse))
    }

    #[test]
    fn the_tool_uses_the_provider_encoding() {
        let tool = tool_definition(&NativeWebSearch {
            allowed_domains: vec!["example.com".into()],
            blocked_domains: vec![],
            max_uses: 3,
        });
        assert_eq!(
            tool,
            json!({
                "type": "web_search_20260209",
                "name": "web_search",
                "max_uses": 3,
                "allowed_domains": ["example.com"],
            })
        );
    }

    #[test]
    fn text_and_sources_are_collected_from_the_stream() {
        let out = run(vec![
            frame("message_start", json!({"type": "message_start", "message": {"usage": {}}})),
            frame(
                "content_block_start",
                json!({"index": 0, "content_block": {"type": "server_tool_use", "id": "s", "name": "web_search", "input": {}}}),
            ),
            frame(
                "content_block_delta",
                json!({"index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"query\":\"x\"}"}}),
            ),
            frame(
                "content_block_start",
                json!({"index": 1, "content_block": {
                    "type": "web_search_tool_result",
                    "tool_use_id": "s",
                    "content": [
                        {"type": "web_search_result", "url": "https://a.test", "title": "A"},
                        {"type": "web_search_result", "url": "https://b.test", "title": ""},
                        {"type": "web_search_result", "title": "no url"},
                    ],
                }}),
            ),
            frame("content_block_start", json!({"index": 2, "content_block": {"type": "text", "text": ""}})),
            frame("content_block_delta", json!({"index": 2, "delta": {"type": "text_delta", "text": "hello "}})),
            frame(
                "content_block_delta",
                json!({"index": 2, "delta": {"type": "citations_delta", "citation": {"url": "https://c.test", "title": "C"}}}),
            ),
            frame("content_block_delta", json!({"index": 2, "delta": {"type": "text_delta", "text": "world"}})),
            frame("message_stop", json!({"type": "message_stop"})),
        ])
        .unwrap();
        assert_eq!(out.text, "hello world");
        assert_eq!(
            out.sources,
            vec![
                NativeWebSearchSource {
                    url: "https://a.test".into(),
                    title: Some("A".into())
                },
                NativeWebSearchSource {
                    url: "https://b.test".into(),
                    title: None
                },
                NativeWebSearchSource {
                    url: "https://c.test".into(),
                    title: Some("C".into())
                },
            ]
        );
    }

    #[test]
    fn a_failed_search_block_is_not_a_source_list() {
        let out = run(vec![frame(
            "content_block_start",
            json!({"index": 0, "content_block": {
                "type": "web_search_tool_result",
                "content": {"type": "web_search_tool_result_error", "error_code": "max_uses_exceeded"},
            }}),
        )])
        .unwrap();
        assert!(out.sources.is_empty());
    }

    #[test]
    fn stream_errors_surface() {
        let error = run(vec![frame(
            "error",
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
        )])
        .unwrap_err();
        assert!(matches!(error, ProviderError::Provider { message, .. } if message == "busy"));
    }

    #[test]
    fn garbage_frames_are_reported() {
        let error = run(vec![
            "event: content_block_start\ndata: {oops\n\n".to_string()
        ])
        .unwrap_err();
        assert!(matches!(error, ProviderError::Stream(_)));
    }
}
