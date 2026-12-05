//! Provider 内置工具（GLM 的 analyze_image / webReader 等）的 Anthropic 线协议兼容。
//!
//! 对应原 `adapters/src/model/provider-builtin-tool-compat/compat.ts`。服务端执行内置工具后，
//! 把多轮结果合成一个 assistant message 下发：
//!
//! ```text
//! text(「**🌐 …」markdown) → server_tool_use(未知名) → text(「**Output:** …」markdown)
//!   → 裸 tool_result → 下一轮
//! ```
//!
//! 这里把调用和配对的结果改写成 provider 执行的块，去掉与结构化块重复的 markdown 渲染，
//! 没有配对上的裸 `tool_result` 原样放行，由上层丢弃。否则只剩 markdown 进入历史，
//! 模型会照着文字假装调用工具。

use std::collections::HashSet;

use serde_json::{json, Value};

/// 改写后的块类型：线上没有这两种块，只在流映射内部使用。
pub(crate) const PROVIDER_TOOL_USE: &str = "provider_tool_use";
pub(crate) const PROVIDER_TOOL_RESULT: &str = "provider_tool_result";

/// Anthropic 自己的服务端工具，不按内置工具处理。
const KNOWN_SERVER_TOOL_NAMES: [&str; 8] = [
    "web_fetch",
    "web_search",
    "code_execution",
    "text_editor_code_execution",
    "bash_code_execution",
    "tool_search_tool_regex",
    "tool_search_tool_bm25",
    "advisor",
];

// 服务端渲染副本的前缀：调用头以「**🌐」开头，结果以加粗标签开头。
const CALL_RENDERING_PREFIX: &str = "**🌐";
const RESULT_RENDERING_PREFIX: &str = "**";

fn is_builtin_server_tool_use(block: &Value) -> bool {
    block["type"] == "server_tool_use"
        && block["id"].is_string()
        && block["name"]
            .as_str()
            .is_some_and(|name| !KNOWN_SERVER_TOOL_NAMES.contains(&name))
}

fn provider_tool_use_block(block: &Value) -> Value {
    let input = if block["input"].is_null() {
        json!({})
    } else {
        block["input"].clone()
    };
    json!({ "type": PROVIDER_TOOL_USE, "id": block["id"], "name": block["name"], "input": input })
}

fn provider_tool_result_block(block: &Value) -> Value {
    json!({
        "type": PROVIDER_TOOL_RESULT,
        "tool_use_id": block["tool_use_id"],
        "is_error": block["is_error"] == Value::Bool(true),
        "output": provider_tool_output_text(&block["content"]),
    })
}

/// 结果内容统一成模型和界面都能读的文本。
fn provider_tool_output_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(
                |item| match (item["type"].as_str(), item["text"].as_str(), item.as_str()) {
                    (Some("text"), Some(text), _) => text.to_string(),
                    (_, _, Some(text)) => text.to_string(),
                    _ => item.to_string(),
                },
            )
            .collect(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldRole {
    /// 可能是调用头副本。
    Call,
    /// 紧跟服务端调用的第一个 text 块，可能是结果副本。
    Result,
}

impl HeldRole {
    fn prefix(self) -> &'static str {
        match self {
            Self::Call => CALL_RENDERING_PREFIX,
            Self::Result => RESULT_RENDERING_PREFIX,
        }
    }
}

#[derive(Debug)]
struct HeldText {
    index: u64,
    frames: Vec<Value>,
    text: String,
    role: HeldRole,
    /// 结果副本对应的服务端调用；只有紧跟其后的就是这次调用的配对结果时才确认是副本。
    result_for: Option<String>,
    /// 前缀已匹配且整块已收完，等下一个块开始时按结构确认去留。
    complete: bool,
}

/// 逐帧改写，按 message 维护状态。返回继续交给下游的帧（可能为空，也可能补发多帧）。
#[derive(Debug, Default)]
pub(crate) struct BuiltinToolRewriter {
    pending_result_ids: HashSet<String>,
    held: Option<HeldText>,
    /// 上一个开始的块是服务端调用时为其 id；只有紧跟其后的 text 才可能是结果副本。
    after_server_tool_use: Option<String>,
}

