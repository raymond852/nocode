//! `tools/list` 条目归一化（对齐原版 `adapters/src/mcp/descriptor.ts`）。
//!
//! server 返回什么都不能让整张工具表失败：类型不对的字段按缺失处理。

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::adapter::exposed_tool_name;

/// 工具级 `_meta.timeoutMs` 的下限，更小的值视为未声明。
const MCP_TOOL_META_TIMEOUT_MIN_MS: f64 = 1_000.0;
/// 工具级 `_meta.timeoutMs` 的上限：30 分钟。
const MCP_TOOL_META_TIMEOUT_MAX_MS: u64 = 30 * 60 * 1000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolAnnotations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolDescriptor {
    pub server_name: String,
    /// server 侧原始工具名。
    pub tool_name: String,
    /// 注册名 `mcp__server__tool`。
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    pub input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<McpToolAnnotations>,
    #[serde(default)]
    pub always_load: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_hint: Option<String>,
    /// 工具对谁开放（`_meta.ui.visibility`，缺省 model + app）。
    pub visibility: Vec<String>,
}

impl McpToolDescriptor {
    /// 把 server 返回的一条工具归一化。`timeout_ms` 是 server 级超时，工具级声明优先。
    pub fn normalize(
        server_name: &str,
        tool: &Value,
        timeout_ms: Option<u64>,
        always_load: bool,
    ) -> Self {
        let empty = Map::new();
        let record = tool.as_object().unwrap_or(&empty);
        let meta = record
            .get("_meta")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let tool_name = record
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let search_hint = meta
            .get("anthropic/searchHint")
            .and_then(Value::as_str)
            .map(|hint| hint.split_whitespace().collect::<Vec<_>>().join(" "));
        Self {
            server_name: server_name.to_string(),
            name: exposed_tool_name(server_name, &tool_name),
            tool_name,
            description: record
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string),
            timeout_ms: read_tool_meta_timeout(meta).or(timeout_ms),
            input_schema: normalize_input_schema(record.get("inputSchema")),
            output_schema: record
                .get("outputSchema")
                .filter(|v| v.is_object())
                .cloned(),
            annotations: record.get("annotations").and_then(normalize_annotations),
            always_load: always_load
                || meta.get("anthropic/alwaysLoad") == Some(&Value::Bool(true)),
            search_hint,
            visibility: read_visibility(meta),
        }
    }

    pub fn read_only(&self) -> bool {
        self.annotations.as_ref().and_then(|a| a.read_only_hint) == Some(true)
    }

    pub fn destructive(&self) -> bool {
        self.annotations.as_ref().and_then(|a| a.destructive_hint) == Some(true)
    }

    fn idempotent(&self) -> bool {
        self.annotations.as_ref().and_then(|a| a.idempotent_hint) == Some(true)
    }

    /// 只读或幂等的调用可并行。
    pub fn concurrency_safe(&self) -> bool {
        self.read_only() || self.idempotent()
    }

    /// 不含 model 的工具只供 UI 回调，不进模型工具表。
    pub fn model_visible(&self) -> bool {
        self.visibility.iter().any(|v| v == "model")
    }
}

fn read_tool_meta_timeout(meta: &Map<String, Value>) -> Option<u64> {
    let value = meta.get("timeoutMs")?.as_f64()?;
    if !value.is_finite() || value < MCP_TOOL_META_TIMEOUT_MIN_MS {
        return None;
    }
    Some((value.floor() as u64).min(MCP_TOOL_META_TIMEOUT_MAX_MS))
}

fn normalize_input_schema(schema: Option<&Value>) -> Value {
    let Some(schema) = schema.and_then(Value::as_object) else {
        return json!({"type": "object", "properties": {}, "additionalProperties": true});
    };
    let mut normalized = schema.clone();
    normalized.insert("type".to_string(), json!("object"));
    if !normalized.get("properties").is_some_and(Value::is_object) {
        normalized.insert("properties".to_string(), json!({}));
    }
    Value::Object(normalized)
}

