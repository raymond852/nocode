//! Cron 工具：模型管理定时任务的入口，对应 `tool/handlers/cron.ts` 和 `automation-port.ts`。
//!
//! 只有带 [`AutomationService`] 的宿主才注册。子 agent 拿不到它们：`runtime.rs` 把它们排在 agent
//! 工具之后，子 agent 的工具集在那之前就定下了（原版 `subagent_child` 不注册）。

mod contract;
mod validation;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use nocode_tools::{PermissionKind, ResultBudget, Tool, ToolContext, ToolOutcome, UnknownKeys};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use self::contract::{CRON_CREATE, CRON_DELETE, CRON_LIST, CRON_PAUSE_SELF, CRON_UPDATE};
use self::validation::InputContract;
use super::cron::js_trim;
use super::service::AutomationService;
use super::types::{
    Automation, AutomationCreateParams, AutomationUpdateParams, LifecycleStatus, ModelSelection,
    ScheduleRule, ScheduleUnit, WorkspaceScope,
};
use crate::permission::PermissionGate;

const CRON_MODEL_BYTES: usize = 32_000;

const CREATE_IN_BOUND_SESSION_ERROR: &str = "Cannot create a scheduled task inside a session that already belongs to a scheduled task. Ask the user to start a new chat to create another scheduled task.";
const BOUND_SESSION_CHECK_ERROR: &str =
    "Cannot verify whether this session belongs to a scheduled task. Try again later.";
const UPDATE_NOT_FOUND_ERROR: &str = "Scheduled task not found in the current workspace.";
const PAUSE_SELF_OUTSIDE_RUN_ERROR: &str =
    "CronPauseSelf is only available while running a scheduled automation.";
/// 创建上限是要用户手动释放名额的产品边界，不是 Agent 可恢复错误：原始错误里的删除建议会让模型
/// 循环 List/Delete/Create，这里换成不诱导恢复的说明，并结束本轮。
const CREATE_LIMIT_MODEL_MESSAGE: &str = "Automation creation was not performed because the global retained-task limit of 20 was reached. This limit cannot be recovered automatically in the current turn. Do not list, delete, overwrite, retry, or use another tool. Reply once in the user's language that they must manually delete an existing task on the Automations page and then retry.";

/// 上限命中后模型没有给出可用文本时的本地文案，按用户输入选语言。
pub(crate) fn create_limit_fallback(input: &str) -> &'static str {
    static HAN: OnceLock<Regex> = OnceLock::new();
    let han = HAN.get_or_init(|| Regex::new(r"\p{Han}").expect("static regex"));
    if han.is_match(input) {
        "定时任务已达到 20 个上限，本次未创建。请前往“自动化”手动删除一个已有任务后重试。"
    } else {
        "The limit of 20 scheduled tasks has been reached, so no task was created. Manually delete an existing task on the Automations page, then try again."
    }
}

/// 本轮是否由定时任务派发。身份只来自 Host 注入的这一轮 id：绑定会话里用户自己的输入不算，用户
/// 仍可以在那里改删任务。
fn automation_turn_id(ctx: &ToolContext) -> Option<&str> {
    ctx.automation_id
        .as_deref()
        .map(js_trim)
        .filter(|id| !id.is_empty())
}

fn current_scope(ctx: &ToolContext) -> WorkspaceScope {
    WorkspaceScope::new(ctx.workspace.to_string_lossy())
}

/// 工具输出里的 automation（`toModelAutomation`），缺失的字段不出现。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ModelAutomation<'a> {
    automation_id: &'a str,
    title: &'a str,
    cron_expr: &'a str,
    prompt: &'a str,
    enabled: bool,
    lifecycle_status: LifecycleStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_run_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_run_at: Option<i64>,
    run_count: i64,
    recurring: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_runs: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule_rule: Option<&'a ScheduleRule>,
}

