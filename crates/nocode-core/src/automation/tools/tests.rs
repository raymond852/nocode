use serde_json::json;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::automation::store::test_support::{poke, temp_store, TestClock};
use crate::automation::store::{AutomationStore, CreateOptions};
use crate::automation::AUTOMATION_CREATE_LIMIT;
use crate::permission::{AlwaysAllowGate, CollabMode, ModeGate};

const NOW: i64 = 1_777_975_200_000;
const MINUTE: i64 = 60_000;
const WORKSPACE: &str = "/w";

struct Fixture {
    _dir: TempDir,
    store: Arc<AutomationStore>,
    clock: TestClock,
    tools: Vec<Arc<dyn Tool>>,
}

impl Fixture {
    fn new() -> Self {
        Self::with_mode(CollabMode::Build)
    }

    fn with_mode(mode: CollabMode) -> Self {
        let (dir, store, clock) = temp_store(NOW);
        let tools = cron_tools(
            AutomationService::new(store.clone()),
            ModelSelection::new("provider", "model").with_reasoning_level("high"),
            Arc::new(ModeGate::with_mode(AlwaysAllowGate, mode)),
        );
        Self {
            _dir: dir,
            store,
            clock,
            tools,
        }
    }

    fn tool(&self, name: &str) -> &Arc<dyn Tool> {
        self.tools
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("no tool {name}"))
    }

    /// 工具调用链路：规整、JSON Schema 校验、执行。
    async fn call(&self, name: &str, input: Value, ctx: &ToolContext) -> ToolOutcome {
        let tool = self.tool(name);
        let input = tool.normalize_input(input);
        match tool.validate_input(&input) {
            Some(error) => ToolOutcome::err(error),
            None => tool.execute(&input, ctx).await,
        }
    }

    fn seed(&self, title: &str, workspace: &str) -> String {
        let params = AutomationCreateParams {
            title: title.into(),
            cron_expr: "0 9 * * *".into(),
            prompt: "do it".into(),
            workspace_path: workspace.into(),
            recurring: true,
            ..Default::default()
        };
        self.store
            .create(
                &params,
                CreateOptions {
                    next_run_at: Some(NOW + 60 * MINUTE),
                    lifecycle_status: None,
                },
            )
            .unwrap()
            .automation_id
    }

    fn get(&self, id: &str) -> Automation {
        self.store.get(id, None).unwrap().unwrap()
    }

    fn count(&self) -> usize {
        self.store.list(None).unwrap().len()
    }
}

fn user_turn() -> ToolContext {
    ToolContext::with_workspace(WORKSPACE, WORKSPACE)
        .for_turn(CancellationToken::new(), Some("session-1".into()))
}

fn user_turn_in(session: &str) -> ToolContext {
    ToolContext::with_workspace(WORKSPACE, WORKSPACE)
        .for_turn(CancellationToken::new(), Some(session.into()))
}

fn automation_turn(id: &str) -> ToolContext {
    user_turn().with_automation_id(Some(id.into()))
}

fn parsed(outcome: &ToolOutcome) -> Value {
    assert!(outcome.ok, "{}", outcome.output);
    serde_json::from_str(&outcome.output).unwrap()
}

fn failed(outcome: ToolOutcome) -> String {
    assert!(!outcome.ok, "{}", outcome.output);
    outcome.output
}

fn created_id(outcome: &ToolOutcome) -> String {
    parsed(outcome)["automation"]["automationId"]
        .as_str()
        .unwrap()
        .to_string()
}

fn daily() -> Value {
    json!({"cron": "0 9 * * *", "prompt": "喝水", "title": "每天9点喝水"})
}

#[test]
fn names_kinds_and_budgets_match_the_contract() {
    let fixture = Fixture::new();
    let names: Vec<&str> = fixture.tools.iter().map(|tool| tool.name()).collect();
    assert_eq!(
        names,
        [
            "CronCreate",
            "CronList",
            "CronUpdate",
            "CronDelete",
            "CronPauseSelf"
        ]
    );
    for tool in &fixture.tools {
        let expected = if tool.name() == "CronList" {
            PermissionKind::ReadOnly
        } else {
            PermissionKind::Write
        };
        assert_eq!(tool.permission(), expected, "{}", tool.name());
        assert_eq!(tool.result_budget().max_model_bytes, 32_000);
        assert_eq!(tool.input_schema()["type"], "object");
        assert_eq!(tool.input_schema()["additionalProperties"], false);
    }
    assert!(fixture.tool("CronList").concurrency_safe(&json!({})));
    assert!(!fixture.tool("CronCreate").concurrency_safe(&json!({})));
}

#[test]
fn descriptions_append_the_usage_lines_verbatim() {
    let fixture = Fixture::new();
    let create = fixture.tool("CronCreate").description();
    assert!(
        create.starts_with("Create a persistent scheduled automation in the current workspace.")
    );
    assert!(create.contains("or call CronCreate.\n\nUsage:\n- Use this only when the user"));
    assert_eq!(create.matches("\n- ").count(), 14);
    assert!(create.ends_with("The run cannot edit or delete the automation itself."));

    let update = fixture.tool("CronUpdate").description();
    assert_eq!(update.matches("\n- ").count(), 9);
    let pause = fixture.tool("CronPauseSelf").description();
    assert_eq!(pause.matches("\n- ").count(), 3);

    assert_eq!(
        fixture.tool("CronList").description(),
        "List scheduled automations in the current workspace."
    );
    assert_eq!(
        fixture.tool("CronDelete").description(),
        "Delete a scheduled automation from the current workspace by automation id."
    );
}

