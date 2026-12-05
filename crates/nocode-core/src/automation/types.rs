//! 定时任务领域类型，对应 `@zcode/shared` 的 `automation-types.ts`。
//!
//! 字段名与原版 camelCase 一致：设置页和 RPC 直接用这些 serde 类型。SQLite 列名是
//! snake_case，映射留在 [`super::store`]。

use serde::{Deserialize, Deserializer, Serialize};
use std::sync::Arc;

/// 单个本地任务索引允许保留的定时任务定义总数；所有生命周期状态都计入。
pub const AUTOMATION_CREATE_LIMIT: i64 = 20;

/// 整条 automation 的生命周期。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleStatus {
    Active,
    Completed,
    Failed,
    Paused,
}

impl LifecycleStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Paused => "paused",
        }
    }

    /// 未知值按 `failed` 读：不再调度，也不会拖垮整个列表。
    pub(crate) fn parse(raw: &str) -> Self {
        match raw {
            "active" => Self::Active,
            "completed" => Self::Completed,
            "paused" => Self::Paused,
            _ => Self::Failed,
        }
    }
}

/// 单条 automation 当前一轮的派发信息态（供 UI/诊断）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchStatus {
    Idle,
    Claimed,
    Dispatched,
    FailedToDispatch,
}

impl DispatchStatus {
    pub(crate) fn parse(raw: &str) -> Self {
        match raw {
            "claimed" => Self::Claimed,
            "dispatched" => Self::Dispatched,
            "failed_to_dispatch" => Self::FailedToDispatch,
            _ => Self::Idle,
        }
    }
}

/// workspace 位置；本期恒为 local，remote 只为读旧库保留。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocationKind {
    Local,
    Remote,
}

/// 触发来源：定时 or 立即运行。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunTrigger {
    Schedule,
    Manual,
}

impl RunTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::Manual => "manual",
        }
    }

    pub(crate) fn parse(raw: &str) -> Self {
        match raw {
            "manual" => Self::Manual,
            _ => Self::Schedule,
        }
    }
}

/// 单次 run 的派发结果（scheduler 权威，驱动重试）。skipped=错过触发窗口。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunDispatchStatus {
    Claimed,
    Dispatched,
    FailedToDispatch,
    Skipped,
}

impl RunDispatchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claimed => "claimed",
            Self::Dispatched => "dispatched",
            Self::FailedToDispatch => "failed_to_dispatch",
            Self::Skipped => "skipped",
        }
    }

    pub(crate) fn parse(raw: &str) -> Self {
        match raw {
            "dispatched" => Self::Dispatched,
            "failed_to_dispatch" => Self::FailedToDispatch,
            "skipped" => Self::Skipped,
            _ => Self::Claimed,
        }
    }
}

/// 单次 run 产出 session 后的运行结果，仅用于展示。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcome {
    Running,
    Succeeded,
    Failed,
    Stopped,
}

impl RunOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw {
            "running" => Some(Self::Running),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "stopped" => Some(Self::Stopped),
            _ => None,
        }
    }
}

/// 自定义重复的单位；同时是 scheduleRule.unit 与会话侧 carrier 的 intervalUnit。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleUnit {
    Minute,
    Hourly,
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonthlyMode {
    Date,
    Weekday,
}

/// 自定义重复规则；cronExpr 保留为兼容展示，调度以本字段为权威。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRule {
    pub unit: ScheduleUnit,
    pub interval: i64,
    pub hour: i64,
    pub minute: i64,
    pub anchor_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekdays: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub month_days: Option<Vec<i64>>,
    /// yearly 用：1-12 人类月份。缺省回退 anchorAt 的月份（兼容未写该字段的旧记录）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub months: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_mode: Option<MonthlyMode>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelSelectionOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_level: Option<String>,
}

/// 结构化模型意图，对应 `modelSelectionSchema`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelSelection {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<ModelSelectionOptions>,
}

