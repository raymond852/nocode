//! 子 agent 的 MCP 范围。对应原 `runtime/methods/subagent.ts` 的 `resolveSubagentMcpAccess` 与
//! `validateSubagentMcpRequirements`：
//!
//! - 子 agent 借用父 agent 已有的连接，不管连接的生命周期
//! - profile 写了 `mcpServers` 时只拿这些 server 的工具，且它们必须已连接
//! - 写明的工具名单里点名的 MCP 工具（`mcp__server__tool`）必须在父 agent 的工具里，
//!   点名的 server（`mcp__server__*`）必须已连接
//!
//! 检查不过就不启动，错误文本逐字对齐原版。

use std::collections::HashSet;

use super::profiles::AgentProfile;
use crate::mcp::sanitize_part;

/// 父 agent 的 server 是否已连接（参数是配置名或工具名里的形式）。
pub type McpStatusProbe = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub(super) const MCP_UNAVAILABLE: &str =
    "Subagent MCP is unavailable because the parent startup snapshot is unavailable";

/// 工具名里的 server 段：`mcp__<server>__<tool>`（server 段经过 sanitize，不含 `__`）。
pub(super) fn server_of(tool_name: &str) -> Option<&str> {
    let rest = tool_name.strip_prefix("mcp__")?;
    let end = rest.find("__")?;
    Some(&rest[..end])
}

/// `mcp`（全部 MCP 工具）或 `mcp__<server>__*`（一个 server 的全部工具）。
pub(super) fn is_server_selector(name: &str) -> bool {
    name == "mcp" || (name.starts_with("mcp__") && name.ends_with("__*"))
}

/// 名单项是否选中这个工具：同名，或 server 选择器覆盖它。
pub(super) fn selects(wanted: &str, tool_name: &str) -> bool {
    if wanted == tool_name {
        return true;
    }
    if wanted == "mcp" {
        return tool_name.starts_with("mcp__");
    }
    match wanted.strip_suffix('*') {
        Some(prefix) if is_server_selector(wanted) => tool_name.starts_with(prefix),
        _ => false,
    }
}

/// `mcpServers` 限定的 server（工具名里的形式）；没写或空表 = 不限。
pub(super) fn scoped_servers(profile: &AgentProfile) -> Option<HashSet<String>> {
    let names = profile
        .mcp_servers
        .as_ref()
        .filter(|names| !names.is_empty())?;
    Some(names.iter().map(|name| sanitize_part(name)).collect())
}

/// 不属于任何 server 的工具总是放行；MCP 工具只在范围内放行。
pub(super) fn in_scope(scoped: Option<&HashSet<String>>, tool_name: &str) -> bool {
    match server_of(tool_name) {
        Some(server) => scoped.is_none_or(|servers| servers.contains(server)),
        None => true,
    }
}

