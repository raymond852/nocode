//! 权限引擎 trait 与规则引擎。
//!
//! 核心只定义接口；交互式确认由 CLI（stdin）或 serve（协议）实现。
//! [`AlwaysAllowGate`] 供测试使用；[`ModeGate`] 提供协作模式
//! （build / plan / edit / guarded / yolo，TUI / REPL / serve / web 四端共用），
//! 同时持有规则引擎（[`engine`]），前端只需实现 `check` 就能得到规则、模式与持久化。
//!
//! 工具调用流程：[`PermissionGate::evaluate`] 给出静态裁决（allow / ask / deny），
//! ask 时调用 [`PermissionGate::prompt`] 询问用户。裸闸门（测试替身）`evaluate` 返回
//! None，调用方退回 `check`。

mod bash_parse;
mod bash_policy;
mod bash_registry;
mod capability;
mod engine;
mod guarded;
pub(crate) mod memory_file;
mod rules;
mod store;
pub(crate) mod visualize_file;
mod webfetch;

use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use nocode_tools::{PermissionKind, ToolHints, UserInteraction};

pub use capability::{RiskLevel, SideEffectScope, ToolCapability};
pub(crate) use engine::RULE_USER_INTERACTION;
pub use engine::{PermissionContext, PermissionSettings, PermissionVerdict};
pub use rules::{
    default_permission_updates, PermissionRule, PermissionRuleset, PermissionUpdate, RuleBehavior,
};
pub use store::{default_session_db_path, project_id_for, ProjectRuleStore, SqliteRuleStore};

use engine::PermissionEngine;

/// 用户拒绝时回给模型的正文（原版 `PERMISSION_DENIED_BY_USER_CONTENT`，逐字）。
pub const PERMISSION_DENIED_BY_USER_CONTENT: &str = "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed.";

/// 用户拒绝文案；有反馈时附在固定句式之后（`buildPermissionDeniedContent`）。
pub fn permission_denied_content(feedback: Option<&str>) -> String {
    match feedback.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => format!(
            "{PERMISSION_DENIED_BY_USER_CONTENT} To tell you how to proceed, the user said:\n{text}"
        ),
        None => PERMISSION_DENIED_BY_USER_CONTENT.to_string(),
    }
}

/// 单次权限检查的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    /// 仅本次允许。
    Allow,
    /// 本会话内该工具始终允许。
    AllowAlways,
    /// 把建议规则写入项目规则（"Do not ask again for matching requests in this project"）。
    AllowProject,
    /// 拒绝。
    Deny,
}

/// 一次权限请求（新增方法共用的入参）。
#[derive(Debug, Clone, Copy)]
pub struct PermissionRequest<'a> {
    pub tool: &'a str,
    pub kind: PermissionKind,
    pub summary: &'a str,
    pub input: &'a Value,
    /// 工具自报的风险提示（目前只有 MCP 的 annotations）。
    pub hints: ToolHints,
    /// 这次调用的工作目录：Bash 的 git 命令算不算只读要看那里的 git 环境。不是工具调用时没有。
    pub cwd: Option<&'a std::path::Path>,
}

/// 用户的回答。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionAnswer {
    pub decision: PermissionDecision,
    /// 拒绝时附带的自由文本，转给模型（见 [`permission_denied_content`]）。
    pub feedback: Option<String>,
}

impl From<PermissionDecision> for PermissionAnswer {
    fn from(decision: PermissionDecision) -> Self {
        Self {
            decision,
            feedback: None,
        }
    }
}

#[async_trait]
pub trait PermissionGate: Send + Sync {
    async fn check(
        &self,
        tool: &str,
        kind: PermissionKind,
        summary: &str,
        detail: &Value,
    ) -> PermissionDecision;

    /// 会话内放行记忆（REPL 的 "always allow <tool>"）。
    fn grant_session(&self, tool: &str) {
        let _ = (tool,);
    }

    /// Deny 时附带给模型看的说明（如 plan 模式只读提示）；None = 通用拒绝文案。
    fn deny_notice(&self, _tool: &str, _kind: PermissionKind) -> Option<String> {
        None
    }

    /// 当前是否处于 plan 模式（决定计划提醒）。
    fn plan_active(&self) -> bool {
        false
    }

