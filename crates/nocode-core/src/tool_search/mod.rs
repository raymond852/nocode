//! 按需加载工具（原版 `core/tool/search/*`）。
//!
//! 只实现 local 模式：MCP 工具常驻注册表但不默认进请求，模型先用 ToolSearch
//! 搜索/展开定义，再用 DeferredToolCall 执行。原生 `defer_loading` /
//! `tool_reference` 模式还没移植，所以 `auto` 在支持工具调用的模型上落到 local。

pub mod search;
pub mod tools;

pub use tools::{DeferredToolCallTool, ToolSearchTool, DEFERRED_TOOL_CALL_NAME, TOOL_SEARCH_NAME};

/// 应用设置 `toolSearchMode` 的取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolSearchMode {
    #[default]
    Off,
    Auto,
    Local,
}

impl ToolSearchMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            "local" => Some(Self::Local),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Local => "local",
        }
    }

    /// 实际生效的模式：没有工具调用能力时一律关闭。
    pub fn resolve(self, supports_tool_call: bool) -> Self {
        match self {
            Self::Off => Self::Off,
            Self::Auto | Self::Local if supports_tool_call => Self::Local,
            _ => Self::Off,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parsing_and_resolution() {
        assert_eq!(ToolSearchMode::parse(" AUTO "), Some(ToolSearchMode::Auto));
        assert_eq!(ToolSearchMode::parse("native"), None);
        assert_eq!(ToolSearchMode::Off.resolve(true), ToolSearchMode::Off);
        assert_eq!(ToolSearchMode::Auto.resolve(true), ToolSearchMode::Local);
        assert_eq!(ToolSearchMode::Local.resolve(false), ToolSearchMode::Off);
    }
}