impl<'a> From<&'a Automation> for ModelAutomation<'a> {
    fn from(automation: &'a Automation) -> Self {
        Self {
            automation_id: &automation.automation_id,
            title: &automation.title,
            cron_expr: &automation.cron_expr,
            prompt: &automation.prompt,
            enabled: automation.enabled,
            lifecycle_status: automation.lifecycle_status,
            next_run_at: automation.next_run_at,
            last_run_at: automation.last_run_at,
            run_count: automation.run_count,
            recurring: automation.recurring,
            max_runs: automation.max_runs,
            schedule_rule: automation.schedule_rule.as_ref(),
        }
    }
}

#[derive(Serialize)]
struct AutomationOutput<'a> {
    automation: ModelAutomation<'a>,
    message: String,
}

#[derive(Serialize)]
struct ListOutput<'a> {
    automations: Vec<ModelAutomation<'a>>,
}

#[derive(Serialize)]
struct DeleteOutput<'a> {
    deleted: bool,
    id: &'a str,
    message: String,
}

#[derive(Serialize)]
struct PauseOutput<'a> {
    paused: bool,
    id: &'a str,
    message: String,
}

fn success(output: &impl Serialize) -> ToolOutcome {
    ToolOutcome::ok(serde_json::to_string(output).unwrap_or_default())
}

fn text_field(input: &Value, key: &str) -> Option<String> {
    let text = input.get(key)?.as_str()?;
    Some(js_trim(text).to_string())
}

fn integer_field(input: &Value, key: &str) -> Option<i64> {
    input.get(key)?.as_i64()
}

fn boolean_field(input: &Value, key: &str) -> Option<bool> {
    input.get(key)?.as_bool()
}

/// `intervalUnit` + `interval` 周期 carrier，两者都在才算。
fn interval_carrier(input: &Value) -> Option<(ScheduleUnit, i64)> {
    let unit = serde_json::from_value(input.get("intervalUnit")?.clone()).ok()?;
    Some((unit, integer_field(input, "interval")?))
}

/// 注册时定下的依赖，五个工具共用。
struct CronDeps {
    service: AutomationService,
    /// 会话当前模型，不是模型可控的入参。
    selection: ModelSelection,
    gate: Arc<dyn PermissionGate>,
}

#[derive(Clone, Copy)]
enum CronAction {
    Create,
    List,
    Update,
    Delete,
    PauseSelf,
}

struct CronTool {
    action: CronAction,
    contract: InputContract,
    deps: Arc<CronDeps>,
}

/// 组装五个 Cron 工具。
pub(crate) fn cron_tools(
    service: AutomationService,
    selection: ModelSelection,
    gate: Arc<dyn PermissionGate>,
) -> Vec<Arc<dyn Tool>> {
    let deps = Arc::new(CronDeps {
        service,
        selection,
        gate,
    });
    [
        (CronAction::Create, CRON_CREATE),
        (CronAction::List, CRON_LIST),
        (CronAction::Update, CRON_UPDATE),
        (CronAction::Delete, CRON_DELETE),
        (CronAction::PauseSelf, CRON_PAUSE_SELF),
    ]
    .into_iter()
    .map(|(action, contract)| {
        Arc::new(CronTool {
            action,
            contract,
            deps: deps.clone(),
        }) as Arc<dyn Tool>
    })
    .collect()
}

impl CronTool {
    /// 工具清单只是可见性约束，幻觉出来的调用要在这里拦下，且不能碰服务。
    fn assert_not_automation_turn(&self, ctx: &ToolContext) -> Result<(), ToolOutcome> {
        match automation_turn_id(ctx) {
            Some(_) => Err(ToolOutcome::err(format!(
                "{} is not allowed while running a scheduled automation.",
                self.contract.tool
            ))),
            None => Ok(()),
        }
    }

    fn parse(&self, input: &Value) -> Result<(), ToolOutcome> {
        match self.contract.parse_error(input) {
            Some(error) => Err(ToolOutcome::err(error)),
            None => Ok(()),
        }
    }