    /// 通向用户的提问与计划审批端口。闸门本来就是这条通道（原版的答案也由权限组件收集），
    /// `build_agent` 从这里取，前端不用另外传。None = 没有用户，相关工具返回明确错误。
    fn interaction(&self) -> Option<Arc<dyn UserInteraction>> {
        None
    }

    /// 静态裁决。None = 该闸门没有规则引擎，调用方直接走 `check`。
    fn evaluate(&self, _request: &PermissionRequest<'_>) -> Option<PermissionVerdict> {
        None
    }

    /// 按指定的协作模式静态裁决（子代理声明了自己的模式，见 [`FixedModeGate`]）。
    /// None = 该闸门没有规则引擎。
    fn evaluate_in_mode(
        &self,
        _mode: CollabMode,
        _request: &PermissionRequest<'_>,
    ) -> Option<PermissionVerdict> {
        None
    }

    /// 询问用户（`evaluate` 给出 ask 之后）。默认转给 `check`；要收集拒绝反馈的前端可覆盖。
    async fn prompt(
        &self,
        request: &PermissionRequest<'_>,
        _verdict: &PermissionVerdict,
    ) -> PermissionAnswer {
        self.check(request.tool, request.kind, request.summary, request.input)
            .await
            .into()
    }

    /// 把规则更新写进项目规则（落盘）。
    fn apply_updates(&self, _updates: &[PermissionUpdate]) -> Result<(), String> {
        Ok(())
    }

    /// 协作模式名（hook 入参 `mode`）。
    fn mode_name(&self) -> &'static str {
        CollabMode::default().as_str()
    }

    /// 这条路径被 deny 规则挡住读取（ask 不算）。压缩补回文件时不弹确认，按它跳过。
    fn read_denied(&self, path: &str) -> bool {
        let input = serde_json::json!({ "file_path": path });
        let request = PermissionRequest {
            tool: "Read",
            kind: PermissionKind::ReadOnly,
            summary: path,
            input: &input,
            hints: ToolHints::default(),
            cwd: None,
        };
        self.evaluate(&request)
            .is_some_and(|verdict| verdict.behavior == RuleBehavior::Deny)
    }

    /// 组装时注入工作区信息（项目规则、用户权限设置）。
    fn attach(&self, _context: &PermissionContext) {}
}

/// 全部放行（测试 / 组装兜底）。
pub struct AlwaysAllowGate;

#[async_trait]
impl PermissionGate for AlwaysAllowGate {
    async fn check(
        &self,
        _tool: &str,
        _kind: PermissionKind,
        _summary: &str,
        _detail: &Value,
    ) -> PermissionDecision {
        PermissionDecision::Allow
    }

    fn mode_name(&self) -> &'static str {
        CollabMode::Yolo.as_str()
    }
}

/// 协作模式。
///
/// - `build`：只读放行，有副作用的工具询问；
/// - `plan`：只读——允许只读工具、非破坏性 MCP 与显式声明的会话能力，其余拒绝；
/// - `edit`：工作区文件编辑放行，其余同 build；
/// - `guarded`：以 yolo 为基线，危险命令走一次性确认；
/// - `yolo`：全部放行（CLI `-y` 等价）；
/// - `auto`：保留值，一律拒绝。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CollabMode {
    /// 默认：有副作用的工具逐次询问。
    #[default]
    Build,
    /// 只读：写 / 执行类工具直接拒绝。
    Plan,
    /// 编辑：文件编辑免询问。
    Edit,
    /// 全部放行。
    Yolo,
    /// yolo 基线 + 危险命令一次性确认。
    Guarded,
    /// 保留：原版未实现，所有工具拒绝。
    Auto,
}

impl CollabMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            CollabMode::Build => "build",
            CollabMode::Plan => "plan",
            CollabMode::Edit => "edit",
            CollabMode::Yolo => "yolo",
            CollabMode::Guarded => "guarded",
            CollabMode::Auto => "auto",
        }
    }
}

impl std::fmt::Display for CollabMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for CollabMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "build" => Ok(CollabMode::Build),
            "plan" => Ok(CollabMode::Plan),
            "edit" => Ok(CollabMode::Edit),
            "yolo" => Ok(CollabMode::Yolo),
            "guarded" => Ok(CollabMode::Guarded),
            "auto" => Ok(CollabMode::Auto),
            other => Err(format!(
                "unknown mode `{other}`; expected one of: build | plan | edit | guarded | yolo"
            )),
        }
    }
}