#[test]
fn input_schemas_match_the_generated_shapes() {
    let fixture = Fixture::new();
    let create = fixture.tool("CronCreate").input_schema();
    assert_eq!(create["required"], json!(["prompt", "title"]));
    let delay = &create["properties"]["delayMinutes"];
    assert_eq!(
        delay["oneOf"],
        json!([
            {"type": "integer", "exclusiveMinimum": 0, "maximum": 525600},
            {"type": "null"}
        ])
    );
    assert!(delay["description"]
        .as_str()
        .unwrap()
        .starts_with("For any relative delay"));
    let max_runs = &create["properties"]["maxRuns"];
    assert_eq!(max_runs["type"], "integer");
    assert_eq!(max_runs["exclusiveMinimum"], 0);
    let interval = &create["properties"]["interval"];
    assert_eq!(
        (&interval["minimum"], &interval["maximum"]),
        (&json!(1), &json!(200))
    );
    assert_eq!(
        create["properties"]["intervalUnit"]["enum"],
        json!(["minute", "hourly", "daily", "weekly", "monthly", "yearly"])
    );
    assert_eq!(create["properties"]["cron"]["minLength"], 1);

    let update = fixture.tool("CronUpdate").input_schema();
    assert_eq!(update["required"], json!(["id", "title"]));
    assert_eq!(
        update["properties"]["maxRuns"]["oneOf"],
        json!([{"type": "integer", "exclusiveMinimum": 0}, {"type": "null"}])
    );
    assert!(update.get("anyOf").is_none());

    assert_eq!(
        fixture.tool("CronDelete").input_schema()["required"],
        json!(["id"])
    );
    for name in ["CronList", "CronPauseSelf"] {
        let schema = fixture.tool(name).input_schema();
        assert_eq!(schema["properties"], json!({}));
        assert!(schema.get("required").is_none());
    }
}

#[test]
fn visibility_follows_the_turn_identity() {
    let fixture = Fixture::new();
    let visible = |ctx: &ToolContext| -> Vec<&str> {
        fixture
            .tools
            .iter()
            .filter(|tool| tool.available_in_turn(ctx))
            .map(|tool| tool.name())
            .collect()
    };
    assert_eq!(
        visible(&user_turn()),
        ["CronCreate", "CronList", "CronUpdate", "CronDelete"]
    );
    assert_eq!(
        visible(&automation_turn("a")),
        ["CronList", "CronPauseSelf"]
    );
    assert_eq!(
        visible(&automation_turn("   ")),
        ["CronCreate", "CronList", "CronUpdate", "CronDelete"],
        "空身份不算执行轮"
    );
}

#[tokio::test]
async fn create_saves_the_session_context_the_model_cannot_set() {
    let fixture = Fixture::new();
    let outcome = fixture.call("CronCreate", daily(), &user_turn()).await;
    let id = created_id(&outcome);
    let automation = fixture.get(&id);
    assert_eq!(automation.title, "每天9点喝水");
    assert_eq!(automation.prompt, "喝水");
    assert_eq!(automation.cron_expr, "0 9 * * *");
    assert!(automation.recurring);
    assert_eq!(automation.max_runs, None);
    assert_eq!(automation.workspace_path, WORKSPACE);
    assert_eq!(automation.workspace_identity, None);
    assert_eq!(automation.target_task_id.as_deref(), Some("session-1"));
    assert_eq!(automation.mode.as_deref(), Some("build"));
    assert_eq!(
        automation.model_selection,
        Some(ModelSelection::new("provider", "model").with_reasoning_level("high"))
    );
    assert!(automation.next_run_at.is_some_and(|next| next > NOW));
}

#[tokio::test]
async fn create_output_is_compact_and_in_contract_order() {
    let fixture = Fixture::new();
    let outcome = fixture.call("CronCreate", daily(), &user_turn()).await;
    let id = created_id(&outcome);
    let next = fixture.get(&id).next_run_at.unwrap();
    assert_eq!(
        outcome.output,
        format!(
            "{{\"automation\":{{\"automationId\":\"{id}\",\"title\":\"每天9点喝水\",\
             \"cronExpr\":\"0 9 * * *\",\"prompt\":\"喝水\",\"enabled\":true,\
             \"lifecycleStatus\":\"active\",\"nextRunAt\":{next},\"runCount\":0,\
             \"recurring\":true}},\"message\":\"Created automation {id}.\"}}"
        )
    );
}

