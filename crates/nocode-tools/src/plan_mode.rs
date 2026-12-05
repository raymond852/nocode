//! EnterPlanMode / ExitPlanMode。对应原 `handlers/plan-mode.ts`、`handlers/plan-mode-prompts.ts`
//! 与 `runtime/helpers/plan-file-continuity.ts`。
//!
//! 两个工具都由 [`crate::UserInteraction`] 落地：模式切换在前端，批准弹窗也在前端。
//! 子 agent 不暴露这两个工具（没有独立的批准恢复面），由注册方剔除。

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};
use crate::interaction::PlanDecision;
use crate::text_io::{self, WriteRequest};
use crate::traits::{PermissionKind, Tool, UnknownKeys};

const MAX_PLAN_MODE_MODEL_BYTES: usize = 100_000;
pub const PLAN_MODE_MAX_PLAN_CHARS: usize = 20_000;
pub const ENTER_PLAN_MODE_TOOL_NAME: &str = "EnterPlanMode";
pub const EXIT_PLAN_MODE_TOOL_NAME: &str = "ExitPlanMode";

const PLAN_REJECTED_MESSAGE: &str = "The plan was not approved by the user.";

const ENTER_PLAN_MODE_DESCRIPTION: &str = r#"Use this tool proactively when you're about to start a non-trivial implementation task. Getting user sign-off on your approach before writing code prevents wasted effort and ensures alignment. This tool transitions you into plan mode where you can explore the codebase and design an implementation approach for user approval.

## When to Use This Tool

**Prefer using EnterPlanMode** for implementation tasks unless they're simple. Use it when ANY of these conditions apply:

1. **New Feature Implementation**: Adding meaningful new functionality
   - Example: "Add a logout button" - where should it go? What should happen on click?
   - Example: "Add form validation" - what rules? What error messages?

2. **Multiple Valid Approaches**: The task can be solved in several different ways
   - Example: "Add caching to the API" - could use Redis, in-memory, file-based, etc.
   - Example: "Improve performance" - many optimization strategies possible

3. **Code Modifications**: Changes that affect existing behavior or structure
   - Example: "Update the login flow" - what exactly should change?
   - Example: "Refactor this component" - what's the target architecture?

4. **Architectural Decisions**: The task requires choosing between patterns or technologies
   - Example: "Add real-time updates" - WebSockets vs SSE vs polling
   - Example: "Implement state management" - Redux vs Context vs custom solution

5. **Multi-File Changes**: The task will likely touch more than 2-3 files
   - Example: "Refactor the authentication system"
   - Example: "Add a new API endpoint with tests"

6. **Unclear Requirements**: You need to explore before understanding the full scope
   - Example: "Make the app faster" - need to profile and identify bottlenecks
   - Example: "Fix the bug in checkout" - need to investigate root cause

7. **User Preferences Matter**: The implementation could reasonably go multiple ways
   - If you would use AskUserQuestion to clarify the approach, use EnterPlanMode instead
   - Plan mode lets you explore first, then present options with context

## When NOT to Use This Tool

Only skip EnterPlanMode for simple tasks:
- Single-line or few-line fixes (typos, obvious bugs, small tweaks)
- Adding a single function with clear requirements
- Tasks where the user has given very specific, detailed instructions
- Pure research/exploration tasks (use the Agent tool instead)

## What Happens in Plan Mode

In plan mode, you'll:
1. Thoroughly explore the codebase using Glob, Grep, and Read
2. Understand existing patterns and architecture
3. Design an implementation approach
4. Present your plan to the user for approval
5. Use AskUserQuestion if you need to clarify approaches
6. Exit plan mode with ExitPlanMode when ready to implement

## Examples

### GOOD - Use EnterPlanMode:
User: "Add user authentication to the app"
- Requires architectural decisions (session vs JWT, where to store tokens, middleware structure)

User: "Optimize the database queries"
- Multiple approaches possible, need to profile first, significant impact

User: "Implement dark mode"
- Architectural decision on theme system, affects many components