/// 协作模式闸门：置于 gate 链最外层，内层仍是常规询问链
/// （如 [`AllowlistGate`] → 交互式闸门）。模式可运行时切换（session.set_mode）。
///
/// 规则引擎也在这里：`evaluate` 给出静态裁决，只有 ask 才进入内层询问链。
pub struct ModeGate<G> {
    inner: G,
    mode: Mutex<CollabMode>,
    engine: PermissionEngine,
}

impl<G> ModeGate<G> {
    #[cfg(test)]
    pub fn new(inner: G) -> Self {
        Self::with_mode(inner, CollabMode::default())
    }

    pub fn with_mode(inner: G, mode: CollabMode) -> Self {
        Self {
            inner,
            mode: Mutex::new(mode),
            engine: PermissionEngine::default(),
        }
    }

    pub fn mode(&self) -> CollabMode {
        *self.mode.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn set_mode(&self, mode: CollabMode) {
        *self.mode.lock().unwrap_or_else(|p| p.into_inner()) = mode;
    }
}

#[async_trait]
impl<G: PermissionGate> PermissionGate for ModeGate<G> {
    async fn check(
        &self,
        tool: &str,
        kind: PermissionKind,
        summary: &str,
        detail: &Value,
    ) -> PermissionDecision {
        let request = PermissionRequest {
            tool,
            kind,
            summary,
            input: detail,
            hints: ToolHints::default(),
            cwd: None,
        };
        let verdict = self.engine.evaluate(self.mode(), &request);
        match verdict.behavior {
            RuleBehavior::Allow => PermissionDecision::Allow,
            RuleBehavior::Deny => PermissionDecision::Deny,
            RuleBehavior::Ask => self.inner.prompt(&request, &verdict).await.decision,
        }
    }

    fn evaluate(&self, request: &PermissionRequest<'_>) -> Option<PermissionVerdict> {
        Some(self.engine.evaluate(self.mode(), request))
    }

    fn evaluate_in_mode(
        &self,
        mode: CollabMode,
        request: &PermissionRequest<'_>,
    ) -> Option<PermissionVerdict> {
        Some(self.engine.evaluate(mode, request))
    }

    async fn prompt(
        &self,
        request: &PermissionRequest<'_>,
        verdict: &PermissionVerdict,
    ) -> PermissionAnswer {
        self.inner.prompt(request, verdict).await
    }

    fn apply_updates(&self, updates: &[PermissionUpdate]) -> Result<(), String> {
        self.engine.apply_updates(updates)
    }

    fn mode_name(&self) -> &'static str {
        self.mode().as_str()
    }

    fn attach(&self, context: &PermissionContext) {
        self.engine.attach(context);
    }

    fn grant_session(&self, tool: &str) {
        self.engine.grant_session(tool);
        self.inner.grant_session(tool);
    }

    fn deny_notice(&self, _tool: &str, kind: PermissionKind) -> Option<String> {
        plan_deny_notice(self.mode(), kind)
    }

    fn plan_active(&self) -> bool {
        self.mode() == CollabMode::Plan
    }

    fn interaction(&self) -> Option<Arc<dyn UserInteraction>> {
        self.inner.interaction()
    }
}

/// plan 模式拒绝写入、执行类工具时给模型的说明。
fn plan_deny_notice(mode: CollabMode, kind: PermissionKind) -> Option<String> {
    (mode == CollabMode::Plan && kind != PermissionKind::ReadOnly).then(|| {
        "plan 模式为只读：写入/执行类工具已被拒绝；切换到 build/edit/yolo 模式后可执行".to_string()
    })
}

/// 声明了自己权限模式的子代理：静态裁决按这个模式算，规则、会话放行和询问链仍走父会话的闸门，
/// 要问用户时出现在父会话里（原版子运行时按 `resolveSubagentPermissionMode` 的结果建执行状态）。
pub struct FixedModeGate {
    parent: Arc<dyn PermissionGate>,
    mode: CollabMode,
}

