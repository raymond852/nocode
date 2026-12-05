//! Cron 工具给模型的契约：名称、描述和入参。文本逐字来自 `tool/handlers/cron.ts` 与
//! `contracts/tools/automation.ts`。原版的 `shouldDefer` 没有移植，这里没有延迟工具的概念，
//! 五个工具都直接可见。

use serde_json::{Map, Value};

use super::validation::{Field, FieldKind, InputContract, Violation};

const CREATE_DESCRIPTION: &str = concat!(
    "Create a persistent scheduled automation in the current workspace. It uses the host's real current clock for relative delayMinutes schedules, or a standard 5-field cron expression in the user's local timezone for absolute/recurring schedules, and survives app restarts. The prompt must describe the final scheduled work directly and must never ask the run to create, schedule, or configure another automation or call CronCreate.",
    "\n\nUsage:",
    "\n- Use this only when the user explicitly asks to schedule future automatic work.",
    "\n- Interpret cron in the user's local timezone using fields: minute hour day-of-month month day-of-week. Do not convert to UTC.",
    "\n- For any schedule expressed as a delay from now — 'in 3 minutes' sets delayMinutes=3, '8分钟后' sets delayMinutes=8, 'in 2 hours' sets delayMinutes=120, 'later'/'稍后' — set delayMinutes to the total whole minutes, omit cron, set recurring=false, and omit maxRuns. The host anchors to its real current clock; never infer the current time or convert a relative delay into a cron or clock time yourself.",
    "\n- Use '*/20 * * * *' for every 20 minutes, '0 * * * *' for hourly, and '0 9 * * 1-5' for weekdays at 09:00.",
    "\n- For every N minutes/hours/days/weeks/months/years, always set intervalUnit (minute|hourly|daily|weekly|monthly|yearly) and interval together. interval must be an integer from 1 to 200, including values cron could express directly. Supply a legal 5-field compatible cron only for time-of-day/day/weekday/month slots; never put an out-of-range step in cron. Examples: every 20 minutes -> intervalUnit='minute', interval=20, cron='* * * * *'; every 31 hours at minute 49 -> intervalUnit='hourly', interval=31, cron='49 * * * *'; every 40 days at 09:00 -> intervalUnit='daily', interval=40, cron='0 9 * * *'. Omit intervalUnit/interval only for ordinary calendar cron schedules, such as weekdays at 09:00.",
    "\n- Pin minute, hour, day-of-month, and month in cron only for an absolute wall-clock date the user names outright, such as 'tomorrow at 9am' or 'on July 30 at 20:00'; set recurring=false and omit maxRuns (the default limit is 1). A relative one-shot such as '8分钟后' or 'in 2 hours' must use delayMinutes instead, because a self-computed one-shot time that has just passed silently rolls a full year forward.",
    "\n- For exactly N scheduled runs, set recurring=false and maxRuns=N. recurring=true is indefinite and must not be combined with maxRuns.",
    "\n- Automations persist in the current workspace until the user deletes them. Finite automations become completed and retain their history; they are not session-only or auto-deleted.",
    "\n- Honor exact user-provided times without adding jitter or shifting the schedule.",
    "\n- Do not include workspace paths or identities in the input; the current session workspace is used.",
    "\n- Always set title and preserve the user's natural-language schedule phrase verbatim in it. The title may be concise, but must not omit timing such as '每20分钟', '每天早上9点', or 'every Friday'.",
    "\n- Write prompt as a complete instruction that can run later without relying on unstated conversation context.",
    "\n- Write the final work directly in prompt. Never ask the scheduled run to create, schedule, or configure another automation, and never ask it to call CronCreate.",
    "\n- If the user describes a condition under which the automation should stop, write that stop condition into prompt and tell the run to call CronPauseSelf once the condition is met. The run cannot edit or delete the automation itself.",
);

const LIST_DESCRIPTION: &str = "List scheduled automations in the current workspace.";

