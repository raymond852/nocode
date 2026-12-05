//! `tools/call` 结果转成模型内容（对齐原版 `core/src/mcp/index.ts` 与
//! `image-normalization.ts`）。

use std::path::{Path, PathBuf};

use base64::Engine as _;
use nocode_tools::ToolImage;
use serde_json::Value;

/// 单张内联图片的 base64 上限：再大的图会撑爆 provider 请求体。
pub const MCP_IMAGE_INLINE_BASE64_BYTES: usize = 200 * 1024;
/// 工具结果进入模型的字节上限。
pub const MCP_RESULT_MAX_MODEL_BYTES: usize = 50_000;
const ERROR_PRESENTATION_META_KEY: &str = "nocode/errorPresentation";
const ERROR_PRESENTATION_MESSAGE_ONLY: &str = "message-only";

/// 模型看到的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct FormattedToolResult {
    pub text: String,
    pub images: Vec<ToolImage>,
    pub is_error: bool,
}

enum Block {
    Text(String),
    Image(ToolImage),
}

fn stringify(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn base64_payload(data: &str) -> &str {
    if !data.starts_with("data:") {
        return data;
    }
    data.split_once(',').map_or(data, |(_, payload)| payload)
}

fn format_byte_size(bytes: usize) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 10.0 || unit == 0 {
        format!("{} {}", value.round() as u64, UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// 存超限图片的地方：参数是 mime 和解码后的字节，返回存下的路径；存不下时返回 None。
pub type SaveImage<'a> = dyn FnMut(&str, &[u8]) -> Option<PathBuf> + 'a;

fn format_image(block: &Value, save: &mut SaveImage) -> Block {
    let declared_mime = block.get("mimeType").and_then(Value::as_str);
    let (Some(data), Some(mime_type)) = (block.get("data").and_then(Value::as_str), declared_mime)
    else {
        let mime_type = declared_mime.unwrap_or("unknown");
        return Block::Text(format!("[MCP image content omitted: {mime_type}]"));
    };
    let payload = base64_payload(data);
    if payload.len() > MCP_IMAGE_INLINE_BASE64_BYTES {
        return Block::Text(oversized_image(mime_type, payload, save));
    }
    Block::Image(ToolImage {
        media_type: mime_type.to_string(),
        data: payload.to_string(),
    })
}

/// 超过内联上限的图片整张落盘，模型看到三行说明（原版 `image-normalization.ts`）。
/// 原版的 URI 是它自己的 `zcode-artifact://`，这边没有对应的读取端，给文件 URL。
fn oversized_image(mime_type: &str, payload: &str, save: &mut SaveImage) -> String {
    let size = format_byte_size(payload.len());
    let limit = format_byte_size(MCP_IMAGE_INLINE_BASE64_BYTES);
    let compact: String = payload.split_ascii_whitespace().collect();
    let saved = base64::engine::general_purpose::STANDARD
        .decode(compact)
        .ok()
        .filter(|bytes| !bytes.is_empty())
        .and_then(|bytes| save(mime_type, &bytes));
    let Some(path) = saved else {
        return format!(
            "MCP image content omitted: {mime_type}, base64={size} exceeds inline limit {limit}.\nThe original image could not be saved."
        );
    };
    format!(
        "MCP image content saved instead of being inlined: {mime_type}, base64={size}, inlineLimit={limit}.\nArtifact: {}\nArtifact URI: {}",
        path.display(),
        file_uri(&path)
    )
}

fn file_uri(path: &Path) -> String {
    url::Url::from_file_path(path).map_or_else(|()| path.display().to_string(), String::from)
}

fn format_block(block: &Value, save: &mut SaveImage) -> Option<Block> {
    match block.get("type").and_then(Value::as_str) {
        Some("text") if block.get("text").is_some_and(Value::is_string) => {
            let text = block["text"].as_str().unwrap_or_default();
            (!text.is_empty()).then(|| Block::Text(text.to_string()))
        }
        Some("image") => Some(format_image(block, save)),
        Some("audio") => {
            let mime_type = block
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            Some(Block::Text(format!(
                "[MCP audio content omitted: {mime_type}]"
            )))
        }
        Some("resource") => {
            let resource = block.get("resource").unwrap_or(block);
            Some(Block::Text(format!(
                "MCP resource content:\n{}",
                stringify(resource)
            )))
        }
        _ => Some(Block::Text(stringify(block))),
    }
}

fn has_informative_structured_content(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        Some(_) => true,
    }
}

/// 把 `tools/call` 结果排版给模型；不是合法结果时退回整体 JSON。超限的图片交给 `save`。
pub fn format_tool_result(result: &Value, save: &mut SaveImage) -> FormattedToolResult {
    let Some(content) = result.get("content").and_then(Value::as_array) else {
        return FormattedToolResult {
            text: stringify(result),
            images: Vec::new(),
            is_error: false,
        };
    };
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut blocks: Vec<Block> = content
        .iter()
        .filter_map(|block| format_block(block, save))
        .collect();
    let structured = result.get("structuredContent");
    if has_informative_structured_content(structured) {
        let structured = structured.unwrap_or(&Value::Null);
        blocks.push(Block::Text(format!(
            "Structured content:\n{}",
            stringify(structured)
        )));
    }

    let empty = blocks.is_empty();
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            Block::Text(text) => texts.push(text),
            Block::Image(image) => images.push(image),
        }
    }
    let mut text = if empty {
        stringify(result)
    } else {
        texts.join("\n\n")
    };
    if is_error {
        let presentation = result
            .get("_meta")
            .and_then(|meta| meta.get(ERROR_PRESENTATION_META_KEY))
            .and_then(Value::as_str);
        if presentation != Some(ERROR_PRESENTATION_MESSAGE_ONLY) {
            text = format!("MCP tool returned an error:\n{text}");
        }
    }
    FormattedToolResult {
        text,
        images,
        is_error,
    }
}

