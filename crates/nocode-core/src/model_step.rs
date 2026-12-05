//! 一次模型请求：消费流，把各种结局归一成 [`StepOutcome`]。
//!
//! 对应原 `core/src/runtime/methods/turn-model-step.ts` 的流处理部分与
//! `adapters/src/model/{stream-idle-timeout,tool-input-normalization}.ts`。
//! 模型步骤本身不碰会话：提交与重试都由 turn 循环决定。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use nocode_providers::{
    CompletionRequest, ContentBlock, Message, ModelClient, ProviderError, StopReason, StreamEvent,
    Usage,
};
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::event::AgentEvent;
use crate::usage_store::{ModelCallSummary, UsageMeter};

pub(crate) const STREAM_IDLE_TIMEOUT_MS: u64 = 600_000;
const STREAM_IDLE_RETRY_STEP_MS: u64 = 30_000;
const PROVIDER_TOOL_INTERRUPTED_RESULT: &str =
    "[Server-side tool execution was interrupted before its result arrived]";
const PROVIDER_TOOL_SUMMARY_CHARS: usize = 80;

/// 流恢复次数越多，给慢响应的耐心越大。`base == 0` 表示不设超时。
pub(crate) fn stream_idle_timeout(base_ms: u64, recovery_attempt: u32) -> Option<Duration> {
    (base_ms > 0).then(|| {
        Duration::from_millis(base_ms + u64::from(recovery_attempt) * STREAM_IDLE_RETRY_STEP_MS)
    })
}

/// 流结束后聚合出的工具调用。
#[derive(Debug, Clone)]
pub(crate) struct PendingCall {
    pub id: String,
    pub name: String,
    pub input: Value,
    /// 入参不是合法 JSON 对象时的说明（只记日志）；坏 JSON 时 `input` 是 `{}`，非对象值原样
    /// 留在 `input` 里，都由校验给模型回错。
    pub input_error: Option<String>,
}

/// 模型服务端自己执行的一轮工具（GLM 的 analyze_image / webReader 等）：
/// 服务端把多轮合并成一条回复返回，这里还原成先后的 assistant 与工具结果。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProviderToolRound {
    /// 这次调用之前的思考与文本。
    pub blocks: Vec<ContentBlock>,
    pub id: String,
    pub name: String,
    pub input: Value,
    pub output: String,
    pub is_error: bool,
    settled: bool,
}

impl ProviderToolRound {
    /// 一轮落成一条 assistant 加一条工具结果，与本地工具同形：
    /// 压缩分组和冷恢复都不需要区分，回放时服务端看到的也是逐轮的历史。
    pub fn into_messages(self) -> [Message; 2] {
        let Self {
            mut blocks,
            id,
            name,
            input,
            output,
            is_error,
            ..
        } = self;
        blocks.push(ContentBlock::ToolUse {
            id: id.clone(),
            name,
            input,
        });
        [
            Message::new(nocode_providers::Role::Assistant, blocks),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: id,
                content: output,
                is_error,
                images: Vec::new(),
            }]),
        ]
    }
}

/// 一次模型回复；被打断或失败时可能不完整。
#[derive(Debug, Default)]
pub(crate) struct ModelReply {
    /// 服务端已经执行完的工具轮，排在 `blocks` 之前。
    pub provider_rounds: Vec<ProviderToolRound>,
    /// 按到达顺序的思考 / 文本 / 工具调用块。
    pub blocks: Vec<ContentBlock>,
    pub calls: Vec<PendingCall>,
    pub stop: Option<StopReason>,
    pub usage: Option<Usage>,
}

impl ModelReply {
    pub fn text(&self) -> String {
        self.blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// 没有文本、没有工具调用、也没有用量：请求等于没发生过。
    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
            && self.provider_rounds.is_empty()
            && self.usage.is_none_or(|usage| usage == Usage::default())
            && self.text().trim().is_empty()
    }

    /// 写进 assistant 消息、供上下文估算当基准的用量。服务端多轮工具的用量是各轮之和，
    /// 不代表当前上下文大小；展示用的用量不受影响。
    pub fn context_anchor(&self) -> Option<Usage> {
        if self.provider_rounds.is_empty() {
            self.usage
        } else {
            None
        }
    }