const UPDATE_DESCRIPTION: &str = concat!(
    "Update selected definition fields of an existing scheduled automation in the current workspace while preserving its id and run history.",
    "\n\nUsage:",
    "\n- Use CronList first when the automation id is not already known. Never guess an automation id.",
    "\n- Always pass title on every CronUpdate. Rewrite it so it describes the task after the update and keeps the user's natural-language schedule phrase consistent with cron; for example, changing every 5 minutes to every 6 minutes must also update the title.",
    "\n- Apart from the required synchronized title, only pass fields the user asked to change. Omitted fields preserve their existing values.",
    "\n- Interpret cron in the user's local timezone using five fields: minute hour day-of-month month day-of-week. Do not convert to UTC.",
    "\n- To create or change every N minutes/hours/days/weeks/months/years, pass intervalUnit and interval together for every N-unit schedule. interval must be an integer from 1 to 200 even when cron could express N. Also pass a legal compatible cron with only the time/day/weekday/month slot; for example, every 40 days at 09:00 uses intervalUnit='daily', interval=40, cron='0 9 * * *'. Omit the pair only when preserving or using an ordinary calendar cron schedule.",
    "\n- Use numeric maxRuns only with recurring=false. Setting recurring=true clears any old finite limit automatically; never combine recurring=true with a numeric maxRuns.",
    "\n- CronUpdate cannot change workspace, session binding, model, provider, mode, thought level, run count, history, or enabled state.",
    "\n- Do not simulate an update by deleting and recreating the automation.",
    "\n- After a successful update, reply with only a brief confirmation. Do not restate the automation fields in a fenced code block or simulate a text file because the UI renders the updated automation card.",
);

const DELETE_DESCRIPTION: &str =
    "Delete a scheduled automation from the current workspace by automation id.";

const PAUSE_SELF_DESCRIPTION: &str = concat!(
    "Pause the scheduled automation that triggered the current run so it stops running on schedule until the user resumes it. It only targets the automation of this run, takes no input, and cannot change the automation definition.",
    "\n\nUsage:",
    "\n- Call this only when the stop condition written in the automation prompt is met.",
    "\n- Do not call it to skip a single run; finish the run normally instead.",
    "\n- After pausing, briefly tell the user the automation was paused and why.",
);

const OPTIONAL_TEXT: FieldKind = FieldKind::Text { required: false };
const REQUIRED_TEXT: FieldKind = FieldKind::Text { required: true };

const CREATE_FIELDS: &[Field] = &[
    Field {
        name: "cron",
        kind: OPTIONAL_TEXT,
        description: "Standard 5-field cron expression in the user's local timezone: minute hour day-of-month month day-of-week. Use it only for an absolute named date/time or a recurring schedule; required unless delayMinutes is set. For any relative delay such as 'in 8 minutes'/'8分钟后' or 'in 2 hours'/'2小时后', omit cron and use delayMinutes instead — never convert a relative phrase into a fixed clock time or calendar date, because a just-passed one-shot time silently rolls a full year forward. Examples: '*/20 * * * *' means every 20 minutes, '0 * * * *' means hourly, and '0 9 * * 1-5' means weekdays at 09:00. Do not convert to UTC.",
    },
    Field {
        name: "delayMinutes",
        kind: FieldKind::NullablePositiveInt { max: Some(525_600) },
        description: "For any relative delay from now — 'in 3 minutes' (3), '8分钟后' (8), 'in 2 hours' (120), 'later'/'稍后' — set the exact positive delay in whole minutes and omit cron. The host calculates the future local schedule from its real current clock, so never compute an absolute time or cron yourself. For an absolute named date/time or a recurring schedule, omit it (or set null) and provide cron.",
    },
    Field {
        name: "prompt",
        kind: REQUIRED_TEXT,
        description: "Complete prompt to send at every scheduled fire. Include all instructions needed when the automation runs. Describe the final work directly; do not ask it to create or schedule another automation or call CronCreate.",
    },
    Field {
        name: "title",
        kind: REQUIRED_TEXT,
        description: "Concise automation title that preserves the user's natural-language schedule phrase verbatim. For example, for '每20分钟提醒我喝水', use '每20分钟喝水提醒', not '喝水提醒'.",
    },
    Field {
        name: "recurring",
        kind: FieldKind::Boolean,
        description: "true (default) repeats until paused or deleted. false creates a finite automation; without maxRuns it runs once.",
    },
    Field {
        name: "maxRuns",
        kind: FieldKind::PositiveInt,
        description: "Maximum successful scheduled dispatch count. Use only with recurring=false; omit for a one-shot automation (defaults to 1).",
    },
    Field {
        name: "intervalUnit",
        kind: FieldKind::IntervalUnit,
        description: "Custom recurring interval unit for every N minutes/hours/days/weeks/months/years. Pair with interval (1-200) for every N-unit request, even if cron can express N; submit a legal compatible cron whose time/day slots are used by the scheduleRule. Omit both for ordinary calendar cron schedules.",
    },
    Field {
        name: "interval",
        kind: FieldKind::Interval,
        description: "Integer interval from 1 to 200 paired with intervalUnit. The host carries the real interval via scheduleRule; the compatible cron is only a legal display expression. Must be set together with intervalUnit.",
    },
];

