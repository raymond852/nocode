//! 把 MCP 工具投影成注册表 `Tool`（对齐原版 `core/src/mcp/index.ts`）。

use std::collections::HashSet;
use std::sync::Arc;

use nocode_tools::{
    write_binary_artifact, DeferredToolSpec, PermissionKind, Tool, ToolContext, ToolHints,
    ToolOutcome, UnknownKeys,
};
use serde_json::{json, Map, Value};

use super::connection::{McpCallOptions, McpCallRequest};
use super::descriptor::McpToolDescriptor;
use super::manager::McpManager;
use super::result::{apply_mcp_result_budget, format_tool_result};
use super::{McpProgress, DEFAULT_MCP_TIMEOUT_MS, TOOL_PREFIX};

/// 工具名 sanitize（对齐原版 `name.ts`）：非法字符转 `_`，连续 `_` 折叠，空串 `unknown`。
pub fn sanitize_part(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for c in part.chars() {
        let c = if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            c
        } else {
            '_'
        };
        if c != '_' || !out.ends_with('_') {
            out.push(c);
        }
    }
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

pub fn exposed_tool_name(server: &str, tool: &str) -> String {
    format!(
        "{TOOL_PREFIX}{}__{}",
        sanitize_part(server),
        sanitize_part(tool)
    )
}

pub struct McpToolAdapter {
    manager: Arc<McpManager>,
    descriptor: McpToolDescriptor,
    /// 工具搜索开启时才有值：常驻注册表，但要先被 ToolSearch 发现。
    deferred: Option<DeferredToolSpec>,
}

impl McpToolAdapter {
    pub fn new(manager: Arc<McpManager>, descriptor: McpToolDescriptor) -> Self {
        Self {
            manager,
            descriptor,
            deferred: None,
        }
    }

    /// 把工具标成延迟加载。`alwaysLoad` 的声明由调用方传 `false`。
    pub fn with_deferred(mut self, deferred: bool) -> Self {
        if deferred {
            self.deferred = Some(DeferredToolSpec {
                name: self.descriptor.name.clone(),
                description: self.descriptor.description.clone().unwrap_or_default(),
                input_schema: self.descriptor.input_schema.clone(),
                server: Some(self.descriptor.server_name.clone()),
                tool: Some(self.descriptor.tool_name.clone()),
                search_hint: self.descriptor.search_hint.clone(),
                always_load: self.descriptor.always_load,
            });
        }
        self
    }
}

/// 请求 `_meta`：server 可以忽略这些扩展键，同时平铺一份给只读顶层键的实现。
fn request_meta(ctx: &ToolContext) -> Value {
    let mut context = Map::new();
    if let Some(session_id) = &ctx.session_id {
        context.insert("session_id".to_string(), json!(session_id));
    }
    context.insert("runtime_scope".to_string(), json!("main"));
    let workspace = ctx.workspace().to_string_lossy().into_owned();
    context.insert(
        "workspace_path".to_string(),
        json!(ctx.cwd().to_string_lossy()),
    );
    context.insert("workspace_key".to_string(), json!(workspace));
    let mut meta = context.clone();
    meta.insert(
        "com.nocode/request-context".to_string(),
        Value::Object(context),
    );
    Value::Object(meta)
}

#[async_trait::async_trait]
impl Tool for McpToolAdapter {
    fn name(&self) -> &str {
        &self.descriptor.name
    }

    fn description(&self) -> &str {
        self.descriptor.description.as_deref().unwrap_or_default()
    }

    fn input_schema(&self) -> Value {
        self.descriptor.input_schema.clone()
    }