fn normalize_annotations(value: &Value) -> Option<McpToolAnnotations> {
    let record = value.as_object()?;
    let read = |key: &str| record.get(key).and_then(Value::as_bool);
    Some(McpToolAnnotations {
        read_only_hint: read("readOnlyHint"),
        destructive_hint: read("destructiveHint"),
        idempotent_hint: read("idempotentHint"),
        open_world_hint: read("openWorldHint"),
    })
}

fn read_visibility(meta: &Map<String, Value>) -> Vec<String> {
    let declared = meta
        .get("ui")
        .and_then(|ui| ui.get("visibility"))
        .and_then(Value::as_array);
    let mut visibility = Vec::new();
    for item in declared.into_iter().flatten().filter_map(Value::as_str) {
        if matches!(item, "model" | "app") && !visibility.iter().any(|v| v == item) {
            visibility.push(item.to_string());
        }
    }
    if visibility.is_empty() {
        return vec!["model".to_string(), "app".to_string()];
    }
    visibility
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_declared_schema_and_forces_object_shape() {
        let tool = json!({
            "name": "search",
            "description": "Find",
            "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]},
        });
        let descriptor = McpToolDescriptor::normalize("web", &tool, None, false);
        assert_eq!(descriptor.name, "mcp__web__search");
        assert_eq!(descriptor.input_schema["properties"]["q"]["type"], "string");
        assert_eq!(descriptor.input_schema["required"][0], "q");

        let odd = McpToolDescriptor::normalize(
            "web",
            &json!({"inputSchema": {"properties": 3}}),
            None,
            false,
        );
        assert_eq!(odd.tool_name, "unknown");
        assert_eq!(
            odd.input_schema,
            json!({"type": "object", "properties": {}})
        );

        let missing = McpToolDescriptor::normalize("web", &json!({"name": "x"}), None, false);
        assert_eq!(
            missing.input_schema,
            json!({"type": "object", "properties": {}, "additionalProperties": true})
        );
    }

    #[test]
    fn meta_timeout_overrides_the_server_budget_within_bounds() {
        let with = |timeout: Value| {
            let tool = json!({"name": "x", "_meta": {"timeoutMs": timeout}});
            McpToolDescriptor::normalize("s", &tool, Some(5000), false).timeout_ms
        };
        assert_eq!(with(json!(60000.5)), Some(60000));
        assert_eq!(with(json!(999)), Some(5000), "below the minimum is ignored");
        assert_eq!(with(json!(99_999_999)), Some(1_800_000));
        assert_eq!(with(json!("60000")), Some(5000));
    }

    #[test]
    fn reads_hints_visibility_and_always_load() {
        let tool = json!({
            "name": "x",
            "annotations": {"readOnlyHint": true, "destructiveHint": "yes"},
            "_meta": {
                "anthropic/alwaysLoad": true,
                "anthropic/searchHint": "  find   things\n",
                "ui": {"visibility": ["app", "app", "bogus"]},
            },
        });
        let descriptor = McpToolDescriptor::normalize("s", &tool, None, false);
        assert!(descriptor.always_load);
        assert_eq!(descriptor.search_hint.as_deref(), Some("find things"));
        assert!(descriptor.read_only());
        assert!(descriptor.concurrency_safe());
        assert!(!descriptor.destructive());
        assert_eq!(descriptor.visibility, vec!["app"]);
        assert!(!descriptor.model_visible());

        let plain = McpToolDescriptor::normalize("s", &json!({"name": "x"}), None, true);
        assert!(plain.always_load, "server-level alwaysLoad applies");
        assert!(plain.model_visible());
        assert!(!plain.concurrency_safe());
    }

    #[test]
    fn descriptor_round_trips_with_wire_field_names() {
        let tool = json!({"name": "x", "inputSchema": {"properties": {"a": {}}}});
        let descriptor = McpToolDescriptor::normalize("s", &tool, None, false);
        let encoded = serde_json::to_value(&descriptor).unwrap();
        assert_eq!(encoded["inputSchema"]["properties"]["a"], json!({}));
        let decoded: McpToolDescriptor = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, descriptor);
    }
}