User: "Add a delete button to the user profile"
- Seems simple but involves: where to place it, confirmation dialog, API call, error handling, state updates

User: "Update the error handling in the API"
- Affects multiple files, user should approve the approach

### BAD - Don't use EnterPlanMode:
User: "Fix the typo in the README"
- Straightforward, no planning needed

User: "Add a console.log to debug this function"
- Simple, obvious implementation

User: "What files handle routing?"
- Research task, not implementation planning

## Important Notes

- This tool REQUIRES user approval - they must consent to entering plan mode
- If unsure whether to use it, err on the side of planning - it's better to get alignment upfront than to redo work
- Users appreciate being consulted before significant changes are made to their codebase
"#;

const EXIT_PLAN_MODE_DESCRIPTION: &str = r#"Use this tool when you are in plan mode and have finished writing your plan and are ready for user approval.

## How This Tool Works
- You should have already explored the codebase and finalized the plan you want the user to review
- This tool DOES take the plan content as the required plan parameter in NoCode
- Pass the complete plan in the plan field; the user will review that content before approving implementation
- This tool simply signals that you're done planning and ready for the user to review and approve
- The user will see the contents of the plan parameter when they review it

## When to Use This Tool
IMPORTANT: Only use this tool when the task requires planning the implementation steps of a task that requires writing code. For research tasks where you're gathering information, searching files, reading files or in general trying to understand the codebase - do NOT use this tool.

## Before Using This Tool
Ensure your plan is complete and unambiguous:
- If you have unresolved questions about requirements or approach, use AskUserQuestion before finalizing your plan
- Once your plan is finalized, use THIS tool to request approval

**Important:** Do NOT use AskUserQuestion to ask "Is this plan okay?" or "Should I proceed?" - that's exactly what THIS tool does. ExitPlanMode inherently requests user approval of your plan.

## Examples

1. Initial task: "Search for and understand the implementation of vim mode in the codebase" - Do not use the exit plan mode tool because you are not planning the implementation steps of a task.
2. Initial task: "Help me implement yank mode for vim" - Use the exit plan mode tool after you have finished planning the implementation steps of the task.
3. Initial task: "Add a new feature to handle user authentication" - If unsure about auth method (OAuth, JWT, etc.), use AskUserQuestion first, then use exit plan mode tool after clarifying the approach.
"#;

fn budget() -> ResultBudget {
    ResultBudget::truncate(MAX_PLAN_MODE_MODEL_BYTES, MAX_PLAN_MODE_MODEL_BYTES)
}

fn not_configured(tool: &str) -> ToolOutcome {
    ToolOutcome::err(format!("SessionModePort is not configured for {tool}"))
}

/// 子 agent 没有独立的计划审批恢复面，等待确认会卡住父回合。原版把计划工具从子 agent 的
/// 工具面剔除；这里再兜一层，防止工具面过滤漏掉时真的进入等待。
fn not_for_subagents(tool: &str) -> ToolOutcome {
    ToolOutcome::err(format!("{tool} is not available to subagents"))
}

pub struct EnterPlanModeTool;

#[async_trait]
impl Tool for EnterPlanModeTool {
    fn name(&self) -> &str {
        ENTER_PLAN_MODE_TOOL_NAME
    }

    fn description(&self) -> &str {
        ENTER_PLAN_MODE_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    /// 原版是 `.strict()`：多余的参数报给模型。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Reject
    }

    /// 切到 plan 模式不走审批。
    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn concurrency_safe(&self, _input: &Value) -> bool {
        false
    }

    fn result_budget(&self) -> ResultBudget {
        budget()
    }