    /// server 给的 schema 就是全部契约：不补默认值，多余的键按它自己的 `additionalProperties`。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Schema
    }

    /// 所有 MCP 工具都要审批：server 声明的只读提示不可信。
    fn permission(&self) -> PermissionKind {
        PermissionKind::Execute
    }

    /// 把 server 的 annotations 交给权限引擎：plan 模式据此拒绝破坏性工具。
    fn hints(&self) -> ToolHints {
        ToolHints {
            read_only: self.descriptor.read_only(),
            destructive: self.descriptor.destructive(),
        }
    }

    fn concurrency_safe(&self, _input: &Value) -> bool {
        self.descriptor.concurrency_safe()
    }

    fn deferred_spec(&self) -> Option<&DeferredToolSpec> {
        self.deferred.as_ref()
    }

    /// 延迟工具只在本会话已经发现过后才进请求；`alwaysLoad` 不进目录、始终可见。
    fn available_in_turn(&self, ctx: &ToolContext) -> bool {
        match &self.deferred {
            Some(spec) if !spec.always_load => ctx.session().is_tool_loaded(&self.descriptor.name),
            _ => true,
        }
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        if let Some(spec) = &self.deferred {
            if !spec.always_load && !ctx.session().is_tool_loaded(&self.descriptor.name) {
                return ToolOutcome::failure(format!(
                    "{} is deferred. Search for it with ToolSearch and load its definition before calling it.",
                    self.descriptor.name
                ));
            }
        }
        let arguments = if input.is_object() {
            input.clone()
        } else {
            json!({})
        };
        // 带上进度令牌：server 持续上报进度时调用不超时（见 `ServerConnection::call_tool`）。
        // 进度转给工具卡片显示进度条和说明
        let sink = ctx.progress.clone();
        let on_progress = Arc::new(move |update: McpProgress| {
            if let Some(sink) = &sink {
                sink.report(card_progress(update));
            }
        });
        let request = McpCallRequest {
            tool_name: self.descriptor.tool_name.clone(),
            arguments,
            meta: Some(request_meta(ctx)),
        };
        let options = McpCallOptions {
            timeout_ms: Some(self.descriptor.timeout_ms.unwrap_or(DEFAULT_MCP_TIMEOUT_MS)),
            cancel: Some(ctx.cancel.clone()),
            cancel_message: format!("MCP tool {} was cancelled", self.descriptor.name),
            on_progress: Some(on_progress),
        };
        match self
            .manager
            .call_tool(&self.descriptor.server_name, request, options)
            .await
        {
            Ok(result) => {
                // 超限的图片按调用存进会话的产物目录
                let call_id = ctx.tool_call_id.as_deref().unwrap_or("call");
                let mut index = 0;
                let mut save = |mime: &str, bytes: &[u8]| {
                    index += 1;
                    let name = &self.descriptor.name;
                    write_binary_artifact(ctx, name, call_id, index, mime, bytes)
                };
                let formatted = format_tool_result(&result, &mut save);
                let text = apply_mcp_result_budget(formatted.text);
                let outcome = if formatted.is_error {
                    ToolOutcome::err(text)
                } else {
                    ToolOutcome::ok(text)
                };
                outcome.with_images(formatted.images)
            }
            Err(error) => ToolOutcome::err(error.to_string()),
        }
    }
}

/// 卡片上的说明最多这么多字（原版投影 `message.slice(0, 200)`）。
const PROGRESS_MESSAGE_CHARS: usize = 200;

/// server 的进度通知 → 卡片进度。说明去掉首尾空白，空的不带。
fn card_progress(update: McpProgress) -> nocode_tools::ToolProgress {
    let message = update
        .message
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.chars().take(PROGRESS_MESSAGE_CHARS).collect());
    nocode_tools::ToolProgress {
        progress: update.progress.is_finite().then_some(update.progress),
        total: update
            .total
            .filter(|total| total.is_finite() && *total > 0.0),
        message,
        ..Default::default()
    }
}