impl BuiltinToolRewriter {
    pub fn push(&mut self, frame: Value) -> Vec<Value> {
        let kind = frame["type"].as_str().unwrap_or_default().to_string();
        let index = frame["index"].as_u64();
        // ping 不影响块边界，不打断缓冲
        if kind == "ping" {
            return vec![frame];
        }
        if kind == "message_start" {
            let mut out = self.flush_held();
            self.pending_result_ids.clear();
            self.after_server_tool_use = None;
            out.push(frame);
            return out;
        }
        if index.is_some() && self.held.as_ref().map(|held| held.index) == index {
            return self.push_held(frame, &kind);
        }
        let (true, Some(index)) = (kind == "content_block_start", index) else {
            let mut out = self.flush_held();
            out.push(frame);
            return out;
        };

        let block = frame["content_block"].clone();
        let after_server_tool_use = self.after_server_tool_use.take();
        if is_builtin_server_tool_use(&block) {
            // 调用头副本只有紧跟其后的就是服务端调用时才确认是副本
            self.drop_confirmed_copy(HeldRole::Call, None);
            let mut out = self.flush_held();
            let id = block["id"].as_str().unwrap_or_default().to_string();
            self.pending_result_ids.insert(id.clone());
            self.after_server_tool_use = Some(id);
            out.push(with_block(frame, provider_tool_use_block(&block)));
            return out;
        }
        if let (Some("tool_result"), Some(id)) =
            (block["type"].as_str(), block["tool_use_id"].as_str())
        {
            let paired = self.pending_result_ids.remove(id);
            // 结果副本只有紧跟其后的就是配对的 tool_result 时才确认是副本，否则原样放行
            if paired {
                self.drop_confirmed_copy(HeldRole::Result, Some(id));
            }
            let mut out = self.flush_held();
            out.push(if paired {
                with_block(frame, provider_tool_result_block(&block))
            } else {
                frame
            });
            return out;
        }
        let mut out = self.flush_held();
        if block["type"] == "text" {
            self.held = Some(HeldText {
                index,
                frames: vec![frame],
                text: block["text"].as_str().unwrap_or_default().to_string(),
                role: if after_server_tool_use.is_some() {
                    HeldRole::Result
                } else {
                    HeldRole::Call
                },
                result_for: after_server_tool_use,
                complete: false,
            });
            out.extend(self.decide_held_prefix(false));
            return out;
        }
        out.push(frame);
        out
    }

    /// 流结束时补发仍在缓冲的帧。
    pub fn finish(&mut self) -> Vec<Value> {
        self.flush_held()
    }

    fn push_held(&mut self, frame: Value, kind: &str) -> Vec<Value> {
        let Some(held) = self.held.as_mut() else {
            return vec![frame];
        };
        if kind == "content_block_delta" && frame["delta"]["type"] == "text_delta" {
            held.text
                .push_str(frame["delta"]["text"].as_str().unwrap_or_default());
        }
        held.frames.push(frame);
        if kind == "content_block_stop" {
            let decided = self.decide_held_prefix(true);
            if let Some(held) = self.held.as_mut() {
                held.complete = true;
            }
            return decided;
        }
        self.decide_held_prefix(false)
    }

    /// 前缀不匹配就放行；匹配则继续缓冲，等下一个块开始时按结构确认。
    fn decide_held_prefix(&mut self, stopped: bool) -> Vec<Value> {
        let Some(held) = self.held.as_ref() else {
            return Vec::new();
        };
        let prefix = held.role.prefix();
        let text = held.text.trim_start();
        let decidable = stopped || text.encode_utf16().count() >= prefix.encode_utf16().count();
        if decidable && !text.starts_with(prefix) {
            return self.flush_held();
        }
        Vec::new()
    }

    /// 下一个块确认缓冲块就是服务端渲染副本时丢弃它；其余情况由 `flush_held` 原样放行。
    fn drop_confirmed_copy(&mut self, role: HeldRole, result_for: Option<&str>) {
        let Some(held) = self.held.as_ref() else {
            return;
        };
        if !held.complete || held.role != role {
            return;
        }
        if role == HeldRole::Result && held.result_for.as_deref() != result_for {
            return;
        }
        self.held = None;
    }

    fn flush_held(&mut self) -> Vec<Value> {
        self.held.take().map(|held| held.frames).unwrap_or_default()
    }
}