    async fn execute(&self, _input: &Value, ctx: &ToolContext) -> ToolOutcome {
        if ctx.subagent_scope {
            return not_for_subagents(ENTER_PLAN_MODE_TOOL_NAME);
        }
        let Some(interaction) = &ctx.interaction else {
            return not_configured(ENTER_PLAN_MODE_TOOL_NAME);
        };
        match interaction.enter_plan_mode().await {
            Ok(_) => ToolOutcome::ok(concat!(
                "Entered plan mode. You should now focus on exploring the codebase and designing an implementation approach.\n",
                "\n",
                "In plan mode, you should:\n",
                "1. Thoroughly explore the codebase to understand existing patterns\n",
                "2. Identify similar features and architectural approaches\n",
                "3. Consider multiple approaches and their trade-offs\n",
                "4. Use AskUserQuestion if you need to clarify the approach\n",
                "5. Design a concrete implementation strategy\n",
                "6. When ready, use ExitPlanMode to present your plan for approval\n",
                "\n",
                "Remember: DO NOT write or edit any files yet. This is a read-only exploration and planning phase."
            )),
            Err(message) => ToolOutcome::err(message),
        }
    }
}

pub struct ExitPlanModeTool;

#[async_trait]
impl Tool for ExitPlanModeTool {
    fn name(&self) -> &str {
        EXIT_PLAN_MODE_TOOL_NAME
    }

    fn description(&self) -> &str {
        EXIT_PLAN_MODE_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "plan": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": PLAN_MODE_MAX_PLAN_CHARS,
                    "description": "The implementation plan to present to the user for approval."
                },
                "allowedPrompts": {
                    "type": "array",
                    "description": "Prompt-based permissions needed to implement the plan. These describe categories of actions rather than specific commands.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "tool": {"type": "string", "enum": ["Bash"], "description": "The tool this prompt applies to"},
                            "prompt": {
                                "type": "string",
                                "description": "Semantic description of the action, e.g. \"run tests\", \"install dependencies\""
                            }
                        },
                        "required": ["tool", "prompt"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["plan"]
        })
    }

    /// 原版是 `.catchall`：schema 没列的参数照收。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Schema
    }

    /// 批准由 [`crate::UserInteraction::review_plan`] 完成；这里不能走通用闸门，plan 模式下
    /// 闸门会把非只读工具直接拒掉，计划就永远提交不上去。
    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn concurrency_safe(&self, _input: &Value) -> bool {
        false
    }

    fn result_budget(&self) -> ResultBudget {
        budget()
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        if ctx.subagent_scope {
            return not_for_subagents(EXIT_PLAN_MODE_TOOL_NAME);
        }
        let plan = input
            .get("plan")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if plan.trim().is_empty() {
            return ToolOutcome::failure(
                "InputValidationError: ExitPlanMode: plan must contain at least 1 character(s)",
            );
        }
        if plan.chars().count() > PLAN_MODE_MAX_PLAN_CHARS {
            return ToolOutcome::failure(format!(
                "InputValidationError: ExitPlanMode: plan must contain at most {PLAN_MODE_MAX_PLAN_CHARS} character(s)"
            ));
        }
        let Some(interaction) = &ctx.interaction else {
            return not_configured(EXIT_PLAN_MODE_TOOL_NAME);
        };
        if !interaction.is_plan_mode() {
            return ToolOutcome::err(
                "You are not in plan mode. This tool is only for exiting plan mode after writing a plan. If your plan was already approved, continue with implementation.",
            );
        }
        let decision = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                return ToolOutcome::err("ExitPlanMode was cancelled before plan mode was exited")
            }
            decision = interaction.review_plan(plan) => decision,
        };
        match decision {
            Ok(PlanDecision::Approved) => {}
            Ok(PlanDecision::Rejected { feedback }) => {
                return ToolOutcome::err(rejection_message(feedback.as_deref()))
            }
            Err(message) => return ToolOutcome::err(message),
        }
        // 计划文件是断点续做用的，写失败不挡住退出
        let _ = write_approved_plan(ctx, plan);
        if let Err(message) = interaction.exit_plan_mode().await {
            return ToolOutcome::err(message);
        }
        ToolOutcome::ok(format!(
            "User has approved your plan. You can now start coding. Start with updating your todo list if applicable.\n\n## Approved Plan:\n{}",
            plan.trim()
        ))
    }
}