    /// 打断时能保留的部分：工具调用没有结果，没收到签名的思考块回放时会被拒绝。
    pub fn into_committable(self) -> (Vec<ProviderToolRound>, Vec<ContentBlock>) {
        let mut rounds = self.provider_rounds;
        for round in &mut rounds {
            round.blocks.retain(|b| {
                !matches!(
                    b,
                    ContentBlock::Thinking {
                        signature: None,
                        ..
                    }
                )
            });
        }
        let blocks = self
            .blocks
            .into_iter()
            .filter(|b| {
                !matches!(
                    b,
                    ContentBlock::ToolUse { .. }
                        | ContentBlock::Thinking {
                            signature: None,
                            ..
                        }
                )
            })
            .collect();
        (rounds, blocks)
    }
}

#[derive(Debug)]
pub(crate) enum StepOutcome {
    Completed(ModelReply),
    Interrupted(ModelReply),
    /// `mid_stream` 为 false 表示连接阶段失败，provider 已按退避重试过。
    Failed {
        error: ProviderError,
        mid_stream: bool,
    },
}

#[derive(Default)]
struct ReplyBuilder {
    rounds: Vec<ProviderToolRound>,
    blocks: Vec<ContentBlock>,
    /// call_id → 部分 JSON，同一 id 只保留一次（去重）。
    inputs: HashMap<String, String>,
    stop: Option<StopReason>,
    usage: Option<Usage>,
}

impl ReplyBuilder {
    fn apply(&mut self, event: StreamEvent) {
        match event {
            StreamEvent::MessageStart => {}
            StreamEvent::TextDelta(delta) => match self.blocks.last_mut() {
                Some(ContentBlock::Text { text }) => text.push_str(&delta),
                _ => self.blocks.push(ContentBlock::Text { text: delta }),
            },
            StreamEvent::ThinkingDelta(delta) => match self.blocks.last_mut() {
                Some(ContentBlock::Thinking {
                    thinking,
                    signature,
                }) if signature.is_none() || thinking.is_empty() => thinking.push_str(&delta),
                _ => self.blocks.push(ContentBlock::Thinking {
                    thinking: delta,
                    signature: None,
                }),
            },
            StreamEvent::ThinkingSignature(value) => {
                match self.blocks.last_mut() {
                    Some(ContentBlock::Thinking { signature, .. }) => *signature = Some(value),
                    // 签名先于正文到达（content_block_start 携带）
                    _ => self.blocks.push(ContentBlock::Thinking {
                        thinking: String::new(),
                        signature: Some(value),
                    }),
                }
            }
            StreamEvent::RedactedThinking(data) => {
                self.blocks.push(ContentBlock::RedactedThinking { data })
            }
            StreamEvent::ToolUseStart { id, name } => {
                if !self.inputs.contains_key(&id) {
                    self.inputs.insert(id.clone(), String::new());
                    self.blocks.push(ContentBlock::ToolUse {
                        id,
                        name,
                        input: Value::Object(Map::new()),
                    });
                }
            }
            StreamEvent::ToolInputDelta { id, json } => {
                if let Some(partial) = self.inputs.get_mut(&id) {
                    partial.push_str(&json);
                }
            }
            StreamEvent::ProviderToolCall { id, name, input } => {
                if self.round_is_new(&id) {
                    // 客户端工具留在最后一轮：它们要等流结束后在本地执行
                    let (client, prior) = std::mem::take(&mut self.blocks)
                        .into_iter()
                        .partition(|b| matches!(b, ContentBlock::ToolUse { .. }));
                    self.blocks = client;
                    self.rounds.push(ProviderToolRound {
                        blocks: prior,
                        id,
                        name,
                        input,
                        output: String::new(),
                        is_error: false,
                        settled: false,
                    });
                }
            }
            StreamEvent::ProviderToolResult {
                id,
                output,
                is_error,
            } => {
                if let Some(round) = self.rounds.iter_mut().find(|r| r.id == id && !r.settled) {
                    round.output = output;
                    round.is_error = is_error;
                    round.settled = true;
                }
            }
            StreamEvent::MessageStop { stop_reason, usage } => {
                self.stop = Some(stop_reason);
                self.usage = Some(usage);
            }
        }
    }

    fn round_is_new(&self, id: &str) -> bool {
        !self.rounds.iter().any(|round| round.id == id)
    }

    fn round_is_open(&self, id: &str) -> bool {
        self.rounds
            .iter()
            .any(|round| round.id == id && !round.settled)
    }