#[tokio::test]
async fn auto_mode_is_saved_as_build_and_other_modes_are_kept() {
    let fixture = Fixture::with_mode(CollabMode::Auto);
    let id = created_id(&fixture.call("CronCreate", daily(), &user_turn()).await);
    assert_eq!(fixture.get(&id).mode.as_deref(), Some("build"));

    let fixture = Fixture::with_mode(CollabMode::Yolo);
    let id = created_id(&fixture.call("CronCreate", daily(), &user_turn()).await);
    assert_eq!(fixture.get(&id).mode.as_deref(), Some("yolo"));
}

#[tokio::test]
async fn relative_delays_are_one_shots_anchored_to_the_host_clock() {
    let fixture = Fixture::new();
    let input = json!({"delayMinutes": 8, "prompt": "上课", "title": "8分钟后上课提醒"});
    let id = created_id(&fixture.call("CronCreate", input, &user_turn()).await);
    let automation = fixture.get(&id);
    assert!(!automation.recurring);
    assert_eq!(automation.next_run_at, Some(NOW + 8 * MINUTE));
}

#[tokio::test]
async fn a_null_delay_means_an_ordinary_cron() {
    let fixture = Fixture::new();
    let mut input = daily();
    input["delayMinutes"] = Value::Null;
    let id = created_id(&fixture.call("CronCreate", input, &user_turn()).await);
    assert!(fixture.get(&id).recurring);
}

#[tokio::test]
async fn finite_runs_keep_their_limit() {
    let fixture = Fixture::new();
    let mut input = daily();
    input["recurring"] = json!(false);
    input["maxRuns"] = json!(3);
    let id = created_id(&fixture.call("CronCreate", input, &user_turn()).await);
    let automation = fixture.get(&id);
    assert!(!automation.recurring);
    assert_eq!(automation.max_runs, Some(3));
}

#[tokio::test]
async fn the_interval_carrier_becomes_a_recurring_schedule_rule() {
    let fixture = Fixture::new();
    let input = json!({
        "cron": "0 9 * * *",
        "prompt": "p",
        "title": "每40天",
        "intervalUnit": "daily",
        "interval": 40,
    });
    let outcome = fixture.call("CronCreate", input, &user_turn()).await;
    let rule = &parsed(&outcome)["automation"]["scheduleRule"];
    assert_eq!(rule["unit"], "daily");
    assert_eq!(rule["interval"], 40);
    let automation = fixture.get(&created_id(&outcome));
    assert!(automation.recurring);
    assert_eq!(automation.schedule_rule.unwrap().interval, 40);
}

#[tokio::test]
async fn invalid_cron_reaches_the_model_as_the_service_error() {
    let fixture = Fixture::new();
    let input = json!({"cron": "nonsense", "prompt": "p", "title": "t"});
    let error = failed(fixture.call("CronCreate", input, &user_turn()).await);
    assert!(error.starts_with("非法的 cron 表达式"), "{error}");
    assert_eq!(fixture.count(), 0);
}

#[tokio::test]
async fn automation_turns_cannot_change_automations() {
    let fixture = Fixture::new();
    let id = fixture.seed("kept", WORKSPACE);
    let ctx = automation_turn(&id);
    let calls = [
        ("CronCreate", daily()),
        ("CronUpdate", json!({"id": id, "title": "hijacked"})),
        ("CronDelete", json!({"id": id})),
    ];
    for (name, input) in calls {
        assert_eq!(
            failed(fixture.call(name, input, &ctx).await),
            format!("{name} is not allowed while running a scheduled automation.")
        );
    }
    assert_eq!(fixture.count(), 1);
    assert_eq!(fixture.get(&id).title, "kept");
}

#[tokio::test]
async fn the_turn_check_comes_before_input_parsing() {
    let fixture = Fixture::new();
    // JSON Schema 放行、zod 不放行的入参：执行轮看到的还是身份错误。
    let input = json!({"prompt": "   ", "title": "t"});
    assert_eq!(
        failed(
            fixture
                .call("CronCreate", input, &automation_turn("a"))
                .await
        ),
        "CronCreate is not allowed while running a scheduled automation."
    );
}

#[tokio::test]
async fn bound_sessions_cannot_create_another_automation() {
    let fixture = Fixture::new();
    fixture.call("CronCreate", daily(), &user_turn()).await;
    assert_eq!(
        failed(fixture.call("CronCreate", daily(), &user_turn()).await),
        "Cannot create a scheduled task inside a session that already belongs to a scheduled task. \
         Ask the user to start a new chat to create another scheduled task."
    );
    assert_eq!(fixture.count(), 1);

    let outcome = fixture
        .call("CronCreate", daily(), &user_turn_in("session-2"))
        .await;
    assert!(outcome.ok, "{}", outcome.output);
}

#[tokio::test]
async fn users_can_still_manage_the_task_bound_to_their_session() {
    let fixture = Fixture::new();
    let id = created_id(&fixture.call("CronCreate", daily(), &user_turn()).await);
    let input = json!({"id": id, "title": "改名"});
    assert!(fixture.call("CronUpdate", input, &user_turn()).await.ok);
    assert!(
        fixture
            .call("CronDelete", json!({"id": id}), &user_turn())
            .await
            .ok
    );
}

