// @ts-check
// 定时任务的展示层（原版 automationFormat、automationCardSchedule、automationStatusFilter）：
// cron 和 builder 互转、可读摘要、状态分组、相对时间。覆盖不到的表达式显示「自定义」，不把
// cron 文本直接给用户。纯函数，文案函数 `t` 由调用方传入。

/**
 * @typedef {(key:string, vars?:Record<string,string|number>)=>string} Translate
 * @typedef {"hourly"|"daily"|"weekdays"|"weekly"|"monthly"|"custom"} CronFrequency
 * @typedef {"minute"|"hourly"|"daily"|"weekly"|"monthly"|"yearly"} CustomRepeatUnit
 * @typedef {{
 *   frequency:CronFrequency, hour:number, minute:number, weekdays:number[], dayOfMonth:number, rawExpr:string,
 *   customInterval:number, customUnit:CustomRepeatUnit, customWeekdays:number[], customMonthDays:number[],
 *   customMonth:number, customMonthlyMode:"date"|"weekday"
 * }} CronBuilderState
 * @typedef {"active"|"paused"|"completed"|"failed"} AutomationStatusKind
 */

export const WEEKDAY_ORDER = /** @type {const} */ ([1, 2, 3, 4, 5, 6, 0]);

/** @param {number} value */
export const pad2 = (value) => String(value).padStart(2, "0");
const CARD_RELATIVE_NEXT_RUN_THRESHOLD_MS = 30 * 24 * 60 * 60 * 1000;

/** 最近一次派发失败时展示失败态；循环任务本身仍保持 active 并继续调度。 @param {any} automation */
export function hasFailureState(automation) {
  return (
    automation.lifecycleStatus === "failed" ||
    automation.dispatchStatus === "failed_to_dispatch" ||
    Boolean(automation.lastError?.trim())
  );
}

/** 派发失败进入退避队列时，失败态旁展示真实的重试排队信息。 @param {any} automation */
export function hasRetryQueueState(automation) {
  return (
    hasFailureState(automation) &&
    automation.dispatchStatus === "failed_to_dispatch" &&
    (automation.dispatchAttempts ?? 0) > 0 &&
    typeof automation.retryAt === "number"
  );
}

/** 终态优先，其次 paused/enabled，最后 active。 @param {any} automation @returns {AutomationStatusKind} */
export function resolveStatusKind(automation) {
  if (automation.lifecycleStatus === "failed") return "failed";
  if (automation.lifecycleStatus === "completed") return "completed";
  if (automation.lifecycleStatus === "paused" || !automation.enabled) return "paused";
  return "active";
}

/** 筛选分组以卡片上的徽章为准：先看失败，再看完成，其余进行中。 @param {any} automation */
export function resolveFilterKind(automation) {
  if (hasFailureState(automation)) return "failed";
  return resolveStatusKind(automation) === "completed" ? "completed" : "inProgress";
}

/** 组装 cron builder 状态 → 5 段 cron 表达式（分 时 日 月 周）。 @param {CronBuilderState} state */
export function buildCronExpr(state) {
  const { frequency, hour, minute, weekdays, dayOfMonth, rawExpr } = state;
  switch (frequency) {
    case "hourly":
      return `${minute} * * * *`;
    case "daily":
      return `${minute} ${hour} * * *`;
    case "weekdays":
      return `${minute} ${hour} * * 1-5`;
    case "weekly": {
      const days = weekdays.length > 0 ? [...weekdays].sort((a, b) => a - b).join(",") : "*";
      return `${minute} ${hour} * * ${days}`;
    }
    case "monthly":
      return `${minute} ${hour} ${dayOfMonth} * *`;
    case "custom": {
      const interval = Math.max(1, Math.floor(state.customInterval));
      // 超出 cron 步长上限的真实间隔由 scheduleRule 承载，这里只留合法的候选
      if (state.customUnit === "minute") {
        return interval <= 59 ? `*/${interval} * * * *` : "* * * * *";
      }
      if (state.customUnit === "hourly") {
        return interval <= 24 ? `${minute} */${interval} * * *` : `${minute} * * * *`;
      }
      if (state.customUnit === "daily") {
        return interval <= 31 ? `${minute} ${hour} */${interval} * *` : `${minute} ${hour} * * *`;
      }
      if (state.customUnit === "weekly") {
        const days = state.customWeekdays.length > 0 ? state.customWeekdays.join(",") : "1";
        return `${minute} ${hour} * * ${days}`;
      }
      if (state.customUnit === "monthly") {
        if (state.customMonthlyMode === "weekday") {
          return `${minute} ${hour} * * ${state.customWeekdays[0] ?? 1}#1`;
        }
        const days = state.customMonthDays.length > 0 ? state.customMonthDays.join(",") : "1";
        return `${minute} ${hour} ${days} * *`;
      }
      const yearMonth = Math.min(12, Math.max(1, Math.floor(state.customMonth)));
      const yearDay = state.customMonthDays[0] ?? new Date().getDate();
      return `${minute} ${hour} ${yearDay} ${yearMonth} *`;
    }
    default:
      return rawExpr.trim();
  }
}

