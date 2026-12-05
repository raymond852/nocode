//! 权限规则引擎：`PermissionService.checkPermission` 的移植。
//!
//! 判定顺序（与原版逐条对应）：plan 切换 → 用户交互工具 → guarded 危险命令 → alwaysAsk →
//! yolo/guarded 放行 → auto 保留拒绝 → disallowedTools → 项目 deny → 项目 ask → plan 策略 →
//! 项目 allow → WebFetch 预批 → allowedTools → edit/build 模式。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use serde::Deserialize;
use serde_json::Value;

use super::bash_policy::BashRulePolicy;
use super::capability::{bash_command, RiskLevel, SideEffectScope, ToolCapability};
use super::guarded::match_dangerous_command;
use super::rules::{
    default_permission_updates, matches_rule_content, matches_rule_tool_name, rule_subjects,
    PermissionRule, PermissionRuleset, PermissionUpdate, RuleBehavior,
};
use super::store::{default_session_db_path, project_id_for, ProjectRuleStore, SqliteRuleStore};
use super::webfetch::is_preapproved_url;
use super::{CollabMode, PermissionRequest};

/// 用户配置 `permission{allowedTools,disallowedTools,autoApproveHighRisk}`。
///
/// `mode` 由前端决定初始模式，不走这里；`allowMediumRiskInAuto` 随 auto 模式一起保留未实现。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PermissionSettings {
    pub allowed_tools: HashSet<String>,
    pub disallowed_tools: HashSet<String>,
    pub auto_approve_high_risk: bool,
}

/// 接入规则引擎所需的工作区信息（组装时经 `PermissionGate::attach` 注入）。
#[derive(Debug, Clone, Default)]
pub struct PermissionContext {
    /// 项目目录：决定 project id。
    pub project_dir: PathBuf,
    pub settings: PermissionSettings,
    /// `storage.sessionDbPath` 覆盖；None 用默认库路径。
    pub session_db_path: Option<PathBuf>,
}

/// 工具自己带用户交互（提问、计划审批）时的规则号。
pub(crate) const RULE_USER_INTERACTION: &str = "tool.userInteraction";

/// 静态裁决结果（原版 `PermissionDecisionResult`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionVerdict {
    pub behavior: RuleBehavior,
    pub rule_id: String,
    pub reason: Option<String>,
    pub risk_level: RiskLevel,
    pub side_effect_scope: SideEffectScope,
    /// ask 来自工具自报的 alwaysAsk：PreToolUse 的 allow 不能抹掉这道确认。
    pub always_ask: bool,
    /// 一次性确认（guarded 危险命令）：不得产生会话或项目授权。
    pub user_once: bool,
    /// 「不再询问」时写入项目规则的建议更新。
    pub suggested_updates: Vec<PermissionUpdate>,
}

/// 一次判定的全部输入。
struct CheckInput<'a> {
    tool: &'a str,
    input: &'a Value,
    mode: CollabMode,
    capability: &'a ToolCapability,
    project_rules: Option<&'a PermissionRuleset>,
    session_rules: &'a PermissionRuleset,
    settings: &'a PermissionSettings,
    rule_policy: Option<&'a BashRulePolicy>,
}

