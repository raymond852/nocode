//! 调度规则：`automationCron.ts`、`automationCronValidation.ts`、`automationIntervalCarrier.ts`
//! 的移植。
//!
//! 所有函数都对时区泛型：生产传 `chrono::Local`，测试传带 DST 的假时区。规则可能来自磁盘上的
//! 旧库或外部写入，算术一律走 checked 版本，越界时返回「没有下一次」，不会 panic。

use super::cron::{
    is_valid_cron_expr, js_split_whitespace, js_trim, local_to_ms, ms_to_local,
    previous_fixed_calendar, CronSchedule,
};
use super::types::{
    Automation, AutomationError, AutomationUpdateParams, MonthlyMode, ScheduleRule, ScheduleUnit,
};
use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Timelike};

const ONE_SHOT_MISSED_RUN_GRACE_MS: i64 = 60 * 1_000;
/// 一次性固定月日 cron「目标刚过去」的识别窗口。模型对“现在”的时刻常是陈旧的，把相对请求自算成
/// 绝对 cron 时，目标分钟往往已过去几分钟到几十分钟。窗口内的过期目标视为模型算错、而非用户真想
/// 约到下一年：<1min 立即补执行，其余在写库前拒绝并提示改用 delayMinutes。
const ONE_SHOT_STALE_TARGET_WINDOW_MS: i64 = 30 * 60 * 1_000;

const MAX_MONTHLY_AUTOMATION_SCHEDULE_INTERVAL: i64 = 1_200;
/// 会话侧自定义重复 carrier 的受控上限；不要收紧管理页历史 scheduleRule 的领域上限。
const MAX_SESSION_AUTOMATION_INTERVAL: i64 = 200;
const MAX_RELATIVE_DELAY_MINUTES: i64 = 525_600;

/// 纯一次性任务（非循环且至多执行一次）。相对延迟的语义是一个确定的目标时刻，不是间隔型重复规则：
/// 错过窗口后必须进入终态，不得从兼容性 scheduleRule 推导出新的执行承诺。
pub fn is_one_shot_automation(recurring: bool, max_runs: Option<i64>) -> bool {
    !recurring && max_runs.unwrap_or(1) <= 1
}

/// 判断直接提交的 scheduleRule 是否仅更新展示字段，比较时忽略 anchorAt。
pub(crate) fn same_rule_definition(left: &ScheduleRule, right: &ScheduleRule) -> bool {
    let sorted = |values: &Option<Vec<i64>>| {
        values.as_ref().map(|values| {
            let mut values = values.clone();
            values.sort_unstable();
            values
        })
    };
    left.unit == right.unit
        && left.interval == right.interval
        && left.hour == right.hour
        && left.minute == right.minute
        && sorted(&left.weekdays) == sorted(&right.weekdays)
        && sorted(&left.month_days) == sorted(&right.month_days)
        && sorted(&left.months) == sorted(&right.months)
        && left.monthly_mode == right.monthly_mode
}

/// cron 的下一个触发时间，严格晚于 `from`；无未来触发返回 `Ok(None)`。
pub fn compute_next_run_at<Tz: TimeZone>(
    cron_expr: &str,
    from: i64,
    tz: &Tz,
) -> Result<Option<i64>, AutomationError> {
    let schedule = CronSchedule::parse(cron_expr)
        .ok_or_else(|| AutomationError::InvalidCronExpr(cron_expr.to_string()))?;
    Ok(schedule.next_after(from, tz))
}

/// 有权威规则时按规则算，否则按 cron 算。
pub fn compute_automation_next_run_at<Tz: TimeZone>(
    cron_expr: &str,
    schedule_rule: Option<&ScheduleRule>,
    from: i64,
    tz: &Tz,
) -> Result<Option<i64>, AutomationError> {
    match schedule_rule {
        Some(rule) => Ok(compute_schedule_rule_next_run_at(rule, from, tz)),
        None => compute_next_run_at(cron_expr, from, tz),
    }
}

/// 调度循环用：表达式坏了不能拖垮结算。这种行只可能来自外部写入，记日志后不再排下一次。
pub(crate) fn next_run_for_automation<Tz: TimeZone>(
    automation: &Automation,
    from: i64,
    tz: &Tz,
) -> Option<i64> {
    match compute_automation_next_run_at(
        &automation.cron_expr,
        automation.schedule_rule.as_ref(),
        from,
        tz,
    ) {
        Ok(next) => next,
        Err(error) => {
            tracing::warn!(automation = %automation.automation_id, %error, "无法计算下一次运行");
            None
        }
    }
}

/// 将“几分钟后”收口为以服务端真实时钟为锚点的一次性规则。cronExpr 仅用于兼容展示，实际
/// nextRunAt 由带秒级 anchorAt 的 scheduleRule 计算，避免五段 cron 提前或延后一整分钟。
pub fn build_relative_delay_schedule<Tz: TimeZone>(
    delay_minutes: i64,
    from: i64,
    tz: &Tz,
) -> Option<(String, ScheduleRule)> {
    let target = ms_to_local(tz, from.checked_add(delay_minutes.checked_mul(60_000)?)?)?;
    let cron_expr = format!(
        "{} {} {} {} *",
        target.minute(),
        target.hour(),
        target.day(),
        target.month()
    );
    let rule = ScheduleRule {
        unit: ScheduleUnit::Minute,
        interval: delay_minutes,
        hour: i64::from(target.hour()),
        minute: i64::from(target.minute()),
        anchor_at: from,
        weekdays: None,
        month_days: None,
        months: None,
        monthly_mode: None,
    };
    Some((cron_expr, rule))
}

/// 原版的 `FIXED_CALENDAR_CRON`：四段数字加一个 `*`。
fn is_fixed_calendar_cron(cron_expr: &str) -> bool {
    let parts: Vec<&str> = js_split_whitespace(cron_expr).collect();
    parts.len() == 5
        && parts[..4]
            .iter()
            .all(|part| part.bytes().all(|b| b.is_ascii_digit()))
        && parts[4] == "*"
}

/// 对应 `toLocaleString()`：原版是 Electron 的 locale，桌面端面向中文用户，固定 zh-CN 写法。
fn format_local_time<Tz: TimeZone>(at: i64, tz: &Tz) -> String {
    ms_to_local(tz, at).map_or_else(
        || at.to_string(),
        |local| local.format("%Y/%-m/%-d %H:%M:%S").to_string(),
    )
}