/// 启动前检查。`child_tools` 是已经过滤好的子 agent 工具名。
pub(super) fn check(
    profile: &AgentProfile,
    connected: Option<&McpStatusProbe>,
    child_tools: &[String],
) -> Result<(), String> {
    if let Some(names) = profile
        .mcp_servers
        .as_ref()
        .filter(|names| !names.is_empty())
    {
        let Some(connected) = connected else {
            return Err(MCP_UNAVAILABLE.to_string());
        };
        let missing: Vec<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|name| !connected(name))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "Required MCP server is not connected: {}",
                missing.join(", ")
            ));
        }
    }
    let Some(explicit) = profile.explicit_tools() else {
        return Ok(());
    };
    let required_tools: Vec<&str> = explicit
        .iter()
        .map(String::as_str)
        .filter(|name| name.starts_with("mcp__") && !is_server_selector(name))
        .collect();
    let required_servers: Vec<&str> = explicit
        .iter()
        .filter_map(|name| {
            name.strip_prefix("mcp__")
                .and_then(|rest| rest.strip_suffix("__*"))
        })
        .collect();
    if required_tools.is_empty() && required_servers.is_empty() {
        return Ok(());
    }
    let Some(connected) = connected else {
        return Err(MCP_UNAVAILABLE.to_string());
    };
    let missing_servers: Vec<&str> = required_servers
        .into_iter()
        .filter(|server| !connected(server))
        .collect();
    if !missing_servers.is_empty() {
        return Err(format!(
            "Required MCP server is not connected: {}",
            missing_servers.join(", ")
        ));
    }
    let missing_tools: Vec<&str> = required_tools
        .into_iter()
        .filter(|name| !child_tools.iter().any(|tool| tool == name))
        .collect();
    if missing_tools.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Required MCP tool is not available in the parent startup snapshot: {}",
        missing_tools.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn profile(tools: Option<Vec<&str>>, servers: Option<Vec<&str>>) -> AgentProfile {
        AgentProfile {
            name: "a".into(),
            description: "d".into(),
            allowed_tools: tools.map(|list| list.into_iter().map(str::to_string).collect()),
            mcp_servers: servers.map(|list| list.into_iter().map(str::to_string).collect()),
            ..Default::default()
        }
    }

    fn probe(connected: &'static [&'static str]) -> McpStatusProbe {
        Arc::new(move |name: &str| connected.contains(&name))
    }

    #[test]
    fn names_and_selectors() {
        assert_eq!(server_of("mcp__github__list_issues"), Some("github"));
        assert_eq!(server_of("mcp__github"), None);
        assert_eq!(server_of("Read"), None);
        assert!(selects("mcp__github__*", "mcp__github__list_issues"));
        assert!(!selects("mcp__github__*", "mcp__gitlab__list"));
        assert!(selects("mcp", "mcp__gitlab__list"));
        assert!(!selects("mcp", "Read"));
        assert!(!selects("mcp__github__list*", "mcp__github__list_issues"));
    }

    #[test]
    fn scoped_servers_limit_only_mcp_tools() {
        let scoped = scoped_servers(&profile(None, Some(vec!["my docs"])));
        let scoped = scoped.as_ref();
        assert!(in_scope(scoped, "mcp__my_docs__search"));
        assert!(!in_scope(scoped, "mcp__github__issues"));
        assert!(in_scope(scoped, "Read"));
        assert!(scoped_servers(&profile(None, Some(vec![]))).is_none());
        assert!(in_scope(None, "mcp__github__issues"));
    }

    #[test]
    fn named_servers_must_be_connected() {
        let wants = profile(None, Some(vec!["github", "docs"]));
        assert_eq!(check(&wants, None, &[]).unwrap_err(), MCP_UNAVAILABLE);
        assert_eq!(
            check(&wants, Some(&probe(&["github"])), &[]).unwrap_err(),
            "Required MCP server is not connected: docs"
        );
        assert!(check(&wants, Some(&probe(&["github", "docs"])), &[]).is_ok());
    }

    #[test]
    fn explicit_mcp_tools_must_be_available() {
        let wants = profile(
            Some(vec!["Read", "mcp__github__issues", "mcp__docs__*"]),
            None,
        );
        let tools = vec!["Read".to_string(), "mcp__github__issues".to_string()];
        assert_eq!(check(&wants, None, &tools).unwrap_err(), MCP_UNAVAILABLE);
        assert_eq!(
            check(&wants, Some(&probe(&["github"])), &tools).unwrap_err(),
            "Required MCP server is not connected: docs"
        );
        assert_eq!(
            check(&wants, Some(&probe(&["github", "docs"])), &["Read".to_string()]).unwrap_err(),
            "Required MCP tool is not available in the parent startup snapshot: mcp__github__issues"
        );
        assert!(check(&wants, Some(&probe(&["github", "docs"])), &tools).is_ok());
        // 继承全部工具时不点名，不检查
        assert!(check(&profile(Some(vec!["*", "mcp__x__y"]), None), None, &[]).is_ok());
    }
}