#[tokio::test]
async fn an_unknown_binding_fails_closed() {
    let fixture = Fixture::new();
    poke(&fixture.store, "DROP TABLE automations");
    assert_eq!(
        failed(fixture.call("CronCreate", daily(), &user_turn()).await),
        "Cannot verify whether this session belongs to a scheduled task. Try again later."
    );
}

#[tokio::test]
async fn a_session_less_call_skips_the_binding_check() {
    let fixture = Fixture::new();
    let ctx = ToolContext::with_workspace(WORKSPACE, WORKSPACE);
    let id = created_id(&fixture.call("CronCreate", daily(), &ctx).await);
    assert_eq!(fixture.get(&id).target_task_id, None);
}

#[tokio::test]
async fn the_limit_stops_the_turn_with_a_message_that_does_not_invite_recovery() {
    let fixture = Fixture::new();
    for index in 0..AUTOMATION_CREATE_LIMIT {
        fixture.seed(&format!("t{index}"), "/elsewhere");
    }
    let outcome = fixture.call("CronCreate", daily(), &user_turn()).await;
    assert!(outcome.stop_turn);
    assert_eq!(
        failed(outcome),
        "Automation creation was not performed because the global retained-task limit of 20 was \
         reached. This limit cannot be recovered automatically in the current turn. Do not list, \
         delete, overwrite, retry, or use another tool. Reply once in the user's language that \
         they must manually delete an existing task on the Automations page and then retry."
    );
    assert_eq!(fixture.count(), AUTOMATION_CREATE_LIMIT as usize);
}

#[test]
fn the_limit_fallback_follows_the_input_language() {
    assert_eq!(
        create_limit_fallback("每天9点提醒我"),
        "定时任务已达到 20 个上限，本次未创建。请前往“自动化”手动删除一个已有任务后重试。"
    );
    assert_eq!(
        create_limit_fallback("remind me"),
        "The limit of 20 scheduled tasks has been reached, so no task was created. Manually \
         delete an existing task on the Automations page, then try again."
    );
}

#[tokio::test]
async fn list_is_scoped_to_the_workspace_and_stays_available_in_runs() {
    let fixture = Fixture::new();
    let here = fixture.seed("here", WORKSPACE);
    fixture.seed("there", "/elsewhere");
    let outcome = fixture
        .call("CronList", json!({}), &automation_turn(&here))
        .await;
    let automations = parsed(&outcome)["automations"].as_array().unwrap().clone();
    assert_eq!(automations.len(), 1);
    assert_eq!(automations[0]["automationId"], here.as_str());
    assert_eq!(automations[0]["title"], "here");
    assert_eq!(automations[0]["lifecycleStatus"], "active");
    assert_eq!(automations[0]["nextRunAt"], NOW + 60 * MINUTE);
    assert!(automations[0].get("lastRunAt").is_none());
    assert!(automations[0].get("maxRuns").is_none());
    assert!(automations[0].get("scheduleRule").is_none());
    assert!(automations[0].get("modelSelection").is_none());
    assert!(automations[0].get("mode").is_none());
}

#[tokio::test]
async fn update_changes_only_the_fields_it_was_given() {
    let fixture = Fixture::new();
    let id = fixture.seed("old", WORKSPACE);
    let input = json!({"id": id, "title": "新标题", "cron": "*/6 * * * *"});
    let outcome = fixture.call("CronUpdate", input, &user_turn()).await;
    let output = parsed(&outcome);
    assert_eq!(output["message"], format!("Updated automation {id}."));
    assert_eq!(output["automation"]["title"], "新标题");
    assert_eq!(output["automation"]["cronExpr"], "*/6 * * * *");
    assert_eq!(fixture.get(&id).prompt, "do it");
}

#[tokio::test]
async fn updates_to_a_missing_or_foreign_automation_say_so() {
    let fixture = Fixture::new();
    let elsewhere = fixture.seed("there", "/elsewhere");
    for id in ["missing", elsewhere.as_str()] {
        let input = json!({"id": id, "title": "x"});
        assert_eq!(
            failed(fixture.call("CronUpdate", input, &user_turn()).await),
            "Scheduled task not found in the current workspace."
        );
    }
    assert_eq!(fixture.get(&elsewhere).title, "there");
}

#[tokio::test]
async fn the_carrier_switches_a_finite_automation_to_an_endless_one() {
    let fixture = Fixture::new();
    let mut input = daily();
    input["recurring"] = json!(false);
    input["maxRuns"] = json!(2);
    let id = created_id(&fixture.call("CronCreate", input, &user_turn()).await);

    let update = json!({
        "id": id,
        "title": "每40天",
        "cron": "0 9 * * *",
        "intervalUnit": "daily",
        "interval": 40,
    });
    assert!(fixture.call("CronUpdate", update, &user_turn()).await.ok);
    let automation = fixture.get(&id);
    assert!(automation.recurring);
    assert_eq!(automation.max_runs, None);
    assert_eq!(automation.schedule_rule.unwrap().interval, 40);
}