/// 新建任务的首次触发时间。一次性固定月日 cron 如果刚错过目标分钟，下一次会滚到下一年；
/// 仅允许小于一分钟的工具调用跨分钟误差立即补执行，已经陈旧的目标必须拒绝并重新计算。
pub fn compute_initial_next_run_at<Tz: TimeZone>(
    cron_expr: &str,
    recurring: bool,
    schedule_rule: Option<&ScheduleRule>,
    from: i64,
    tz: &Tz,
) -> Result<Option<i64>, AutomationError> {
    let next_run_at = compute_automation_next_run_at(cron_expr, schedule_rule, from, tz)?;
    if recurring || schedule_rule.is_some() || !is_fixed_calendar_cron(cron_expr) {
        return Ok(next_run_at);
    }

    let target_age = previous_fixed_calendar(cron_expr, from, tz)
        .filter(|previous| from >= *previous && from - previous <= ONE_SHOT_STALE_TARGET_WINDOW_MS)
        .map(|previous| from - previous);
    let rolled_to_next_calendar_occurrence =
        next_run_at.is_none_or(|next| next - from > ONE_SHOT_STALE_TARGET_WINDOW_MS);
    if let Some(age) = target_age {
        if rolled_to_next_calendar_occurrence {
            if age < ONE_SHOT_MISSED_RUN_GRACE_MS {
                return Ok(Some(from));
            }
            // 超过一分钟已不能安全推断用户仍想补执行，必须在写库前拒绝。
            return Err(AutomationError::StaleOneShot(format_local_time(
                from - age,
                tz,
            )));
        }
    }
    // 不存在的日期（如 4/31）永远算不出下一次。croner 的 previousRuns 在这里抛 TypeError，
    // 结果是创建失败；这里用 cron 非法的错误明确拒绝，不写一条永远不会跑的一次性任务。
    if next_run_at.is_none() {
        return Err(AutomationError::InvalidCronExpr(cron_expr.to_string()));
    }
    Ok(next_run_at)
}

/// `new Date(y, m, d)`：月、日可溢出，按日历顺延。`month` 从 0 起。
fn calendar_date(year: i64, month: i64, day: i64) -> Option<NaiveDate> {
    let year = year.checked_add(month.div_euclid(12))?;
    let first = NaiveDate::from_ymd_opt(
        i32::try_from(year).ok()?,
        month.rem_euclid(12) as u32 + 1,
        1,
    )?;
    first.checked_add_signed(TimeDelta::try_days(day.checked_sub(1)?)?)
}

/// `atTime`：日历日上的本地时分，hour/minute 溢出同样顺延。
fn at_time<Tz: TimeZone>(date: NaiveDate, hour: i64, minute: i64, tz: &Tz) -> Option<i64> {
    let midnight = date.and_hms_opt(0, 0, 0)?;
    let minutes = hour.checked_mul(60)?.checked_add(minute)?;
    local_to_ms(
        tz,
        midnight.checked_add_signed(TimeDelta::try_minutes(minutes)?)?,
    )
}

/// 周日为 0。
fn js_weekday(date: NaiveDate) -> i64 {
    i64::from(date.weekday().num_days_from_sunday())
}

/// JS 数组默认 `sort()` 按字符串比较；合法的 0-6 与数值序相同，这里连非法值也保持一致。
fn js_default_sorted(values: &[i64]) -> Vec<i64> {
    let mut values = values.to_vec();
    values.sort_by_key(ToString::to_string);
    values
}

/// 自定义重复规则的下一次运行；所有计算都使用本地日历时间。
pub fn compute_schedule_rule_next_run_at<Tz: TimeZone>(
    rule: &ScheduleRule,
    from: i64,
    tz: &Tz,
) -> Option<i64> {
    let interval = rule.interval.max(1);
    let anchor = ms_to_local(tz, rule.anchor_at)?;
    let (anchor_year, anchor_month, anchor_day) = (
        i64::from(anchor.year()),
        i64::from(anchor.month0()),
        i64::from(anchor.day()),
    );
    let anchor_date = anchor.date();

    match rule.unit {
        ScheduleUnit::Minute => {
            let step = interval.checked_mul(60_000)?;
            // 分钟间隔从创建/修改时刻开始，不能像 `*/N` cron 一样提前命中下一个墙钟刻度。
            // 始终从固定 anchor 推导还能避免 scheduler 晚派发后逐轮累积漂移。
            let steps = from
                .checked_sub(rule.anchor_at)?
                .div_euclid(step)
                .checked_add(1)?
                .max(1);
            rule.anchor_at.checked_add(steps.checked_mul(step)?)
        }
        ScheduleUnit::Hourly => {
            let base = hourly_base(anchor, rule.minute, tz)?;
            let step = interval.checked_mul(3_600_000)?;
            let steps = from
                .checked_sub(base)?
                .div_euclid(step)
                .checked_add(1)?
                .max(0);
            base.checked_add(steps.checked_mul(step)?)
        }
        ScheduleUnit::Daily => {
            for index in 0..36_600_i64 {
                let date = calendar_date(
                    anchor_year,
                    anchor_month,
                    anchor_day.checked_add(index.checked_mul(interval)?)?,
                )?;
                let candidate = at_time(date, rule.hour, rule.minute, tz)?;
                if candidate > from {
                    return Some(candidate);
                }
            }
            None
        }
        ScheduleUnit::Weekly => {
            let week_start = anchor_date
                .checked_sub_signed(TimeDelta::try_days((js_weekday(anchor_date) + 6) % 7)?)?;
            let weekdays = match rule.weekdays.as_deref() {
                Some(weekdays) if !weekdays.is_empty() => js_default_sorted(weekdays),
                _ => vec![1],
            };
            let mut week = 0_i64;
            while week < 5_220 {
                for weekday in &weekdays {
                    // 保持原版的遍历顺序：周日排最前但偏移是 6，返回的不一定是当周最早的一天。
                    let day_offset = weekday.checked_add(6)? % 7;
                    let days = week.checked_mul(7)?.checked_add(day_offset)?;
                    let date = week_start.checked_add_signed(TimeDelta::try_days(days)?)?;
                    let candidate = at_time(date, rule.hour, rule.minute, tz)?;
                    if candidate > from {
                        return Some(candidate);
                    }
                }
                week = week.checked_add(interval)?;
            }
            None
        }
        ScheduleUnit::Monthly => {
            // 1200 同时是合法月度间隔与搜索边界：包含边界才能算出 100 年后的下一轮。
            let mut offset = 0_i64;
            while offset <= MAX_MONTHLY_AUTOMATION_SCHEDULE_INTERVAL {
                let month = calendar_date(anchor_year, anchor_month.checked_add(offset)?, 1)?;
                for date in monthly_candidates(rule, month)? {
                    let candidate = at_time(date, rule.hour, rule.minute, tz)?;
                    if candidate > from {
                        return Some(candidate);
                    }
                }
                offset = offset.checked_add(interval)?;
            }
            None
        }
        ScheduleUnit::Yearly => {
            // 月份优先取 months（1-12），缺省回退锚点月份（兼容旧记录）；日期取 monthDays[0]
            // 或锚点日。如 2/30、非闰年 2/29 会滚到下个月，跳过该年避免误触发。
            let target_month = match rule.months.as_ref().and_then(|months| months.first()) {
                Some(month) => month.checked_sub(1)?.rem_euclid(12),
                None => anchor_month,
            };
            let target_day = rule
                .month_days
                .as_ref()
                .and_then(|days| days.first())
                .copied()
                .unwrap_or(anchor_day);
            let mut offset = 0_i64;
            while offset < 400 {
                let date =
                    calendar_date(anchor_year.checked_add(offset)?, target_month, target_day)?;
                if i64::from(date.month0()) == target_month {
                    let candidate = at_time(date, rule.hour, rule.minute, tz)?;
                    if candidate > from {
                        return Some(candidate);
                    }
                }
                offset = offset.checked_add(interval)?;
            }
            None
        }
    }
}