/// 工具禁用规则里的工具名集合。
///
/// `Bash(git *)` 这种带参数的规则移除整个工具，与内置工具同样处理。
pub fn tool_rule_name_set(rules: &[String]) -> HashSet<String> {
    rules
        .iter()
        .map(|rule| rule.split('(').next().unwrap_or(rule).trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

/// 按 allowed（精确名）与 disallowed 过滤，再去掉不给模型看的工具。
pub fn select_tools(
    descriptors: Vec<McpToolDescriptor>,
    allowed: Option<&[String]>,
    disallowed: &[String],
) -> Vec<McpToolDescriptor> {
    let allowed: Option<HashSet<&str>> =
        allowed.map(|names| names.iter().map(String::as_str).collect());
    let disallowed = tool_rule_name_set(disallowed);
    descriptors
        .into_iter()
        .filter(|tool| {
            allowed
                .as_ref()
                .is_none_or(|names| names.contains(tool.name.as_str()))
        })
        .filter(|tool| !disallowed.contains(&tool.name))
        .filter(McpToolDescriptor::model_visible)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_tools_enter_the_request_only_after_tool_search() {
        let descriptor = McpToolDescriptor::normalize(
            "demo",
            &json!({
                "name": "echo",
                "description": "Echo input",
                "inputSchema": {"type": "object"}
            }),
            None,
            false,
        );
        let manager = McpManager::new(super::super::McpManagerOptions::default());
        let deferred = McpToolAdapter::new(manager.clone(), descriptor.clone()).with_deferred(true);
        let ctx = ToolContext::new(std::env::temp_dir());
        assert!(!deferred.available_in_turn(&ctx));
        assert!(deferred.deferred_spec().is_some());
        ctx.session().mark_tool_loaded("mcp__demo__echo");
        assert!(deferred.available_in_turn(&ctx));

        let always = McpToolAdapter::new(manager, descriptor).with_deferred(false);
        assert!(always.available_in_turn(&ctx));
        assert!(always.deferred_spec().is_none());
    }

    #[test]
    fn server_progress_becomes_card_progress() {
        let card = card_progress(McpProgress {
            progress: 3.0,
            total: Some(10.0),
            message: Some(format!("  {}  ", "步".repeat(250))),
        });
        assert_eq!(card.progress, Some(3.0));
        assert_eq!(card.total, Some(10.0));
        assert_eq!(
            card.message.as_deref().map(|m| m.chars().count()),
            Some(200)
        );
        assert!(card.output_tail.is_none() && card.elapsed_ms.is_none());

        // 没有总数、空说明、坏数字都不带
        let bare = card_progress(McpProgress {
            progress: f64::NAN,
            total: Some(0.0),
            message: Some("   ".into()),
        });
        assert_eq!(bare, nocode_tools::ToolProgress::default());
    }

    #[test]
    fn tool_naming() {
        assert_eq!(
            exposed_tool_name("fetch", "get_page"),
            "mcp__fetch__get_page"
        );
        // 原版不裁剪首尾 `_`
        assert_eq!(
            exposed_tool_name("My Server!", "get.page"),
            "mcp__My_Server___get_page"
        );
        assert_eq!(sanitize_part(""), "unknown");
        assert_eq!(sanitize_part("a__b"), "a_b");
        assert_eq!(sanitize_part("中文"), "_");
    }

    #[test]
    fn selection_applies_allow_deny_and_visibility() {
        let make = |tool: Value| McpToolDescriptor::normalize("s", &tool, None, false);
        let tools = vec![
            make(json!({"name": "a"})),
            make(json!({"name": "b"})),
            make(json!({"name": "c", "_meta": {"ui": {"visibility": ["app"]}}})),
        ];
        let names = |list: Vec<McpToolDescriptor>| {
            list.into_iter().map(|t| t.tool_name).collect::<Vec<_>>()
        };
        assert_eq!(
            names(select_tools(tools.clone(), None, &[])),
            vec!["a", "b"]
        );
        assert_eq!(
            names(select_tools(
                tools.clone(),
                None,
                &["mcp__s__a(x)".to_string()]
            )),
            vec!["b"]
        );
        assert_eq!(
            names(select_tools(tools, Some(&["mcp__s__b".to_string()]), &[])),
            vec!["b"]
        );
    }
}