#[tokio::test]
async fn max_runs_can_be_set_and_cleared() {
    let fixture = Fixture::new();
    let id = fixture.seed("t", WORKSPACE);
    let finite = json!({"id": id, "title": "t", "recurring": false, "maxRuns": 4});
    assert!(fixture.call("CronUpdate", finite, &user_turn()).await.ok);
    assert_eq!(fixture.get(&id).max_runs, Some(4));

    let endless = json!({"id": id, "title": "t", "recurring": true, "maxRuns": null});
    assert!(fixture.call("CronUpdate", endless, &user_turn()).await.ok);
    let automation = fixture.get(&id);
    assert!(automation.recurring);
    assert_eq!(automation.max_runs, None);
}

#[tokio::test]
async fn delete_reports_both_outcomes() {
    let fixture = Fixture::new();
    let id = fixture.seed("t", WORKSPACE);
    let elsewhere = fixture.seed("there", "/elsewhere");

    let outcome = fixture
        .call("CronDelete", json!({"id": id}), &user_turn())
        .await;
    assert_eq!(
        outcome.output,
        format!("{{\"deleted\":true,\"id\":\"{id}\",\"message\":\"Deleted automation {id}.\"}}")
    );
    let outcome = fixture
        .call("CronDelete", json!({"id": elsewhere}), &user_turn())
        .await;
    assert!(outcome.ok, "没找到不是工具错误");
    let output = parsed(&outcome);
    assert_eq!(output["deleted"], false);
    assert_eq!(
        output["message"],
        format!("Automation {elsewhere} was not found in the current workspace.")
    );
    assert!(fixture.store.get(&elsewhere, None).unwrap().is_some());
}

#[tokio::test]
async fn pause_self_targets_only_the_automation_of_this_run() {
    let fixture = Fixture::new();
    let target = fixture.seed("target", WORKSPACE);
    let other = fixture.seed("other", WORKSPACE);
    let outcome = fixture
        .call("CronPauseSelf", json!({}), &automation_turn(&target))
        .await;
    let output = parsed(&outcome);
    assert_eq!(output["paused"], true);
    assert_eq!(output["id"], target.as_str());
    assert_eq!(
        output["message"],
        format!(
            "Paused automation {target}. It will not run on schedule until the user resumes it."
        )
    );
    assert_eq!(
        fixture.get(&target).lifecycle_status,
        LifecycleStatus::Paused
    );
    assert_eq!(
        fixture.get(&other).lifecycle_status,
        LifecycleStatus::Active
    );

    let outcome = fixture
        .call("CronPauseSelf", json!({}), &automation_turn(&target))
        .await;
    let output = parsed(&outcome);
    assert_eq!(output["paused"], false);
    assert_eq!(
        output["message"],
        format!(
            "Automation {target} is not active (already paused, completed, failed, or deleted), \
             so nothing changed."
        )
    );
}

#[tokio::test]
async fn pause_self_needs_a_run_identity_and_takes_no_input() {
    let fixture = Fixture::new();
    let id = fixture.seed("t", WORKSPACE);
    for ctx in [user_turn(), automation_turn("  ")] {
        assert_eq!(
            failed(fixture.call("CronPauseSelf", json!({}), &ctx).await),
            "CronPauseSelf is only available while running a scheduled automation."
        );
    }
    assert_eq!(
        failed(
            fixture
                .call("CronPauseSelf", json!({"id": id}), &automation_turn("a"))
                .await
        ),
        "<tool_use_error>InputValidationError: CronPauseSelf failed due to the following issue:\n\
         An unexpected parameter `id` was provided</tool_use_error>"
    );
    assert_eq!(fixture.get(&id).lifecycle_status, LifecycleStatus::Active);
}

#[tokio::test]
async fn the_run_identity_is_trimmed() {
    let fixture = Fixture::new();
    let id = fixture.seed("t", WORKSPACE);
    let ctx = automation_turn(&format!("  {id} "));
    assert_eq!(
        parsed(&fixture.call("CronPauseSelf", json!({}), &ctx).await)["id"],
        id.as_str()
    );
}

fn schema_error(tool: &str, input: Value) -> String {
    let fixture = Fixture::new();
    let tool = fixture.tool(tool);
    tool.validate_input(&tool.normalize_input(input))
        .expect("input must be rejected")
}

fn wrapped(body: &str) -> String {
    format!("<tool_use_error>InputValidationError: {body}</tool_use_error>")
}

#[test]
fn missing_parameters_are_listed_in_field_order() {
    assert_eq!(
        schema_error("CronCreate", json!({})),
        wrapped(
            "CronCreate failed due to the following issues:\n\
             The required parameter `prompt` is missing\n\
             The required parameter `title` is missing"
        )
    );
    assert_eq!(
        schema_error("CronUpdate", json!({"title": "t"})),
        wrapped(
            "CronUpdate failed due to the following issue:\n\
             The required parameter `id` is missing"
        )
    );
}

#[test]
fn unexpected_parameters_are_named() {
    let mut input = daily();
    input["workspace"] = json!("/w");
    assert_eq!(
        schema_error("CronCreate", input),
        wrapped(
            "CronCreate failed due to the following issue:\n\
             An unexpected parameter `workspace` was provided"
        )
    );
    assert_eq!(
        schema_error("CronList", json!({"limit": 1})),
        wrapped(
            "CronList failed due to the following issue:\n\
             An unexpected parameter `limit` was provided"
        )
    );
}