impl CheckInput<'_> {
    fn verdict(&self, behavior: RuleBehavior, rule_id: &str, reason: String) -> PermissionVerdict {
        PermissionVerdict {
            behavior,
            rule_id: rule_id.to_string(),
            reason: Some(reason),
            risk_level: self.capability.risk_level,
            side_effect_scope: self.capability.side_effect_scope,
            always_ask: self.capability.always_ask,
            user_once: false,
            suggested_updates: Vec::new(),
        }
    }

    fn allow(&self, rule_id: &str, reason: impl Into<String>) -> PermissionVerdict {
        self.verdict(RuleBehavior::Allow, rule_id, reason.into())
    }

    fn ask(&self, rule_id: &str, reason: impl Into<String>) -> PermissionVerdict {
        self.verdict(RuleBehavior::Ask, rule_id, reason.into())
    }

    fn deny(&self, rule_id: &str, reason: impl Into<String>) -> PermissionVerdict {
        self.verdict(RuleBehavior::Deny, rule_id, reason.into())
    }

    fn deny_disallowed(&self) -> PermissionVerdict {
        self.deny(
            "rule.disallowedTools",
            format!("Tool {} is explicitly disallowed", self.tool),
        )
    }

    fn deny_project(&self) -> PermissionVerdict {
        self.deny(
            "rule.project.deny",
            format!("Tool {} is denied by project permission rules", self.tool),
        )
    }

    fn deny_auto(&self) -> PermissionVerdict {
        self.deny(
            "mode.auto.unimplemented",
            "Auto mode is reserved but not implemented yet",
        )
    }

    fn matches_rules(&self, ruleset: Option<&PermissionRuleset>, behavior: RuleBehavior) -> bool {
        let Some(ruleset) = ruleset else {
            return false;
        };
        let tool_rules: Vec<&PermissionRule> = ruleset
            .rules(behavior)
            .iter()
            .filter(|rule| matches_rule_tool_name(&rule.tool_name, self.tool))
            .collect();
        if tool_rules.is_empty() {
            return false;
        }
        if let Some(policy) = self.rule_policy {
            return policy.evaluate(behavior, &tool_rules);
        }
        tool_rules.iter().any(|rule| self.matches_rule(rule))
    }

    fn matches_rule(&self, rule: &PermissionRule) -> bool {
        let Some(content) = rule.content() else {
            return true;
        };
        rule_subjects(self.input, self.tool)
            .iter()
            .any(|subject| matches_rule_content(subject, content))
    }

    fn is_preapproved_webfetch(&self) -> bool {
        self.tool == "WebFetch"
            && self
                .input
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(is_preapproved_url)
    }

    /// needsApproval=false 越不过 build/edit 对 workspace 副作用的通用询问，无人值守的执行轮会停在
    /// 审批上。这个工具没有模型可控的 id，只能暂停 Host 为本轮注入、用户可恢复的任务。
    fn is_preapproved_pause_self(&self) -> bool {
        let capability = self.capability;
        self.tool == "CronPauseSelf"
            && capability.permission_name == Some("automation.pause")
            && capability.side_effect_scope == SideEffectScope::Workspace
            && capability.risk_level == RiskLevel::Low
            && !capability.destructive
            && !capability.needs_approval
    }

    fn check_always_ask(&self) -> PermissionVerdict {
        if self.mode == CollabMode::Auto {
            return self.deny_auto();
        }
        if self.settings.disallowed_tools.contains(self.tool) {
            return self.deny_disallowed();
        }
        if self.matches_rules(self.project_rules, RuleBehavior::Deny) {
            return self.deny_project();
        }
        if self.matches_rules(Some(self.session_rules), RuleBehavior::Allow) {
            return self.allow(
                "rule.session.allow",
                format!("Tool {} was allowed for this session", self.tool),
            );
        }
        self.ask(
            "tool.alwaysAsk",
            format!("Tool {} always requires explicit approval", self.tool),
        )
    }

    fn check_plan_mode(&self) -> PermissionVerdict {
        let capability = self.capability;
        if capability.read_only && !capability.destructive {
            return self.allow(
                "mode.plan.readOnly",
                "Plan mode allows read-only tool execution",
            );
        }
        if capability.permission_name == Some("mcp") && !capability.destructive {
            return self.allow(
                "mode.plan.mcp",
                "Plan mode allows non-destructive MCP tool execution",
            );
        }
        if capability.allowed_in_plan_mode
            && capability.side_effect_scope == SideEffectScope::Session
            && !capability.destructive
            && !capability.needs_approval
        {
            return self.allow(
                "mode.plan.explicitSessionCapability",
                "Plan mode allows this explicit non-destructive session control action",
            );
        }
        self.deny(
            "mode.plan.nonReadOnly",
            "Plan mode only allows read-only, non-destructive tools",
        )
    }

    fn check_build_mode(&self) -> PermissionVerdict {
        let capability = self.capability;
        if capability.read_only && !capability.destructive && !capability.needs_approval {
            return self.allow("mode.build.readOnly", "Build mode allows read-only tools");
        }
        if capability.risk_level == RiskLevel::Critical {
            return self.ask(
                "mode.build.criticalRisk",
                "Critical risk tools require explicit approval",
            );
        }
        if capability.risk_level == RiskLevel::High && !self.settings.auto_approve_high_risk {
            return self.ask(
                "mode.build.highRisk",
                "High risk tools require explicit approval",
            );
        }
        if capability.side_effect_scope == SideEffectScope::Session
            && capability.risk_level == RiskLevel::Low
            && !capability.destructive
            && !capability.needs_approval
        {
            return self.allow(
                "mode.build.sessionState",
                "Build mode allows low-risk session-local state updates",
            );
        }
        if capability.needs_approval
            || capability.destructive
            || capability.side_effect_scope != SideEffectScope::None
        {
            return self.ask(
                "mode.build.sideEffect",
                "Tool has side effects and requires approval",
            );
        }
        self.allow(
            "mode.build.lowRisk",
            "Build mode allows low-risk tool execution",
        )
    }

    fn check_edit_mode(&self) -> PermissionVerdict {
        if self.capability.permission_name == Some("edit")
            && self.capability.side_effect_scope == SideEffectScope::Workspace
        {
            return self.allow("mode.edit.fileEdit", "Edit mode allows file edit tools");
        }
        self.check_build_mode()
    }

    fn check(&self) -> PermissionVerdict {
        let plan_enabled = self.mode == CollabMode::Plan;
        if self.tool == "EnterPlanMode" {
            return self.allow(
                "tool.plan.enter",
                "EnterPlanMode switches to plan mode without a permission prompt",
            );
        }
        if self.tool == "ExitPlanMode" && !plan_enabled {
            return self.deny(
                "mode.plan.exitOnly",
                "ExitPlanMode can only be used while plan mode is active",
            );
        }
        if self.capability.requires_user_interaction {
            if self.settings.disallowed_tools.contains(self.tool) {
                return self.deny_disallowed();
            }
            return self.ask(
                RULE_USER_INTERACTION,
                format!("Tool {} requires user interaction", self.tool),
            );
        }
        // 独立 Plan 优先于 Guarded 的 YOLO 基础策略，审批不能解除 Plan 的执行限制。
        if let (false, CollabMode::Guarded, Some(rule)) = (
            plan_enabled,
            self.mode,
            self.capability.user_approval_rule.as_deref(),
        ) {
            let mut verdict = self.ask(
                rule,
                "Dangerous command requires your approval for this execution",
            );
            verdict.user_once = true;
            return verdict;
        }
        if self.capability.always_ask {
            return self.check_always_ask();
        }
        if matches!(self.mode, CollabMode::Yolo | CollabMode::Guarded) && !plan_enabled {
            return self.allow("mode.yolo", "Yolo mode bypasses permission prompts");
        }
        if self.mode == CollabMode::Auto {
            return self.deny_auto();
        }
        if self.settings.disallowed_tools.contains(self.tool) {
            return self.deny_disallowed();
        }
        if self.matches_rules(self.project_rules, RuleBehavior::Deny) {
            return self.deny_project();
        }
        if self.matches_rules(self.project_rules, RuleBehavior::Ask) {
            return self.ask(
                "rule.project.ask",
                format!(
                    "Tool {} requires approval by project permission rules",
                    self.tool
                ),
            );
        }
        if plan_enabled {
            return self.check_plan_mode();
        }
        if self.matches_rules(self.project_rules, RuleBehavior::Allow) {
            return self.allow(
                "rule.project.allow",
                format!("Tool {} is allowed by project permission rules", self.tool),
            );
        }
        if self.is_preapproved_webfetch() {
            return self.allow("tool.webfetch.preapproved", "WebFetch URL is preapproved");
        }
        if self.is_preapproved_pause_self() {
            return self.allow(
                "tool.automationPauseSelf.preapproved",
                "The current automation run may pause only its own automation",
            );
        }
        if self.settings.allowed_tools.contains(self.tool) {
            return self.allow(
                "rule.allowedTools",
                format!("Tool {} is explicitly allowed", self.tool),
            );
        }
        if self.mode == CollabMode::Edit {
            return self.check_edit_mode();
        }
        self.check_build_mode()
    }
}