const UPDATE_FIELDS: &[Field] = &[
    Field {
        name: "id",
        kind: REQUIRED_TEXT,
        description: "Automation id returned by CronCreate or CronList",
    },
    Field {
        name: "cron",
        kind: OPTIONAL_TEXT,
        description: "Replacement standard 5-field cron expression in the user's local timezone. Omit to preserve the existing schedule. Do not convert to UTC.",
    },
    Field {
        name: "prompt",
        kind: OPTIONAL_TEXT,
        description: "Replacement prompt for future scheduled fires. Omit to preserve the existing prompt.",
    },
    Field {
        name: "title",
        kind: REQUIRED_TEXT,
        description: "Required synchronized automation title describing the task after this update. Keep the user's natural-language schedule phrase consistent with cron (for example, changing every 5 minutes to every 6 minutes must also change the title), and update the title when the prompt meaning changes.",
    },
    Field {
        name: "recurring",
        kind: FieldKind::Boolean,
        description: "Replacement recurrence mode. true repeats indefinitely and clears any old finite maxRuns limit; false is finite. Do not combine true with a numeric maxRuns.",
    },
    Field {
        name: "maxRuns",
        kind: FieldKind::NullablePositiveInt { max: None },
        description: "Replacement maximum successful scheduled dispatch count for recurring=false. null clears the existing limit and is valid only when recurring=true is included in the same update; when recurring=true is supplied without maxRuns, the service clears the old limit automatically.",
    },
    Field {
        name: "intervalUnit",
        kind: FieldKind::IntervalUnit,
        description: "Switch this automation to a long recurring interval whose step exceeds a cron field ceiling (hourly N>24, daily N>31, etc.). Pair with interval and submit a legal compatible cron (omit cron to keep the existing schedule's minute).",
    },
    Field {
        name: "interval",
        kind: FieldKind::Interval,
        description: "Positive integer interval paired with intervalUnit. Must be set together with intervalUnit.",
    },
];

const DELETE_FIELDS: &[Field] = &[Field {
    name: "id",
    kind: REQUIRED_TEXT,
    description: "Automation id returned by CronCreate or CronList",
}];

/// 相对任务判定的唯一口径：只有显式的数字才是相对延迟，`null` 与省略都表示「非相对」。
fn has_relative_delay(input: &Map<String, Value>) -> bool {
    input.get("delayMinutes").is_some_and(Value::is_number)
}

/// 收集没过的 refinement，全部都跑，不短路。
struct Rules(Vec<Violation>);

impl Rules {
    fn require(&mut self, holds: bool, path: Option<&'static str>, message: &'static str) {
        if !holds {
            self.0.push(Violation { path, message });
        }
    }
}

