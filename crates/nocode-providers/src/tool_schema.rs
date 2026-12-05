//! 工具入参 schema 的线上变体。
//!
//! 对应原 `adapters/src/model/{tool-transform,strict-tool-schema}.ts`：
//! - strict：Anthropic constrained decoding 只接受 JSON Schema 的一个子集，能折的约束折进
//!   description（模型仍读得到），折不了的形状退回普通 schema；只有裸 `claude-` 模型启用，
//!   兼容网关可能拒绝不认识的工具字段。
//! - `requiresMfjsToolSchema`：K3 只接受 `#/$defs/...` 的本地引用，而 MCP schema 会复用
//!   `#/properties/...`，在序列化边界把引用目标抄进 `$defs`，不改原工具定义。

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::error::ProviderError;
use crate::types::ToolDefinition;

/// strict 模式认识的 string format；其余 format 折进 description。
const STRICT_STRING_FORMATS: [&str; 10] = [
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "uri",
    "ipv4",
    "ipv6",
    "uuid",
];

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// 折进 description 的关键字及其措辞。
fn folded_keyword(key: &str, value: &Value) -> Option<String> {
    let text = value_text(value);
    Some(match key {
        "minimum" => format!("minimum {text}"),
        "maximum" => format!("maximum {text}"),
        "exclusiveMinimum" => format!("greater than {text}"),
        "exclusiveMaximum" => format!("less than {text}"),
        "multipleOf" => format!("multiple of {text}"),
        "minLength" => format!("at least {text} characters"),
        "maxLength" => format!("at most {text} characters"),
        "pattern" => format!("must match /{text}/"),
        "minItems" => format!("at least {text} items"),
        "maxItems" => format!("at most {text} items"),
        "default" => format!("default {value}"),
        _ => return None,
    })
}

/// Anthropic 首方直连模型（裸 `claude-` 前缀；`anthropic/claude-…` 等网关路由 ID 不算）。
pub fn is_anthropic_first_party_model_id(model: &str) -> bool {
    model.starts_with("claude-")
}

/// 把 schema 转成 strict 子集里的等价物；形状不可表达时返回 None，调用方发送原 schema、不带 strict。
///
/// 不可表达 = `$ref`/`$defs`（递归）、`additionalProperties` 是 schema、空 schema、tuple。
pub fn to_strict_tool_schema(schema: &Value) -> Option<Value> {
    let node = schema.as_object()?;
    if ["$ref", "$defs", "prefixItems"]
        .iter()
        .any(|key| node.contains_key(*key))
    {
        return None;
    }

    let mut notes = Vec::new();
    let mut out = Map::new();
    for (key, value) in node {
        if let Some(note) = folded_keyword(key, value) {
            notes.push(note);
        } else if key == "format"
            && value
                .as_str()
                .is_some_and(|format| !STRICT_STRING_FORMATS.contains(&format))
        {
            notes.push(format!("format {}", value_text(value)));
        } else {
            out.insert(key.clone(), value.clone());
        }
    }

    if let Some(Value::Object(properties)) = out.get_mut("properties") {
        for child in properties.values_mut() {
            *child = to_strict_tool_schema(child)?;
        }
    }
    if let Some(items @ Value::Object(_)) = out.get_mut("items") {
        *items = to_strict_tool_schema(items)?;
    }
    for combinator in ["anyOf", "allOf"] {
        if let Some(Value::Array(branches)) = out.get_mut(combinator) {
            for branch in branches {
                *branch = to_strict_tool_schema(branch)?;
            }
        }
    }

    let is_object = match out.get("type") {
        Some(Value::String(kind)) => kind == "object",
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "object"),
        _ => false,
    };
    if is_object {
        if out
            .get("additionalProperties")
            .is_some_and(Value::is_object)
        {
            return None;
        }
        out.insert("additionalProperties".to_string(), Value::Bool(false));
        if !out.get("properties").is_some_and(Value::is_object) {
            out.insert("properties".to_string(), json!({}));
        }
    }
    // 空 schema（unknown）：没有任何可约束的东西
    if out.is_empty() && notes.is_empty() {
        return None;
    }
    if !notes.is_empty() {
        let existing = out
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let folded = notes.join("; ");
        let description = if existing.is_empty() {
            folded
        } else {
            format!("{existing} ({folded})")
        };
        out.insert("description".to_string(), Value::String(description));
    }
    Some(Value::Object(out))
}

fn collect_non_defs_local_refs(value: &Value, refs: &mut Vec<String>) {
    match value {
        Value::Array(items) => items
            .iter()
            .for_each(|item| collect_non_defs_local_refs(item, refs)),
        Value::Object(record) => {
            if let Some(Value::String(reference)) = record.get("$ref") {
                let local = reference.starts_with("#/") && !reference.starts_with("#/$defs/");
                if local && !refs.contains(reference) {
                    refs.push(reference.clone());
                }
            }
            record
                .values()
                .for_each(|child| collect_non_defs_local_refs(child, refs));
        }
        _ => {}
    }
}