/// `new Date(anchor).setMinutes(minute, 0, 0)`：保留本地的时，换分钟再转回时间戳。
fn hourly_base<Tz: TimeZone>(anchor: NaiveDateTime, minute: i64, tz: &Tz) -> Option<i64> {
    let hour_start = anchor.date().and_hms_opt(anchor.hour(), 0, 0)?;
    local_to_ms(
        tz,
        hour_start.checked_add_signed(TimeDelta::try_minutes(minute)?)?,
    )
}

fn monthly_candidates(rule: &ScheduleRule, month: NaiveDate) -> Option<Vec<NaiveDate>> {
    let (year, month_index) = (i64::from(month.year()), i64::from(month.month0()));
    if rule.monthly_mode == Some(MonthlyMode::Weekday) {
        let weekday = rule
            .weekdays
            .as_ref()
            .and_then(|weekdays| weekdays.first())
            .copied()
            .unwrap_or(1);
        // `%` 同 JS：负数保持负号，非法 weekday 也与原版算到同一天。
        let day =
            1_i64.checked_add((weekday.checked_sub(js_weekday(month))?.checked_add(7)?) % 7)?;
        return Some(vec![calendar_date(year, month_index, day)?]);
    }
    let mut days = match rule.month_days.as_deref() {
        Some(days) if !days.is_empty() => days.to_vec(),
        _ => vec![1],
    };
    days.sort_unstable();
    Some(
        days.into_iter()
            .filter_map(|day| calendar_date(year, month_index, day))
            .filter(|date| date.month() == month.month() && date.year() == month.year())
            .collect(),
    )
}

/// 将“每 N 分钟”的 cron 展示表达式识别为带创建时刻锚点的产品调度规则。
pub fn infer_minute_interval_schedule_rule<Tz: TimeZone>(
    cron_expr: &str,
    anchor_at: i64,
    tz: &Tz,
) -> Option<ScheduleRule> {
    let parts: Vec<&str> = js_split_whitespace(cron_expr).collect();
    let [first, "*", "*", "*", "*"] = parts.as_slice() else {
        return None;
    };
    let digits = first.strip_prefix("*/")?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let interval = digits.parse::<i64>().ok()?;
    let anchor = ms_to_local(tz, anchor_at)?;
    Some(ScheduleRule {
        unit: ScheduleUnit::Minute,
        interval,
        hour: i64::from(anchor.hour()),
        minute: i64::from(anchor.minute()),
        anchor_at,
        weekdays: None,
        month_days: None,
        months: None,
        monthly_mode: None,
    })
}

#[derive(Debug, Default)]
struct CronFields {
    minute: Option<i64>,
    hour: Option<i64>,
    month_days: Option<Vec<i64>>,
    months: Option<Vec<i64>>,
    weekdays: Option<Vec<i64>>,
}

/// `Number(token)` 且是整数。cron 合法性在别处校验，这里只需要十进制数字；空串是 0。
fn js_integer(token: &str) -> Option<i64> {
    if token.is_empty() {
        return Some(0);
    }
    if !token.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    token.parse().ok()
}

/// 解析 cron 五段字段。返回各段的纯数字解析结果，范围字段按逗号分隔，通配段返回 `None`。
/// 步长、序号这些写法已超出 carrier 场景，忽略后由调用方回退默认值。
fn parse_cron_fields(cron_expr: &str) -> CronFields {
    let parts: Vec<&str> = js_split_whitespace(js_trim(cron_expr)).collect();
    if parts.len() < 5 {
        return CronFields::default();
    }
    let single = |token: &str| {
        if token == "*" || token == "?" {
            None
        } else {
            js_integer(token)
        }
    };
    let list = |token: &str| {
        if token == "*" || token == "?" {
            return None;
        }
        let values: Vec<i64> = token.split(',').filter_map(js_integer).collect();
        (!values.is_empty()).then_some(values)
    };
    CronFields {
        minute: single(parts[0]),
        hour: single(parts[1]),
        month_days: list(parts[2]),
        months: list(parts[3]),
        weekdays: list(parts[4]),
    }
}