/** 尽力把已有 cron 反解析回 builder 状态；不认识的落到 custom。 @param {string} expr @returns {CronBuilderState} */
function parseCronToBuilder(expr) {
  /** @type {CronBuilderState} */
  const fallback = {
    frequency: "custom",
    hour: 9,
    minute: 0,
    weekdays: [1],
    dayOfMonth: 1,
    rawExpr: expr,
    customInterval: 1,
    customUnit: "daily",
    customWeekdays: [1],
    customMonthDays: [1],
    customMonth: new Date().getMonth() + 1,
    customMonthlyMode: "date",
  };
  const parts = expr.trim().split(/\s+/);
  if (parts.length !== 5) return fallback;
  const [min, hr, dom, mon, dow] = parts;
  const minNum = Number(min);
  const hrNum = Number(hr);
  /** @param {string} value */
  const isNum = (value) => /^\d+$/.test(value);

  const minuteInterval = /^\*\/([1-9]\d*)$/.exec(min);
  if (minuteInterval && hr === "*" && dom === "*" && mon === "*" && dow === "*") {
    return { ...fallback, frequency: "custom", customInterval: Number(minuteInterval[1]), customUnit: "minute" };
  }
  const hourlyInterval = /^\*\/(\d+)$/.exec(hr);
  if (isNum(min) && hourlyInterval && dom === "*" && mon === "*" && dow === "*") {
    return {
      ...fallback,
      frequency: "custom",
      minute: minNum,
      customInterval: Math.max(1, Number(hourlyInterval[1])),
      customUnit: "hourly",
    };
  }
  const dailyInterval = /^\*\/(\d+)$/.exec(dom);
  if (isNum(min) && isNum(hr) && dailyInterval && mon === "*" && dow === "*") {
    return {
      ...fallback,
      frequency: "custom",
      hour: hrNum,
      minute: minNum,
      customInterval: Math.max(1, Number(dailyInterval[1])),
      customUnit: "daily",
    };
  }
  if (isNum(min) && hr === "*" && dom === "*" && mon === "*" && dow === "*") {
    return { ...fallback, frequency: "hourly", minute: minNum };
  }
  if (isNum(min) && isNum(hr) && dom === "*" && mon === "*" && dow === "*") {
    return { ...fallback, frequency: "daily", hour: hrNum, minute: minNum };
  }
  if (isNum(min) && isNum(hr) && dom === "*" && mon === "*" && dow === "1-5") {
    return { ...fallback, frequency: "weekdays", hour: hrNum, minute: minNum };
  }
  if (isNum(min) && isNum(hr) && dom === "*" && mon === "*" && dow !== "*") {
    const days = dow
      .split(",")
      .map((day) => Number(day))
      .filter((day) => Number.isInteger(day) && day >= 0 && day <= 6);
    if (days.length > 0) {
      return { ...fallback, frequency: "weekly", hour: hrNum, minute: minNum, weekdays: days };
    }
  }
  // 月份是数字，和每月的 `MON === "*"` 区分
  if (isNum(min) && isNum(hr) && isNum(dom) && isNum(mon) && dow === "*") {
    const monthNum = Number(mon);
    if (monthNum >= 1 && monthNum <= 12) {
      return {
        ...fallback,
        frequency: "custom",
        hour: hrNum,
        minute: minNum,
        customUnit: "yearly",
        customMonth: monthNum,
        customMonthDays: [Number(dom)],
      };
    }
  }
  if (isNum(min) && isNum(hr) && isNum(dom) && mon === "*" && dow === "*") {
    return { ...fallback, frequency: "monthly", hour: hrNum, minute: minNum, dayOfMonth: Number(dom) };
  }
  return fallback;
}

/** @param {number} day @param {Translate} t */
const weekdayLabel = (day, t) => t(`automations.weekday.${day}`);