#[test]
fn parameter_lines_go_missing_then_unexpected_then_wrong_type() {
    let input = json!({"cron": 5, "title": "t", "extra": true});
    assert_eq!(
        schema_error("CronCreate", input),
        wrapped(
            "CronCreate failed due to the following issues:\n\
             The required parameter `prompt` is missing\n\
             An unexpected parameter `extra` was provided\n\
             The parameter `cron` type is expected as `string` but provided as `number`"
        )
    );
}

#[test]
fn integer_fields_report_int_for_fractions_and_number_for_the_rest() {
    let input = json!({
        "prompt": "p",
        "title": "t",
        "cron": "* * * * *",
        "recurring": "yes",
        "maxRuns": 1.5,
        "intervalUnit": "daily",
        "interval": "2",
    });
    assert_eq!(
        schema_error("CronCreate", input),
        wrapped(
            "CronCreate failed due to the following issues:\n\
             The parameter `recurring` type is expected as `boolean` but provided as `string`\n\
             The parameter `maxRuns` type is expected as `int` but provided as `number`\n\
             The parameter `interval` type is expected as `number` but provided as `string`"
        )
    );
}

#[test]
fn a_non_object_input_has_an_empty_parameter_name() {
    let fixture = Fixture::new();
    let tool = fixture.tool("CronCreate");
    assert_eq!(
        tool.validate_input(&json!([1])).unwrap(),
        wrapped(
            "CronCreate failed due to the following issue:\n\
             The parameter `` type is expected as `object` but provided as `array`"
        )
    );
    assert_eq!(
        tool.validate_input(&tool.normalize_input(json!("not json")))
            .unwrap(),
        wrapped(
            "CronCreate failed due to the following issue:\n\
             The parameter `` type is expected as `object` but provided as `string`"
        )
    );
}

#[test]
fn range_failures_are_dumped_as_issues() {
    let mut input = daily();
    input["intervalUnit"] = json!("daily");
    input["interval"] = json!(201);
    assert_eq!(
        schema_error("CronCreate", input),
        wrapped(
            r#"[
  {
    "origin": "number",
    "code": "too_big",
    "maximum": 200,
    "inclusive": true,
    "path": [
      "interval"
    ],
    "message": "Too big: expected number to be <=200"
  }
]"#
        )
    );

    let mut input = daily();
    input["intervalUnit"] = json!("daily");
    input["interval"] = json!(0);
    assert_eq!(
        schema_error("CronCreate", input),
        wrapped(
            r#"[
  {
    "origin": "number",
    "code": "too_small",
    "minimum": 1,
    "inclusive": true,
    "path": [
      "interval"
    ],
    "message": "Too small: expected number to be >=1"
  }
]"#
        )
    );
}

#[test]
fn an_oversized_delay_is_reported_as_too_big_not_as_a_union() {
    let input = json!({"prompt": "p", "title": "t", "delayMinutes": 525601});
    assert_eq!(
        schema_error("CronCreate", input),
        wrapped(
            r#"[
  {
    "origin": "number",
    "code": "too_big",
    "maximum": 525600,
    "inclusive": true,
    "path": [
      "delayMinutes"
    ],
    "message": "Too big: expected number to be <=525600"
  }
]"#
        )
    );
}

#[test]
fn a_bad_nullable_integer_falls_back_to_the_union_issue() {
    let input = json!({"prompt": "p", "title": "t", "delayMinutes": "soon"});
    assert_eq!(
        schema_error("CronCreate", input),
        wrapped(
            r#"[
  {
    "code": "invalid_union",
    "errors": [
      [
        {
          "expected": "number",
          "code": "invalid_type",
          "path": [],
          "message": "Invalid input: expected number, received string"
        }
      ],
      [
        {
          "expected": "null",
          "code": "invalid_type",
          "path": [],
          "message": "Invalid input: expected null, received string"
        }
      ]
    ],
    "path": [
      "delayMinutes"
    ],
    "message": "Invalid input"
  }
]"#
        )
    );

    let input = json!({"id": "a", "title": "t", "maxRuns": 1.5});
    assert_eq!(
        schema_error("CronUpdate", input),
        wrapped(
            r#"[
  {
    "code": "invalid_union",
    "errors": [
      [
        {
          "expected": "int",
          "format": "safeint",
          "code": "invalid_type",
          "path": [],
          "message": "Invalid input: expected int, received number"
        }
      ],
      [
        {
          "expected": "null",
          "code": "invalid_type",
          "path": [],
          "message": "Invalid input: expected null, received number"
        }
      ]
    ],
    "path": [
      "maxRuns"
    ],
    "message": "Invalid input"
  }
]"#
        )
    );
}

#[test]
fn a_fraction_in_a_nullable_field_still_runs_the_refinements() {
    // int 检查没过只是 dirty，refinement 照跑，runtime 的问题盖过 union。
    let input = json!({"prompt": "p", "title": "t", "cron": "* * * * *", "delayMinutes": 1.5});
    assert_eq!(
        schema_error("CronCreate", input),
        wrapped(
            r#"[
  {
    "code": "custom",
    "path": [
      "cron"
    ],
    "message": "a relative delay must omit cron; the host computes the schedule from its real clock"
  }
]"#
        )
    );
}