impl ModelSelection {
    pub fn new(provider_id: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            options: None,
        }
    }

    pub fn with_reasoning_level(mut self, level: impl Into<String>) -> Self {
        self.options = Some(ModelSelectionOptions {
            reasoning_level: Some(level.into()),
        });
        self
    }

    /// 按 schema 的 `trim().min(1)` 归一化；空的 options 与省略等价。不合法返回 `None`。
    pub(crate) fn normalized(&self) -> Option<Self> {
        let trimmed = |value: &str| {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_string())
        };
        let options = match &self.options {
            None => None,
            Some(options) => match &options.reasoning_level {
                None => None,
                Some(level) => Some(ModelSelectionOptions {
                    reasoning_level: Some(trimmed(level)?),
                }),
            },
        };
        Some(Self {
            provider_id: trimmed(&self.provider_id)?,
            model_id: trimmed(&self.model_id)?,
            options,
        })
    }
}

/// 一条定时任务定义 + 调度状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Automation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    /// 创建定义时固化，之后不跟随虚拟项目 roots 编辑。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_directories: Option<Vec<String>>,
    pub automation_id: String,
    pub title: String,
    /// 5 段 cron，本地时区。
    pub cron_expr: String,
    pub prompt: String,
    /// 缺失表示派发时继续跟随 Workspace 首选；存在时固定结构化模型意图。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    /// 权限模式；派发时透传，缺省走 workspace 默认。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// `workspaceIdentity?.trim() || workspacePath`
    pub workspace_key: String,
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    /// 会话内创建的 cron 绑定到当前 task；后续触发都投递回该 task，不再新建 session。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_task_id: Option<String>,
    pub location_kind: LocationKind,
    /// true=无限循环；false=有限次（配合 maxRuns）。
    pub recurring: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<i64>,
    /// 自定义重复的截止时间（本地所选日期的日末，毫秒时间戳）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_rule: Option<ScheduleRule>,
    /// 会话来源的只读调度是否已被用户在管理页显式删除并重设。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_edited_by_user: Option<bool>,
    pub run_count: i64,
    pub enabled: bool,
    pub lifecycle_status: LifecycleStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<i64>,
    pub dispatch_status: DispatchStatus,
    pub dispatch_attempts: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 一次触发的运行历史 / runId 幂等台账。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRun {
    /// `automationId:scheduledAt` / `automationId:manual:uuid`
    pub run_id: String,
    pub automation_id: String,
    pub workspace_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_at: Option<i64>,
    pub trigger: RunTrigger,
    /// 首次派发后固定；同一 run 的派发重试不得重新读取 Workspace 首选。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    pub dispatch_status: RunDispatchStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<RunOutcome>,
    /// dispatched 成功后回填，用于历史跳转。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub attempts: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 创建 automation 的入参（workspace 由调用方从 session 上下文注入）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AutomationCreateParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    /// 创建定义时固化，之后不跟随虚拟项目 roots 编辑。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_directories: Option<Vec<String>>,
    pub title: String,
    pub cron_expr: String,
    /// 仅创建期使用：由服务层基于真实当前时间换算为 cronExpr，不写入数据库。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_delay_minutes: Option<i64>,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub workspace_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    /// 当前会话内创建时由 runtime 注入，模型不可控。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_task_id: Option<String>,
    pub recurring: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_rule: Option<ScheduleRule>,
    /// 会话侧自定义重复 carrier。与 scheduleRule、relativeDelayMinutes 互斥。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval_unit: Option<ScheduleUnit>,
    /// 1–200 的整数间隔，必须与 intervalUnit 配对。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<i64>,
}

/// JSON 里「缺字段」和「显式 null」语义不同：外层 `None` 是不修改，`Some(None)` 是清空。
fn tri_state<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// 编辑 automation 的可变字段。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AutomationUpdateParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cron_expr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// `None`=不修改；`Some(None)`=清空，回退到 Workspace 首选。
    #[serde(
        deserialize_with = "tri_state",
        skip_serializing_if = "Option::is_none"
    )]
    pub model_selection: Option<Option<ModelSelection>>,
    /// `None`=不修改；`Some(None)`=清空，回退到 workspace 默认权限模式。
    #[serde(
        deserialize_with = "tri_state",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recurring: Option<bool>,
    /// `None`=通常不修改；recurring=true 时领域层会自动清空旧上限；
    /// 显式清空必须同时传 recurring=true。
    #[serde(
        deserialize_with = "tri_state",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_runs: Option<Option<i64>>,
    /// `None`=不修改；`Some(None)`=永不结束。
    #[serde(
        deserialize_with = "tri_state",
        skip_serializing_if = "Option::is_none"
    )]
    pub end_at: Option<Option<i64>>,
    /// `None`=不修改；`Some(None)`=恢复为普通 cron。
    #[serde(
        deserialize_with = "tri_state",
        skip_serializing_if = "Option::is_none"
    )]
    pub schedule_rule: Option<Option<ScheduleRule>>,
    /// 会话侧自定义重复 carrier（同 create 侧）。`None`=不修改。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval_unit: Option<ScheduleUnit>,
    /// 1–200 的整数间隔，必须与 intervalUnit 配对。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<i64>,
    /// 仅由管理页在用户实际修改调度时写入；`None`=保留原来源状态。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_edited_by_user: Option<bool>,
}