/** builder → 可读摘要。 @param {CronBuilderState} state @param {Translate} t */
export function describeCronBuilder(state, t) {
  const time = `${pad2(state.hour)}:${pad2(state.minute)}`;
  switch (state.frequency) {
    case "hourly":
      return t("automations.schedule.hourly", { minute: pad2(state.minute) });
    case "daily":
      return t("automations.schedule.daily", { time });
    case "weekdays":
      return t("automations.schedule.weekdays", { time });
    case "weekly": {
      const order = /** @type {readonly number[]} */ (WEEKDAY_ORDER);
      const days = [...state.weekdays]
        .sort((a, b) => order.indexOf(a) - order.indexOf(b))
        .map((day) => weekdayLabel(day, t))
        .join("、");
      return t("automations.schedule.weekly", { days, time });
    }
    case "monthly":
      return t("automations.schedule.monthly", { day: String(state.dayOfMonth), time });
    case "custom": {
      const interval = String(state.customInterval);
      if (state.customUnit === "minute") return t("automations.schedule.customMinutes", { interval });
      if (state.customUnit === "hourly") {
        // 小时周期没有固定 hour，通用模板会把默认的 9 点展示出来
        return t("automations.schedule.customHourly", { interval, time: pad2(state.minute) });
      }
      if (state.customUnit === "weekly") {
        const days = state.customWeekdays.map((day) => weekdayLabel(day, t)).join(t("automations.weekday.separator"));
        return t("automations.schedule.customWeekly", { interval, days, time });
      }
      if (state.customUnit === "monthly") {
        if (state.customMonthlyMode === "weekday") {
          const day = weekdayLabel(state.customWeekdays[0] ?? 1, t);
          return t("automations.schedule.customMonthlyWeekday", { interval, day, time });
        }
        return t("automations.schedule.customMonthlyDates", { interval, days: state.customMonthDays.join(", "), time });
      }
      if (state.customUnit === "yearly") {
        return t("automations.schedule.customYearly", {
          interval,
          month: String(state.customMonth),
          day: String(state.customMonthDays[0] ?? 1),
          time,
        });
      }
      return t("automations.schedule.custom", { interval, unit: t("automations.customRepeat.unit.day"), time });
    }
    default:
      return state.rawExpr;
  }
}

/** cron → 可读摘要；无法识别显示「自定义」。 @param {string} expr @param {Translate} t */
function describeCron(expr, t) {
  const normalized = expr.trim().replace(/\s+/g, " ");
  const minuteInterval = /^\*\/([1-9]\d*) \* \* \* \*$/.exec(normalized);
  if (minuteInterval) return t("automations.schedule.customMinutes", { interval: minuteInterval[1] });
  // 五段 cron 不带年份，`M H DOM MON *` 分不清一次性和年度重复，不猜语义
  if (/^\d+ \d+ \d+ \d+ \*$/.test(normalized)) return t("automations.frequency.custom");
  if (/^\d+ \d+ \d+ \*\/\d+ \*$/.test(normalized)) return t("automations.frequency.custom");
  const builder = parseCronToBuilder(normalized);
  // 未识别的表达式带着 09:00 默认值，不能当成真实调度展示
  if (builder.frequency === "custom" && buildCronExpr(builder) !== normalized) {
    return t("automations.frequency.custom");
  }
  return describeCronBuilder(builder, t);
}

/** @param {any} rule @returns {CronBuilderState} */
function scheduleRuleToBuilder(rule) {
  return {
    frequency: "custom",
    hour: rule.hour,
    minute: rule.minute,
    weekdays: rule.weekdays ?? [1],
    dayOfMonth: rule.monthDays?.[0] ?? 1,
    rawExpr: "",
    customInterval: rule.interval,
    customUnit: rule.unit,
    customWeekdays: rule.weekdays ?? [1],
    customMonthDays: rule.monthDays ?? [1],
    customMonth: rule.months?.[0] ?? new Date(rule.anchorAt).getMonth() + 1,
    customMonthlyMode: rule.monthlyMode ?? "date",
  };
}

/** 卡片优先展示 scheduleRule；只解析 cron 会把「每 30 个月」显示成「每月」。 @param {any} automation @param {Translate} t */
export function describeCardSchedule(automation, t) {
  // 一次性任务没有频率，真实时机由「下次运行」承载
  if (automation.recurring === false && (automation.maxRuns ?? 1) <= 1) {
    return t("automations.frequency.custom");
  }
  if (automation.scheduleRule) return describeCronBuilder(scheduleRuleToBuilder(automation.scheduleRule), t);
  return describeCron(automation.cronExpr, t);
}