    /// 已绑定定时任务的会话不再创建。归属查询是阻止递归创建的授权边界，查询失败不能当成未绑定。
    async fn assert_session_unbound(
        &self,
        scope: &WorkspaceScope,
        ctx: &ToolContext,
    ) -> Result<(), ToolOutcome> {
        let Some(session_id) = ctx.session_id.as_deref() else {
            return Ok(());
        };
        match self.deps.service.has_task_binding(scope, session_id).await {
            Ok(false) => Ok(()),
            Ok(true) => Err(ToolOutcome::err(CREATE_IN_BOUND_SESSION_ERROR)),
            Err(error) => {
                tracing::warn!(session = session_id, %error, "CronCreate 查询会话归属失败");
                Err(ToolOutcome::err(BOUND_SESSION_CHECK_ERROR))
            }
        }
    }

    async fn create(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolOutcome> {
        self.assert_not_automation_turn(ctx)?;
        self.parse(input)?;
        let scope = current_scope(ctx);
        self.assert_session_unbound(&scope, ctx).await?;

        // 相对时间不由模型换算；兼容字段仍要求 cronExpr，服务层会用真实时钟覆盖占位值。
        let delay_minutes = integer_field(input, "delayMinutes");
        let carrier = interval_carrier(input);
        let recurring = if delay_minutes.is_some() {
            false
        } else {
            carrier.is_some() || boolean_field(input, "recurring").unwrap_or(true)
        };
        let mode = match self.deps.gate.mode_name() {
            "auto" => "build",
            mode => mode,
        };
        let params = AutomationCreateParams {
            title: text_field(input, "title").unwrap_or_default(),
            cron_expr: text_field(input, "cron").unwrap_or_else(|| "* * * * *".to_string()),
            relative_delay_minutes: delay_minutes,
            prompt: text_field(input, "prompt").unwrap_or_default(),
            model_selection: Some(self.deps.selection.clone()),
            mode: Some(mode.to_string()),
            workspace_path: scope.workspace_path,
            target_task_id: ctx.session_id.clone(),
            recurring,
            // 新建 carrier 不带有限上限。
            max_runs: integer_field(input, "maxRuns").filter(|_| carrier.is_none()),
            interval_unit: carrier.map(|(unit, _)| unit),
            interval: carrier.map(|(_, interval)| interval),
            ..Default::default()
        };
        match self.deps.service.create(params).await {
            Ok(automation) => Ok(success(&AutomationOutput {
                automation: (&automation).into(),
                message: format!("Created automation {}.", automation.automation_id),
            })),
            Err(error) if error.is_create_limit() => {
                Err(ToolOutcome::err(CREATE_LIMIT_MODEL_MESSAGE).with_stop_turn())
            }
            Err(error) => Err(ToolOutcome::err(error.to_string())),
        }
    }

    async fn list(&self, ctx: &ToolContext) -> Result<ToolOutcome, ToolOutcome> {
        let scope = current_scope(ctx);
        let automations = self
            .deps
            .service
            .list(Some(&scope))
            .await
            .map_err(|error| ToolOutcome::err(error.to_string()))?;
        Ok(success(&ListOutput {
            automations: automations.iter().map(Into::into).collect(),
        }))
    }

    async fn update(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolOutcome> {
        self.assert_not_automation_turn(ctx)?;
        self.parse(input)?;
        let id = text_field(input, "id").unwrap_or_default();
        let carrier = interval_carrier(input);
        // 历史一次性任务只带 carrier 会保留 recurring=false，首次派发后就完成了，carrier 必须原子
        // 切换成无限循环。
        let (recurring, max_runs) = if carrier.is_some() {
            (Some(true), Some(None))
        } else {
            let max_runs = input.get("maxRuns").map(Value::as_i64);
            (boolean_field(input, "recurring"), max_runs)
        };
        let params = AutomationUpdateParams {
            title: text_field(input, "title"),
            cron_expr: text_field(input, "cron"),
            prompt: text_field(input, "prompt"),
            recurring,
            max_runs,
            interval_unit: carrier.map(|(unit, _)| unit),
            interval: carrier.map(|(_, interval)| interval),
            ..Default::default()
        };
        let scope = current_scope(ctx);
        let automation = self
            .deps
            .service
            .update(&id, params, Some(&scope))
            .await
            .map_err(|error| ToolOutcome::err(error.to_string()))?
            .ok_or_else(|| ToolOutcome::err(UPDATE_NOT_FOUND_ERROR))?;
        Ok(success(&AutomationOutput {
            automation: (&automation).into(),
            message: format!("Updated automation {}.", automation.automation_id),
        }))
    }

    async fn delete(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolOutcome> {
        self.assert_not_automation_turn(ctx)?;
        self.parse(input)?;
        let id = text_field(input, "id").unwrap_or_default();
        let scope = current_scope(ctx);
        let deleted = self
            .deps
            .service
            .delete(&id, Some(&scope))
            .await
            .map_err(|error| ToolOutcome::err(error.to_string()))?;
        let message = if deleted {
            format!("Deleted automation {id}.")
        } else {
            format!("Automation {id} was not found in the current workspace.")
        };
        Ok(success(&DeleteOutput {
            deleted,
            id: &id,
            message,
        }))
    }

    /// 暂停目标只来自这一轮的身份，任何路径都不能用模型入参或会话元数据反推。
    async fn pause_self(&self, ctx: &ToolContext) -> Result<ToolOutcome, ToolOutcome> {
        let id = automation_turn_id(ctx)
            .ok_or_else(|| ToolOutcome::err(PAUSE_SELF_OUTSIDE_RUN_ERROR))?;
        let scope = current_scope(ctx);
        let paused = self
            .deps
            .service
            .pause(id, Some(&scope))
            .await
            .map_err(|error| ToolOutcome::err(error.to_string()))?;
        let message = if paused {
            format!(
                "Paused automation {id}. It will not run on schedule until the user resumes it."
            )
        } else {
            format!("Automation {id} is not active (already paused, completed, failed, or deleted), so nothing changed.")
        };
        Ok(success(&PauseOutput {
            paused,
            id,
            message,
        }))
    }
}

#[async_trait]
impl Tool for CronTool {
    fn name(&self) -> &str {
        self.contract.tool
    }

    fn description(&self) -> &str {
        self.contract.description
    }

    fn input_schema(&self) -> Value {
        self.contract.json_schema()
    }

    /// 原版是 `.strict()`：多余的参数报给模型。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Reject
    }

    fn permission(&self) -> PermissionKind {
        match self.action {
            CronAction::List => PermissionKind::ReadOnly,
            _ => PermissionKind::Write,
        }
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::truncate(CRON_MODEL_BYTES, CRON_MODEL_BYTES)
    }

    fn normalize_input(&self, input: Value) -> Value {
        self.contract.normalize(input)
    }

    fn validate_input(&self, input: &Value) -> Option<String> {
        self.contract.schema_error(input)
    }

    /// 执行轮只跑任务 prompt，不能反过来管理自己的定义；CronPauseSelf 只有执行轮才有目标。
    fn available_in_turn(&self, ctx: &ToolContext) -> bool {
        let automation_turn = automation_turn_id(ctx).is_some();
        match self.action {
            CronAction::List => true,
            CronAction::PauseSelf => automation_turn,
            CronAction::Create | CronAction::Update | CronAction::Delete => !automation_turn,
        }
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let result = match self.action {
            CronAction::Create => self.create(input, ctx).await,
            CronAction::List => self.list(ctx).await,
            CronAction::Update => self.update(input, ctx).await,
            CronAction::Delete => self.delete(input, ctx).await,
            CronAction::PauseSelf => self.pause_self(ctx).await,
        };
        result.unwrap_or_else(|outcome| outcome)
    }
}

#[cfg(test)]
mod tests;