/// 写/单查操作的 workspace 归属；用于跨 workspace 隔离校验。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceScope {
    pub workspace_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
}

impl WorkspaceScope {
    pub fn new(workspace_path: impl Into<String>) -> Self {
        Self {
            workspace_path: workspace_path.into(),
            workspace_identity: None,
        }
    }

    pub fn key(&self) -> String {
        resolve_workspace_key(&self.workspace_path, self.workspace_identity.as_deref())
    }
}

/// `workspaceIdentity?.trim() || workspacePath`
pub fn resolve_workspace_key(workspace_path: &str, workspace_identity: Option<&str>) -> String {
    match workspace_identity.map(str::trim) {
        Some(identity) if !identity.is_empty() => identity.to_string(),
        _ => workspace_path.to_string(),
    }
}

/// UI 校验过的任务模式集合（`nocodeTaskModeSchema`）。
pub(crate) fn is_valid_task_mode(mode: &str) -> bool {
    matches!(
        mode,
        "default"
            | "yolo"
            | "guarded"
            | "plan"
            | "edit"
            | "acceptEdits"
            | "auto"
            | "dontAsk"
            | "bypassPermissions"
            | "autoEdit"
            | "build"
    )
}

/// 时钟注入点：生产用系统时钟，测试用可拨动的时钟。返回 Unix 毫秒。
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| chrono::Utc::now().timestamp_millis())
}