fn with_block(mut frame: Value, block: Value) -> Value {
    frame["content_block"] = block;
    frame
}

fn is_rendering_text(block: Option<&Value>, prefix: &str) -> bool {
    block.is_some_and(|block| {
        block["type"] == "text"
            && block["text"]
                .as_str()
                .is_some_and(|text| text.trim_start().starts_with(prefix))
    })
}

/// 非流式 JSON 的同样改写：没有配对的裸 `tool_result` 直接去掉。
pub(crate) fn rewrite_content(content: &[Value]) -> Vec<Value> {
    let mut output: Vec<Value> = Vec::with_capacity(content.len());
    let mut pending_result_ids = HashSet::new();
    let mut previous_server_tool_use: Option<&str> = None;
    for (position, block) in content.iter().enumerate() {
        let after_server_tool_use = previous_server_tool_use.take();
        if is_builtin_server_tool_use(block) {
            if is_rendering_text(output.last(), CALL_RENDERING_PREFIX) {
                output.pop();
            }
            let id = block["id"].as_str().unwrap_or_default();
            pending_result_ids.insert(id);
            output.push(provider_tool_use_block(block));
            previous_server_tool_use = Some(id);
            continue;
        }
        if block["type"] == "tool_result" {
            if block["tool_use_id"]
                .as_str()
                .is_some_and(|id| pending_result_ids.remove(id))
            {
                output.push(provider_tool_result_block(block));
            }
            continue;
        }
        // 结果副本必须夹在服务端调用和它的配对 tool_result 之间，不能只凭加粗前缀判断
        let next = content.get(position + 1);
        let before_paired_result = next.is_some_and(|next| {
            next["type"] == "tool_result" && next["tool_use_id"].as_str() == after_server_tool_use
        });
        if after_server_tool_use.is_some()
            && before_paired_result
            && is_rendering_text(Some(block), RESULT_RENDERING_PREFIX)
        {
            continue;
        }
        output.push(block.clone());
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(index: u64, block: Value) -> Value {
        json!({ "type": "content_block_start", "index": index, "content_block": block })
    }

    fn text_delta(index: u64, text: &str) -> Value {
        json!({
            "type": "content_block_delta",
            "index": index,
            "delta": { "type": "text_delta", "text": text },
        })
    }

    fn stop(index: u64) -> Value {
        json!({ "type": "content_block_stop", "index": index })
    }

    fn text_block() -> Value {
        json!({ "type": "text", "text": "" })
    }

    fn server_call() -> Value {
        json!({ "type": "server_tool_use", "id": "srv_1", "name": "analyze_image", "input": {"u": 1} })
    }

    fn bare_result(id: &str) -> Value {
        json!({ "type": "tool_result", "tool_use_id": id, "content": [{"type": "text", "text": "cat"}] })
    }

    fn run(frames: Vec<Value>) -> Vec<Value> {
        let mut rewriter = BuiltinToolRewriter::default();
        let mut out: Vec<Value> = frames.into_iter().flat_map(|f| rewriter.push(f)).collect();
        out.extend(rewriter.finish());
        out
    }

    fn block_types(frames: &[Value]) -> Vec<String> {
        frames
            .iter()
            .filter(|f| f["type"] == "content_block_start")
            .map(|f| {
                f["content_block"]["type"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    fn texts(frames: &[Value]) -> String {
        frames
            .iter()
            .filter_map(|f| f["delta"]["text"].as_str())
            .collect()
    }

    #[test]
    fn rendered_copies_around_a_server_call_are_removed() {
        let out = run(vec![
            start(0, text_block()),
            text_delta(0, "**🌐 Z.ai Built-in Tool"),
            stop(0),
            start(1, server_call()),
            stop(1),
            start(2, text_block()),
            text_delta(2, "**Output:** a cat"),
            stop(2),
            start(3, bare_result("srv_1")),
            stop(3),
            start(4, text_block()),
            text_delta(4, "A cat."),
            stop(4),
        ]);
        assert_eq!(
            block_types(&out),
            [PROVIDER_TOOL_USE, PROVIDER_TOOL_RESULT, "text"]
        );
        assert_eq!(texts(&out), "A cat.");
        let call = out
            .iter()
            .find(|f| f["content_block"]["type"] == PROVIDER_TOOL_USE)
            .unwrap();
        assert_eq!(call["content_block"]["input"], json!({"u": 1}));
        let result = out
            .iter()
            .find(|f| f["content_block"]["type"] == PROVIDER_TOOL_RESULT)
            .unwrap();
        assert_eq!(result["content_block"]["output"], "cat");
        assert_eq!(result["content_block"]["is_error"], false);
    }

    #[test]
    fn ordinary_bold_text_survives() {
        // 加粗开头但后面不是服务端调用：不是调用头副本
        let out = run(vec![
            start(0, text_block()),
            text_delta(0, "**🌐 a heading"),
            stop(0),
            start(1, text_block()),
            text_delta(1, "plain"),
            stop(1),
        ]);
        assert_eq!(texts(&out), "**🌐 a headingplain");
    }

    #[test]
    fn bold_text_after_a_call_without_a_result_survives() {
        let out = run(vec![
            start(0, server_call()),
            stop(0),
            start(1, text_block()),
            text_delta(1, "**Bold** answer"),
            stop(1),
        ]);
        assert_eq!(texts(&out), "**Bold** answer");
    }

    #[test]
    fn a_result_for_another_call_does_not_confirm_the_copy() {
        let out = run(vec![
            start(0, server_call()),
            stop(0),
            start(1, text_block()),
            text_delta(1, "**Output:** x"),
            stop(1),
            start(2, bare_result("other")),
            stop(2),
        ]);
        assert_eq!(texts(&out), "**Output:** x");
        assert_eq!(block_types(&out)[1..], ["text", "tool_result"]);
    }

    #[test]
    fn known_server_tools_and_plain_text_pass_through() {
        let web =
            json!({ "type": "server_tool_use", "id": "s", "name": "web_search", "input": {} });
        let out = run(vec![
            start(0, web.clone()),
            start(1, text_block()),
            text_delta(1, "hi"),
        ]);
        assert_eq!(out[0]["content_block"], web);
        assert_eq!(texts(&out), "hi");
    }

    #[test]
    fn deltas_flow_as_soon_as_the_prefix_is_decided() {
        let mut rewriter = BuiltinToolRewriter::default();
        assert!(rewriter.push(start(0, text_block())).is_empty());
        assert!(rewriter.push(text_delta(0, "*")).is_empty());
        // 第一个字符还不够判断，够了立刻放行缓冲帧
        let flushed = rewriter.push(text_delta(0, "hello"));
        assert_eq!(flushed.len(), 3);
        assert_eq!(rewriter.push(text_delta(0, "!")).len(), 1);
    }

    #[test]
    fn ping_does_not_break_the_hold_but_message_start_does() {
        let mut rewriter = BuiltinToolRewriter::default();
        rewriter.push(start(0, text_block()));
        rewriter.push(text_delta(0, "**🌐 x"));
        rewriter.push(stop(0));
        assert_eq!(rewriter.push(json!({"type": "ping"})).len(), 1);
        let flushed = rewriter.push(json!({"type": "message_start"}));
        assert_eq!(flushed.len(), 4);
    }

    #[test]
    fn json_content_gets_the_same_rewrite() {
        let content = vec![
            json!({"type": "text", "text": "**🌐 tool"}),
            server_call(),
            json!({"type": "text", "text": "**Output:** x"}),
            bare_result("srv_1"),
            bare_result("orphan"),
            json!({"type": "text", "text": "**done**"}),
        ];
        let out = rewrite_content(&content);
        let types: Vec<_> = out.iter().map(|b| b["type"].as_str().unwrap()).collect();
        assert_eq!(types, [PROVIDER_TOOL_USE, PROVIDER_TOOL_RESULT, "text"]);
        assert_eq!(out[2]["text"], "**done**");
    }

    #[test]
    fn result_content_becomes_text() {
        assert_eq!(provider_tool_output_text(&json!("x")), "x");
        assert_eq!(provider_tool_output_text(&Value::Null), "");
        assert_eq!(
            provider_tool_output_text(&json!([{"type": "text", "text": "a"}, "b", {"k": 1}])),
            "ab{\"k\":1}"
        );
        assert_eq!(provider_tool_output_text(&json!({"k": 1})), "{\"k\":1}");
    }
}