    /// 流结束时还没等到结果的服务端调用不会再有结果了，一律按错误收口，
    /// 否则历史里会留下悬空的 tool_use。返回被收口的调用 id。
    fn settle_rounds(&mut self) -> Vec<String> {
        let mut settled = Vec::new();
        for round in self.rounds.iter_mut().filter(|round| !round.settled) {
            round.output = PROVIDER_TOOL_INTERRUPTED_RESULT.to_string();
            round.is_error = true;
            round.settled = true;
            settled.push(round.id.clone());
        }
        settled
    }

    fn finish(self) -> ModelReply {
        let Self {
            rounds,
            mut blocks,
            inputs,
            stop,
            usage,
        } = self;
        let mut calls = Vec::new();
        for block in &mut blocks {
            if let ContentBlock::ToolUse { id, name, input } = block {
                let (value, input_error) =
                    normalize_tool_input(inputs.get(id).map_or("", String::as_str));
                // 历史里的 tool_use 必须是对象，否则下一次请求会被 API 拒绝
                *input = if value.is_object() {
                    value.clone()
                } else {
                    Value::Object(Map::new())
                };
                calls.push(PendingCall {
                    id: id.clone(),
                    name: name.clone(),
                    input: value,
                    input_error,
                });
            }
        }
        ModelReply {
            provider_rounds: rounds,
            blocks,
            calls,
            stop,
            usage,
        }
    }
}

/// 模型给的入参文本 → 调用的入参。空、null、坏 JSON 都归一成 `{}`；顶层是 JSON 字符串时
/// 再解析一次（原版 `normalizeTopLevelJsonString`）。别的非对象值原样留下，由入参校验报回给模型。
pub(crate) fn normalize_tool_input(raw: &str) -> (Value, Option<String>) {
    let text = raw.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return (Value::Object(Map::new()), None);
    }
    let value = match serde_json::from_str::<Value>(text) {
        Ok(Value::String(inner)) => serde_json::from_str(&inner).unwrap_or(Value::String(inner)),
        Ok(value) => value,
        Err(e) => {
            return (
                Value::Object(Map::new()),
                Some(format!("tool input is not valid JSON: {e}")),
            )
        }
    };
    match value {
        Value::Object(_) => (value, None),
        Value::Null => (Value::Object(Map::new()), None),
        other => {
            let note = format!("tool input must be a JSON object, got: {other}");
            (other, Some(note))
        }
    }
}

/// 这次请求走哪条线路。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Transport {
    Stream,
    Generate,
}

enum StreamEnd {
    Cancelled,
    Closed,
    Failed(ProviderError),
}

/// 发一次流式请求并消费到底。`emit_deltas` 为 false 时不把文本与思考转给界面
/// （压缩摘要不是给用户看的）。
pub(crate) async fn run(
    client: &Arc<dyn ModelClient>,
    req: CompletionRequest,
    cancel: &CancellationToken,
    tx: &mpsc::Sender<AgentEvent>,
    idle_timeout: Option<Duration>,
    emit_deltas: bool,
    meter: Option<UsageMeter>,
) -> StepOutcome {
    consume(
        client,
        req,
        cancel,
        tx,
        idle_timeout,
        emit_deltas,
        Transport::Stream,
        meter,
    )
    .await
}

/// 发一次非流式请求：用户看不到过程的调用（辅助模型、压缩回退）。
/// 整个响应一次到达，空闲时限退化成整次请求的时限。
pub(crate) async fn run_generate(
    client: &Arc<dyn ModelClient>,
    req: CompletionRequest,
    cancel: &CancellationToken,
    tx: &mpsc::Sender<AgentEvent>,
    idle_timeout: Option<Duration>,
    meter: Option<UsageMeter>,
) -> StepOutcome {
    consume(
        client,
        req,
        cancel,
        tx,
        idle_timeout,
        false,
        Transport::Generate,
        meter,
    )
    .await
}

async fn open_response(
    client: &Arc<dyn ModelClient>,
    req: &CompletionRequest,
    idle_timeout: Option<Duration>,
    transport: Transport,
) -> Result<nocode_providers::client::EventStream, ProviderError> {
    match (transport, idle_timeout) {
        (Transport::Stream, _) => client.stream(req).await,
        (Transport::Generate, None) => client.generate(req).await,
        (Transport::Generate, Some(limit)) => tokio::time::timeout(limit, client.generate(req))
            .await
            .unwrap_or(Err(ProviderError::StreamStalled(limit.as_millis() as u64))),
    }
}

fn is_model_output(event: &StreamEvent) -> bool {
    match event {
        StreamEvent::TextDelta(delta) | StreamEvent::ThinkingDelta(delta) => !delta.is_empty(),
        StreamEvent::ToolUseStart { .. } | StreamEvent::ProviderToolCall { .. } => true,
        _ => false,
    }
}