/// 会话侧自定义重复 carrier（intervalUnit + interval）归一化为权威 scheduleRule。
///
/// cron 各字段有步长上限，「每50小时」「每40天」「每13个月」无法用五段 cron 表达。会话侧所有
/// “每 N 单位”均用 carrier 携带真实间隔，cronExpr 仅作合法兼容展示。兼容 cron 字段缺失时回退到
/// 安全默认值，保证调度引擎仍可计算下一轮。
pub fn build_interval_schedule_rule<Tz: TimeZone>(
    interval_unit: ScheduleUnit,
    interval: i64,
    cron_expr: &str,
    anchor_at: i64,
    tz: &Tz,
) -> Option<ScheduleRule> {
    let fields = parse_cron_fields(cron_expr);
    let anchor = ms_to_local(tz, anchor_at)?;
    let anchor_hour = i64::from(anchor.hour());
    let anchor_minute = i64::from(anchor.minute());
    let minute = fields.minute.unwrap_or(anchor_minute);
    let hour = fields.hour.unwrap_or(anchor_hour);
    let month_days = fields
        .month_days
        .unwrap_or_else(|| vec![i64::from(anchor.day())]);
    let months = fields
        .months
        .unwrap_or_else(|| vec![i64::from(anchor.month())]);
    let weekdays = fields.weekdays.unwrap_or_else(|| vec![1]);

    let base = ScheduleRule {
        unit: interval_unit,
        interval,
        hour,
        minute,
        anchor_at,
        weekdays: None,
        month_days: None,
        months: None,
        monthly_mode: None,
    };
    Some(match interval_unit {
        // 分钟间隔调度完全以 anchorAt 推进，hour/minute 仅作展示；保留锚点时分以便卡片展示。
        ScheduleUnit::Minute => ScheduleRule {
            hour: anchor_hour,
            minute: anchor_minute,
            ..base
        },
        // 引擎 hourly 分支只用 minute 对齐分钟；hour 不参与计算。
        ScheduleUnit::Hourly => ScheduleRule { hour: 0, ..base },
        ScheduleUnit::Daily => base,
        ScheduleUnit::Weekly => ScheduleRule {
            weekdays: Some(weekdays),
            ..base
        },
        ScheduleUnit::Monthly => ScheduleRule {
            month_days: Some(month_days),
            monthly_mode: Some(MonthlyMode::Date),
            ..base
        },
        ScheduleUnit::Yearly => ScheduleRule {
            months: Some(months),
            month_days: Some(month_days),
            ..base
        },
    })
}

fn only_integers_in_range(values: Option<&[i64]>, min: i64, max: i64) -> bool {
    values.is_some_and(|values| {
        !values.is_empty() && values.iter().all(|value| (min..=max).contains(value))
    })
}

fn invalid_rule(message: &str) -> AutomationError {
    AutomationError::InvalidScheduleRule(message.to_string())
}

/// 规则必须先通过领域校验才能写入内部任务库。unit 与 monthlyMode 的枚举校验由类型保证。
pub fn assert_valid_schedule_rule(rule: &ScheduleRule) -> Result<(), AutomationError> {
    if rule.interval < 1 {
        return Err(invalid_rule("interval 必须是正整数"));
    }
    if rule.unit == ScheduleUnit::Monthly
        && rule.interval > MAX_MONTHLY_AUTOMATION_SCHEDULE_INTERVAL
    {
        return Err(invalid_rule("monthly interval 不能超过 1200"));
    }
    if !(0..=23).contains(&rule.hour) {
        return Err(invalid_rule("hour 必须是 0-23 的整数"));
    }
    if !(0..=59).contains(&rule.minute) {
        return Err(invalid_rule("minute 必须是 0-59 的整数"));
    }
    let weekdays = rule.weekdays.as_deref();
    let month_days = rule.month_days.as_deref();
    let months = rule.months.as_deref();
    if weekdays.is_some() && !only_integers_in_range(weekdays, 0, 6) {
        return Err(invalid_rule("weekdays 必须是 0-6 的非空整数数组"));
    }
    if rule.unit == ScheduleUnit::Weekly && !only_integers_in_range(weekdays, 0, 6) {
        return Err(invalid_rule("weekly 规则必须包含有效的 weekdays"));
    }
    if rule.unit == ScheduleUnit::Monthly {
        let weekday_mode = rule.monthly_mode == Some(MonthlyMode::Weekday);
        if weekday_mode && !only_integers_in_range(weekdays, 0, 6) {
            return Err(invalid_rule("monthly weekday 规则必须包含有效的 weekdays"));
        }
        if !weekday_mode && !only_integers_in_range(month_days, 1, 31) {
            return Err(invalid_rule("monthly date 规则必须包含有效的 monthDays"));
        }
    }
    if months.is_some() && !only_integers_in_range(months, 1, 12) {
        return Err(invalid_rule("months 必须是 1-12 的非空整数数组"));
    }
    if month_days.is_some() && !only_integers_in_range(month_days, 1, 31) {
        return Err(invalid_rule("monthDays 必须是 1-31 的非空整数数组"));
    }
    Ok(())
}

/// 校验 interval carrier 需要的上下文。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct IntervalCarrierInput {
    pub interval_unit: Option<ScheduleUnit>,
    pub interval: Option<i64>,
    pub has_schedule_rule: bool,
    pub has_relative_delay: bool,
    pub recurring: Option<bool>,
    pub has_numeric_max_runs: bool,
}

fn invalid_carrier(message: &str) -> AutomationError {
    AutomationError::InvalidIntervalCarrier(message.to_string())
}

/// intervalUnit + interval 是受控输入，服务层必须再次校验，避免内部调用绕过 contract 写入超出
/// UI 语义的间隔。显式清除规则（`scheduleRule: null`）也不能与 carrier 混用。
pub(crate) fn assert_valid_interval_carrier(
    input: IntervalCarrierInput,
) -> Result<(), AutomationError> {
    if input.interval_unit.is_none() != input.interval.is_none() {
        return Err(invalid_carrier(
            "intervalUnit 与 interval 必须同时提交或同时省略",
        ));
    }
    if input
        .interval
        .is_some_and(|interval| !(1..=MAX_SESSION_AUTOMATION_INTERVAL).contains(&interval))
    {
        return Err(invalid_carrier("interval 必须是 1-200 的整数"));
    }
    if input.interval_unit.is_none() {
        return Ok(());
    }
    if input.has_relative_delay {
        return Err(invalid_carrier(
            "intervalUnit 是周期 carrier，不能与一次性 relativeDelayMinutes 同时提交",
        ));
    }
    if input.has_schedule_rule {
        return Err(invalid_carrier(
            "intervalUnit carrier 不能与直传 scheduleRule 同时提交",
        ));
    }
    // carrier 的真实语义是无限循环；若放行 recurring=false 或 maxRuns，首次派发后就会按
    // 一次性 / 有限任务结束，留下 scheduleRule 与生命周期模式相互矛盾的数据。
    if input.recurring == Some(false) {
        return Err(invalid_carrier(
            "intervalUnit carrier 必须使用 recurring=true",
        ));
    }
    if input.has_numeric_max_runs {
        return Err(invalid_carrier(
            "intervalUnit carrier 不能与有限 maxRuns 同时提交",
        ));
    }
    Ok(())
}

/// carrier 更新必须原子切换无限循环，避免 scheduleRule 与生命周期模式脱节。
pub(crate) fn force_interval_carrier_recurring(params: &mut AutomationUpdateParams) {
    params.recurring = Some(true);
    params.max_runs = Some(None);
}

fn invalid_delay(message: &str) -> AutomationError {
    AutomationError::InvalidRelativeDelay(message.to_string())
}