#[test]
fn unknown_units_list_the_options() {
    let mut input = daily();
    input["intervalUnit"] = json!("fortnightly");
    input["interval"] = json!(2);
    assert_eq!(
        schema_error("CronCreate", input),
        wrapped(
            r#"[
  {
    "code": "invalid_value",
    "values": [
      "minute",
      "hourly",
      "daily",
      "weekly",
      "monthly",
      "yearly"
    ],
    "path": [
      "intervalUnit"
    ],
    "message": "Invalid option: expected one of \"minute\"|\"hourly\"|\"daily\"|\"weekly\"|\"monthly\"|\"yearly\""
  }
]"#
        )
    );
}

#[test]
fn an_empty_string_keeps_field_order_and_lets_refinements_run() {
    assert_eq!(
        schema_error("CronCreate", json!({"prompt": "", "title": "t"})),
        wrapped(
            r#"[
  {
    "origin": "string",
    "code": "too_small",
    "minimum": 1,
    "inclusive": true,
    "path": [
      "prompt"
    ],
    "message": "Too small: expected string to have >=1 characters"
  },
  {
    "code": "custom",
    "path": [
      "cron"
    ],
    "message": "cron is required when delayMinutes is not set"
  }
]"#
        )
    );
}

#[test]
fn a_type_error_elsewhere_stops_the_refinements() {
    assert_eq!(
        schema_error("CronCreate", json!({"prompt": "p", "title": 1})),
        wrapped(
            "CronCreate failed due to the following issue:\n\
             The parameter `title` type is expected as `string` but provided as `number`"
        )
    );
}

async fn parse_error(tool: &str, input: Value) -> String {
    let fixture = Fixture::new();
    let outcome = fixture.call(tool, input, &user_turn()).await;
    assert_eq!(fixture.count(), 0);
    failed(outcome)
}

fn custom_error(path: &str, message: &str) -> String {
    format!(
        r#"[
  {{
    "code": "custom",
    "message": "{message}",
    "path": [
      "{path}"
    ]
  }}
]"#
    )
}

#[tokio::test]
async fn refinements_after_the_schema_check_are_plain_zod_errors() {
    let cases = [
        (
            json!({"prompt": "p", "title": "t"}),
            "cron",
            "cron is required when delayMinutes is not set",
        ),
        (
            json!({"prompt": "p", "title": "t", "delayMinutes": 3, "cron": "* * * * *"}),
            "cron",
            "a relative delay must omit cron; the host computes the schedule from its real clock",
        ),
        (
            json!({"prompt": "p", "title": "t", "delayMinutes": 3, "recurring": true}),
            "recurring",
            "a relative delay creates a one-shot automation and cannot use recurring=true",
        ),
        (
            json!({"prompt": "p", "title": "t", "delayMinutes": 3, "maxRuns": 2}),
            "maxRuns",
            "a relative delay runs once and cannot use maxRuns",
        ),
        (
            json!({"prompt": "p", "title": "t", "cron": "* * * * *", "interval": 3}),
            "interval",
            "intervalUnit and interval must be set together",
        ),
        (
            json!({"prompt": "p", "title": "t", "cron": "* * * * *", "intervalUnit": "daily"}),
            "interval",
            "intervalUnit and interval must be set together",
        ),
        (
            json!({
                "prompt": "p", "title": "t", "cron": "* * * * *",
                "intervalUnit": "daily", "interval": 3, "recurring": false,
            }),
            "recurring",
            "intervalUnit is a recurring carrier and requires recurring=true",
        ),
        (
            json!({
                "prompt": "p", "title": "t", "cron": "* * * * *",
                "intervalUnit": "daily", "interval": 3, "maxRuns": 2,
            }),
            "maxRuns",
            "intervalUnit is a recurring carrier and cannot combine with maxRuns",
        ),
    ];
    for (input, path, message) in cases {
        assert_eq!(
            parse_error("CronCreate", input).await,
            custom_error(path, message)
        );
    }
}

#[tokio::test]
async fn every_failed_refinement_is_reported() {
    let input = json!({
        "prompt": "p", "title": "t", "delayMinutes": 3, "intervalUnit": "daily", "interval": 3,
    });
    assert_eq!(
        parse_error("CronCreate", input).await,
        custom_error(
            "intervalUnit",
            "intervalUnit is a recurring carrier and cannot combine with a relative delayMinutes"
        )
    );

    let input = json!({
        "prompt": "p", "title": "t", "delayMinutes": 3, "recurring": true, "maxRuns": 2,
    });
    assert_eq!(
        parse_error("CronCreate", input).await,
        r#"[
  {
    "code": "custom",
    "message": "a relative delay creates a one-shot automation and cannot use recurring=true",
    "path": [
      "recurring"
    ]
  },
  {
    "code": "custom",
    "message": "a relative delay runs once and cannot use maxRuns",
    "path": [
      "maxRuns"
    ]
  }
]"#
    );
}

