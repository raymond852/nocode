//! 工具权限能力：把工具名 + [`PermissionKind`] 还原成原版的能力标记。
//!
//! 原版每个工具自带 metadata（readOnly / destructive / sideEffectScope / riskLevel /
//! needsApproval / permission 名）。Rust 的 [`nocode_tools::Tool`] 只暴露
//! [`PermissionKind`]，所以这里按规范工具名查表（Bash、Read、Write…），其余工具（MCP、
//! 尚未改名的小写工具）按 kind 回落到原版 `resolveCapability` 的默认值。

use serde_json::Value;

use nocode_tools::PermissionKind;

/// 风险等级（对齐原版 `RiskLevel`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RiskLevel {
    Low,
    #[default]
    Medium,
    High,
    Critical,
}

/// 副作用范围（对齐原版 `ModelToolSideEffectScope`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SideEffectScope {
    None,
    #[default]
    Workspace,
    Network,
    System,
    Session,
    UserInteraction,
}

/// 一次调用解析后的权限能力。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolCapability {
    pub allowed_in_plan_mode: bool,
    pub always_ask: bool,
    pub read_only: bool,
    pub destructive: bool,
    pub requires_user_interaction: bool,
    pub side_effect_scope: SideEffectScope,
    pub risk_level: RiskLevel,
    pub needs_approval: bool,
    /// 原版 `permission.permission`（"edit" / "mcp" / "bash"…）。
    pub permission_name: Option<&'static str>,
    /// guarded 模式下命中的危险命令规则号（`safety.bash.*`）。
    pub user_approval_rule: Option<String>,
}

/// MCP 工具名前缀（与 `crate::mcp::TOOL_PREFIX` 一致）。
const MCP_PREFIX: &str = "mcp__";

impl ToolCapability {
    fn table(
        permission_name: Option<&'static str>,
        read_only: bool,
        side_effect_scope: SideEffectScope,
        risk_level: RiskLevel,
        needs_approval: bool,
    ) -> Self {
        Self {
            read_only,
            side_effect_scope,
            risk_level,
            needs_approval,
            permission_name,
            ..Default::default()
        }
    }

    /// 只读 Bash 的运行时覆盖：免审批、低风险、无副作用。
    fn bash_read_only() -> Self {
        Self::table(
            Some("bash"),
            true,
            SideEffectScope::None,
            RiskLevel::Low,
            false,
        )
    }

    #[cfg(test)]
    pub fn resolve(tool: &str, kind: PermissionKind) -> Self {
        Self::resolve_with_hints(tool, kind, nocode_tools::ToolHints::default())
    }

    /// 按工具名、本次调用的 kind 与工具自报的风险提示解析能力。
    ///
    /// `kind` 来自 `Tool::permission_for`：Bash 经此表达「只读命令」的运行时判定。
    pub fn resolve_with_hints(
        tool: &str,
        kind: PermissionKind,
        hints: nocode_tools::ToolHints,
    ) -> Self {
        use RiskLevel::{High, Low, Medium};
        use SideEffectScope as S;
        let mut capability = match tool {
            "Read" => Self::table(Some("read"), true, S::None, Low, false),
            "Glob" | "Grep" => Self::table(Some("read"), true, S::None, Low, false),
            "TodoRead" => Self::table(Some("todo.read"), true, S::None, Low, false),
            "TodoWrite" => Self::table(Some("todo.write"), true, S::Session, Low, false),
            "Skill" => Self::table(Some("skill"), true, S::Session, Low, false),
            "Agent" | "Task" => Self::table(Some("subagent"), true, S::Session, Low, false),
            "SendMessage" => Self::table(Some("agent.message.send"), false, S::Session, Low, false),
            "RespondToCoordinator" => Self {
                allowed_in_plan_mode: true,
                ..Self::table(Some("agent.message.respond"), false, S::Session, Low, false)
            },
            "WebSearch" => Self::table(Some("websearch"), true, S::Network, Low, false),
            "WebFetch" => Self::table(Some("webfetch"), true, S::Network, Medium, true),
            "Write" | "Edit" | "ApplyPatch" => {
                Self::table(Some("edit"), false, S::Workspace, Medium, true)
            }
            "Bash" if kind == PermissionKind::ReadOnly => Self::bash_read_only(),
            "Bash" => Self::table(Some("bash"), false, S::System, High, true),
            "CronCreate" => {
                Self::table(Some("automation.create"), false, S::Workspace, Medium, true)
            }
            "CronList" => Self::table(Some("automation.read"), true, S::None, Low, false),
            "CronUpdate" => {
                Self::table(Some("automation.update"), false, S::Workspace, Medium, true)
            }
            "CronDelete" => Self {
                destructive: true,
                ..Self::table(Some("automation.delete"), false, S::Workspace, Medium, true)
            },
            "CronPauseSelf" => {
                Self::table(Some("automation.pause"), false, S::Workspace, Low, false)
            }
            "AskUserQuestion" => Self {
                requires_user_interaction: true,
                ..Self::table(
                    Some("userInteraction.askQuestion"),
                    true,
                    S::UserInteraction,
                    Low,
                    true,
                )
            },
            "EnterPlanMode" => Self::table(Some("plan.enter"), false, S::Session, Low, false),
            "ExitPlanMode" => Self {
                requires_user_interaction: true,
                ..Self::table(Some("plan.exit"), false, S::Session, Low, true)
            },
            _ if tool.starts_with(MCP_PREFIX) => {
                let read_only = kind == PermissionKind::ReadOnly;
                let risk = if read_only { Low } else { Medium };
                Self::table(Some("mcp"), read_only, S::Network, risk, true)
            }
            _ => Self::from_kind(kind),
        };
        // MCP server 的 annotations 只能收紧、不能放宽审批；plan 模式靠 destructive
        // 拒绝破坏性工具，hook 的 riskLevel 也据此变成 High。
        if tool.starts_with(MCP_PREFIX) {
            capability.destructive = hints.destructive;
            capability.read_only = hints.read_only && !hints.destructive;
            if hints.destructive {
                capability.risk_level = High;
                capability.needs_approval = true;
            } else if hints.read_only {
                capability.risk_level = Low;
            }
        }
        capability
    }