impl FixedModeGate {
    pub fn new(parent: Arc<dyn PermissionGate>, mode: CollabMode) -> Self {
        Self { parent, mode }
    }
}

#[async_trait]
impl PermissionGate for FixedModeGate {
    async fn check(
        &self,
        tool: &str,
        kind: PermissionKind,
        summary: &str,
        detail: &Value,
    ) -> PermissionDecision {
        let request = PermissionRequest {
            tool,
            kind,
            summary,
            input: detail,
            hints: ToolHints::default(),
            cwd: None,
        };
        let Some(verdict) = self.evaluate(&request) else {
            return self.parent.check(tool, kind, summary, detail).await;
        };
        match verdict.behavior {
            RuleBehavior::Allow => PermissionDecision::Allow,
            RuleBehavior::Deny => PermissionDecision::Deny,
            RuleBehavior::Ask => self.parent.prompt(&request, &verdict).await.decision,
        }
    }

    fn evaluate(&self, request: &PermissionRequest<'_>) -> Option<PermissionVerdict> {
        self.parent.evaluate_in_mode(self.mode, request)
    }

    fn evaluate_in_mode(
        &self,
        mode: CollabMode,
        request: &PermissionRequest<'_>,
    ) -> Option<PermissionVerdict> {
        self.parent.evaluate_in_mode(mode, request)
    }

    async fn prompt(
        &self,
        request: &PermissionRequest<'_>,
        verdict: &PermissionVerdict,
    ) -> PermissionAnswer {
        self.parent.prompt(request, verdict).await
    }

    fn apply_updates(&self, updates: &[PermissionUpdate]) -> Result<(), String> {
        self.parent.apply_updates(updates)
    }

    fn mode_name(&self) -> &'static str {
        self.mode.as_str()
    }

    fn grant_session(&self, tool: &str) {
        self.parent.grant_session(tool);
    }

    fn deny_notice(&self, _tool: &str, kind: PermissionKind) -> Option<String> {
        plan_deny_notice(self.mode, kind)
    }

    fn plan_active(&self) -> bool {
        self.mode == CollabMode::Plan
    }

    fn interaction(&self) -> Option<Arc<dyn UserInteraction>> {
        self.parent.interaction()
    }
}

/// 会话级放行名单 + 委托内层询问（只读工具自动放行）。
pub struct AllowlistGate<G> {
    pub inner: G,
    pub session_allow: Mutex<HashSet<String>>,
}

impl<G> AllowlistGate<G> {
    pub fn new(inner: G) -> Self {
        Self {
            inner,
            session_allow: Mutex::new(HashSet::new()),
        }
    }
}

#[async_trait]
impl<G: PermissionGate> PermissionGate for AllowlistGate<G> {
    async fn check(
        &self,
        tool: &str,
        kind: PermissionKind,
        summary: &str,
        detail: &Value,
    ) -> PermissionDecision {
        if kind == PermissionKind::ReadOnly {
            return PermissionDecision::Allow;
        }
        if self
            .session_allow
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(tool)
        {
            return PermissionDecision::Allow;
        }
        self.inner.check(tool, kind, summary, detail).await
    }

    fn evaluate(&self, request: &PermissionRequest<'_>) -> Option<PermissionVerdict> {
        self.inner.evaluate(request)
    }

    /// 引擎已经判定要问：只读 kind 不再自动放行；名单命中可免问，
    /// 但一次性确认与 alwaysAsk 必须真的到达用户。
    async fn prompt(
        &self,
        request: &PermissionRequest<'_>,
        verdict: &PermissionVerdict,
    ) -> PermissionAnswer {
        let listed = self
            .session_allow
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(request.tool);
        if listed && !verdict.user_once && !verdict.always_ask {
            return PermissionDecision::Allow.into();
        }
        self.inner.prompt(request, verdict).await
    }

    fn apply_updates(&self, updates: &[PermissionUpdate]) -> Result<(), String> {
        self.inner.apply_updates(updates)
    }

