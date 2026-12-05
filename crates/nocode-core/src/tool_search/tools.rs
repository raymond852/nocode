//! ToolSearch / DeferredToolCall 两个控制工具（对齐原版 local 模式）。
//!
//! ToolSearch 只返回命中的工具定义并记进会话状态；DeferredToolCall 在
//! `tool_batch` 里被改写成目标工具的调用，自身不会真正执行。

use std::time::Duration;

use async_trait::async_trait;
use nocode_tools::{
    DeferredToolSpec, PermissionKind, ResultBudget, Tool, ToolContext, ToolOutcome, UnknownKeys,
};
use serde_json::{json, Value};

use crate::tool_search::search::search_tools;

pub const TOOL_SEARCH_NAME: &str = "ToolSearch";
pub const DEFERRED_TOOL_CALL_NAME: &str = "DeferredToolCall";
pub const TOOL_SEARCH_DEFAULT_RESULTS: usize = 5;

const TOOL_SEARCH_TIMEOUT: Duration = Duration::from_secs(10);
const TOOL_SEARCH_MAX_BYTES: usize = 100_000;

const NO_MATCHING_TOOLS_MESSAGE: &str =
    "No matching deferred tools found. Loaded tools are not searchable here and need no loading. Check your loaded tool list and query; try corrected spelling, alternative names, or broader keywords before concluding a tool is missing.";

const TOOL_SEARCH_DESCRIPTION: &str = "Fetches full schema definitions for deferred tools so they can be called using DeferredToolCall. Call deferred tools through DeferredToolCall with {name, input}. Call resident tools directly using their normal tool calls, even if their definitions were returned by direct selection. For deferred tools, parameters describes the input object passed to DeferredToolCall.";

const DEFERRED_TOOL_CALL_DESCRIPTION: &str = "Immediately call one deferred tool and return its result. Use ToolSearch to load its complete definition, then pass its exact name and input object. Only deferred tools can be called here; call resident tools directly using their normal tool calls.";

/// 搜索目录里的延迟工具；命中后把它们标记为已加载，后续请求会直接带上定义。
pub struct ToolSearchTool;

#[async_trait]
impl Tool for ToolSearchTool {
    fn name(&self) -> &str {
        TOOL_SEARCH_NAME
    }

    fn description(&self) -> &str {
        TOOL_SEARCH_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Query to find deferred tools. Use \"select:<tool_name>\" for direct selection, or keywords to search. Regular expressions are not supported."
                },
                "max_results": {
                    "type": "number",
                    "description": "Maximum number of results to return (default: 5)"
                }
            },
            "required": ["query", "max_results"]
        })
    }

    /// 给模型看的 schema 要求显式传 `max_results`，执行侧照原版先补默认值。
    fn normalize_input(&self, mut input: Value) -> Value {
        if let Some(object) = input.as_object_mut() {
            object
                .entry("max_results")
                .or_insert_with(|| json!(TOOL_SEARCH_DEFAULT_RESULTS));
        }
        input
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn timeout(&self) -> Option<Duration> {
        Some(TOOL_SEARCH_TIMEOUT)
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::truncate(TOOL_SEARCH_MAX_BYTES, TOOL_SEARCH_MAX_BYTES)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let query = input
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let max_results = input
            .get("max_results")
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or(TOOL_SEARCH_DEFAULT_RESULTS)
            .clamp(1, 50);
        let loaded = ctx.session().loaded_tools();
        let catalog: Vec<DeferredToolSpec> = ctx
            .deferred_tools()
            .iter()
            .filter(|tool| !loaded.contains(&tool.name))
            .cloned()
            .collect();
        let matches = search_tools(query, &catalog, max_results);
        if matches.is_empty() {
            return ToolOutcome::ok(NO_MATCHING_TOOLS_MESSAGE);
        }
        let session = ctx.session();
        for name in &matches {
            session.mark_tool_loaded(name);
        }
        let definitions: Vec<String> = matches
            .iter()
            .filter_map(|name| catalog.iter().find(|tool| &tool.name == name))
            .map(|tool| {
                let definition = json!({
                    "description": tool.description,
                    "name": tool.name,
                    "parameters": tool.input_schema,
                });
                format!("<function>{definition}</function>")
            })
            .collect();
        let action = if matches.len() == 1 {
            "Call it now"
        } else {
            "Call them now"
        };
        let output = format!(
            "<functions>\n{}\n</functions>\n<system-reminder>Loaded: {}. {} with {} {{\"name\":\"<tool name>\",\"input\":{{...}}}}, using the exact tool name and filling input according to its schema above. No additional ToolSearch is needed before calling these tools.</system-reminder>",
            definitions.join("\n"),
            matches.join(", "),
            action,
            DEFERRED_TOOL_CALL_NAME
        );
        ToolOutcome::ok(output)
    }
}

/// 占位：真正的调用在 `tool_batch` 里改写为目标工具，执行到这里说明外层逻辑没接上。
pub struct DeferredToolCallTool;

#[async_trait]
impl Tool for DeferredToolCallTool {
    fn name(&self) -> &str {
        DEFERRED_TOOL_CALL_NAME
    }

    fn description(&self) -> &str {
        DEFERRED_TOOL_CALL_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Exact deferred tool name."
                },
                "input": {
                    "type": "object",
                    "description": "Input object for the target tool."
                }
            },
            "required": ["name", "input"],
            "additionalProperties": false
        })
    }

    /// 原版是 `.strict()`：多余的参数报给模型。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Reject
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::Execute
    }

    async fn execute(&self, _input: &Value, _ctx: &ToolContext) -> ToolOutcome {
        ToolOutcome::failure("DeferredToolCall must be resolved before tool execution.")
    }
}