/// 百分号解码后按 JSON Pointer 规则还原 `~1`、`~0`。
fn decode_pointer_segment(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut position = 0;
    while position < bytes.len() {
        if bytes[position] == b'%' {
            let hex = segment.get(position + 1..position + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            position += 3;
        } else {
            decoded.push(bytes[position]);
            position += 1;
        }
    }
    let text = String::from_utf8(decoded).ok()?;
    Some(text.replace("~1", "/").replace("~0", "~"))
}

fn resolve_local_pointer<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let mut current = root;
    for encoded in reference.strip_prefix("#/")?.split('/') {
        let segment = decode_pointer_segment(encoded)?;
        current = match current {
            Value::Array(items) => {
                if segment.is_empty() || !segment.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                items.get(segment.parse::<usize>().ok()?)?
            }
            Value::Object(record) => record.get(&segment)?,
            _ => return None,
        };
    }
    Some(current)
}

fn rewrite_refs(value: &Value, keys: &BTreeMap<String, String>) -> Value {
    match value {
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| rewrite_refs(item, keys)).collect())
        }
        Value::Object(record) => Value::Object(
            record
                .iter()
                .map(|(key, child)| {
                    let hoisted = (key == "$ref")
                        .then(|| child.as_str().and_then(|reference| keys.get(reference)))
                        .flatten();
                    let child = hoisted.map_or_else(
                        || rewrite_refs(child, keys),
                        |def| Value::String(format!("#/$defs/{def}")),
                    );
                    (key.clone(), child)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// 把 `#/$defs/` 以外的本地引用抄进 `$defs` 并改写。引用不到目标时拒绝发送，
/// 否则模型端只会报一个看不出来源的 schema 错误。
pub fn hoist_local_refs_to_defs(tool: &str, schema: &Value) -> Result<Value, ProviderError> {
    let mut refs = Vec::new();
    collect_non_defs_local_refs(schema, &mut refs);
    if let Some(reference) = refs
        .iter()
        .find(|r| resolve_local_pointer(schema, r).is_none())
    {
        return Err(ProviderError::InvalidOption(format!(
            "Tool {tool} contains an unresolvable local schema reference {reference}"
        )));
    }
    if refs.is_empty() {
        return Ok(schema.clone());
    }

    let existing: Map<String, Value> = schema["$defs"].as_object().cloned().unwrap_or_default();
    let mut used: Vec<String> = existing.keys().cloned().collect();
    let mut keys = BTreeMap::new();
    let mut next = 0usize;
    for reference in &refs {
        let mut key = format!("ref_{next}");
        while used.contains(&key) {
            next += 1;
            key = format!("ref_{next}");
        }
        next += 1;
        used.push(key.clone());
        keys.insert(reference.clone(), key);
    }

    let mut root = rewrite_refs(schema, &keys);
    let mut defs: Map<String, Value> = root["$defs"].as_object().cloned().unwrap_or_default();
    for (reference, key) in &keys {
        if let Some(target) = resolve_local_pointer(schema, reference) {
            defs.insert(key.clone(), rewrite_refs(target, &keys));
        }
    }
    root["$defs"] = Value::Object(defs);
    Ok(root)
}

/// 改写请求体里的工具 schema。`pointer` 是 schema 在单个工具里的 JSON Pointer。
pub(crate) fn hoist_wire_schemas(
    body: &mut Value,
    tools: &[ToolDefinition],
    pointer: &str,
) -> Result<(), ProviderError> {
    let Some(Value::Array(wire)) = body.get_mut("tools") else {
        return Ok(());
    };
    for (tool, definition) in wire.iter_mut().zip(tools) {
        if let Some(schema) = tool.pointer_mut(pointer) {
            *schema = hoist_local_refs_to_defs(&definition.name, schema)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bare_claude_ids_are_first_party() {
        assert!(is_anthropic_first_party_model_id("claude-sonnet-4-5"));
        assert!(!is_anthropic_first_party_model_id(
            "anthropic/claude-sonnet-4-5"
        ));
        assert!(!is_anthropic_first_party_model_id("glm-5"));
    }

    #[test]
    fn constraints_fold_into_the_description() {
        let schema = json!({
            "type": "object",
            "properties": {
                "age": { "type": "integer", "minimum": 0, "maximum": 150, "description": " Age " },
                "name": { "type": "string", "minLength": 1, "format": "custom", "default": "x" },
                "day": { "type": "string", "format": "date" },
                "tags": { "type": "array", "items": { "type": "string" }, "maxItems": 3 },
            },
            "required": ["age"],
        });
        let strict = to_strict_tool_schema(&schema).unwrap();
        assert_eq!(strict["additionalProperties"], false);
        let age = &strict["properties"]["age"];
        assert_eq!(age["description"], "Age (minimum 0; maximum 150)");
        assert!(age.get("minimum").is_none());
        let name = &strict["properties"]["name"];
        assert_eq!(
            name["description"],
            "at least 1 characters; format custom; default \"x\""
        );
        assert_eq!(strict["properties"]["day"]["format"], "date");
        assert_eq!(
            strict["properties"]["tags"]["description"],
            "at most 3 items"
        );
        assert_eq!(strict["required"], json!(["age"]));
    }

    #[test]
    fn inexpressible_shapes_are_refused() {
        assert_eq!(to_strict_tool_schema(&json!({"$ref": "#/x"})), None);
        assert_eq!(to_strict_tool_schema(&json!({})), None);
        assert_eq!(
            to_strict_tool_schema(
                &json!({"type": "object", "additionalProperties": {"type": "string"}})
            ),
            None
        );
        assert_eq!(
            to_strict_tool_schema(&json!({"type": "object", "properties": {"a": {}}})),
            None
        );
        assert_eq!(
            to_strict_tool_schema(&json!({"type": "array", "prefixItems": []})),
            None
        );
        assert_eq!(
            to_strict_tool_schema(&json!({"anyOf": [{"type": "string"}, {"$ref": "#/x"}]})),
            None
        );
    }

    #[test]
    fn objects_get_closed_with_empty_properties() {
        let strict = to_strict_tool_schema(&json!({"type": ["object", "null"]})).unwrap();
        assert_eq!(strict["additionalProperties"], false);
        assert_eq!(strict["properties"], json!({}));
    }

    #[test]
    fn local_refs_are_hoisted_into_defs() {
        let schema = json!({
            "type": "object",
            "properties": {
                "a": { "type": "object", "properties": { "v": { "type": "string" } } },
                "b": { "$ref": "#/properties/a" },
                "c": { "$ref": "#/properties/a/properties/v" },
                "d": { "$ref": "#/$defs/kept" },
            },
            "$defs": { "kept": { "type": "number" }, "ref_0": { "type": "null" } },
        });
        let out = hoist_local_refs_to_defs("mcp__x", &schema).unwrap();
        assert_eq!(out["properties"]["b"]["$ref"], "#/$defs/ref_1");
        assert_eq!(out["properties"]["c"]["$ref"], "#/$defs/ref_2");
        assert_eq!(out["properties"]["d"]["$ref"], "#/$defs/kept");
        assert_eq!(out["$defs"]["ref_0"], json!({"type": "null"}));
        assert_eq!(out["$defs"]["ref_1"], schema["properties"]["a"]);
        assert_eq!(out["$defs"]["ref_2"], json!({"type": "string"}));
    }

    #[test]
    fn nested_refs_inside_hoisted_targets_are_rewritten() {
        let schema = json!({
            "properties": {
                "a": { "items": { "$ref": "#/properties/b" } },
                "b": { "type": "string" },
                "c": { "$ref": "#/properties/a" },
            },
        });
        let out = hoist_local_refs_to_defs("t", &schema).unwrap();
        let a = out["properties"]["c"]["$ref"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .to_string();
        assert!(out["$defs"][&a]["items"]["$ref"]
            .as_str()
            .unwrap()
            .starts_with("#/$defs/ref_"));
    }

    #[test]
    fn schemas_without_local_refs_stay_untouched() {
        let schema = json!({"type": "object", "properties": {"a": {"$ref": "#/$defs/x"}}, "$defs": {"x": {}}});
        assert_eq!(hoist_local_refs_to_defs("t", &schema).unwrap(), schema);
    }

    #[test]
    fn unresolvable_refs_are_rejected() {
        let schema = json!({"properties": {"a": {"$ref": "#/properties/missing"}}});
        let error = hoist_local_refs_to_defs("mcp__x", &schema).unwrap_err();
        assert!(error.to_string().contains(
            "Tool mcp__x contains an unresolvable local schema reference #/properties/missing"
        ));
    }

    #[test]
    fn pointer_segments_decode_like_the_original() {
        let schema = json!({"a/b": {"c~d": [{"e f": 1}]}});
        assert_eq!(
            resolve_local_pointer(&schema, "#/a~1b/c~0d/0/e%20f"),
            Some(&json!(1))
        );
        assert_eq!(resolve_local_pointer(&schema, "#/a~1b/c~0d/x"), None);
        assert_eq!(resolve_local_pointer(&schema, "#/a%zz"), None);
    }
}