/// 定时任务域的错误。文案是用户/模型可见的，逐字沿用原版。
#[derive(Debug, thiserror::Error)]
pub enum AutomationError {
    #[error("非法的 cron 表达式：{0}")]
    InvalidCronExpr(String),
    #[error("非法的定时任务调度规则：{0}")]
    InvalidScheduleRule(String),
    #[error("非法的自定义重复入参：{0}")]
    InvalidIntervalCarrier(String),
    #[error("{0}")]
    InvalidMaxRunsUpdate(String),
    #[error("非法的相对时间定时任务：{0}")]
    InvalidRelativeDelay(String),
    /// 参数是格式化好的本地时间。
    #[error("一次性定时任务的目标时间（{0}）已过去；相对时间请使用 delayMinutes，绝对时间请确认未来时刻后重试")]
    StaleOneShot(String),
    #[error("[AUTOMATION_CREATE_LIMIT_REACHED] At most 20 automations may be retained. Delete an existing automation before creating another.")]
    CreateLimit,
    #[error("Invalid automation mode: {0}")]
    InvalidMode(String),
    #[error("project.bound-task")]
    ProjectBoundTask,
    #[error("project.creation-unavailable")]
    ProjectCreationUnavailable,
    #[error("Automation 不存在或不属于当前工作区")]
    NotInWorkspace,
    #[error("Automation 模型选择不可用，请重新选择模型与思考档位")]
    ModelSelectionUnavailable,
    #[error("Automation run 不存在或无法固定模型选择: {0}")]
    RunSelectionUnavailable(String),
    #[error("Automation 模型选择不合法")]
    InvalidModelSelection,
    #[error("additionalDirectories 必须是最多 256 项的非空字符串数组")]
    InvalidAdditionalDirectories,
    #[error("Automation immediate dispatcher is unavailable.")]
    DispatcherUnavailable,
    #[error("automation store: {0}")]
    Store(#[from] rusqlite::Error),
    #[error("automation store: {0}")]
    Io(#[from] std::io::Error),
    #[error("automation store task failed: {0}")]
    Join(String),
}

impl AutomationError {
    /// 创建上限是需要用户手动释放名额的产品边界，工具层据此关闭当前 turn 的恢复循环。
    pub fn is_create_limit(&self) -> bool {
        matches!(self, Self::CreateLimit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn automation_serializes_with_the_original_field_names() {
        let automation = Automation {
            project_id: None,
            host_id: None,
            additional_directories: None,
            automation_id: "automation-1".into(),
            title: "t".into(),
            cron_expr: "* * * * *".into(),
            prompt: "p".into(),
            model_selection: Some(ModelSelection::new("p", "m").with_reasoning_level("high")),
            mode: Some("build".into()),
            workspace_key: "/w".into(),
            workspace_path: "/w".into(),
            workspace_identity: None,
            target_task_id: Some("s".into()),
            location_kind: LocationKind::Local,
            recurring: true,
            max_runs: None,
            end_at: None,
            schedule_rule: None,
            schedule_edited_by_user: None,
            run_count: 3,
            enabled: true,
            lifecycle_status: LifecycleStatus::Active,
            next_run_at: Some(10),
            last_run_at: None,
            dispatch_status: DispatchStatus::FailedToDispatch,
            dispatch_attempts: 1,
            retry_at: Some(20),
            last_error: None,
            created_at: 1,
            updated_at: 2,
        };
        assert_eq!(
            serde_json::to_value(&automation).unwrap(),
            json!({
                "automationId": "automation-1",
                "title": "t",
                "cronExpr": "* * * * *",
                "prompt": "p",
                "modelSelection": {
                    "providerId": "p",
                    "modelId": "m",
                    "options": {"reasoningLevel": "high"}
                },
                "mode": "build",
                "workspaceKey": "/w",
                "workspacePath": "/w",
                "targetTaskId": "s",
                "locationKind": "local",
                "recurring": true,
                "runCount": 3,
                "enabled": true,
                "lifecycleStatus": "active",
                "nextRunAt": 10,
                "dispatchStatus": "failed_to_dispatch",
                "dispatchAttempts": 1,
                "retryAt": 20,
                "createdAt": 1,
                "updatedAt": 2
            })
        );
    }

    #[test]
    fn update_params_keep_missing_and_null_apart() {
        let missing: AutomationUpdateParams = serde_json::from_value(json!({})).unwrap();
        assert_eq!(missing.max_runs, None);
        assert_eq!(missing.schedule_rule, None);

        let cleared: AutomationUpdateParams = serde_json::from_value(json!({
            "maxRuns": null,
            "scheduleRule": null,
            "modelSelection": null,
            "mode": null,
            "endAt": null
        }))
        .unwrap();
        assert_eq!(cleared.max_runs, Some(None));
        assert_eq!(cleared.schedule_rule, Some(None));
        assert_eq!(cleared.model_selection, Some(None));
        assert_eq!(cleared.mode, Some(None));
        assert_eq!(cleared.end_at, Some(None));

        let set: AutomationUpdateParams =
            serde_json::from_value(json!({"maxRuns": 3, "intervalUnit": "hourly", "interval": 5}))
                .unwrap();
        assert_eq!(set.max_runs, Some(Some(3)));
        assert_eq!(set.interval_unit, Some(ScheduleUnit::Hourly));
    }

    #[test]
    fn model_selection_rejects_unknown_keys_and_blank_fields() {
        assert!(serde_json::from_value::<ModelSelection>(
            json!({"providerId": "p", "modelId": "m", "extra": 1})
        )
        .is_err());
        assert_eq!(ModelSelection::new("  ", "m").normalized(), None);
        assert_eq!(
            ModelSelection::new(" p ", " m ").normalized(),
            Some(ModelSelection::new("p", "m"))
        );
        let empty_options = ModelSelection {
            options: Some(ModelSelectionOptions::default()),
            ..ModelSelection::new("p", "m")
        };
        assert_eq!(
            empty_options.normalized(),
            Some(ModelSelection::new("p", "m"))
        );
    }

    #[test]
    fn workspace_key_prefers_a_non_blank_identity() {
        assert_eq!(resolve_workspace_key("/w", None), "/w");
        assert_eq!(resolve_workspace_key("/w", Some("  ")), "/w");
        assert_eq!(resolve_workspace_key("/w", Some(" id ")), "id");
    }

    #[test]
    fn limit_error_keeps_the_code_the_ui_matches_on() {
        let message = AutomationError::CreateLimit.to_string();
        assert_eq!(
            message,
            "[AUTOMATION_CREATE_LIMIT_REACHED] At most 20 automations may be retained. Delete an existing automation before creating another."
        );
        assert!(AutomationError::CreateLimit.is_create_limit());
    }
}