    fn mode_name(&self) -> &'static str {
        self.inner.mode_name()
    }

    fn attach(&self, context: &PermissionContext) {
        self.inner.attach(context);
    }

    fn grant_session(&self, tool: &str) {
        self.session_allow
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(tool.to_string());
    }

    fn deny_notice(&self, tool: &str, kind: PermissionKind) -> Option<String> {
        self.inner.deny_notice(tool, kind)
    }

    fn plan_active(&self) -> bool {
        self.inner.plan_active()
    }

    fn interaction(&self) -> Option<Arc<dyn UserInteraction>> {
        self.inner.interaction()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct DenyGate;
    #[async_trait]
    impl PermissionGate for DenyGate {
        async fn check(
            &self,
            _: &str,
            _: PermissionKind,
            _: &str,
            _: &Value,
        ) -> PermissionDecision {
            PermissionDecision::Deny
        }
    }

    #[tokio::test]
    async fn readonly_auto_allows() {
        let gate = AllowlistGate::new(DenyGate);
        assert_eq!(
            gate.check("read", PermissionKind::ReadOnly, "", &json!({}))
                .await,
            PermissionDecision::Allow
        );
    }

    #[tokio::test]
    async fn write_delegates_then_session_grant() {
        let gate = AllowlistGate::new(DenyGate);
        assert_eq!(
            gate.check("write", PermissionKind::Write, "", &json!({}))
                .await,
            PermissionDecision::Deny
        );
        gate.grant_session("write");
        assert_eq!(
            gate.check("write", PermissionKind::Write, "", &json!({}))
                .await,
            PermissionDecision::Allow
        );
    }

    #[tokio::test]
    async fn always_allow() {
        let gate = AlwaysAllowGate;
        assert_eq!(
            gate.check("bash", PermissionKind::Execute, "", &json!({}))
                .await,
            PermissionDecision::Allow
        );
    }

    #[tokio::test]
    async fn plan_mode_denies_write_and_execute() {
        let gate = ModeGate::with_mode(DenyGate, CollabMode::Plan);
        // 只读放行（不进内层也无所谓——只读本就免询问）
        assert_eq!(
            gate.check("read", PermissionKind::ReadOnly, "", &json!({}))
                .await,
            PermissionDecision::Allow
        );
        // 写 / 执行直接拒绝，且附带 plan 只读说明
        assert_eq!(
            gate.check("write", PermissionKind::Write, "", &json!({}))
                .await,
            PermissionDecision::Deny
        );
        assert_eq!(
            gate.check("bash", PermissionKind::Execute, "", &json!({}))
                .await,
            PermissionDecision::Deny
        );
        let notice = gate.deny_notice("write", PermissionKind::Write).unwrap();
        assert!(notice.contains("plan 模式为只读"), "{notice}");
        assert!(gate.deny_notice("read", PermissionKind::ReadOnly).is_none());
    }

    #[tokio::test]
    async fn yolo_allows_all_without_asking_inner() {
        let gate = ModeGate::with_mode(DenyGate, CollabMode::Yolo);
        for kind in [
            PermissionKind::ReadOnly,
            PermissionKind::Write,
            PermissionKind::Execute,
        ] {
            assert_eq!(
                gate.check("any", kind, "", &json!({})).await,
                PermissionDecision::Allow
            );
        }
    }

    #[tokio::test]
    async fn build_and_edit_delegate_to_inner() {
        let gate = ModeGate::new(DenyGate);
        assert_eq!(gate.mode(), CollabMode::Build);
        assert_eq!(
            gate.check("bash", PermissionKind::Execute, "", &json!({}))
                .await,
            PermissionDecision::Deny
        );
        gate.set_mode(CollabMode::Edit);
        assert_eq!(
            gate.check("bash", PermissionKind::Execute, "", &json!({}))
                .await,
            PermissionDecision::Deny
        );
        // 切到 yolo 后同一工具放行
        gate.set_mode(CollabMode::Yolo);
        assert_eq!(
            gate.check("bash", PermissionKind::Execute, "", &json!({}))
                .await,
            PermissionDecision::Allow
        );
    }

    #[tokio::test]
    async fn grant_session_passes_through_to_inner() {
        // 会话级放行名单沿用 AllowlistGate::grant_session，经 ModeGate 透传
        let gate = ModeGate::new(AllowlistGate::new(DenyGate));
        assert_eq!(
            gate.check("write", PermissionKind::Write, "", &json!({}))
                .await,
            PermissionDecision::Deny
        );
        gate.grant_session("write");
        assert_eq!(
            gate.check("write", PermissionKind::Write, "", &json!({}))
                .await,
            PermissionDecision::Allow
        );
    }

    #[tokio::test]
    async fn guarded_prompt_reaches_the_user_past_the_session_list() {
        let gate = ModeGate::with_mode(AllowlistGate::new(DenyGate), CollabMode::Guarded);
        gate.grant_session("Bash");
        let input = json!({"command": "rm -rf /"});
        let request = PermissionRequest {
            tool: "Bash",
            kind: PermissionKind::Execute,
            summary: "",
            input: &input,
            hints: ToolHints::default(),
            cwd: None,
        };
        let verdict = gate.evaluate(&request).unwrap();
        assert!(verdict.user_once);
        assert_eq!(
            gate.prompt(&request, &verdict).await.decision,
            PermissionDecision::Deny
        );
    }

    #[tokio::test]
    async fn engine_ask_on_a_read_only_kind_is_not_auto_allowed() {
        let gate = ModeGate::new(AllowlistGate::new(DenyGate));
        let decision = gate
            .check(
                "WebFetch",
                PermissionKind::ReadOnly,
                "",
                &json!({"url": "https://a.test"}),
            )
            .await;
        assert_eq!(decision, PermissionDecision::Deny);
    }

    #[tokio::test]
    async fn mode_name_passes_through_the_chain() {
        let gate = ModeGate::with_mode(AllowlistGate::new(DenyGate), CollabMode::Guarded);
        assert_eq!(gate.mode_name(), "guarded");
        assert_eq!(AlwaysAllowGate.mode_name(), "yolo");
        assert_eq!(DenyGate.mode_name(), "build");
    }

    #[tokio::test]
    async fn bare_gates_have_no_engine() {
        let input = json!({});
        let request = PermissionRequest {
            tool: "x",
            kind: PermissionKind::Write,
            summary: "",
            input: &input,
            hints: ToolHints::default(),
            cwd: None,
        };
        assert!(DenyGate.evaluate(&request).is_none());
        assert!(AllowlistGate::new(DenyGate).evaluate(&request).is_none());
    }

    #[tokio::test]
    async fn plan_allows_mcp_tools_now() {
        let gate = ModeGate::with_mode(DenyGate, CollabMode::Plan);
        assert_eq!(
            gate.check("mcp__s__t", PermissionKind::Execute, "", &json!({}))
                .await,
            PermissionDecision::Allow
        );
    }

    #[test]
    fn plan_rejects_destructive_mcp_tools() {
        let gate = ModeGate::with_mode(DenyGate, CollabMode::Plan);
        let input = json!({});
        let destructive = PermissionRequest {
            tool: "mcp__s__delete",
            kind: PermissionKind::Execute,
            summary: "",
            input: &input,
            hints: ToolHints {
                read_only: false,
                destructive: true,
            },
            cwd: None,
        };
        let verdict = gate.evaluate(&destructive).unwrap();
        assert_eq!(verdict.behavior, RuleBehavior::Deny);
        assert_eq!(verdict.risk_level, RiskLevel::High);

        let plain = PermissionRequest {
            hints: ToolHints::default(),
            ..destructive
        };
        assert_eq!(gate.evaluate(&plain).unwrap().behavior, RuleBehavior::Allow);
    }

    #[test]
    fn denial_text_is_verbatim_and_keeps_feedback() {
        assert!(permission_denied_content(None)
            .starts_with("The user doesn't want to proceed with this tool use."));
        assert_eq!(
            permission_denied_content(Some("  ")),
            PERMISSION_DENIED_BY_USER_CONTENT
        );
        let with_feedback = permission_denied_content(Some(" use rg instead "));
        assert!(with_feedback.ends_with(
            "wait for the user to tell you how to proceed. To tell you how to proceed, the user said:\nuse rg instead"
        ));
    }

    #[test]
    fn mode_parse_roundtrip() {
        for s in ["build", "plan", "edit", "yolo", "guarded", "auto", " PLAN "] {
            let m: CollabMode = s.parse().unwrap();
            assert_eq!(m.as_str(), s.trim().to_ascii_lowercase());
        }
        assert!("bogus".parse::<CollabMode>().is_err());
        assert_eq!(CollabMode::default(), CollabMode::Build);
    }
}