/** 编辑页的初始 builder：有规则时规则优先。 @param {any} rule @param {string} cronExpr */
export function builderFromAutomation(rule, cronExpr) {
  const parsed = parseCronToBuilder(cronExpr);
  if (!rule) return parsed;
  return { ...parsed, ...scheduleRuleToBuilder(rule), rawExpr: parsed.rawExpr };
}

/** 本地时区偏移 → GMT 文案，支持 GMT+5:30。 */
export function formatGmtOffset(offsetMinutes = -new Date().getTimezoneOffset()) {
  if (offsetMinutes === 0) return "GMT";
  const sign = offsetMinutes > 0 ? "+" : "-";
  const absolute = Math.abs(offsetMinutes);
  const hours = Math.floor(absolute / 60);
  const minutes = absolute % 60;
  return `GMT${sign}${hours}${minutes > 0 ? `:${pad2(minutes)}` : ""}`;
}

/** 毫秒时间戳 → 本地日期时间（YYYY-MM-DD HH:MM）。 @param {number|undefined} ts */
export function formatDateTime(ts) {
  if (!ts) return "-";
  const d = new Date(ts);
  return `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

/** 相对时间（如 “in 2h”“3d ago”）。 @param {number|undefined} ts @param {number} now @param {Translate} t */
function formatRelativeToNow(ts, now, t) {
  if (!ts) return "-";
  const diff = ts - now;
  const abs = Math.abs(diff);
  const future = diff >= 0;
  const minute = 60_000;
  const hour = 60 * minute;
  const day = 24 * hour;
  if (abs < minute) return t(future ? "automations.time.soon" : "automations.time.justNow");
  let value;
  let unit;
  if (abs < hour) {
    value = Math.round(abs / minute);
    unit = "automations.time.minutes";
  } else if (abs < day) {
    value = Math.round(abs / hour);
    unit = "automations.time.hours";
  } else {
    value = Math.round(abs / day);
    unit = "automations.time.days";
  }
  const amount = t(unit, { value: String(value) });
  return t(future ? "automations.time.in" : "automations.time.ago", { amount });
}

/** 卡片的下次运行：过期不展示，一个月内相对时间，更远绝对时间。 @param {number|undefined} ts @param {number} now @param {Translate} t */
export function formatCardNextRun(ts, now, t) {
  if (!ts || ts <= now) return null;
  return ts - now <= CARD_RELATIVE_NEXT_RUN_THRESHOLD_MS ? formatRelativeToNow(ts, now, t) : formatDateTime(ts);
}

/** 运行时长 → 可读文本（如 “1m 20s”）。 @param {number|undefined} start @param {number|undefined} end */
export function formatDuration(start, end) {
  if (!start || !end || end < start) return "-";
  const total = Math.round((end - start) / 1000);
  const min = Math.floor(total / 60);
  const sec = total % 60;
  return min <= 0 ? `${sec}s` : `${min}m ${sec}s`;
}

/** @param {any} run */
export function resolveRunStatus(run) {
  if (run.dispatchStatus === "skipped") return "skipped";
  if (run.dispatchStatus === "failed_to_dispatch") return "failed";
  switch (run.outcome) {
    case "succeeded":
      return "succeeded";
    case "failed":
      return "failed";
    case "stopped":
      return "stopped";
    default:
      return "running";
  }
}

/** 页码序列：首尾各 3 页、当前页左右各 1 页，其余折叠成省略号。 @param {number} current @param {number} total */
export function buildRunsPageItems(current, total) {
  if (total <= 7) return Array.from({ length: total }, (_, index) => index + 1);
  const pages = new Set([1, 2, 3, total - 2, total - 1, total, current - 1, current, current + 1]);
  const sorted = [...pages].filter((page) => page >= 1 && page <= total).sort((a, b) => a - b);
  /** @type {(number|"ellipsis")[]} */
  const items = [];
  let previous = 0;
  for (const page of sorted) {
    if (previous && page - previous > 1) items.push("ellipsis");
    items.push(page);
    previous = page;
  }
  return items;
}

/** 日期输入值（默认明天）。 @param {number|undefined} timestamp */
export function toDateInputValue(timestamp) {
  const date = timestamp ? new Date(timestamp) : new Date(Date.now() + 24 * 60 * 60 * 1_000);
  return `${date.getFullYear()}-${pad2(date.getMonth() + 1)}-${pad2(date.getDate())}`;
}

/** 截止日期取那一天的最后一毫秒。 @param {string} value */
export function localDateEndTimestamp(value) {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value);
  if (!match) return undefined;
  const date = new Date(Number(match[1]), Number(match[2]) - 1, Number(match[3]), 23, 59, 59, 999);
  return Number.isNaN(date.getTime()) ? undefined : date.getTime();
}