fn head_of(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// 超预算时留头部并说明截断。
pub fn apply_mcp_result_budget(text: String) -> String {
    if text.len() <= MCP_RESULT_MAX_MODEL_BYTES {
        return text;
    }
    let notice = format!(
        "\n\n[Tool output truncated by resultBudget: originalBytes={}, maxModelBytes={MCP_RESULT_MAX_MODEL_BYTES}, strategy=truncate]",
        text.len()
    );
    let keep = MCP_RESULT_MAX_MODEL_BYTES.saturating_sub(notice.len());
    format!("{}{notice}", head_of(&text, keep))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 不关心落盘的测试：什么也存不下。
    fn format_tool_result(result: &Value) -> FormattedToolResult {
        super::format_tool_result(result, &mut |_, _| None)
    }

    #[test]
    fn joins_text_blocks_and_skips_empty_ones() {
        let result = format_tool_result(&json!({
            "content": [
                {"type": "text", "text": "one"},
                {"type": "text", "text": ""},
                {"type": "text", "text": "two"},
            ],
        }));
        assert_eq!(result.text, "one\n\ntwo");
        assert!(!result.is_error);
        assert!(result.images.is_empty());
    }

    #[test]
    fn images_resources_and_structured_content_are_preserved() {
        let result = format_tool_result(&json!({
            "content": [
                {"type": "image", "data": "data:image/png;base64,QUJD", "mimeType": "image/png"},
                {"type": "image", "mimeType": "image/webp"},
                {"type": "audio", "data": "x", "mimeType": "audio/wav"},
                {"type": "resource", "resource": {"uri": "file:///a", "text": "body"}},
                {"type": "other", "x": 1},
            ],
            "structuredContent": {"ok": true},
        }));
        assert_eq!(
            result.images,
            vec![ToolImage {
                media_type: "image/png".to_string(),
                data: "QUJD".to_string(),
            }]
        );
        assert!(result
            .text
            .contains("[MCP image content omitted: image/webp]"));
        assert!(result
            .text
            .contains("[MCP audio content omitted: audio/wav]"));
        assert!(result
            .text
            .contains("MCP resource content:\n{\n  \"uri\": \"file:///a\",\n  \"text\": \"body\""));
        assert!(result
            .text
            .contains("Structured content:\n{\n  \"ok\": true\n}"));
    }

    #[test]
    fn empty_structured_content_adds_nothing() {
        for empty in [json!(null), json!({}), json!([])] {
            let result = format_tool_result(&json!({
                "content": [{"type": "text", "text": "x"}],
                "structuredContent": empty,
            }));
            assert_eq!(result.text, "x");
        }
    }

    #[test]
    fn oversized_images_are_saved_and_small_ones_stay_inline() {
        let bytes = vec![7u8; MCP_IMAGE_INLINE_BASE64_BYTES];
        let big = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let mut saved = Vec::new();
        let result = super::format_tool_result(
            &json!({
                "content": [
                    {"type": "image", "data": big, "mimeType": "image/png"},
                    {"type": "image", "data": "QUJD", "mimeType": "image/jpeg"},
                ],
            }),
            &mut |mime, data| {
                saved.push((mime.to_string(), data.to_vec()));
                Some(PathBuf::from("/data/tool-results/s/shot 1.png"))
            },
        );
        assert_eq!(saved, [("image/png".to_string(), bytes)]);
        assert_eq!(
            result.text,
            "MCP image content saved instead of being inlined: image/png, base64=267 KiB, inlineLimit=200 KiB.\n\
             Artifact: /data/tool-results/s/shot 1.png\n\
             Artifact URI: file:///data/tool-results/s/shot%201.png"
        );
        assert_eq!(
            result.images,
            vec![ToolImage {
                media_type: "image/jpeg".to_string(),
                data: "QUJD".to_string(),
            }]
        );
    }

    #[test]
    fn oversized_images_that_cannot_be_saved_become_text() {
        let data = "A".repeat(MCP_IMAGE_INLINE_BASE64_BYTES + 4);
        let result = format_tool_result(&json!({
            "content": [{"type": "image", "data": data, "mimeType": "image/png"}],
        }));
        assert!(result.images.is_empty());
        assert_eq!(
            result.text,
            "MCP image content omitted: image/png, base64=200 KiB exceeds inline limit 200 KiB.\nThe original image could not be saved."
        );
    }

    #[test]
    fn errors_are_prefixed_unless_message_only() {
        let body = json!({"content": [{"type": "text", "text": "boom"}], "isError": true});
        let result = format_tool_result(&body);
        assert!(result.is_error);
        assert_eq!(result.text, "MCP tool returned an error:\nboom");

        let mut plain = body.clone();
        plain["_meta"] = json!({"nocode/errorPresentation": "message-only"});
        assert_eq!(format_tool_result(&plain).text, "boom");
    }

    #[test]
    fn empty_or_malformed_results_fall_back_to_json() {
        assert_eq!(
            format_tool_result(&json!({"content": []})).text,
            "{\n  \"content\": []\n}"
        );
        assert_eq!(
            format_tool_result(&json!({"weird": 1})).text,
            "{\n  \"weird\": 1\n}"
        );
    }

    #[test]
    fn budget_keeps_the_head_and_states_the_original_size() {
        assert_eq!(apply_mcp_result_budget("short".to_string()), "short");
        let long = "é".repeat(40_000);
        let truncated = apply_mcp_result_budget(long);
        assert!(truncated.len() <= MCP_RESULT_MAX_MODEL_BYTES);
        assert!(truncated.ends_with("originalBytes=80000, maxModelBytes=50000, strategy=truncate]"));
        assert!(truncated.starts_with("éé"));
    }

    #[test]
    fn byte_sizes_format_like_the_original() {
        assert_eq!(format_byte_size(0), "0 B");
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(1536), "1.5 KiB");
        assert_eq!(format_byte_size(5 * 1024 * 1024), "5.0 MiB");
    }
}