#[tokio::test]
async fn update_refinements_match_the_contract() {
    let cases = [
        (
            json!({"id": "a", "title": "t", "maxRuns": null}),
            "maxRuns",
            "Clearing maxRuns requires recurring=true in the same update",
        ),
        (
            json!({"id": "a", "title": "t", "recurring": true, "maxRuns": 2}),
            "maxRuns",
            "recurring=true cannot be combined with a numeric maxRuns",
        ),
        (
            json!({"id": "a", "title": "t", "interval": 2}),
            "interval",
            "intervalUnit and interval must be set together",
        ),
        (
            json!({
                "id": "a", "title": "t", "intervalUnit": "daily", "interval": 2,
                "recurring": false,
            }),
            "recurring",
            "intervalUnit is a recurring carrier and cannot combine with recurring=false",
        ),
        (
            json!({"id": "a", "title": "t", "intervalUnit": "daily", "interval": 2, "maxRuns": 3}),
            "maxRuns",
            "intervalUnit is a recurring carrier and only allows maxRuns=null with recurring=true",
        ),
    ];
    for (input, path, message) in cases {
        assert_eq!(
            parse_error("CronUpdate", input).await,
            custom_error(path, message)
        );
    }
}

#[tokio::test]
async fn blank_strings_and_non_positive_numbers_pass_the_schema_and_fail_in_the_handler() {
    assert_eq!(
        parse_error(
            "CronCreate",
            json!({"prompt": "   ", "title": "t", "cron": "* * * * *"})
        )
        .await,
        r#"[
  {
    "code": "too_small",
    "minimum": 1,
    "type": "string",
    "inclusive": true,
    "exact": false,
    "message": "String must contain at least 1 character(s)",
    "path": [
      "prompt"
    ]
  }
]"#
    );
    for (field, value, input) in [
        (
            "delayMinutes",
            0,
            json!({"prompt": "p", "title": "t", "delayMinutes": 0}),
        ),
        (
            "maxRuns",
            -2,
            json!({"prompt": "p", "title": "t", "cron": "* * * * *", "recurring": false, "maxRuns": -2}),
        ),
    ] {
        assert_eq!(
            parse_error("CronCreate", input).await,
            format!(
                r#"[
  {{
    "code": "too_small",
    "minimum": 0,
    "type": "number",
    "inclusive": false,
    "exact": false,
    "message": "Number must be greater than 0",
    "path": [
      "{field}"
    ]
  }}
]"#
            ),
            "{value}"
        );
    }
    assert_eq!(
        parse_error("CronDelete", json!({"id": "  "})).await,
        r#"[
  {
    "code": "too_small",
    "minimum": 1,
    "type": "string",
    "inclusive": true,
    "exact": false,
    "message": "String must contain at least 1 character(s)",
    "path": [
      "id"
    ]
  }
]"#
    );
}

#[test]
fn a_blank_string_next_to_a_real_schema_failure_is_canonicalized() {
    let input = json!({"prompt": "   ", "title": "t", "cron": "* * * * *", "delayMinutes": 600000});
    let error = schema_error("CronCreate", input);
    assert!(
        error.contains("\"message\": \"Too small: expected string to have >=1 characters\""),
        "{error}"
    );
    assert!(error.contains("\"message\": \"Too big: expected number to be <=525600\""));
    assert!(error.contains("a relative delay must omit cron"));
}

#[test]
fn the_input_is_trimmed_once_it_parses() {
    let fixture = Fixture::new();
    let tool = fixture.tool("CronCreate");
    assert_eq!(
        tool.normalize_input(
            json!({"cron": " 0 9 * * * ", "prompt": " p\n", "title": "\u{3000}t"})
        ),
        json!({"cron": "0 9 * * *", "prompt": "p", "title": "t"})
    );
    // 不通过时保留原文，错误文本引用的才是模型传的值。
    let raw = json!({"cron": " 0 9 * * * ", "prompt": "   ", "title": "t"});
    assert_eq!(tool.normalize_input(raw.clone()), raw);
}

#[test]
fn string_inputs_are_parsed_as_json() {
    let fixture = Fixture::new();
    let tool = fixture.tool("CronDelete");
    assert_eq!(
        tool.normalize_input(json!(r#"{"id": " a "}"#)),
        json!({"id": "a"})
    );
    assert_eq!(tool.normalize_input(json!("oops")), json!("oops"));
}

#[tokio::test]
async fn whole_floats_count_as_integers() {
    let fixture = Fixture::new();
    let input = json!({"delayMinutes": 3.0, "prompt": "p", "title": "t"});
    let id = created_id(&fixture.call("CronCreate", input, &user_turn()).await);
    assert_eq!(fixture.get(&id).next_run_at, Some(NOW + 3 * MINUTE));
    fixture.clock.advance(MINUTE);
}

#[test]
fn absurdly_large_numbers_cannot_panic() {
    let fixture = Fixture::new();
    let tool = fixture.tool("CronCreate");
    let input = json!({"cron": "* * * * *", "prompt": "p", "title": "t", "recurring": false, "maxRuns": 1e300});
    let normalized = tool.normalize_input(input);
    assert_eq!(normalized["maxRuns"], i64::MAX);
    assert_eq!(tool.validate_input(&normalized), None);
}