fn refine_create(input: &Map<String, Value>) -> Vec<Violation> {
    let relative = has_relative_delay(input);
    let has_cron = input.contains_key("cron");
    let has_max_runs = input.contains_key("maxRuns");
    let has_unit = input.contains_key("intervalUnit");
    let recurring = input.get("recurring").and_then(Value::as_bool);

    let mut rules = Rules(Vec::new());
    rules.require(
        relative || has_cron,
        Some("cron"),
        "cron is required when delayMinutes is not set",
    );
    rules.require(
        !relative || !has_cron,
        Some("cron"),
        "a relative delay must omit cron; the host computes the schedule from its real clock",
    );
    rules.require(
        !relative || recurring != Some(true),
        Some("recurring"),
        "a relative delay creates a one-shot automation and cannot use recurring=true",
    );
    rules.require(
        !relative || !has_max_runs,
        Some("maxRuns"),
        "a relative delay runs once and cannot use maxRuns",
    );
    rules.require(
        !has_unit || !relative,
        Some("intervalUnit"),
        "intervalUnit is a recurring carrier and cannot combine with a relative delayMinutes",
    );
    rules.require(
        has_unit == input.contains_key("interval"),
        Some("interval"),
        "intervalUnit and interval must be set together",
    );
    rules.require(
        !has_unit || recurring != Some(false),
        Some("recurring"),
        "intervalUnit is a recurring carrier and requires recurring=true",
    );
    rules.require(
        !has_unit || !has_max_runs,
        Some("maxRuns"),
        "intervalUnit is a recurring carrier and cannot combine with maxRuns",
    );
    rules.0
}

const UPDATE_TARGET_FIELDS: [&str; 7] = [
    "cron",
    "prompt",
    "title",
    "recurring",
    "maxRuns",
    "intervalUnit",
    "interval",
];

fn refine_update(input: &Map<String, Value>) -> Vec<Violation> {
    let max_runs = input.get("maxRuns");
    let clears_max_runs = max_runs.is_some_and(Value::is_null);
    let numeric_max_runs = max_runs.is_some_and(Value::is_number);
    let has_unit = input.contains_key("intervalUnit");
    let recurring = input.get("recurring").and_then(Value::as_bool);

    let mut rules = Rules(Vec::new());
    rules.require(
        UPDATE_TARGET_FIELDS
            .iter()
            .any(|field| input.contains_key(*field)),
        None,
        "CronUpdate requires at least one field to update",
    );
    rules.require(
        !clears_max_runs || recurring == Some(true),
        Some("maxRuns"),
        "Clearing maxRuns requires recurring=true in the same update",
    );
    rules.require(
        recurring != Some(true) || !numeric_max_runs,
        Some("maxRuns"),
        "recurring=true cannot be combined with a numeric maxRuns",
    );
    rules.require(
        has_unit == input.contains_key("interval"),
        Some("interval"),
        "intervalUnit and interval must be set together",
    );
    rules.require(
        !has_unit || recurring != Some(false),
        Some("recurring"),
        "intervalUnit is a recurring carrier and cannot combine with recurring=false",
    );
    rules.require(
        !has_unit || max_runs.is_none() || (clears_max_runs && recurring == Some(true)),
        Some("maxRuns"),
        "intervalUnit is a recurring carrier and only allows maxRuns=null with recurring=true",
    );
    rules.0
}

fn no_rules(_input: &Map<String, Value>) -> Vec<Violation> {
    Vec::new()
}

pub(super) const CRON_CREATE: InputContract = InputContract {
    tool: "CronCreate",
    description: CREATE_DESCRIPTION,
    fields: CREATE_FIELDS,
    refine: refine_create,
};

pub(super) const CRON_LIST: InputContract = InputContract {
    tool: "CronList",
    description: LIST_DESCRIPTION,
    fields: &[],
    refine: no_rules,
};

pub(super) const CRON_UPDATE: InputContract = InputContract {
    tool: "CronUpdate",
    description: UPDATE_DESCRIPTION,
    fields: UPDATE_FIELDS,
    refine: refine_update,
};

pub(super) const CRON_DELETE: InputContract = InputContract {
    tool: "CronDelete",
    description: DELETE_DESCRIPTION,
    fields: DELETE_FIELDS,
    refine: no_rules,
};

pub(super) const CRON_PAUSE_SELF: InputContract = InputContract {
    tool: "CronPauseSelf",
    description: PAUSE_SELF_DESCRIPTION,
    fields: &[],
    refine: no_rules,
};