/// 规则引擎的可变状态：设置、会话规则、项目规则后端。
#[derive(Default)]
pub(super) struct PermissionEngine {
    settings: Mutex<PermissionSettings>,
    session_rules: Mutex<PermissionRuleset>,
    store: Mutex<Option<Arc<dyn ProjectRuleStore>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PermissionEngine {
    pub fn attach(&self, context: &PermissionContext) {
        *lock(&self.settings) = context.settings.clone();
        let db_path = context
            .session_db_path
            .clone()
            .or_else(default_session_db_path);
        *lock(&self.store) = db_path.map(|path| {
            let store = SqliteRuleStore::new(path, project_id_for(&context.project_dir));
            Arc::new(store) as Arc<dyn ProjectRuleStore>
        });
    }

    #[cfg(test)]
    pub fn set_store(&self, store: Arc<dyn ProjectRuleStore>) {
        *lock(&self.store) = Some(store);
    }

    #[cfg(test)]
    pub fn set_settings(&self, settings: PermissionSettings) {
        *lock(&self.settings) = settings;
    }

    pub fn evaluate(&self, mode: CollabMode, request: &PermissionRequest<'_>) -> PermissionVerdict {
        let mut capability =
            ToolCapability::resolve_with_hints(request.tool, request.kind, request.hints);
        if mode == CollabMode::Guarded && request.tool == "Bash" {
            capability.user_approval_rule =
                bash_command(request.input).and_then(match_dangerous_command);
        }
        let store = lock(&self.store).clone();
        let settings = lock(&self.settings).clone();
        let session_rules = lock(&self.session_rules).clone();
        let rule_policy = (request.tool == "Bash")
            .then(|| BashRulePolicy::for_input(request.input, request.cwd))
            .flatten();
        let project_rules = store.as_ref().map(|store| store.load());
        let project_rules = match project_rules {
            None | Some(Ok(None)) => None,
            Some(Ok(rules)) => rules,
            Some(Err(error)) => {
                tracing::warn!(%error, "failed to load project permission rules");
                return PermissionVerdict {
                    behavior: RuleBehavior::Deny,
                    rule_id: "rule.project.loadFailed".to_string(),
                    reason: Some("Failed to load project permission rules".to_string()),
                    risk_level: capability.risk_level,
                    side_effect_scope: capability.side_effect_scope,
                    always_ask: capability.always_ask,
                    user_once: false,
                    suggested_updates: Vec::new(),
                };
            }
        };
        let input = CheckInput {
            tool: request.tool,
            input: request.input,
            mode,
            capability: &capability,
            project_rules: project_rules.as_ref(),
            session_rules: &session_rules,
            settings: &settings,
            rule_policy: rule_policy.as_ref(),
        };
        let mut verdict = input.check();
        if verdict.behavior == RuleBehavior::Ask && !verdict.user_once {
            verdict.suggested_updates = rule_policy
                .map(|policy| policy.suggested_updates)
                .filter(|updates| !updates.is_empty())
                .unwrap_or_else(|| default_permission_updates(request.tool, request.input));
        }
        verdict
    }

    /// 会话授权按工具整体授予（`buildSessionPermissionUpdates`）。
    pub fn grant_session(&self, tool: &str) {
        lock(&self.session_rules).apply(&[PermissionUpdate::add_rules(
            RuleBehavior::Allow,
            vec![PermissionRule::new(tool, None)],
        )]);
    }

    /// 写项目规则（与原版同一个 SQLite 表）。
    pub fn apply_updates(&self, updates: &[PermissionUpdate]) -> Result<(), String> {
        if updates.is_empty() {
            return Ok(());
        }
        let store = lock(&self.store).clone();
        let Some(store) = store else {
            return Err("no project permission store".to_string());
        };
        let mut ruleset = store.load()?.unwrap_or_default();
        ruleset.apply(updates);
        store.save(&ruleset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nocode_tools::PermissionKind;
    use serde_json::json;

    /// 内存版项目规则。
    #[derive(Default)]
    struct MemoryStore {
        rules: Mutex<Option<PermissionRuleset>>,
        fail_load: bool,
    }

    impl ProjectRuleStore for MemoryStore {
        fn load(&self) -> Result<Option<PermissionRuleset>, String> {
            if self.fail_load {
                return Err("boom".to_string());
            }
            Ok(lock(&self.rules).clone())
        }
        fn save(&self, ruleset: &PermissionRuleset) -> Result<(), String> {
            *lock(&self.rules) = Some(ruleset.clone());
            Ok(())
        }
    }

    fn rule(tool: &str, content: Option<&str>) -> PermissionRule {
        PermissionRule::new(tool, content)
    }

    fn engine_with(behavior: RuleBehavior, rules: Vec<PermissionRule>) -> PermissionEngine {
        let engine = PermissionEngine::default();
        let mut ruleset = PermissionRuleset::default();
        ruleset.apply(&[PermissionUpdate::add_rules(behavior, rules)]);
        engine.set_store(Arc::new(MemoryStore {
            rules: Mutex::new(Some(ruleset)),
            fail_load: false,
        }));
        engine
    }

    fn check(
        engine: &PermissionEngine,
        mode: CollabMode,
        tool: &str,
        kind: PermissionKind,
        input: Value,
    ) -> PermissionVerdict {
        engine.evaluate(
            mode,
            &PermissionRequest {
                tool,
                kind,
                summary: "",
                input: &input,
                hints: nocode_tools::ToolHints::default(),
                cwd: None,
            },
        )
    }

    fn bash(engine: &PermissionEngine, mode: CollabMode, command: &str) -> PermissionVerdict {
        check(
            engine,
            mode,
            "Bash",
            PermissionKind::Execute,
            json!({"command": command}),
        )
    }

    #[test]
    fn plan_transitions_come_first() {
        let engine = PermissionEngine::default();
        let enter = check(
            &engine,
            CollabMode::Yolo,
            "EnterPlanMode",
            PermissionKind::Write,
            json!({}),
        );
        assert_eq!(enter.behavior, RuleBehavior::Allow);
        assert_eq!(enter.rule_id, "tool.plan.enter");
        let exit = check(
            &engine,
            CollabMode::Build,
            "ExitPlanMode",
            PermissionKind::Write,
            json!({}),
        );
        assert_eq!(exit.behavior, RuleBehavior::Deny);
        assert_eq!(exit.rule_id, "mode.plan.exitOnly");
        let exit = check(
            &engine,
            CollabMode::Plan,
            "ExitPlanMode",
            PermissionKind::Write,
            json!({}),
        );
        assert_eq!(exit.behavior, RuleBehavior::Ask);
        assert_eq!(exit.rule_id, "tool.userInteraction");
    }

    #[test]
    fn user_interaction_asks_even_in_yolo_but_disallowed_wins() {
        let engine = PermissionEngine::default();
        let verdict = check(
            &engine,
            CollabMode::Yolo,
            "AskUserQuestion",
            PermissionKind::ReadOnly,
            json!({}),
        );
        assert_eq!(verdict.behavior, RuleBehavior::Ask);
        assert_eq!(verdict.rule_id, "tool.userInteraction");

        engine.set_settings(PermissionSettings {
            disallowed_tools: HashSet::from(["AskUserQuestion".to_string()]),
            ..Default::default()
        });
        let verdict = check(
            &engine,
            CollabMode::Yolo,
            "AskUserQuestion",
            PermissionKind::ReadOnly,
            json!({}),
        );
        assert_eq!(verdict.behavior, RuleBehavior::Deny);
        assert_eq!(
            verdict.reason.as_deref(),
            Some("Tool AskUserQuestion is explicitly disallowed")
        );
    }

    #[test]
    fn guarded_asks_once_for_dangerous_commands_and_yolo_otherwise() {
        let engine = PermissionEngine::default();
        let verdict = bash(&engine, CollabMode::Guarded, "git status; rm -rf /");
        assert_eq!(verdict.behavior, RuleBehavior::Ask);
        assert_eq!(verdict.rule_id, "safety.bash.remove-critical-path");
        assert_eq!(
            verdict.reason.as_deref(),
            Some("Dangerous command requires your approval for this execution")
        );
        assert!(verdict.user_once);
        assert!(
            verdict.suggested_updates.is_empty(),
            "一次性确认不能带建议规则"
        );

        let verdict = bash(&engine, CollabMode::Guarded, "ls -la");
        assert_eq!(verdict.behavior, RuleBehavior::Allow);
        assert_eq!(verdict.rule_id, "mode.yolo");
    }

    #[test]
    fn yolo_runs_before_project_rules_and_disallowed_tools() {
        let engine = engine_with(RuleBehavior::Deny, vec![rule("Bash", None)]);
        let verdict = bash(&engine, CollabMode::Yolo, "ls");
        assert_eq!(verdict.behavior, RuleBehavior::Allow);
        assert_eq!(verdict.rule_id, "mode.yolo");
    }

    #[test]
    fn auto_mode_is_reserved() {
        let engine = PermissionEngine::default();
        let verdict = bash(&engine, CollabMode::Auto, "ls");
        assert_eq!(verdict.behavior, RuleBehavior::Deny);
        assert_eq!(verdict.rule_id, "mode.auto.unimplemented");
    }

    #[test]
    fn deny_beats_ask_beats_allow() {
        let engine = PermissionEngine::default();
        let mut ruleset = PermissionRuleset::default();
        ruleset.apply(&[
            PermissionUpdate::add_rules(RuleBehavior::Allow, vec![rule("Write", None)]),
            PermissionUpdate::add_rules(RuleBehavior::Ask, vec![rule("Write", Some("a*"))]),
            PermissionUpdate::add_rules(RuleBehavior::Deny, vec![rule("Write", Some("secret/*"))]),
        ]);
        engine.set_store(Arc::new(MemoryStore {
            rules: Mutex::new(Some(ruleset)),
            fail_load: false,
        }));
        let write = |path: &str| {
            check(
                &engine,
                CollabMode::Build,
                "Write",
                PermissionKind::Write,
                json!({"file_path": path}),
            )
        };
        let denied = write("secret/x");
        assert_eq!(denied.rule_id, "rule.project.deny");
        assert_eq!(
            denied.reason.as_deref(),
            Some("Tool Write is denied by project permission rules")
        );
        assert_eq!(write("abc").rule_id, "rule.project.ask");
        assert_eq!(write("other").rule_id, "rule.project.allow");
        assert_eq!(write("other").behavior, RuleBehavior::Allow);
    }

    #[test]
    fn project_deny_applies_before_plan_and_allow_after_it() {
        let engine = engine_with(RuleBehavior::Allow, vec![rule("Write", None)]);
        let verdict = check(
            &engine,
            CollabMode::Plan,
            "Write",
            PermissionKind::Write,
            json!({}),
        );
        assert_eq!(verdict.rule_id, "mode.plan.nonReadOnly");
        assert_eq!(verdict.behavior, RuleBehavior::Deny);

        let engine = engine_with(RuleBehavior::Deny, vec![rule("Read", None)]);
        let verdict = check(
            &engine,
            CollabMode::Plan,
            "Read",
            PermissionKind::ReadOnly,
            json!({}),
        );
        assert_eq!(verdict.rule_id, "rule.project.deny");
    }

    #[test]
    fn edit_rule_covers_write() {
        let engine = engine_with(RuleBehavior::Allow, vec![rule("Edit", None)]);
        let verdict = check(
            &engine,
            CollabMode::Build,
            "Write",
            PermissionKind::Write,
            json!({}),
        );
        assert_eq!(verdict.rule_id, "rule.project.allow");
    }

    #[test]
    fn bash_rules_are_compound_aware() {
        let engine = engine_with(RuleBehavior::Allow, vec![rule("Bash", Some("git push:*"))]);
        assert_eq!(
            bash(&engine, CollabMode::Build, "git push origin main").behavior,
            RuleBehavior::Allow
        );
        let verdict = bash(&engine, CollabMode::Build, "git push; rm -rf /");
        assert_eq!(verdict.behavior, RuleBehavior::Ask);
        assert_eq!(verdict.rule_id, "mode.build.highRisk");
    }

    #[test]
    fn webfetch_uses_domain_rules_and_the_preapproved_list() {
        let engine = engine_with(
            RuleBehavior::Allow,
            vec![rule("WebFetch", Some("domain:example.com"))],
        );
        let fetch = |url: &str| {
            check(
                &engine,
                CollabMode::Build,
                "WebFetch",
                PermissionKind::Execute,
                json!({"url": url}),
            )
        };
        assert_eq!(fetch("https://EXAMPLE.com/x").rule_id, "rule.project.allow");
        assert_eq!(
            fetch("https://doc.rust-lang.org/x").rule_id,
            "tool.webfetch.preapproved"
        );
        let other = fetch("https://other.test/x");
        assert_eq!(other.behavior, RuleBehavior::Ask);
        assert_eq!(other.rule_id, "mode.build.sideEffect");
    }

    #[test]
    fn allowed_tools_come_after_project_rules() {
        let engine = engine_with(RuleBehavior::Ask, vec![rule("Write", None)]);
        engine.set_settings(PermissionSettings {
            allowed_tools: HashSet::from(["Write".to_string(), "Edit".to_string()]),
            ..Default::default()
        });
        let asked = check(
            &engine,
            CollabMode::Build,
            "Write",
            PermissionKind::Write,
            json!({}),
        );
        assert_eq!(asked.rule_id, "rule.project.ask");
        let allowed = check(
            &engine,
            CollabMode::Build,
            "Edit",
            PermissionKind::Write,
            json!({}),
        );
        assert_eq!(allowed.rule_id, "rule.allowedTools");
    }

    #[test]
    fn pause_self_is_preapproved_after_plan_and_project_rules() {
        let pause = |engine: &PermissionEngine, mode| {
            check(
                engine,
                mode,
                "CronPauseSelf",
                PermissionKind::Write,
                json!({}),
            )
        };
        let engine = PermissionEngine::default();
        for mode in [CollabMode::Build, CollabMode::Edit] {
            let verdict = pause(&engine, mode);
            assert_eq!(verdict.behavior, RuleBehavior::Allow);
            assert_eq!(verdict.rule_id, "tool.automationPauseSelf.preapproved");
            assert_eq!(
                verdict.reason.as_deref(),
                Some("The current automation run may pause only its own automation")
            );
        }
        assert_eq!(
            pause(&engine, CollabMode::Plan).behavior,
            RuleBehavior::Deny
        );

        let denied = engine_with(RuleBehavior::Deny, vec![rule("CronPauseSelf", None)]);
        assert_eq!(
            pause(&denied, CollabMode::Build).behavior,
            RuleBehavior::Deny
        );
        let asked = engine_with(RuleBehavior::Ask, vec![rule("CronPauseSelf", None)]);
        assert_eq!(pause(&asked, CollabMode::Build).behavior, RuleBehavior::Ask);
    }

    #[test]
    fn cron_mutations_still_ask_in_build_mode() {
        let engine = PermissionEngine::default();
        for tool in ["CronCreate", "CronUpdate", "CronDelete"] {
            let verdict = check(
                &engine,
                CollabMode::Build,
                tool,
                PermissionKind::Write,
                json!({}),
            );
            assert_eq!(verdict.behavior, RuleBehavior::Ask, "{tool}");
        }
        let list = check(
            &engine,
            CollabMode::Build,
            "CronList",
            PermissionKind::ReadOnly,
            json!({}),
        );
        assert_eq!(list.behavior, RuleBehavior::Allow);
    }

    #[test]
    fn edit_mode_allows_file_edits_only() {
        let engine = PermissionEngine::default();
        let edit = check(
            &engine,
            CollabMode::Edit,
            "Edit",
            PermissionKind::Write,
            json!({}),
        );
        assert_eq!(edit.rule_id, "mode.edit.fileEdit");
        let bash_call = bash(&engine, CollabMode::Edit, "ls");
        assert_eq!(bash_call.behavior, RuleBehavior::Ask);
    }

    #[test]
    fn build_mode_policy() {
        let engine = PermissionEngine::default();
        let read = check(
            &engine,
            CollabMode::Build,
            "Read",
            PermissionKind::ReadOnly,
            json!({}),
        );
        assert_eq!(read.rule_id, "mode.build.readOnly");
        let todo = check(
            &engine,
            CollabMode::Build,
            "TodoWrite",
            PermissionKind::ReadOnly,
            json!({}),
        );
        assert_eq!(todo.rule_id, "mode.build.readOnly");
        let high = bash(&engine, CollabMode::Build, "make");
        assert_eq!(high.rule_id, "mode.build.highRisk");
        let write = check(
            &engine,
            CollabMode::Build,
            "Write",
            PermissionKind::Write,
            json!({}),
        );
        assert_eq!(write.rule_id, "mode.build.sideEffect");

        engine.set_settings(PermissionSettings {
            auto_approve_high_risk: true,
            ..Default::default()
        });
        assert_eq!(
            bash(&engine, CollabMode::Build, "make").rule_id,
            "mode.build.sideEffect"
        );
    }

    #[test]
    fn plan_mode_policy() {
        let engine = PermissionEngine::default();
        let mcp = check(
            &engine,
            CollabMode::Plan,
            "mcp__s__t",
            PermissionKind::Execute,
            json!({}),
        );
        assert_eq!(mcp.rule_id, "mode.plan.mcp");
        let read = check(
            &engine,
            CollabMode::Plan,
            "Read",
            PermissionKind::ReadOnly,
            json!({}),
        );
        assert_eq!(read.rule_id, "mode.plan.readOnly");
        let denied = bash(&engine, CollabMode::Plan, "make");
        assert_eq!(
            denied.reason.as_deref(),
            Some("Plan mode only allows read-only, non-destructive tools")
        );
    }

    #[test]
    fn agent_messages_are_session_actions() {
        let engine = PermissionEngine::default();
        let send = check(
            &engine,
            CollabMode::Build,
            "SendMessage",
            PermissionKind::ReadOnly,
            json!({}),
        );
        assert_eq!(send.rule_id, "mode.build.sessionState");
        let send = check(
            &engine,
            CollabMode::Plan,
            "SendMessage",
            PermissionKind::ReadOnly,
            json!({}),
        );
        assert_eq!(send.rule_id, "mode.plan.nonReadOnly");
        let reply = check(
            &engine,
            CollabMode::Plan,
            "RespondToCoordinator",
            PermissionKind::ReadOnly,
            json!({}),
        );
        assert_eq!(reply.rule_id, "mode.plan.explicitSessionCapability");
    }

    #[test]
    fn asks_carry_suggested_updates() {
        let engine = PermissionEngine::default();
        let verdict = bash(&engine, CollabMode::Build, "npm run build");
        assert_eq!(
            verdict.suggested_updates[0].rules[0]
                .rule_content
                .as_deref(),
            Some("npm run build:*")
        );
        let write = check(
            &engine,
            CollabMode::Build,
            "Write",
            PermissionKind::Write,
            json!({"file_path": "a.txt"}),
        );
        assert_eq!(
            write.suggested_updates[0].rules[0],
            rule("Write", Some("a.txt"))
        );
    }

    #[test]
    fn load_failure_denies_the_call() {
        let engine = PermissionEngine::default();
        engine.set_store(Arc::new(MemoryStore {
            rules: Mutex::new(None),
            fail_load: true,
        }));
        let verdict = bash(&engine, CollabMode::Build, "ls");
        assert_eq!(verdict.behavior, RuleBehavior::Deny);
        assert_eq!(
            verdict.reason.as_deref(),
            Some("Failed to load project permission rules")
        );
    }

    #[test]
    fn project_updates_persist_and_session_grants_stay_in_memory() {
        let engine = PermissionEngine::default();
        let store = Arc::new(MemoryStore::default());
        engine.set_store(store.clone());
        engine.grant_session("Write");
        assert!(lock(&store.rules).is_none(), "会话规则不落盘");
        let update = PermissionUpdate::add_rules(
            RuleBehavior::Allow,
            vec![rule("Bash", Some("npm run build:*"))],
        );
        engine.apply_updates(&[update]).unwrap();
        assert_eq!(
            bash(&engine, CollabMode::Build, "npm run build").rule_id,
            "rule.project.allow"
        );
    }

    #[test]
    fn project_update_without_a_store_fails() {
        let engine = PermissionEngine::default();
        let update = PermissionUpdate::add_rules(RuleBehavior::Allow, vec![rule("Bash", None)]);
        assert!(engine.apply_updates(&[update]).is_err());
    }
}