/// 原版把用户意见升级成真实 user message；工具层没有这条通道，放进结果文本。
fn rejection_message(feedback: Option<&str>) -> String {
    match feedback.map(str::trim).filter(|f| !f.is_empty()) {
        Some(feedback) => format!("{PLAN_REJECTED_MESSAGE}\n\nUser feedback:\n{feedback}"),
        None => PLAN_REJECTED_MESSAGE.to_string(),
    }
}

/// 批准后的计划文件：`<workspace>/.nocode/plans/plan-<session>.md`。
pub fn approved_plan_path(workspace: &Path, session_id: &str) -> Option<PathBuf> {
    let sanitized = sanitize_session_id(session_id)?;
    Some(
        workspace
            .join(".nocode")
            .join("plans")
            .join(format!("plan-{sanitized}.md")),
    )
}

pub(crate) fn sanitize_session_id(session_id: &str) -> Option<String> {
    let mut sanitized = String::new();
    let mut in_replacement = false;
    for c in session_id.trim().chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            sanitized.push(c);
            in_replacement = false;
        } else if !in_replacement {
            sanitized.push('-');
            in_replacement = true;
        }
    }
    let trimmed = sanitized.trim_matches('-');
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn write_approved_plan(ctx: &ToolContext, plan: &str) -> Option<PathBuf> {
    let session = ctx.session_id.as_deref()?;
    let path = approved_plan_path(ctx.workspace(), session)?;
    text_io::write_text_file(
        &path,
        plan,
        WriteRequest {
            create_parents: true,
            ..Default::default()
        },
    )
    .ok()?;
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction::{PlanModeTransition, Question, QuestionAnswers, UserInteraction};
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;

    struct Mode {
        plan: Mutex<bool>,
        decision: PlanDecision,
    }

    impl Mode {
        fn new(plan: bool, decision: PlanDecision) -> Arc<Self> {
            Arc::new(Self {
                plan: Mutex::new(plan),
                decision,
            })
        }
    }

    #[async_trait]
    impl UserInteraction for Mode {
        async fn ask_questions(&self, _: &[Question]) -> Result<QuestionAnswers, String> {
            Err("unused".into())
        }
        async fn review_plan(&self, _plan: &str) -> Result<PlanDecision, String> {
            Ok(self.decision.clone())
        }
        fn is_plan_mode(&self) -> bool {
            *self.plan.lock().unwrap()
        }
        async fn enter_plan_mode(&self) -> Result<PlanModeTransition, String> {
            *self.plan.lock().unwrap() = true;
            Ok(PlanModeTransition {
                mode: "plan".into(),
                previous_mode: "build".into(),
            })
        }
        async fn exit_plan_mode(&self) -> Result<PlanModeTransition, String> {
            *self.plan.lock().unwrap() = false;
            Ok(PlanModeTransition {
                mode: "build".into(),
                previous_mode: "plan".into(),
            })
        }
    }

    fn session_ctx(dir: &tempfile::TempDir, mode: Arc<Mode>) -> ToolContext {
        let ctx = ToolContext::new(dir.path()).with_interaction(mode);
        ctx.for_turn(Default::default(), Some("sess/1".to_string()))
    }

    #[tokio::test]
    async fn subagents_cannot_touch_plan_mode() {
        let dir = tempdir().unwrap();
        let mode = Mode::new(true, PlanDecision::Approved);
        let ctx = session_ctx(&dir, Arc::clone(&mode)).isolated();
        let enter = EnterPlanModeTool.execute(&json!({}), &ctx).await;
        assert!(!enter.ok);
        assert_eq!(enter.output, "EnterPlanMode is not available to subagents");
        let exit = ExitPlanModeTool.execute(&json!({}), &ctx).await;
        assert!(!exit.ok);
        assert_eq!(exit.output, "ExitPlanMode is not available to subagents");
        assert!(mode.is_plan_mode());
    }

    #[tokio::test]
    async fn enter_switches_mode_and_explains_the_rules() {
        let dir = tempdir().unwrap();
        let mode = Mode::new(false, PlanDecision::Approved);
        let out = EnterPlanModeTool
            .execute(&json!({}), &session_ctx(&dir, mode.clone()))
            .await;
        assert!(out.ok);
        assert!(
            out.output.starts_with("Entered plan mode."),
            "{}",
            out.output
        );
        assert!(
            out.output
                .ends_with("This is a read-only exploration and planning phase."),
            "{}",
            out.output
        );
        assert!(mode.is_plan_mode());
    }

    #[tokio::test]
    async fn approved_plan_exits_and_writes_the_plan_file() {
        let dir = tempdir().unwrap();
        let mode = Mode::new(true, PlanDecision::Approved);
        let out = ExitPlanModeTool
            .execute(
                &json!({"plan": "1. do it\n"}),
                &session_ctx(&dir, mode.clone()),
            )
            .await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            out.output,
            "User has approved your plan. You can now start coding. Start with updating your todo list if applicable.\n\n## Approved Plan:\n1. do it"
        );
        assert!(!mode.is_plan_mode());
        let plan_file = dir.path().join(".nocode/plans/plan-sess-1.md");
        assert_eq!(std::fs::read_to_string(plan_file).unwrap(), "1. do it\n");
    }

    #[tokio::test]
    async fn rejected_plan_stays_in_plan_mode() {
        let dir = tempdir().unwrap();
        let mode = Mode::new(
            true,
            PlanDecision::Rejected {
                feedback: Some("use redis".into()),
            },
        );
        let out = ExitPlanModeTool
            .execute(&json!({"plan": "p"}), &session_ctx(&dir, mode.clone()))
            .await;
        assert!(!out.ok);
        assert_eq!(
            out.output,
            "The plan was not approved by the user.\n\nUser feedback:\nuse redis"
        );
        assert!(mode.is_plan_mode());
        assert!(!dir.path().join(".nocode").exists());
    }

    #[tokio::test]
    async fn exit_outside_plan_mode_is_an_error() {
        let dir = tempdir().unwrap();
        let mode = Mode::new(false, PlanDecision::Approved);
        let out = ExitPlanModeTool
            .execute(&json!({"plan": "p"}), &session_ctx(&dir, mode))
            .await;
        assert!(
            out.output.starts_with("You are not in plan mode."),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn plan_length_is_validated() {
        let dir = tempdir().unwrap();
        let ctx = session_ctx(&dir, Mode::new(true, PlanDecision::Approved));
        let blank = ExitPlanModeTool
            .execute(&json!({"plan": "   "}), &ctx)
            .await;
        assert!(!blank.ok);
        let long = "x".repeat(PLAN_MODE_MAX_PLAN_CHARS + 1);
        let too_long = ExitPlanModeTool.execute(&json!({"plan": long}), &ctx).await;
        assert!(
            too_long.output.contains("at most 20000"),
            "{}",
            too_long.output
        );
    }

    #[tokio::test]
    async fn no_front_end_is_a_clear_error() {
        let ctx = ToolContext::new(std::env::temp_dir());
        assert_eq!(
            EnterPlanModeTool.execute(&json!({}), &ctx).await.output,
            "SessionModePort is not configured for EnterPlanMode"
        );
        assert_eq!(
            ExitPlanModeTool
                .execute(&json!({"plan": "p"}), &ctx)
                .await
                .output,
            "SessionModePort is not configured for ExitPlanMode"
        );
    }

    #[test]
    fn session_ids_are_sanitized_for_file_names() {
        assert_eq!(sanitize_session_id(" a b//c "), Some("a-b-c".to_string()));
        assert_eq!(sanitize_session_id("///"), None);
        assert_eq!(
            approved_plan_path(Path::new("/w"), "s_1").unwrap(),
            PathBuf::from("/w/.nocode/plans/plan-s_1.md")
        );
    }
}