fn provider_tool_summary(input: &Value) -> String {
    let text = input.to_string();
    match text.char_indices().nth(PROVIDER_TOOL_SUMMARY_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

async fn forward_event(tx: &mpsc::Sender<AgentEvent>, builder: &ReplyBuilder, event: &StreamEvent) {
    let forwarded = match event {
        StreamEvent::TextDelta(delta) if !delta.is_empty() => AgentEvent::TextDelta(delta.clone()),
        StreamEvent::ThinkingDelta(delta) if !delta.is_empty() => {
            AgentEvent::ThinkingDelta(delta.clone())
        }
        StreamEvent::ProviderToolCall { id, name, input } if builder.round_is_new(id) => {
            AgentEvent::ToolStarted {
                call_id: id.clone(),
                name: name.clone(),
                summary: provider_tool_summary(input),
            }
        }
        StreamEvent::ProviderToolResult {
            id,
            output,
            is_error,
        } if builder.round_is_open(id) => AgentEvent::ToolFinished {
            call_id: id.clone(),
            ok: !is_error,
            output: output.clone(),
            file_diff: None,
            images: Vec::new(),
        },
        _ => return,
    };
    let _ = tx.send(forwarded).await;
}

fn summarize_call(model: String, outcome: &StepOutcome) -> ModelCallSummary {
    let (status, reply, error) = match outcome {
        StepOutcome::Completed(reply) => ("completed", Some(reply), None),
        StepOutcome::Interrupted(reply) => ("cancelled", Some(reply), None),
        StepOutcome::Failed { error, .. } => ("error", None, Some(error)),
    };
    ModelCallSummary {
        status,
        model,
        finish_reason: reply.and_then(|r| r.stop).map(|stop| format!("{stop:?}")),
        tool_call_count: reply.map_or(0, |r| r.calls.len() as u64),
        usage: reply.and_then(|r| r.usage),
        context_exceeded: error
            .is_some_and(|e| e.kind() == nocode_providers::FailureKind::ContextExceeded),
        error_code: error.map(|e| e.code().to_string()),
        error_message: error.map(ProviderError::to_string),
    }
}

#[allow(clippy::too_many_arguments)]
async fn consume(
    client: &Arc<dyn ModelClient>,
    req: CompletionRequest,
    cancel: &CancellationToken,
    tx: &mpsc::Sender<AgentEvent>,
    idle_timeout: Option<Duration>,
    emit_deltas: bool,
    transport: Transport,
    mut meter: Option<UsageMeter>,
) -> StepOutcome {
    let model = req.model.clone();
    let outcome = drive(
        client,
        req,
        cancel,
        tx,
        idle_timeout,
        emit_deltas,
        transport,
        meter.as_mut(),
    )
    .await;
    if let Some(meter) = meter {
        meter.finish(summarize_call(model, &outcome));
    }
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn drive(
    client: &Arc<dyn ModelClient>,
    mut req: CompletionRequest,
    cancel: &CancellationToken,
    tx: &mpsc::Sender<AgentEvent>,
    idle_timeout: Option<Duration>,
    emit_deltas: bool,
    transport: Transport,
    mut meter: Option<&mut UsageMeter>,
) -> StepOutcome {
    let (retry_tx, mut retry_rx) = mpsc::unbounded_channel();
    req.retry_status = Some(retry_tx);

    let open = open_response(client, &req, idle_timeout, transport);
    tokio::pin!(open);
    let mut stream = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return StepOutcome::Interrupted(ModelReply::default()),
            Some(notice) = retry_rx.recv() => {
                let _ = tx
                    .send(AgentEvent::RetryScheduled {
                        attempt: notice.attempt,
                        max_retries: notice.max_attempts.saturating_sub(1),
                        delay_ms: notice.delay_ms,
                        reason: notice.reason,
                    })
                    .await;
            }
            result = &mut open => match result {
                Ok(stream) => break stream,
                Err(error) => {
                    return StepOutcome::Failed {
                        error,
                        mid_stream: false,
                    }
                }
            },
        }
    };

    let mut builder = ReplyBuilder::default();
    let end = loop {
        let next = async {
            match idle_timeout {
                Some(limit) => tokio::time::timeout(limit, stream.next())
                    .await
                    .map_err(|_| limit),
                None => Ok(stream.next().await),
            }
        };
        let item = tokio::select! {
            biased;
            _ = cancel.cancelled() => break StreamEnd::Cancelled,
            item = next => item,
        };
        let event = match item {
            Err(limit) => {
                break StreamEnd::Failed(ProviderError::StreamStalled(limit.as_millis() as u64))
            }
            Ok(None) => break StreamEnd::Closed,
            Ok(Some(Ok(event))) => event,
            Ok(Some(Err(error))) => break StreamEnd::Failed(error),
        };
        if let Some(meter) = meter.as_deref_mut().filter(|_| is_model_output(&event)) {
            meter.observe_output();
        }
        if emit_deltas {
            forward_event(tx, &builder, &event).await;
        }
        builder.apply(event);
    };

    for id in builder.settle_rounds() {
        if emit_deltas {
            let output = PROVIDER_TOOL_INTERRUPTED_RESULT.to_string();
            let _ = tx
                .send(AgentEvent::ToolFinished {
                    call_id: id,
                    ok: false,
                    output,
                    file_diff: None,
                    images: Vec::new(),
                })
                .await;
        }
    }
    match end {
        StreamEnd::Cancelled => StepOutcome::Interrupted(builder.finish()),
        // 流恢复时未提交的输出作废，服务端工具轮也一样：恢复后的请求会重新走一遍
        StreamEnd::Failed(error) => StepOutcome::Failed {
            error,
            mid_stream: true,
        },
        // 连接正常关闭却没有结束事件：只有文本时当作完整回复（部分 OpenAI 兼容端点如此），
        // 有工具调用则入参可能被截断，按流中断恢复，不能拿半截入参去执行。
        StreamEnd::Closed if builder.stop.is_none() && !builder.inputs.is_empty() => {
            StepOutcome::Failed {
                error: ProviderError::Stream(
                    "connection closed before the tool call completed".into(),
                ),
                mid_stream: true,
            }
        }
        StreamEnd::Closed => StepOutcome::Completed(builder.finish()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn replay(events: Vec<StreamEvent>) -> ModelReply {
        let mut builder = ReplyBuilder::default();
        for event in events {
            builder.apply(event);
        }
        builder.finish()
    }

    #[test]
    fn blocks_keep_arrival_order_and_signature() {
        let reply = replay(vec![
            StreamEvent::ThinkingDelta("hm".into()),
            StreamEvent::ThinkingDelta("m".into()),
            StreamEvent::ThinkingSignature("sig".into()),
            StreamEvent::TextDelta("he".into()),
            StreamEvent::TextDelta("llo".into()),
            StreamEvent::ToolUseStart {
                id: "t".into(),
                name: "Read".into(),
            },
            StreamEvent::ToolInputDelta {
                id: "t".into(),
                json: r#"{"a":"#.into(),
            },
            StreamEvent::ToolInputDelta {
                id: "t".into(),
                json: "1}".into(),
            },
        ]);
        assert_eq!(
            reply.blocks,
            vec![
                ContentBlock::Thinking {
                    thinking: "hmm".into(),
                    signature: Some("sig".into())
                },
                ContentBlock::Text {
                    text: "hello".into()
                },
                ContentBlock::ToolUse {
                    id: "t".into(),
                    name: "Read".into(),
                    input: json!({"a": 1})
                },
            ]
        );
        assert_eq!(reply.calls[0].input, json!({"a": 1}));
    }

    #[test]
    fn new_thinking_block_starts_after_a_signature() {
        let reply = replay(vec![
            StreamEvent::ThinkingDelta("a".into()),
            StreamEvent::ThinkingSignature("s".into()),
            StreamEvent::ThinkingDelta("b".into()),
        ]);
        assert_eq!(reply.blocks.len(), 2);
    }

    #[test]
    fn signature_before_text_is_kept() {
        let reply = replay(vec![
            StreamEvent::ThinkingSignature("s".into()),
            StreamEvent::ThinkingDelta("x".into()),
        ]);
        assert_eq!(
            reply.blocks,
            vec![ContentBlock::Thinking {
                thinking: "x".into(),
                signature: Some("s".into())
            }]
        );
    }

    #[test]
    fn duplicate_tool_ids_are_merged() {
        let reply = replay(vec![
            StreamEvent::ToolUseStart {
                id: "t".into(),
                name: "Read".into(),
            },
            StreamEvent::ToolUseStart {
                id: "t".into(),
                name: "Read".into(),
            },
        ]);
        assert_eq!(reply.calls.len(), 1);
    }

    #[test]
    fn malformed_input_becomes_empty_object_with_note() {
        assert_eq!(normalize_tool_input("").0, json!({}));
        assert!(normalize_tool_input("").1.is_none());
        assert_eq!(normalize_tool_input("null").0, json!({}));
        assert_eq!(normalize_tool_input("\u{feff}{\"a\":1}").0, json!({"a": 1}));
        let (value, note) = normalize_tool_input("{\"a\":");
        assert_eq!(value, json!({}));
        assert!(note.unwrap().contains("not valid JSON"));
        // 非对象值留给校验报类型错
        let (value, note) = normalize_tool_input("[1]");
        assert_eq!(value, json!([1]));
        assert!(note.is_some());
    }

    #[test]
    fn stringified_json_input_is_parsed_again() {
        // 原版 tool-input-normalization.test.ts「safe-parses stringified JSON」
        let (value, note) = normalize_tool_input(r#""{\"value\":\"from-string\"}""#);
        assert_eq!(value, json!({"value": "from-string"}));
        assert!(note.is_none());
        // 里面不是 JSON：字符串原样留给校验
        assert_eq!(normalize_tool_input(r#""plain""#).0, json!("plain"));
    }

    #[test]
    fn non_object_inputs_stay_out_of_the_history() {
        let reply = replay(vec![
            StreamEvent::ToolUseStart {
                id: "t".into(),
                name: "Read".into(),
            },
            StreamEvent::ToolInputDelta {
                id: "t".into(),
                json: "[1, 2]".into(),
            },
        ]);
        assert_eq!(reply.calls[0].input, json!([1, 2]));
        let history = reply.blocks.iter().find_map(|block| match block {
            ContentBlock::ToolUse { input, .. } => Some(input),
            _ => None,
        });
        assert_eq!(history, Some(&json!({})));
    }

    fn provider_call(id: &str) -> StreamEvent {
        StreamEvent::ProviderToolCall {
            id: id.into(),
            name: "analyze_image".into(),
            input: json!({ "url": "a.png" }),
        }
    }

    fn provider_result(id: &str, output: &str) -> StreamEvent {
        StreamEvent::ProviderToolResult {
            id: id.into(),
            output: output.into(),
            is_error: false,
        }
    }

    #[test]
    fn provider_tool_calls_split_the_reply_into_rounds() {
        let reply = replay(vec![
            StreamEvent::ThinkingDelta("look".into()),
            StreamEvent::ThinkingSignature("sig".into()),
            StreamEvent::TextDelta("first".into()),
            provider_call("srv1"),
            provider_result("srv1", "a cat"),
            StreamEvent::TextDelta("second".into()),
            StreamEvent::ToolUseStart {
                id: "local".into(),
                name: "Read".into(),
            },
            provider_call("srv2"),
            provider_result("srv2", "more"),
            StreamEvent::TextDelta("final".into()),
        ]);
        assert_eq!(reply.provider_rounds.len(), 2);
        assert_eq!(reply.provider_rounds[0].blocks.len(), 2);
        assert_eq!(reply.provider_rounds[0].output, "a cat");
        assert_eq!(
            reply.provider_rounds[1].blocks,
            vec![ContentBlock::Text {
                text: "second".into()
            }]
        );
        // 本地工具留到最后一轮，最终文本也只算最后一轮
        assert_eq!(reply.calls.len(), 1);
        assert_eq!(reply.text(), "final");
    }

    #[test]
    fn duplicate_provider_calls_are_ignored() {
        let reply = replay(vec![
            provider_call("srv"),
            provider_result("srv", "once"),
            StreamEvent::TextDelta("kept".into()),
            provider_call("srv"),
            provider_result("srv", "twice"),
        ]);
        assert_eq!(reply.provider_rounds.len(), 1);
        assert_eq!(reply.provider_rounds[0].output, "once");
        assert_eq!(reply.text(), "kept");
    }

    #[test]
    fn provider_rounds_replay_as_ordinary_tool_exchanges() {
        let reply = replay(vec![
            StreamEvent::TextDelta("first".into()),
            provider_call("srv"),
            provider_result("srv", "a cat"),
        ]);
        let [assistant, results] = reply.provider_rounds[0].clone().into_messages();
        assert_eq!(assistant.role, nocode_providers::Role::Assistant);
        assert!(matches!(&assistant.content[0], ContentBlock::Text { text } if text == "first"));
        assert!(matches!(&assistant.content[1], ContentBlock::ToolUse { id, .. } if id == "srv"));
        assert!(matches!(
            &results.content[0],
            ContentBlock::ToolResult { tool_use_id, content, is_error: false, .. }
                if tool_use_id == "srv" && content == "a cat"
        ));
    }

    #[test]
    fn provider_rounds_count_as_content_but_not_as_the_context_anchor() {
        let usage = Usage {
            input_tokens: 9,
            ..Usage::default()
        };
        let reply = replay(vec![
            provider_call("srv"),
            StreamEvent::MessageStop {
                stop_reason: StopReason::EndTurn,
                usage,
            },
        ]);
        assert!(!reply.is_empty());
        assert_eq!(reply.context_anchor(), None);
        assert_eq!(reply.usage, Some(usage));
        assert_eq!(
            replay(vec![stop_event(usage)]).context_anchor(),
            Some(usage)
        );
    }

    fn stop_event(usage: Usage) -> StreamEvent {
        StreamEvent::MessageStop {
            stop_reason: StopReason::EndTurn,
            usage,
        }
    }

    struct StubClient(
        Vec<Result<StreamEvent, ProviderError>>,
        std::sync::atomic::AtomicUsize,
    );

    impl StubClient {
        fn new(items: Vec<Result<StreamEvent, ProviderError>>) -> Arc<dyn ModelClient> {
            Arc::new(Self(items, Default::default()))
        }

        fn items(&self) -> nocode_providers::client::EventStream {
            let items: Vec<_> = self
                .0
                .iter()
                .map(|item| match item {
                    Ok(event) => Ok(event.clone()),
                    Err(error) => Err(ProviderError::Stream(error.to_string())),
                })
                .collect();
            Box::pin(futures::stream::iter(items))
        }
    }

    #[async_trait::async_trait]
    impl ModelClient for StubClient {
        async fn stream(
            &self,
            _: &CompletionRequest,
        ) -> Result<nocode_providers::client::EventStream, ProviderError> {
            Ok(self.items())
        }

        async fn generate(
            &self,
            _: &CompletionRequest,
        ) -> Result<nocode_providers::client::EventStream, ProviderError> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.items())
        }
    }

    async fn run_stub(
        client: Arc<dyn ModelClient>,
        cancel: CancellationToken,
    ) -> (StepOutcome, Vec<AgentEvent>) {
        let (tx, mut rx) = mpsc::channel(32);
        let outcome = run(
            &client,
            CompletionRequest::new("m"),
            &cancel,
            &tx,
            None,
            true,
            None,
        )
        .await;
        drop(tx);
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        (outcome, events)
    }

    fn finished_tools(events: &[AgentEvent]) -> Vec<(String, bool, String)> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolFinished {
                    call_id,
                    ok,
                    output,
                    ..
                } => Some((call_id.clone(), *ok, output.clone())),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn provider_tools_show_up_as_tool_cards() {
        let client = StubClient::new(vec![
            Ok(provider_call("srv")),
            Ok(provider_call("srv")),
            Ok(provider_result("srv", "a cat")),
            Ok(provider_result("srv", "a cat")),
            Ok(stop_event(Usage::default())),
        ]);
        let (outcome, events) = run_stub(client, CancellationToken::new()).await;
        assert!(matches!(outcome, StepOutcome::Completed(_)));
        let started = events
            .iter()
            .filter(|event| matches!(event, AgentEvent::ToolStarted { summary, .. } if summary.contains("a.png")))
            .count();
        assert_eq!(started, 1);
        assert_eq!(
            finished_tools(&events),
            vec![("srv".to_string(), true, "a cat".to_string())]
        );
    }

    #[tokio::test]
    async fn a_call_without_a_result_is_closed_when_the_stream_ends() {
        let client = StubClient::new(vec![
            Ok(provider_call("srv")),
            Ok(stop_event(Usage::default())),
        ]);
        let (outcome, events) = run_stub(client, CancellationToken::new()).await;
        let StepOutcome::Completed(reply) = outcome else {
            panic!("should complete")
        };
        assert!(reply.provider_rounds[0].is_error);
        assert_eq!(
            reply.provider_rounds[0].output,
            PROVIDER_TOOL_INTERRUPTED_RESULT
        );
        assert_eq!(finished_tools(&events)[0].1, false);
    }

    #[tokio::test]
    async fn a_failed_stream_closes_cards_and_drops_its_rounds() {
        let client = StubClient::new(vec![
            Ok(provider_call("srv")),
            Err(ProviderError::Stream("boom".into())),
        ]);
        let (outcome, events) = run_stub(client, CancellationToken::new()).await;
        assert!(matches!(
            outcome,
            StepOutcome::Failed {
                mid_stream: true,
                ..
            }
        ));
        assert_eq!(
            finished_tools(&events),
            vec![(
                "srv".to_string(),
                false,
                PROVIDER_TOOL_INTERRUPTED_RESULT.to_string()
            )]
        );
    }

    #[tokio::test]
    async fn interrupted_replies_keep_settled_rounds_without_unsigned_thinking() {
        let reply = ModelReply {
            provider_rounds: vec![ProviderToolRound {
                blocks: vec![
                    ContentBlock::Thinking {
                        thinking: "x".into(),
                        signature: None,
                    },
                    ContentBlock::Text {
                        text: "kept".into(),
                    },
                ],
                id: "srv".into(),
                name: "n".into(),
                input: json!({}),
                output: String::new(),
                is_error: true,
                settled: true,
            }],
            blocks: vec![ContentBlock::Text {
                text: "tail".into(),
            }],
            ..ModelReply::default()
        };
        let (rounds, blocks) = reply.into_committable();
        assert_eq!(
            rounds[0].blocks,
            vec![ContentBlock::Text {
                text: "kept".into()
            }]
        );
        assert_eq!(blocks.len(), 1);
    }

    #[tokio::test]
    async fn run_generate_uses_the_non_stream_transport() {
        let stub = Arc::new(StubClient(
            vec![
                Ok(StreamEvent::TextDelta("x".into())),
                Ok(stop_event(Usage::default())),
            ],
            Default::default(),
        ));
        let client: Arc<dyn ModelClient> = stub.clone();
        let (tx, mut rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let outcome = run_generate(
            &client,
            CompletionRequest::new("m"),
            &cancel,
            &tx,
            None,
            None,
        )
        .await;
        drop(tx);
        let StepOutcome::Completed(reply) = outcome else {
            panic!("should complete")
        };
        assert_eq!(reply.text(), "x");
        assert_eq!(stub.1.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(rx.recv().await.is_none(), "非流式调用不产生界面事件");
    }

    #[tokio::test]
    async fn the_meter_records_one_row_per_request() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::usage_store::UsageStore::new(
            dir.path().to_path_buf(),
        ));
        let usage = Usage {
            input_tokens: 4,
            output_tokens: 6,
            ..Usage::default()
        };
        let client = StubClient::new(vec![
            Ok(StreamEvent::TextDelta("x".into())),
            Ok(stop_event(usage)),
        ]);
        let (tx, _rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let meter = UsageMeter::start(store.clone(), "s", "main_turn");
        run(
            &client,
            CompletionRequest::new("m"),
            &cancel,
            &tx,
            None,
            false,
            Some(meter),
        )
        .await;

        let failing = StubClient::new(vec![Err(ProviderError::Stream("boom".into()))]);
        let meter = UsageMeter::start(store.clone(), "s", "compact");
        run(
            &failing,
            CompletionRequest::new("m"),
            &cancel,
            &tx,
            None,
            false,
            Some(meter),
        )
        .await;

        let (models, _, _) = store.recorded();
        assert_eq!(models.len(), 2);
        assert_eq!(models.iter().filter(|m| m.status == "error").count(), 1);
        assert_eq!(models.iter().map(|m| m.tokens.total).sum::<u64>(), 10);
    }

    struct StuckClient;

    #[async_trait::async_trait]
    impl ModelClient for StuckClient {
        async fn stream(
            &self,
            _: &CompletionRequest,
        ) -> Result<nocode_providers::client::EventStream, ProviderError> {
            futures::future::pending().await
        }
    }

    #[tokio::test]
    async fn the_idle_limit_bounds_a_whole_non_stream_request() {
        let client: Arc<dyn ModelClient> = Arc::new(StuckClient);
        let (tx, _rx) = mpsc::channel(8);
        let limit = Some(Duration::from_millis(20));
        let cancel = CancellationToken::new();
        let outcome = run_generate(
            &client,
            CompletionRequest::new("m"),
            &cancel,
            &tx,
            limit,
            None,
        )
        .await;
        assert!(matches!(
            outcome,
            StepOutcome::Failed {
                error: ProviderError::StreamStalled(20),
                mid_stream: false
            }
        ));
    }

    #[test]
    fn idle_timeout_grows_with_recovery_attempts() {
        assert_eq!(stream_idle_timeout(0, 3), None);
        assert_eq!(
            stream_idle_timeout(STREAM_IDLE_TIMEOUT_MS, 2),
            Some(Duration::from_millis(660_000))
        );
    }
}
