//! NoCode Rust coding agent — 面向模型的工具目录。
//!
//! 对应原 `apps/zcode-cli/packages/core/src/tool/handlers/`：Bash、Read、Write、Edit、
//! Glob、Grep、TodoWrite、TodoRead、WebFetch、WebSearch、AskUserQuestion、
//! EnterPlanMode、ExitPlanMode、TaskOutput、TaskStop。
//!
//! 工具只声明权限级别（readonly / write / execute），审批策略由
//! `nocode-core` 的权限引擎实现。需要前端或模型的工具经 [`UserInteraction`] 与
//! [`SecondaryModel`] 端口访问，端口没挂时返回明确的工具错误。

pub mod ask_user;
pub mod bash;
pub mod browser;
pub mod budget;
pub mod context;
pub mod edit;
pub mod edit_matchers;
pub mod glob;
pub mod grep;
pub mod interaction;
mod memory_stamp;
pub mod path_policy;
pub mod plan_mode;
pub mod process;
pub mod provider_order;
pub mod read;
pub mod read_image;
pub mod read_pdf;
pub mod read_state;
pub mod read_video;
pub mod secondary;
pub mod session_context;
pub mod task_output;
pub mod task_stop;
pub mod tasks;
pub mod text_io;
pub mod todo;
pub mod traits;
pub mod webfetch;
pub mod websearch;
pub mod write;

pub use budget::{apply_result_budget, write_binary_artifact, ResultBudget};
pub use context::{ProgressSink, SessionState, ToolContext, ToolImage, ToolOutcome, ToolProgress};
pub use interaction::{
    PlanDecision, PlanModeTransition, Question, QuestionAnnotation, QuestionAnswers,
    QuestionOption, UserInteraction,
};
pub use provider_order::order_provider_visible;
pub use secondary::{SecondaryModel, WebSearchRequest, WebSearchResponse, WebSearchSource};
pub use session_context::{
    SessionHistory, SessionTranscript, TranscriptMessage, TranscriptPart, TranscriptRole,
    TranscriptToolResult,
};
pub use tasks::{
    escape_xml, AgentMessageError, NotificationKind, TaskCompletion, TaskControl, TaskEvent,
    TaskNotification, TaskRegistry, TaskSnapshot, TaskStatus, TaskStopError, TaskUsage,
    STOPPED_BY_MODEL, STOPPED_BY_USER, TASK_TYPE_AGENT, TASK_TYPE_BASH,
};
pub use traits::{
    DeferredToolSpec, ModelCapabilities, PermissionKind, Tool, ToolHints, UnknownKeys,
};

use serde_json::Value;

/// 完整注册表（未绑定模型），只用来枚举工具。发给模型的目录走 [`tools_for_model`]。
pub fn default_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    registered_tools(ModelCapabilities::default())
}

/// 绑定具体模型后发给它的内置目录。
pub fn tools_for_model(capabilities: ModelCapabilities) -> Vec<std::sync::Arc<dyn Tool>> {
    let mut tools = registered_tools(capabilities);
    // 搜索只有 provider 原生实现，模型不支持时不进目录（原 `shouldExposeWebSearch`）
    if !capabilities.supports_native_web_search {
        tools.retain(|tool| tool.name() != websearch::WEB_SEARCH_TOOL_NAME);
    }
    tools
}

fn registered_tools(capabilities: ModelCapabilities) -> Vec<std::sync::Arc<dyn Tool>> {
    vec![
        std::sync::Arc::new(bash::BashTool),
        std::sync::Arc::new(browser::tools::BrowserNavigateTool),
        std::sync::Arc::new(browser::tools::BrowserSnapshotTool),
        std::sync::Arc::new(browser::tools::BrowserClickTool),
        std::sync::Arc::new(browser::tools::BrowserTypeTool),
        std::sync::Arc::new(browser::tools::BrowserScrollTool),
        std::sync::Arc::new(browser::tools::BrowserScreenshotTool),
        std::sync::Arc::new(read::ReadTool::for_model(capabilities)),
        std::sync::Arc::new(write::WriteTool),
        std::sync::Arc::new(edit::EditTool),
        std::sync::Arc::new(glob::GlobTool),
        std::sync::Arc::new(grep::GrepTool),
        std::sync::Arc::new(todo::TodoWriteTool),
        std::sync::Arc::new(todo::TodoReadTool),
        std::sync::Arc::new(webfetch::WebFetchTool),
        std::sync::Arc::new(websearch::WebSearchTool),
        std::sync::Arc::new(ask_user::AskUserQuestionTool),
        std::sync::Arc::new(plan_mode::EnterPlanModeTool),
        std::sync::Arc::new(plan_mode::ExitPlanModeTool),
        std::sync::Arc::new(task_output::TaskOutputTool),
        std::sync::Arc::new(task_stop::TaskStopTool),
        std::sync::Arc::new(session_context::ReadSessionContextTool),
    ]
}

/// 从 JSON 取 string 字段（缺失时返回 Err 描述）。
pub fn required_str(input: &Value, key: &str) -> Result<String, String> {
    input
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("missing required string param `{key}`"))
}

pub fn optional_str<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(|v| v.as_str())
}

pub fn optional_u64(input: &Value, key: &str) -> Option<u64> {
    input.get(key).and_then(|v| v.as_u64())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names(tools: &[std::sync::Arc<dyn Tool>]) -> Vec<&str> {
        tools.iter().map(|tool| tool.name()).collect()
    }

    #[test]
    fn web_search_reaches_the_model_only_with_native_support() {
        let without = tools_for_model(ModelCapabilities::default());
        assert!(!names(&without).contains(&"WebSearch"));
        let with = tools_for_model(ModelCapabilities {
            supports_native_web_search: true,
            ..Default::default()
        });
        assert!(names(&with).contains(&"WebSearch"));
        // 其余工具不受影响
        assert_eq!(with.len(), without.len() + 1);
    }

    #[test]
    fn the_unbound_registry_lists_every_tool() {
        assert!(names(&default_tools()).contains(&"WebSearch"));
    }

    #[test]
    fn browser_tools_are_registered() {
        let tools = default_tools();
        let listed = names(&tools);
        for name in browser::BROWSER_TOOLS {
            assert!(listed.contains(&name), "missing {name}");
        }
    }

    #[test]
    fn required_str_missing() {
        let err = required_str(&json!({}), "path").unwrap_err();
        assert!(err.contains("path"));
    }
}
