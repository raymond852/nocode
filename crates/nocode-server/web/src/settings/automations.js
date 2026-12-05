// @ts-check
// 定时任务页（原版 settings/AutomationsSection、AutomationEditView）：卡片列表、编辑、运行历史。
// 模板、闲时任务和工作流依赖云端能力，这里没有。
import { useCallback, useEffect, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { deleteJson, getJson, sendJson } from "../core/api.js";
import { activeWorkspace, prefs, projects, serverInfo, setPrefs } from "../core/store.js";
import { confirmDialog, openMenu, toast } from "../core/ui.js";
import { inDesktop, syncDesktopPrefs } from "../core/desktop.js";
import { openSession } from "../chat/model.js";
import { effortLabel, loadModels, modelList } from "../composer/pickers.js";
import {
  WEEKDAY_ORDER,
  buildCronExpr,
  buildRunsPageItems,
  builderFromAutomation,
  describeCardSchedule,
  describeCronBuilder,
  formatCardNextRun,
  formatDateTime,
  formatDuration,
  formatGmtOffset,
  hasFailureState,
  hasRetryQueueState,
  localDateEndTimestamp,
  pad2,
  resolveFilterKind,
  resolveRunStatus,
  resolveStatusKind,
  toDateInputValue,
} from "./automationFormat.js";

const API = "/api/automations";
const FILTERS = ["all", "inProgress", "completed", "failed"];
const FREQUENCIES = ["hourly", "daily", "weekdays", "weekly", "monthly", "custom"];
const MODES = ["build", "plan", "edit", "yolo"];
/** 单位 → 词条后缀。 */
const UNITS = [
  ["minute", "minute"],
  ["hourly", "hour"],
  ["daily", "day"],
  ["weekly", "week"],
  ["monthly", "month"],
  ["yearly", "year"],
];
const REFRESH_MS = 5_000;
const RUNS_PAGE_SIZE = 8;
const INTERVAL_MAX = 200;
const CREATE_LIMIT = 20;
const LIMIT_ERROR = "AUTOMATION_CREATE_LIMIT_REACHED";
const ALREADY_RUNNING_ERROR = "AUTOMATION_ALREADY_RUNNING";

/** 面板显示时才轮询：组件在设置关闭后仍然挂着。 @param {{current:any}} root @param {()=>void} tick */
function useRefresh(root, tick) {
  useEffect(() => {
    const timer = window.setInterval(() => {
      if (root.current?.offsetParent) tick();
    }, REFRESH_MS);
    return () => window.clearInterval(timer);
  }, [tick]);
}

/** @param {any} value @returns {string} */
const inputValue = (value) => value.currentTarget.value;

/** @param {string} id */
const item = (id) => `${API}/${encodeURIComponent(id)}`;

/** @param {string} path */
function projectLabel(path) {
  return projects.value.find((project) => project.path === path)?.label || path.split("/").filter(Boolean).pop() || path;
}

/** @param {any} automation @param {number} now */
function cardScheduleText(automation, now) {
  const schedule = describeCardSchedule(automation, t);
  const next = formatCardNextRun(automation.nextRunAt, now, t);
  // 暂停、完成、失败后调度不再推进，不展示下次运行
  const showNext = resolveStatusKind(automation) === "active" && !hasFailureState(automation) && next;
  return showNext ? `${schedule} · ${t("automations.nextRun", { when: next })}` : schedule;
}

/** 列表卡片上的提示摘要，换行压成一行。 @param {string} prompt */
const promptSummary = (prompt) => prompt.replace(/\s+/g, " ").trim();

/** @param {{automation:any,now:number,onOpen:()=>void,onMenu:(event:MouseEvent)=>void}} props */
function Card({ automation, now, onOpen, onMenu }) {
  const status = resolveStatusKind(automation);
  const failed = hasFailureState(automation);
  const shownStatus = failed ? "failed" : status;
  return html`<div
    class=${"auto-card" + (status === "completed" ? " done" : "")}
    role="button"
    tabindex="0"
    onClick=${onOpen}
    onKeyDown=${(/** @type {KeyboardEvent} */ event) => {
      if (event.target === event.currentTarget && (event.key === "Enter" || event.key === " ")) {
        event.preventDefault();
        onOpen();
      }
    }}
  >
    <span class="auto-card-title">${automation.title}</span>
    <p class="auto-card-prompt">${promptSummary(automation.prompt)}</p>
    <div class="auto-card-foot">
      <span class=${`auto-status ${shownStatus}`}><span class="auto-dot"></span>${t(`automations.lifecycle.${shownStatus}`)}</span>
      <span class="auto-card-schedule"><${Icon} name="clock" /><span>${cardScheduleText(automation, now)}</span></span>
      ${hasRetryQueueState(automation)
        ? html`<span class="auto-card-count">${t("automations.retryQueued", { attempt: automation.dispatchAttempts })}</span>`
        : null}
      <span class="auto-card-count">${t("automations.runCount", { count: automation.runCount })}</span>
    </div>
    <button
      class="icon-btn auto-card-menu"
      aria-label=${t("automations.moreActions")}
      onClick=${(/** @type {MouseEvent} */ event) => {
        event.stopPropagation();
        onMenu(event);
      }}
    >
      <${Icon} name="ellipsis" />
    </button>
  </div>`;
}

/** 全局开关，和常规设置同一项。 */
function KeepAwakeNotice() {
  if (!inDesktop()) return null;
  const on = prefs.value.keepAwake;
  return html`<div class="auto-notice">
    <span class="auto-notice-text">
      <span>${t("general.keepAwake")}</span>
      <span class="st-sub">${t("general.keepAwakeHint")}</span>
    </span>
    <button
      class=${"switch" + (on ? " on" : "")}
      role="switch"
      aria-checked=${on}
      aria-label=${t("general.keepAwake")}
      onClick=${() => {
        setPrefs({ keepAwake: !on });
        syncDesktopPrefs();
      }}
    ></button>
  </div>`;
}

/** @param {{items:any[],now:number,refreshing:boolean,onRefresh:()=>void,onCreate:()=>void,onOpen:(a:any)=>void,onMenu:(event:MouseEvent,a:any)=>void}} props */
function List({ items, now, refreshing, onRefresh, onCreate, onOpen, onMenu }) {
  const [filter, setFilter] = useState("all");
  const visible = filter === "all" ? items : items.filter((automation) => resolveFilterKind(automation) === filter);
  return html`<p class="st-hint">${t("automations.description.populated")}</p>
    <div class="auto-toolbar">
      ${items.length
        ? html`<div class="seg small">
            ${FILTERS.map(
              (key) => html`<button class=${filter === key ? "active" : ""} onClick=${() => setFilter(key)}>
                ${t(`automations.statusFilter.${key}`)}
              </button>`,
            )}
          </div>`
        : null}
      <span class="auto-spacer"></span>
      <button
        class="icon-btn"
        disabled=${refreshing}
        title=${t(refreshing ? "automations.refreshing" : "automations.refresh")}
        aria-label=${t("automations.refresh")}
        onClick=${onRefresh}
      >
        <${Icon} name="refresh-cw" />
      </button>
      <button class="confirm-btn" onClick=${onCreate}>${t("automations.createManually")}</button>
    </div>
    ${items.length ? html`<${KeepAwakeNotice} />` : null}
    ${items.length === 0
      ? html`<div class="auto-empty">
          <span>${t("automations.empty.title")}</span>
          <span class="st-sub">${t("automations.empty.description")}</span>
        </div>`
      : visible.length === 0
        ? html`<div class="auto-empty">${t("automations.statusFilter.empty")}</div>`
        : html`<div class="auto-grid">
            ${visible.map(
              (automation) => html`<${Card}
                key=${automation.automationId}
                automation=${automation}
                now=${now}
                onOpen=${() => onOpen(automation)}
                onMenu=${(/** @type {MouseEvent} */ event) => onMenu(event, automation)}
              />`,
            )}
          </div>`}`;
}

/** @param {{label:string,children:any,invalid?:boolean}} props */
function Field({ label, children, invalid }) {
  return html`<div class=${"auto-field" + (invalid ? " invalid" : "")}>
    <span class="auto-field-label">${label}</span>
    ${children}
  </div>`;
}

/** @param {{value:number[],single?:boolean,onChange:(days:number[])=>void}} props */
function WeekdayChips({ value, single, onChange }) {
  return html`<div class="auto-chips" role="group" aria-label=${t("automations.form.schedule.weekdaysLabel")}>
    ${WEEKDAY_ORDER.map((day) => {
      const active = value.includes(day);
      return html`<button
        class=${active ? "active" : ""}
        aria-pressed=${active}
        onClick=${() => {
          if (single) onChange([day]);
          // 至少留一天，空集形不成调度
          else if (!active) onChange([...value, day]);
          else if (value.length > 1) onChange(value.filter((other) => other !== day));
        }}
      >
        ${t(`automations.weekday.${day}`)}
      </button>`;
    })}
  </div>`;
}

/** @param {{builder:any,onChange:(patch:any)=>void}} props */
function TimeInput({ builder, onChange }) {
  return html`<input
    type="time"
    aria-label=${t("automations.form.schedule.label")}
    value=${`${pad2(builder.hour)}:${pad2(builder.minute)}`}
    onChange=${(/** @type {any} */ event) => {
      const [hour, minute] = inputValue(event).split(":").map(Number);
      if (Number.isInteger(hour) && Number.isInteger(minute)) onChange({ hour, minute });
    }}
  />
  <span class="st-sub">${formatGmtOffset()}</span>`;
}

/** @param {{value:number,onChange:(minute:number)=>void}} props */
function MinuteSelect({ value, onChange }) {
  return html`<select
    aria-label=${t("automations.form.schedule.label")}
    value=${value}
    onChange=${(/** @type {any} */ event) => onChange(Number(inputValue(event)))}
  >
    ${Array.from({ length: 60 }, (_, minute) => html`<option value=${minute}>${pad2(minute)}</option>`)}
  </select>`;
}

/** 按日期和按年共用的 1-31。 @param {{value:number[],multiple?:boolean,onChange:(days:number[])=>void}} props */
function MonthDays({ value, multiple, onChange }) {
  return html`<div class="auto-days">
    ${Array.from({ length: 31 }, (_, index) => {
      const day = index + 1;
      const active = value.includes(day);
      return html`<button
        class=${active ? "active" : ""}
        aria-pressed=${active}
        onClick=${() => {
          if (!multiple) onChange([day]);
          else if (!active) onChange([...value, day].sort((a, b) => a - b));
          else if (value.length > 1) onChange(value.filter((other) => other !== day));
        }}
      >
        ${day}
      </button>`;
    })}
  </div>`;
}

/** 原版是弹窗，这里内联展开：取消就是换回别的频率。 @param {{builder:any,interval:string,setInterval:(value:string)=>void,onChange:(patch:any)=>void}} props */
function CustomRepeat({ builder, interval, setInterval, onChange }) {
  const unit = builder.customUnit;
  const valid = isIntervalValid(interval);
  return html`<div class="auto-custom">
    <div class="auto-row">
      <span class="auto-row-label">${t("automations.customRepeat.frequency")}</span>
      <input
        class=${"auto-interval" + (valid ? "" : " invalid")}
        inputmode="numeric"
        aria-invalid=${!valid}
        aria-label=${t("automations.customRepeat.frequency")}
        value=${interval}
        onInput=${(/** @type {any} */ event) => {
          const value = inputValue(event);
          // 只收非负整数文本，空值留着方便继续输入
          if (value === "" || /^\d+$/.test(value)) setInterval(value);
          else event.currentTarget.value = interval;
        }}
      />
      <select
        aria-label=${t("automations.customRepeat.frequency")}
        value=${unit}
        onChange=${(/** @type {any} */ event) => {
          const next = inputValue(event);
          onChange(next === "yearly" ? { customUnit: next, customMonthDays: [new Date().getDate()] } : { customUnit: next });
        }}
      >
        ${UNITS.map(([value, label]) => html`<option value=${value}>${t(`automations.customRepeat.unit.${label}`)}</option>`)}
      </select>
    </div>
    ${unit === "weekly"
      ? html`<${WeekdayChips} value=${builder.customWeekdays} onChange=${(/** @type {number[]} */ customWeekdays) => onChange({ customWeekdays })} />`
      : null}
    ${unit === "monthly"
      ? html`<div class="auto-row">
            <span class="auto-row-label">${t("automations.customRepeat.rule")}</span>
            <div class="seg small">
              ${["date", "weekday"].map(
                (mode) => html`<button
                  class=${builder.customMonthlyMode === mode ? "active" : ""}
                  onClick=${() => onChange({ customMonthlyMode: mode })}
                >
                  ${t(mode === "date" ? "automations.customRepeat.byDate" : "automations.customRepeat.byWeekday")}
                </button>`,
              )}
            </div>
          </div>
          ${builder.customMonthlyMode === "date"
            ? html`<${MonthDays}
                multiple
                value=${builder.customMonthDays}
                onChange=${(/** @type {number[]} */ customMonthDays) => onChange({ customMonthDays })}
              />`
            : html`<${WeekdayChips}
                single
                value=${builder.customWeekdays.slice(0, 1)}
                onChange=${(/** @type {number[]} */ customWeekdays) => onChange({ customWeekdays })}
              />`}`
      : null}
    ${unit === "yearly"
      ? html`<div class="auto-row">
            <span class="auto-row-label">${t("automations.form.schedule.yearDateLabel")}</span>
            <select
              aria-label=${t("automations.form.schedule.yearDateLabel")}
              value=${builder.customMonth}
              onChange=${(/** @type {any} */ event) => onChange({ customMonth: Number(inputValue(event)) })}
            >
              ${Array.from({ length: 12 }, (_, index) => html`<option value=${index + 1}>${index + 1}</option>`)}
            </select>
          </div>
          <${MonthDays}
            value=${builder.customMonthDays.slice(0, 1)}
            onChange=${(/** @type {number[]} */ customMonthDays) => onChange({ customMonthDays })}
          />`
      : null}
    ${unit === "minute"
      ? null
      : unit === "hourly"
        ? html`<div class="auto-row">
            <span class="auto-row-label">${t("automations.form.schedule.at")}</span>
            <${MinuteSelect} value=${builder.minute} onChange=${(/** @type {number} */ minute) => onChange({ minute })} />
            <span>${t("automations.customRepeat.minutes")}</span>
          </div>`
        : html`<div class="auto-row">
            <span class="auto-row-label">${t("automations.form.schedule.at")}</span>
            <${TimeInput} builder=${builder} onChange=${onChange} />
          </div>`}
  </div>`;
}

/** @param {{endAt:number|undefined,onChange:(endAt:number|undefined)=>void}} props */
function Ends({ endAt, onChange }) {
  const ends = endAt !== undefined;
  return html`<div class="auto-row">
    <span class="auto-row-label">${t("automations.customRepeat.ends")}</span>
    <div class="seg small">
      <button class=${ends ? "" : "active"} onClick=${() => onChange(undefined)}>${t("automations.customRepeat.neverEnds")}</button>
      <button class=${ends ? "active" : ""} onClick=${() => onChange(localDateEndTimestamp(toDateInputValue(endAt)))}>
        ${t("automations.customRepeat.endsOption")}
      </button>
    </div>
    ${ends
      ? html`<input
          type="date"
          aria-label=${t("automations.customRepeat.ends")}
          value=${toDateInputValue(endAt)}
          onChange=${(/** @type {any} */ event) => {
            const value = localDateEndTimestamp(inputValue(event));
            if (value) onChange(value);
          }}
        />`
      : null}
  </div>`;
}

/** @param {string} interval */
function isIntervalValid(interval) {
  return /^\d+$/.test(interval) && Number(interval) >= 1 && Number(interval) <= INTERVAL_MAX;
}

function defaultBuilder() {
  return {
    frequency: "daily",
    hour: 9,
    minute: 0,
    weekdays: [1],
    dayOfMonth: 1,
    rawExpr: "0 9 * * *",
    customInterval: 1,
    customUnit: "daily",
    customWeekdays: [1],
    customMonthDays: [1],
    customMonth: new Date().getMonth() + 1,
    customMonthlyMode: "date",
  };
}

/** @param {any} builder @param {string} interval @param {number} anchorAt */
function scheduleRuleOf(builder, interval, anchorAt) {
  if (builder.frequency !== "custom") return undefined;
  const yearly = builder.customUnit === "yearly";
  return {
    unit: builder.customUnit,
    interval: Number(interval),
    hour: builder.hour,
    minute: builder.minute,
    anchorAt,
    weekdays: builder.customWeekdays,
    monthDays: builder.customMonthDays,
    // months 只对 yearly 有意义
    ...(yearly ? { months: [builder.customMonth] } : {}),
    monthlyMode: builder.customMonthlyMode,
  };
}

/** 新建时把默认模型固化下来，不存「跟随默认」：之后改默认不该影响已有任务。 */
function initialSelection(/** @type {any} */ editing) {
  const saved = editing?.modelSelection;
  if (saved) return { provider: saved.providerId, model: saved.modelId, effort: saved.options?.reasoningLevel || "" };
  const info = serverInfo.value;
  return { provider: info?.provider || "", model: info?.model || "", effort: "" };
}

/** @param {{editing:any,saving:boolean,onSave:(body:any,options:{stay?:boolean})=>Promise<boolean>,onBack:()=>void,onRunNow:(a:any)=>Promise<void>,onMenu:(event:MouseEvent,a:any)=>void,onClose:()=>void}} props */
function Editor({ editing, saving, onSave, onBack, onRunNow, onMenu, onClose }) {
  const [tab, setTab] = useState("settings");
  // 没动过的标题跟着语言走
  const [titleInput, setTitleInput] = useState(editing ? editing.title : null);
  const title = titleInput ?? t("automations.edit.titlePlaceholder");
  const [prompt, setPrompt] = useState(editing?.prompt ?? "");
  const [builder, setBuilder] = useState(() =>
    editing ? builderFromAutomation(editing.scheduleRule, editing.cronExpr) : defaultBuilder(),
  );
  const [interval, setIntervalText] = useState(String(builder.customInterval));
  const [scheduleRemoved, setScheduleRemoved] = useState(!editing);
  const [endAt, setEndAt] = useState(editing?.endAt);
  const [mode, setMode] = useState(editing?.mode || "build");
  const [selection, setSelection] = useState(() => initialSelection(editing));
  const options = projects.value;
  const [workspace, setWorkspace] = useState(() =>
    options.some((project) => project.path === activeWorkspace.value) ? activeWorkspace.value : options[0]?.path || "",
  );
  const [errors, setErrors] = useState(/** @type {Set<string>} */ (new Set()));
  const [running, setRunning] = useState(false);

  useEffect(() => {
    loadModels();
  }, []);

  const anchorAt = editing?.scheduleRule?.anchorAt ?? 0;
  const rule = scheduleRemoved ? undefined : scheduleRuleOf(builder, interval, anchorAt);
  const cronExpr = scheduleRemoved ? "" : buildCronExpr({ ...builder, customInterval: Number(interval) || 1 });
  const preview = cronExpr ? describeCronBuilder({ ...builder, customInterval: Number(interval) }, t) : "";
  const signature = JSON.stringify([title, prompt, cronExpr, rule, endAt, mode, selection, editing ? "" : workspace]);
  const baseline = useRef(signature);

  /** @param {string} field */
  const touched = (field) => {
    if (!errors.has(field)) return;
    const next = new Set(errors);
    next.delete(field);
    setErrors(next);
  };
  const patchBuilder = (/** @type {any} */ patch) => {
    setBuilder({ ...builder, ...patch });
    touched("schedule");
  };
  const setFrequency = (/** @type {string} */ frequency) => {
    if (!frequency) return;
    setScheduleRemoved(false);
    patchBuilder({ frequency, ...(frequency === "weekdays" ? { weekdays: [1, 2, 3, 4, 5] } : {}) });
  };

  const models = modelList.value;
  const listed = models.some((m) => m.provider === selection.provider && m.model === selection.model);
  const levels = models.find((m) => m.provider === selection.provider && m.model === selection.model)?.reasoning_levels || [];
  const canSubmit = !!selection.model && (!!editing || !!workspace);

  const submit = async (/** @type {{stay?:boolean}} */ options = {}) => {
    const missing = new Set();
    if (!title.trim()) missing.add("title");
    if (!cronExpr || (builder.frequency === "custom" && !isIntervalValid(interval))) missing.add("schedule");
    if (!prompt.trim()) missing.add("prompt");
    setErrors(missing);
    if (missing.size || !canSubmit || saving) return false;
    const body = {
      title: title.trim(),
      cronExpr,
      prompt: prompt.trim(),
      // 编辑有限次任务时不能改成循环
      recurring: editing?.recurring ?? true,
      mode,
      modelSelection: {
        providerId: selection.provider,
        modelId: selection.model,
        ...(selection.effort ? { options: { reasoningLevel: selection.effort } } : {}),
      },
      ...(editing
        ? { endAt: endAt ?? null, scheduleRule: rule ?? null }
        : { workspacePath: workspace, ...(endAt ? { endAt } : {}), ...(rule ? { scheduleRule: rule } : {}) }),
    };
    const saved = await onSave(body, options);
    if (saved) baseline.current = signature;
    return saved;
  };

  const back = async () => {
    if (signature !== baseline.current) {
      const discard = await confirmDialog(t("automations.unsaved.title"), t("automations.unsaved.description"), {
        ok: t("automations.unsaved.discard"),
        danger: true,
      });
      if (!discard) return;
    }
    onBack();
  };

  const saveAndRun = async () => {
    setRunning(true);
    try {
      if (await submit({ stay: true })) await onRunNow(editing);
    } finally {
      setRunning(false);
    }
  };

  const status = editing ? resolveStatusKind(editing) : null;
  return html`<div class="auto-head">
      <button class="icon-btn" aria-label=${t("settings.back")} onClick=${back}><${Icon} name="arrow-left" /></button>
      <span class="auto-head-text">
        <span class="auto-head-title">${editing ? editing.title : t("automations.edit.newTask")}</span>
        <span class="st-sub">${t(editing ? "automations.edit.editSubtitle" : "automations.edit.createSubtitle")}</span>
      </span>
    </div>
    <div class="auto-toolbar">
      ${editing
        ? html`<div class="seg small">
            ${["settings", "history"].map(
              (key) => html`<button class=${tab === key ? "active" : ""} onClick=${() => setTab(key)}>
                ${t(`automations.edit.tab.${key}`)}
              </button>`,
            )}
          </div>`
        : null}
      <span class="auto-spacer"></span>
      ${tab === "settings"
        ? html`<button class="confirm-btn" disabled=${saving || !canSubmit} onClick=${() => submit()}>
            ${t(saving ? "automations.form.saving" : editing ? "automations.form.save" : "automations.edit.createButton")}
          </button>`
        : null}
      ${editing && tab === "settings"
        ? html`<button class="auto-secondary" disabled=${saving || running || !canSubmit} onClick=${saveAndRun}>
            <${Icon} name="play" />${t("automations.runNow")}
          </button>`
        : null}
      ${editing
        ? html`<button
            class="icon-btn"
            aria-label=${t("automations.moreActions")}
            onClick=${(/** @type {MouseEvent} */ event) => onMenu(event, editing)}
          >
            <${Icon} name="ellipsis" />
          </button>`
        : null}
    </div>
    ${tab === "history"
      ? html`<${History} automation=${editing} onClose=${onClose} />`
      : html`<div class="auto-form">
          ${status
            ? html`<${Field} label=${t("automations.form.status.label")}>
                <span class=${`auto-status ${status}`}><span class="auto-dot"></span>${t(`automations.lifecycle.${status}`)}</span>
              <//>`
            : null}
          <${Field} label=${t("automations.form.title.label")} invalid=${errors.has("title")}>
            <input
              maxlength="200"
              aria-label=${t("automations.form.title.label")}
              aria-invalid=${errors.has("title")}
              placeholder=${t("automations.edit.titlePlaceholder")}
              value=${title}
              onInput=${(/** @type {any} */ event) => {
                setTitleInput(inputValue(event));
                touched("title");
              }}
            />
          <//>
          <${Field} label=${t("automations.form.schedule.label")} invalid=${errors.has("schedule")}>
            <div class="auto-row">
              <select
                aria-label=${t("automations.form.schedule.label")}
                aria-invalid=${errors.has("schedule")}
                value=${scheduleRemoved ? "" : builder.frequency}
                onChange=${(/** @type {any} */ event) => setFrequency(inputValue(event))}
              >
                ${scheduleRemoved ? html`<option value="">${t("scheduledPreview.addSchedule")}</option>` : null}
                ${FREQUENCIES.map((value) => html`<option value=${value}>${t(`automations.frequency.${value}`)}</option>`)}
              </select>
              ${scheduleRemoved
                ? null
                : builder.frequency === "monthly"
                  ? html`<select
                      aria-label=${t("automations.form.schedule.label")}
                      value=${builder.dayOfMonth}
                      onChange=${(/** @type {any} */ event) => patchBuilder({ dayOfMonth: Number(inputValue(event)) })}
                    >
                      ${Array.from(
                        { length: 31 },
                        (_, index) => html`<option value=${index + 1}>${t("automations.form.dayOfMonth", { day: index + 1 })}</option>`,
                      )}
                    </select>`
                  : null}
              ${!scheduleRemoved && builder.frequency === "hourly"
                ? html`<span>${t("automations.form.schedule.minutePrefix")}</span>
                    <${MinuteSelect} value=${builder.minute} onChange=${(/** @type {number} */ minute) => patchBuilder({ minute })} />
                    <span>${t("automations.form.schedule.minuteSuffix")}</span>`
                : null}
              ${!scheduleRemoved && !["custom", "hourly"].includes(builder.frequency)
                ? html`<span>${t("automations.form.schedule.at")}</span><${TimeInput} builder=${builder} onChange=${patchBuilder} />`
                : null}
            </div>
            ${!scheduleRemoved && builder.frequency === "weekly"
              ? html`<${WeekdayChips} value=${builder.weekdays} onChange=${(/** @type {number[]} */ weekdays) => patchBuilder({ weekdays })} />`
              : null}
            ${!scheduleRemoved && builder.frequency === "custom"
              ? html`<${CustomRepeat}
                  builder=${builder}
                  interval=${interval}
                  setInterval=${(/** @type {string} */ value) => {
                    setIntervalText(value);
                    touched("schedule");
                  }}
                  onChange=${patchBuilder}
                />`
              : null}
            ${scheduleRemoved ? null : html`<${Ends} endAt=${endAt} onChange=${setEndAt} />`}
            ${preview ? html`<span class="st-sub">${t("automations.form.schedule.preview", { summary: preview })}</span>` : null}
          <//>
          <${Field} label=${t("automations.workspace.label")}>
            ${editing
              ? html`<span class="auto-readonly" title=${editing.workspacePath}>${projectLabel(editing.workspacePath)}</span>`
              : options.length
                ? html`<select
                    aria-label=${t("automations.workspace.label")}
                    value=${workspace}
                    onChange=${(/** @type {any} */ event) => setWorkspace(inputValue(event))}
                  >
                    ${options.map((project) => html`<option value=${project.path}>${project.label}</option>`)}
                  </select>`
                : html`<span class="st-hint warning">${t("automations.form.workspaceUnavailable")}</span>`}
          <//>
          <${Field} label=${t("automations.form.prompt.label")} invalid=${errors.has("prompt")}>
            <div class="st-cap-textarea">
              <textarea
                rows="7"
                aria-label=${t("automations.form.prompt.label")}
                aria-invalid=${errors.has("prompt")}
                placeholder=${t("automations.edit.promptPlaceholder")}
                value=${prompt}
                onInput=${(/** @type {any} */ event) => {
                  setPrompt(inputValue(event));
                  touched("prompt");
                }}
              ></textarea>
            </div>
          <//>
          <div class="auto-row auto-agent">
            <select
              aria-label=${t("mode.switch")}
              value=${mode}
              onChange=${async (/** @type {any} */ event) => {
                const next = inputValue(event);
                const target = event.currentTarget;
                if (next === "yolo") {
                  const ok = await confirmDialog(t("mode.yoloTitle"), t("mode.yoloText"), { ok: t("mode.yoloOk"), danger: true });
                  if (!ok) {
                    target.value = mode;
                    return;
                  }
                }
                setMode(next);
              }}
            >
              ${MODES.map((value) => html`<option value=${value}>${t(`mode.${value}`)}</option>`)}
            </select>
            <select
              aria-label=${t("automations.form.model.label")}
              value=${`${selection.provider}/${selection.model}`}
              onChange=${(/** @type {any} */ event) => {
                const target = models[Number(event.currentTarget.selectedOptions[0]?.dataset.index)];
                if (target) setSelection({ provider: target.provider, model: target.model, effort: "" });
              }}
            >
              ${listed || !selection.model
                ? null
                : html`<option value=${`${selection.provider}/${selection.model}`}>${selection.provider}/${selection.model}</option>`}
              ${models.map(
                (m, index) => html`<option data-index=${index} value=${`${m.provider}/${m.model}`}>${m.provider}/${m.model}</option>`,
              )}
            </select>
            ${levels.length
              ? html`<select
                  aria-label=${t("effort.title")}
                  value=${selection.effort}
                  onChange=${(/** @type {any} */ event) => setSelection({ ...selection, effort: inputValue(event) })}
                >
                  <option value="">${t("effort.default")}</option>
                  ${levels.map((/** @type {string} */ level) => html`<option value=${level}>${effortLabel(level)}</option>`)}
                </select>`
              : null}
          </div>
          ${selection.model ? null : html`<span class="st-hint warning">${t("model.empty")}</span>`}
        </div>`}`;
}

/** @param {{automation:any,onClose:()=>void}} props */
function History({ automation, onClose }) {
  const id = automation.automationId;
  const root = useRef(/** @type {HTMLDivElement|null} */ (null));
  const [runs, setRuns] = useState(/** @type {any[]|null} */ (null));
  const [error, setError] = useState("");
  const [page, setPage] = useState(1);
  const load = useCallback(() => {
    getJson(`${item(id)}/runs`).then(
      (data) => {
        setRuns(data.runs);
        setError("");
      },
      (failure) => setError(failure.message),
    );
  }, [id]);
  useEffect(load, [load]);
  useRefresh(root, load);

  const pages = Math.max(1, Math.ceil((runs?.length || 0) / RUNS_PAGE_SIZE));
  const current = Math.min(page, pages);
  const shown = (runs || []).slice((current - 1) * RUNS_PAGE_SIZE, current * RUNS_PAGE_SIZE);
  const open = async (/** @type {string} */ sessionId) => {
    onClose();
    await openSession(sessionId);
  };
  const remove = async (/** @type {string} */ runId) => {
    try {
      await deleteJson(`${item(id)}/runs/${encodeURIComponent(runId)}`);
      load();
    } catch (failure) {
      toast(/** @type {Error} */ (failure).message, "error");
    }
  };
  const menu = (/** @type {MouseEvent} */ event, /** @type {any} */ run) =>
    openMenu(event, [
      ...(run.sessionId
        ? [{ label: t("automations.runs.openSession"), icon: "messages-square", run: () => open(run.sessionId) }]
        : []),
      { label: t("automations.runs.delete"), icon: "trash", danger: true, run: () => remove(run.runId) },
    ]);

  return html`<div ref=${root} class="auto-history">
    ${error ? html`<p class="st-hint error">${error}</p>` : null}
    ${runs === null && !error ? html`<p class="st-hint">${t("common.loading")}</p>` : null}
    ${runs?.length === 0 ? html`<div class="auto-empty">${t("automations.runs.empty")}</div>` : null}
    ${runs?.length
      ? html`<table class="auto-runs">
          <thead>
            <tr>
              <th>${t("automations.runs.col.triggered")}</th>
              <th>${t("automations.runs.col.trigger")}</th>
              <th>${t("automations.runs.col.status")}</th>
              <th>${t("automations.runs.col.duration")}</th>
              <th></th>
            </tr>
          </thead>
          <tbody>
            ${shown.map((run) => {
              const status = resolveRunStatus(run);
              const detail = status === "failed" ? run.error?.trim() || t("automations.runs.errorUnavailable") : undefined;
              return html`<tr key=${run.runId}>
                <td>${formatDateTime(run.scheduledAt ?? run.createdAt)}</td>
                <td>${t(`automations.trigger.${run.trigger}`)}</td>
                <td title=${detail}>
                  <span class=${`auto-status ${status}`}><span class="auto-dot"></span>${t(`automations.runs.status.${status}`)}</span>
                </td>
                <td>${formatDuration(run.createdAt, run.updatedAt)}</td>
                <td class="auto-runs-actions">
                  <button
                    class="icon-btn"
                    aria-label=${t("automations.moreActions")}
                    onClick=${(/** @type {MouseEvent} */ event) => menu(event, run)}
                  >
                    <${Icon} name="ellipsis" />
                  </button>
                </td>
              </tr>`;
            })}
          </tbody>
        </table>`
      : null}
    ${pages > 1
      ? html`<nav class="auto-pages">
          <button disabled=${current <= 1} onClick=${() => setPage(current - 1)}>${t("automations.runs.prevPage")}</button>
          <span class="auto-page-items">
            ${buildRunsPageItems(current, pages).map((entry) =>
              entry === "ellipsis"
                ? html`<span>…</span>`
                : html`<button
                    class=${entry === current ? "active" : ""}
                    aria-current=${entry === current ? "page" : undefined}
                    onClick=${() => setPage(entry)}
                  >
                    ${entry}
                  </button>`,
            )}
          </span>
          <button disabled=${current >= pages} onClick=${() => setPage(current + 1)}>${t("automations.runs.nextPage")}</button>
        </nav>`
      : null}
  </div>`;
}

/** @param {{onClose:()=>void}} props */
export function AutomationsSettings({ onClose }) {
  const root = useRef(/** @type {HTMLDivElement|null} */ (null));
  const [items, setItems] = useState(/** @type {any[]|null} */ (null));
  const [view, setView] = useState(/** @type {{mode:"list"}|{mode:"create"}|{mode:"edit",id:string}} */ ({ mode: "list" }));
  const [now, setNow] = useState(() => Date.now());
  const [refreshing, setRefreshing] = useState(false);
  const [saving, setSaving] = useState(false);

  const load = useCallback(async () => {
    try {
      const data = await getJson(API);
      setItems(data.automations);
      setNow(Date.now());
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    }
  }, []);
  useEffect(() => {
    load();
  }, [load]);
  useRefresh(root, load);

  const refresh = async () => {
    setRefreshing(true);
    await load();
    setRefreshing(false);
  };

  // 原始错误不展示，界面只说当前动作失败了
  const attempt = async (/** @type {string} */ action, /** @type {()=>Promise<any>} */ run) => {
    try {
      await run();
      await load();
      return true;
    } catch {
      toast(t(`automations.error.${action}`), "error");
      return false;
    }
  };

  const toggle = (/** @type {any} */ automation) =>
    attempt("toggle", () => sendJson(`${item(automation.automationId)}/enabled`, { enabled: !automation.enabled }));
  const restart = (/** @type {any} */ automation) =>
    attempt("restart", () => sendJson(`${item(automation.automationId)}/restart`, {}));
  const remove = async (/** @type {any} */ automation) => {
    const ok = await confirmDialog(t("automations.delete.title"), t("automations.delete.description", { title: automation.title }), {
      ok: t("automations.delete"),
      danger: true,
    });
    if (!ok) return;
    if (await attempt("delete", () => deleteJson(item(automation.automationId)))) setView({ mode: "list" });
  };
  const runNow = async (/** @type {any} */ automation) => {
    try {
      await sendJson(`${item(automation.automationId)}/run`, {});
      toast(t("automations.runNowQueued"));
      await load();
    } catch (error) {
      const busy = /** @type {Error} */ (error).message.includes(ALREADY_RUNNING_ERROR);
      toast(t(busy ? "automations.runNowAlreadyRunning" : "automations.runNowFailed"), busy ? "info" : "error");
    }
  };

  const save = async (/** @type {any} */ body, /** @type {{stay?:boolean}} */ options) => {
    if (saving) return false;
    setSaving(true);
    try {
      const editing = view.mode === "edit" ? view.id : null;
      await (editing ? sendJson(item(editing), body, "PATCH") : sendJson(API, body));
      await load();
      if (!options.stay) setView({ mode: "list" });
      return true;
    } catch (error) {
      const limited = /** @type {Error} */ (error).message.includes(LIMIT_ERROR);
      toast(
        limited
          ? t("automations.error.createLimit", { limit: CREATE_LIMIT })
          : t(view.mode === "edit" ? "automations.error.update" : "automations.error.create"),
        "error",
      );
      return false;
    } finally {
      setSaving(false);
    }
  };

  /** 终态的暂停和继续没有意义。 @param {any} automation */
  const toggleItems = (automation) =>
    automation.lifecycleStatus === "completed" || automation.lifecycleStatus === "failed"
      ? []
      : [
          {
            label: t(automation.enabled ? "automations.pause" : "automations.resume"),
            icon: automation.enabled ? "pause" : "play",
            run: () => toggle(automation),
          },
        ];
  const deleteItem = (/** @type {any} */ automation) => ({
    label: t("automations.delete"),
    icon: "trash",
    danger: true,
    run: () => remove(automation),
  });
  const cardMenu = (/** @type {MouseEvent} */ event, /** @type {any} */ automation) =>
    openMenu(event, [
      { label: t("automations.runNow"), icon: "play", run: () => runNow(automation) },
      ...(automation.lifecycleStatus === "failed"
        ? [{ label: t("automations.restart"), icon: "rotate-ccw", run: () => restart(automation) }]
        : []),
      ...toggleItems(automation),
      { label: t("automations.form.editTitle"), icon: "pencil", run: () => setView({ mode: "edit", id: automation.automationId }) },
      null,
      deleteItem(automation),
    ]);
  const editorMenu = (/** @type {MouseEvent} */ event, /** @type {any} */ automation) =>
    openMenu(event, [...toggleItems(automation), deleteItem(automation)]);

  const editing = view.mode === "edit" ? items?.find((automation) => automation.automationId === view.id) : null;
  // 别处删掉了：编辑页失去目标，回列表
  useEffect(() => {
    if (view.mode === "edit" && items && !editing) {
      toast(t("automations.error.targetNotFound"));
      setView({ mode: "list" });
    }
  }, [view, items, editing]);

  const toList = () => setView({ mode: "list" });
  return html`<div ref=${root} class="auto-page">
    ${items === null ? html`<p class="st-hint">${t("common.loading")}</p>` : null}
    ${items && view.mode === "list"
      ? html`<${List}
          items=${items}
          now=${now}
          refreshing=${refreshing}
          onRefresh=${refresh}
          onCreate=${() => setView({ mode: "create" })}
          onOpen=${(/** @type {any} */ automation) => setView({ mode: "edit", id: automation.automationId })}
          onMenu=${cardMenu}
        />`
      : null}
    ${items && view.mode !== "list" && (view.mode === "create" || editing)
      ? html`<${Editor}
          key=${view.mode === "edit" ? view.id : "create"}
          editing=${editing}
          saving=${saving}
          onSave=${save}
          onBack=${toList}
          onRunNow=${runNow}
          onMenu=${editorMenu}
          onClose=${onClose}
        />`
      : null}
  </div>`;
}