/// 相对延迟只用于一次性任务，并由服务端真实时钟生成调度规则。
pub(crate) fn assert_valid_relative_delay(
    delay_minutes: i64,
    recurring: bool,
    has_max_runs: bool,
    has_schedule_rule: bool,
) -> Result<(), AutomationError> {
    if !(1..=MAX_RELATIVE_DELAY_MINUTES).contains(&delay_minutes) {
        return Err(invalid_delay("delayMinutes 必须是 1-525600 的整数"));
    }
    if recurring {
        return Err(invalid_delay("相对延迟任务必须设置 recurring=false"));
    }
    if has_max_runs {
        return Err(invalid_delay(
            "相对延迟任务固定只运行一次，不能设置 maxRuns",
        ));
    }
    if has_schedule_rule {
        return Err(invalid_delay("不能同时提交 delayMinutes 和 scheduleRule"));
    }
    Ok(())
}

/// 校验 cron 表达式，不合法时给出统一错误。
pub(crate) fn assert_valid_cron(cron_expr: &str) -> Result<(), AutomationError> {
    if is_valid_cron_expr(cron_expr) {
        Ok(())
    } else {
        Err(AutomationError::InvalidCronExpr(cron_expr.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::cron::test_zone::{MIDNIGHT_SHIFT, PACIFIC};
    use super::*;
    use chrono::{DateTime, FixedOffset, Utc};

    fn utc() -> FixedOffset {
        FixedOffset::east_opt(0).unwrap()
    }

    fn ms(text: &str) -> i64 {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .timestamp_millis()
    }

    fn iso(at: i64) -> String {
        DateTime::<Utc>::from_timestamp_millis(at)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    }

    fn rule(
        unit: ScheduleUnit,
        interval: i64,
        hour: i64,
        minute: i64,
        anchor: &str,
    ) -> ScheduleRule {
        ScheduleRule {
            unit,
            interval,
            hour,
            minute,
            anchor_at: ms(anchor),
            weekdays: None,
            month_days: None,
            months: None,
            monthly_mode: None,
        }
    }

    fn next(rule: &ScheduleRule, from: &str) -> Option<String> {
        compute_schedule_rule_next_run_at(rule, ms(from), &utc()).map(iso)
    }

    #[test]
    fn one_shot_means_not_recurring_and_at_most_one_run() {
        assert!(is_one_shot_automation(false, None));
        assert!(is_one_shot_automation(false, Some(1)));
        assert!(!is_one_shot_automation(false, Some(2)));
        assert!(!is_one_shot_automation(true, None));
    }

    #[test]
    fn minute_rule_counts_from_the_anchor_without_drift() {
        let every_ten = rule(ScheduleUnit::Minute, 10, 0, 0, "2026-05-01T11:46:30Z");
        assert_eq!(
            next(&every_ten, "2026-05-01T11:46:30Z").as_deref(),
            Some("2026-05-01T11:56:30Z")
        );
        // 恰好落在刻度上也要往后推一格。
        assert_eq!(
            next(&every_ten, "2026-05-01T11:56:30Z").as_deref(),
            Some("2026-05-01T12:06:30Z")
        );
        assert_eq!(
            next(&every_ten, "2026-05-01T12:00:00Z").as_deref(),
            Some("2026-05-01T12:06:30Z")
        );
        // from 早于 anchor 时第一次也在 anchor 之后。
        assert_eq!(
            next(&every_ten, "2026-05-01T11:00:00Z").as_deref(),
            Some("2026-05-01T11:56:30Z")
        );
    }

    #[test]
    fn hourly_rule_aligns_to_the_rule_minute() {
        let every_31h = rule(ScheduleUnit::Hourly, 31, 0, 49, "2026-05-01T10:20:00Z");
        assert_eq!(
            next(&every_31h, "2026-05-01T10:20:00Z").as_deref(),
            Some("2026-05-01T10:49:00Z")
        );
        assert_eq!(
            next(&every_31h, "2026-05-01T10:49:00Z").as_deref(),
            Some("2026-05-02T17:49:00Z")
        );
    }

    #[test]
    fn daily_rule_steps_whole_days_across_month_end() {
        let every_40d = rule(ScheduleUnit::Daily, 40, 9, 0, "2026-01-31T12:00:00Z");
        assert_eq!(
            next(&every_40d, "2026-01-31T12:00:00Z").as_deref(),
            Some("2026-03-12T09:00:00Z")
        );
    }

    #[test]
    fn daily_rule_keeps_the_wall_clock_across_dst() {
        let daily = rule(ScheduleUnit::Daily, 1, 9, 0, "2026-03-07T20:00:00Z");
        let at =
            |from: &str| compute_schedule_rule_next_run_at(&daily, ms(from), &PACIFIC).map(iso);
        // 09:00 PST 是 17:00Z，切到 PDT 后 09:00 是 16:00Z。
        assert_eq!(
            at("2026-03-07T20:00:00Z").as_deref(),
            Some("2026-03-08T16:00:00Z")
        );
    }

    #[test]
    fn daily_rule_in_the_gap_lands_after_the_transition() {
        let daily = rule(ScheduleUnit::Daily, 1, 2, 30, "2026-03-07T20:00:00Z");
        assert_eq!(
            compute_schedule_rule_next_run_at(&daily, ms("2026-03-07T20:00:00Z"), &PACIFIC)
                .map(iso)
                .as_deref(),
            Some("2026-03-08T10:30:00Z")
        );
    }

    #[test]
    fn daily_rule_handles_a_midnight_gap() {
        let daily = rule(ScheduleUnit::Daily, 1, 0, 30, "2026-03-07T12:00:00Z");
        assert_eq!(
            compute_schedule_rule_next_run_at(&daily, ms("2026-03-07T12:00:00Z"), &MIDNIGHT_SHIFT)
                .map(iso)
                .as_deref(),
            Some("2026-03-08T05:30:00Z")
        );
    }

    #[test]
    fn hourly_rule_uses_fixed_steps_through_the_overlap() {
        let hourly = rule(ScheduleUnit::Hourly, 1, 0, 30, "2026-11-01T07:00:00Z");
        let at =
            |from: &str| compute_schedule_rule_next_run_at(&hourly, ms(from), &PACIFIC).map(iso);
        // 小时规则是固定毫秒步长，回拨的两遍 01:30 都会触发。
        assert_eq!(
            at("2026-11-01T08:00:00Z").as_deref(),
            Some("2026-11-01T08:30:00Z")
        );
        assert_eq!(
            at("2026-11-01T08:30:00Z").as_deref(),
            Some("2026-11-01T09:30:00Z")
        );
    }

    #[test]
    fn weekly_rule_keeps_the_original_iteration_order() {
        // 2026-05-04 是周一。
        let mut every_week = rule(ScheduleUnit::Weekly, 1, 9, 0, "2026-05-04T00:00:00Z");
        every_week.weekdays = Some(vec![3, 1]);
        assert_eq!(
            next(&every_week, "2026-05-04T00:00:00Z").as_deref(),
            Some("2026-05-04T09:00:00Z")
        );
        assert_eq!(
            next(&every_week, "2026-05-04T09:00:00Z").as_deref(),
            Some("2026-05-06T09:00:00Z")
        );
        // 周日排在数组最前，偏移却是 6：原版会先返回周日而跳过当周周一，这里保持一致。
        every_week.weekdays = Some(vec![0, 1]);
        assert_eq!(
            next(&every_week, "2026-05-04T00:00:00Z").as_deref(),
            Some("2026-05-10T09:00:00Z")
        );
    }

    #[test]
    fn weekly_rule_skips_whole_intervals() {
        let mut biweekly = rule(ScheduleUnit::Weekly, 2, 9, 0, "2026-05-05T00:00:00Z");
        biweekly.weekdays = Some(vec![1]);
        assert_eq!(
            next(&biweekly, "2026-05-05T00:00:00Z").as_deref(),
            Some("2026-05-18T09:00:00Z")
        );
    }

    #[test]
    fn monthly_rule_skips_months_without_the_day() {
        let mut month_end = rule(ScheduleUnit::Monthly, 1, 9, 0, "2026-01-31T00:00:00Z");
        month_end.month_days = Some(vec![31]);
        month_end.monthly_mode = Some(MonthlyMode::Date);
        assert_eq!(
            next(&month_end, "2026-01-31T09:00:00Z").as_deref(),
            Some("2026-03-31T09:00:00Z")
        );
    }

    #[test]
    fn monthly_rule_orders_days_and_supports_the_weekday_mode() {
        let mut twice = rule(ScheduleUnit::Monthly, 1, 9, 0, "2026-01-01T00:00:00Z");
        twice.month_days = Some(vec![20, 5]);
        assert_eq!(
            next(&twice, "2026-01-06T00:00:00Z").as_deref(),
            Some("2026-01-20T09:00:00Z")
        );

        let mut first_friday = rule(ScheduleUnit::Monthly, 1, 9, 0, "2026-01-01T00:00:00Z");
        first_friday.monthly_mode = Some(MonthlyMode::Weekday);
        first_friday.weekdays = Some(vec![5]);
        assert_eq!(
            next(&first_friday, "2026-01-03T00:00:00Z").as_deref(),
            Some("2026-02-06T09:00:00Z")
        );
    }

    #[test]
    fn monthly_interval_of_1200_reaches_the_search_boundary() {
        let mut century = rule(ScheduleUnit::Monthly, 1200, 9, 0, "2026-01-01T00:00:00Z");
        century.month_days = Some(vec![1]);
        assert_eq!(
            next(&century, "2026-01-02T00:00:00Z").as_deref(),
            Some("2126-01-01T09:00:00Z")
        );
    }

    #[test]
    fn yearly_rule_skips_years_without_the_date() {
        let mut leap = rule(ScheduleUnit::Yearly, 1, 9, 0, "2026-01-01T00:00:00Z");
        leap.months = Some(vec![2]);
        leap.month_days = Some(vec![29]);
        assert_eq!(
            next(&leap, "2026-01-01T00:00:00Z").as_deref(),
            Some("2028-02-29T09:00:00Z")
        );

        let mut anchor_month = rule(ScheduleUnit::Yearly, 2, 9, 0, "2026-07-15T00:00:00Z");
        anchor_month.month_days = None;
        assert_eq!(
            next(&anchor_month, "2026-07-16T00:00:00Z").as_deref(),
            Some("2028-07-15T09:00:00Z")
        );
    }

    #[test]
    fn exhausted_searches_return_none() {
        let mut never = rule(ScheduleUnit::Yearly, 1, 9, 0, "2026-01-01T00:00:00Z");
        never.months = Some(vec![2]);
        never.month_days = Some(vec![30]);
        assert_eq!(next(&never, "2026-01-01T00:00:00Z"), None);
    }

    #[test]
    fn hostile_rules_neither_panic_nor_hang() {
        let extreme = |unit| ScheduleRule {
            unit,
            interval: i64::MAX,
            hour: i64::MAX,
            minute: i64::MIN,
            anchor_at: i64::MAX,
            weekdays: Some(vec![i64::MIN, i64::MAX]),
            month_days: Some(vec![i64::MIN, i64::MAX]),
            months: Some(vec![i64::MIN, i64::MAX]),
            monthly_mode: Some(MonthlyMode::Weekday),
        };
        for unit in [
            ScheduleUnit::Minute,
            ScheduleUnit::Hourly,
            ScheduleUnit::Daily,
            ScheduleUnit::Weekly,
            ScheduleUnit::Monthly,
            ScheduleUnit::Yearly,
        ] {
            let _ = compute_schedule_rule_next_run_at(&extreme(unit), 0, &utc());
            let anchored = ScheduleRule {
                anchor_at: 0,
                ..extreme(unit)
            };
            let _ = compute_schedule_rule_next_run_at(&anchored, i64::MAX, &utc());
            let _ = compute_schedule_rule_next_run_at(&anchored, i64::MIN, &utc());
            let date_mode = ScheduleRule {
                monthly_mode: Some(MonthlyMode::Date),
                ..anchored
            };
            let _ = compute_schedule_rule_next_run_at(&date_mode, 0, &utc());
        }
    }

    #[test]
    fn zero_or_negative_interval_is_treated_as_one_like_the_original() {
        let zero = rule(ScheduleUnit::Minute, 0, 0, 0, "2026-05-01T00:00:00Z");
        assert_eq!(
            next(&zero, "2026-05-01T00:00:00Z").as_deref(),
            Some("2026-05-01T00:01:00Z")
        );
    }

    #[test]
    fn relative_delay_builds_a_display_cron_and_an_anchored_rule() {
        let from = ms("2026-12-31T23:58:30Z");
        let (cron, rule) = build_relative_delay_schedule(3, from, &utc()).unwrap();
        assert_eq!(cron, "1 0 1 1 *");
        assert_eq!(rule.unit, ScheduleUnit::Minute);
        assert_eq!(rule.interval, 3);
        assert_eq!(rule.anchor_at, from);
        assert_eq!(rule.hour, 0);
        assert_eq!(rule.minute, 1);
        assert_eq!(
            compute_schedule_rule_next_run_at(&rule, from, &utc())
                .map(iso)
                .as_deref(),
            Some("2027-01-01T00:01:30Z")
        );
    }

    #[test]
    fn initial_next_run_keeps_future_one_shots() {
        let from = ms("2026-05-01T10:00:00Z");
        assert_eq!(
            compute_initial_next_run_at("0 12 1 5 *", false, None, from, &utc())
                .unwrap()
                .map(iso)
                .as_deref(),
            Some("2026-05-01T12:00:00Z")
        );
    }

    #[test]
    fn initial_next_run_compensates_a_target_missed_by_seconds() {
        let from = ms("2026-05-01T10:00:30Z");
        assert_eq!(
            compute_initial_next_run_at("0 10 1 5 *", false, None, from, &utc()).unwrap(),
            Some(from)
        );
    }

    #[test]
    fn initial_next_run_rejects_a_stale_target() {
        let from = ms("2026-05-01T10:05:00Z");
        let error =
            compute_initial_next_run_at("0 10 1 5 *", false, None, from, &utc()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "一次性定时任务的目标时间（2026/5/1 10:00:00）已过去；相对时间请使用 delayMinutes，绝对时间请确认未来时刻后重试"
        );
    }

    #[test]
    fn initial_next_run_keeps_next_year_for_targets_beyond_the_window() {
        let from = ms("2026-05-01T11:00:00Z");
        assert_eq!(
            compute_initial_next_run_at("0 10 1 5 *", false, None, from, &utc())
                .unwrap()
                .map(iso)
                .as_deref(),
            Some("2027-05-01T10:00:00Z")
        );
    }

    #[test]
    fn initial_next_run_leaves_recurring_and_rule_based_schedules_alone() {
        let from = ms("2026-05-01T10:05:00Z");
        assert_eq!(
            compute_initial_next_run_at("0 10 1 5 *", true, None, from, &utc())
                .unwrap()
                .map(iso)
                .as_deref(),
            Some("2027-05-01T10:00:00Z")
        );
        let anchored = rule(ScheduleUnit::Minute, 5, 0, 0, "2026-05-01T10:05:00Z");
        assert_eq!(
            compute_initial_next_run_at("0 10 1 5 *", false, Some(&anchored), from, &utc())
                .unwrap()
                .map(iso)
                .as_deref(),
            Some("2026-05-01T10:10:00Z")
        );
    }

    #[test]
    fn initial_next_run_handles_dates_that_do_not_exist() {
        let from = ms("2026-03-01T00:00:00Z");
        // 非闰年的 2/29 落到下一个闰年；4/31 永远不存在。
        assert_eq!(
            compute_initial_next_run_at("0 9 29 2 *", false, None, from, &utc())
                .unwrap()
                .map(iso)
                .as_deref(),
            Some("2028-02-29T09:00:00Z")
        );
        assert!(matches!(
            compute_initial_next_run_at("0 9 31 4 *", false, None, from, &utc()),
            Err(AutomationError::InvalidCronExpr(_))
        ));
        // 循环任务保留原版语义：写入 active，但没有下一次。
        assert_eq!(
            compute_initial_next_run_at("0 9 31 4 *", true, None, from, &utc()).unwrap(),
            None
        );
    }

    #[test]
    fn infer_minute_rule_only_matches_every_n_minutes() {
        let anchor = ms("2026-05-01T11:46:30Z");
        let inferred = infer_minute_interval_schedule_rule("  */10  *\t* * *  ", anchor, &utc());
        let inferred = inferred.unwrap();
        assert_eq!(inferred.interval, 10);
        assert_eq!(inferred.hour, 11);
        assert_eq!(inferred.minute, 46);
        assert_eq!(inferred.anchor_at, anchor);
        for other in [
            "*/0 * * * *",
            "*/05 * * * *",
            "*/10 9 * * *",
            "*/1x * * * *",
            "5 * * * *",
        ] {
            assert!(
                infer_minute_interval_schedule_rule(other, anchor, &utc()).is_none(),
                "{other}"
            );
        }
    }

    #[test]
    fn carrier_takes_time_slots_from_the_compatible_cron() {
        let anchor = ms("2026-05-15T11:46:30Z");
        let build = |unit, interval, cron: &str| {
            build_interval_schedule_rule(unit, interval, cron, anchor, &utc()).unwrap()
        };

        let minute = build(ScheduleUnit::Minute, 20, "5 6 * * *");
        assert_eq!((minute.hour, minute.minute), (11, 46));

        let hourly = build(ScheduleUnit::Hourly, 31, "49 * * * *");
        assert_eq!((hourly.hour, hourly.minute), (0, 49));

        let daily = build(ScheduleUnit::Daily, 40, "0 9 * * *");
        assert_eq!((daily.hour, daily.minute), (9, 0));

        let weekly = build(ScheduleUnit::Weekly, 3, "30 8 * * 1,5");
        assert_eq!(weekly.weekdays, Some(vec![1, 5]));

        let monthly = build(ScheduleUnit::Monthly, 13, "0 9 1,15 * *");
        assert_eq!(monthly.month_days, Some(vec![1, 15]));
        assert_eq!(monthly.monthly_mode, Some(MonthlyMode::Date));

        let yearly = build(ScheduleUnit::Yearly, 2, "0 9 3 7 *");
        assert_eq!(yearly.months, Some(vec![7]));
        assert_eq!(yearly.month_days, Some(vec![3]));
    }

    #[test]
    fn carrier_falls_back_to_the_anchor_for_placeholder_fields() {
        let anchor = ms("2026-05-15T11:46:30Z");
        let weekly =
            build_interval_schedule_rule(ScheduleUnit::Weekly, 2, "* * * * *", anchor, &utc())
                .unwrap();
        assert_eq!((weekly.hour, weekly.minute), (11, 46));
        assert_eq!(weekly.weekdays, Some(vec![1]));

        let yearly = build_interval_schedule_rule(
            ScheduleUnit::Yearly,
            2,
            "*/5 */2 */3 */4 *",
            anchor,
            &utc(),
        )
        .unwrap();
        assert_eq!(yearly.months, Some(vec![5]));
        assert_eq!(yearly.month_days, Some(vec![15]));

        // 段数不足时不能把 `0 9` 当成有效 cron。
        let short =
            build_interval_schedule_rule(ScheduleUnit::Daily, 2, "0 9", anchor, &utc()).unwrap();
        assert_eq!((short.hour, short.minute), (11, 46));
    }

    #[test]
    fn schedule_rule_validation_reports_the_first_problem() {
        let base = rule(ScheduleUnit::Daily, 1, 9, 0, "2026-05-01T00:00:00Z");
        let message =
            |rule: ScheduleRule| assert_valid_schedule_rule(&rule).unwrap_err().to_string();

        assert!(assert_valid_schedule_rule(&base).is_ok());
        assert_eq!(
            message(ScheduleRule {
                interval: 0,
                ..base.clone()
            }),
            "非法的定时任务调度规则：interval 必须是正整数"
        );
        assert_eq!(
            message(ScheduleRule {
                unit: ScheduleUnit::Monthly,
                interval: 1201,
                ..base.clone()
            }),
            "非法的定时任务调度规则：monthly interval 不能超过 1200"
        );
        assert_eq!(
            message(ScheduleRule {
                hour: 24,
                ..base.clone()
            }),
            "非法的定时任务调度规则：hour 必须是 0-23 的整数"
        );
        assert_eq!(
            message(ScheduleRule {
                minute: 60,
                ..base.clone()
            }),
            "非法的定时任务调度规则：minute 必须是 0-59 的整数"
        );
        assert_eq!(
            message(ScheduleRule {
                weekdays: Some(vec![]),
                ..base.clone()
            }),
            "非法的定时任务调度规则：weekdays 必须是 0-6 的非空整数数组"
        );
        assert_eq!(
            message(ScheduleRule {
                unit: ScheduleUnit::Weekly,
                ..base.clone()
            }),
            "非法的定时任务调度规则：weekly 规则必须包含有效的 weekdays"
        );
        assert_eq!(
            message(ScheduleRule {
                unit: ScheduleUnit::Monthly,
                monthly_mode: Some(MonthlyMode::Weekday),
                ..base.clone()
            }),
            "非法的定时任务调度规则：monthly weekday 规则必须包含有效的 weekdays"
        );
        assert_eq!(
            message(ScheduleRule {
                unit: ScheduleUnit::Monthly,
                ..base.clone()
            }),
            "非法的定时任务调度规则：monthly date 规则必须包含有效的 monthDays"
        );
        assert_eq!(
            message(ScheduleRule {
                months: Some(vec![13]),
                ..base.clone()
            }),
            "非法的定时任务调度规则：months 必须是 1-12 的非空整数数组"
        );
        assert_eq!(
            message(ScheduleRule {
                month_days: Some(vec![0]),
                ..base
            }),
            "非法的定时任务调度规则：monthDays 必须是 1-31 的非空整数数组"
        );
    }

    #[test]
    fn carrier_validation_rejects_each_contradiction() {
        let unit = Some(ScheduleUnit::Daily);
        let check = |input: IntervalCarrierInput| {
            assert_valid_interval_carrier(input)
                .unwrap_err()
                .to_string()
        };
        assert!(assert_valid_interval_carrier(IntervalCarrierInput::default()).is_ok());
        assert!(assert_valid_interval_carrier(IntervalCarrierInput {
            interval_unit: unit,
            interval: Some(200),
            recurring: Some(true),
            ..Default::default()
        })
        .is_ok());
        assert_eq!(
            check(IntervalCarrierInput {
                interval_unit: unit,
                ..Default::default()
            }),
            "非法的自定义重复入参：intervalUnit 与 interval 必须同时提交或同时省略"
        );
        assert_eq!(
            check(IntervalCarrierInput {
                interval: Some(1),
                ..Default::default()
            }),
            "非法的自定义重复入参：intervalUnit 与 interval 必须同时提交或同时省略"
        );
        for interval in [0, 201] {
            assert_eq!(
                check(IntervalCarrierInput {
                    interval_unit: unit,
                    interval: Some(interval),
                    ..Default::default()
                }),
                "非法的自定义重复入参：interval 必须是 1-200 的整数"
            );
        }
        let valid = IntervalCarrierInput {
            interval_unit: unit,
            interval: Some(2),
            ..Default::default()
        };
        assert_eq!(
            check(IntervalCarrierInput { has_relative_delay: true, ..valid }),
            "非法的自定义重复入参：intervalUnit 是周期 carrier，不能与一次性 relativeDelayMinutes 同时提交"
        );
        assert_eq!(
            check(IntervalCarrierInput {
                has_schedule_rule: true,
                ..valid
            }),
            "非法的自定义重复入参：intervalUnit carrier 不能与直传 scheduleRule 同时提交"
        );
        assert_eq!(
            check(IntervalCarrierInput {
                recurring: Some(false),
                ..valid
            }),
            "非法的自定义重复入参：intervalUnit carrier 必须使用 recurring=true"
        );
        assert_eq!(
            check(IntervalCarrierInput {
                has_numeric_max_runs: true,
                ..valid
            }),
            "非法的自定义重复入参：intervalUnit carrier 不能与有限 maxRuns 同时提交"
        );
    }

    #[test]
    fn relative_delay_validation_reports_the_first_problem() {
        let message = |delay, recurring, max_runs, rule| {
            assert_valid_relative_delay(delay, recurring, max_runs, rule)
                .unwrap_err()
                .to_string()
        };
        assert!(assert_valid_relative_delay(1, false, false, false).is_ok());
        assert!(assert_valid_relative_delay(525_600, false, false, false).is_ok());
        assert_eq!(
            message(0, false, false, false),
            "非法的相对时间定时任务：delayMinutes 必须是 1-525600 的整数"
        );
        assert_eq!(
            message(525_601, false, false, false),
            "非法的相对时间定时任务：delayMinutes 必须是 1-525600 的整数"
        );
        assert_eq!(
            message(1, true, false, false),
            "非法的相对时间定时任务：相对延迟任务必须设置 recurring=false"
        );
        assert_eq!(
            message(1, false, true, false),
            "非法的相对时间定时任务：相对延迟任务固定只运行一次，不能设置 maxRuns"
        );
        assert_eq!(
            message(1, false, false, true),
            "非法的相对时间定时任务：不能同时提交 delayMinutes 和 scheduleRule"
        );
    }

    #[test]
    fn rule_definition_ignores_the_anchor_and_list_order() {
        let mut left = rule(ScheduleUnit::Weekly, 2, 9, 0, "2026-05-01T00:00:00Z");
        left.weekdays = Some(vec![1, 3]);
        let mut right = rule(ScheduleUnit::Weekly, 2, 9, 0, "2027-05-01T00:00:00Z");
        right.weekdays = Some(vec![3, 1]);
        assert!(same_rule_definition(&left, &right));
        right.interval = 3;
        assert!(!same_rule_definition(&left, &right));
    }
}