    /// 未知工具：只有 kind 可依，对应原版 `resolveCapability` 的默认值。
    fn from_kind(kind: PermissionKind) -> Self {
        let read_only = kind == PermissionKind::ReadOnly;
        Self {
            read_only,
            side_effect_scope: if read_only {
                SideEffectScope::None
            } else {
                SideEffectScope::Workspace
            },
            risk_level: if read_only {
                RiskLevel::Low
            } else {
                RiskLevel::Medium
            },
            needs_approval: !read_only,
            ..Default::default()
        }
    }
}

/// Bash 入参的 `command`。
pub(super) fn bash_command(input: &Value) -> Option<&str> {
    input.get("command").and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_names_use_the_metadata_table() {
        let write = ToolCapability::resolve("Write", PermissionKind::Write);
        assert_eq!(write.permission_name, Some("edit"));
        assert_eq!(write.side_effect_scope, SideEffectScope::Workspace);
        assert!(write.needs_approval && !write.read_only);

        let fetch = ToolCapability::resolve("WebFetch", PermissionKind::Execute);
        assert!(fetch.read_only && fetch.needs_approval);
        assert_eq!(fetch.side_effect_scope, SideEffectScope::Network);

        let bash = ToolCapability::resolve("Bash", PermissionKind::Execute);
        assert_eq!(bash.risk_level, RiskLevel::High);
        assert_eq!(bash.side_effect_scope, SideEffectScope::System);
    }

    #[test]
    fn read_only_bash_is_low_risk_without_approval() {
        let bash = ToolCapability::resolve("Bash", PermissionKind::ReadOnly);
        assert!(bash.read_only && !bash.needs_approval);
        assert_eq!(bash.risk_level, RiskLevel::Low);
        assert_eq!(bash.side_effect_scope, SideEffectScope::None);
    }

    #[test]
    fn cron_tools_use_the_metadata_table() {
        let create = ToolCapability::resolve("CronCreate", PermissionKind::Write);
        assert_eq!(create.permission_name, Some("automation.create"));
        assert!(create.needs_approval && !create.read_only && !create.destructive);

        let list = ToolCapability::resolve("CronList", PermissionKind::ReadOnly);
        assert_eq!(list.permission_name, Some("automation.read"));
        assert!(list.read_only && !list.needs_approval);
        assert_eq!(list.side_effect_scope, SideEffectScope::None);

        let delete = ToolCapability::resolve("CronDelete", PermissionKind::Write);
        assert!(delete.destructive && delete.needs_approval);

        let pause = ToolCapability::resolve("CronPauseSelf", PermissionKind::Write);
        assert_eq!(pause.permission_name, Some("automation.pause"));
        assert_eq!(pause.risk_level, RiskLevel::Low);
        assert_eq!(pause.side_effect_scope, SideEffectScope::Workspace);
        assert!(!pause.needs_approval && !pause.read_only);
    }

    #[test]
    fn unknown_tools_fall_back_on_the_kind() {
        let read = ToolCapability::resolve("custom", PermissionKind::ReadOnly);
        assert!(read.read_only && !read.needs_approval);
        let exec = ToolCapability::resolve("custom", PermissionKind::Execute);
        assert!(!exec.read_only && exec.needs_approval);
        assert_eq!(exec.side_effect_scope, SideEffectScope::Workspace);
        assert_eq!(exec.risk_level, RiskLevel::Medium);
    }

    #[test]
    fn mcp_tools_are_marked_for_plan_mode() {
        let mcp = ToolCapability::resolve("mcp__srv__call", PermissionKind::Execute);
        assert_eq!(mcp.permission_name, Some("mcp"));
        assert_eq!(mcp.side_effect_scope, SideEffectScope::Network);
        assert!(!mcp.destructive && mcp.needs_approval);
    }
}
