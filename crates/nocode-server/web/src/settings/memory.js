// @ts-check
// 记忆设置（原版 MemorySettingsSection + MemorySettingsViewer）：「工作区记忆」总开关，
// 开着时列出每个工作区记忆目录里的 Markdown 文件，只读，交给编辑器打开。
import { useEffect, useMemo, useRef, useState } from "preact/hooks";
import { getJson, sendJson } from "../core/api.js";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { locale, t } from "../core/i18n.js";
import { projects } from "../core/store.js";
import { toast } from "../core/ui.js";
import { EditorButton } from "../panes/editors.js";
import { Placeholder, RefreshButton, ScopeMenu, SearchInput, Switch, visiblePane } from "./parts.js";

/** @typedef {{name:string,path:string,kind:"index"|"item",size:number,updatedAt:number}} MemoryFile */
/** @typedef {{id:string,label:string,updatedAt:number,files:MemoryFile[]}} MemoryWorkspace */

const MINUTE_MS = 60_000;
const RELATIVE_MINUTES_LIMIT = 30;

/** 与记忆目录名里的 slug 同一规则。 @param {string} value */
function normalizeWorkspaceDisplayName(value) {
  const slug = value
    .toLowerCase()
    .replace(/[^a-z0-9._-]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 48);
  return slug || "project";
}

/** slug → 项目名；两个项目撞 slug 时都不替换。 @param {string[]} names */
function displayNameMap(names) {
  const matches = new Map();
  const ambiguous = new Set();
  for (const candidate of names) {
    const displayName = candidate.trim();
    const slug = normalizeWorkspaceDisplayName(displayName);
    if (!displayName || !slug || ambiguous.has(slug)) continue;
    const existing = matches.get(slug);
    if (existing && existing !== displayName) {
      matches.delete(slug);
      ambiguous.add(slug);
      continue;
    }
    matches.set(slug, displayName);
  }
  return matches;
}

/** 已知项目排前（按侧栏顺序），其余保持目录列表顺序。 @param {MemoryWorkspace[]} workspaces @param {string[]} names */
function displayWorkspaces(workspaces, names) {
  const bySlug = displayNameMap(names);
  /** @type {Map<string, number>} */
  const order = new Map();
  names.forEach((name, index) => {
    const slug = normalizeWorkspaceDisplayName(name);
    if (!order.has(slug)) order.set(slug, index);
  });
  return workspaces
    .map((workspace, index) => {
      const slug = normalizeWorkspaceDisplayName(workspace.label);
      return {
        index,
        order: order.get(slug) ?? Number.POSITIVE_INFINITY,
        workspace: { ...workspace, label: bySlug.get(slug) ?? workspace.label },
      };
    })
    .sort((a, b) => a.order - b.order || a.index - b.index)
    .map((entry) => entry.workspace);
}

/** @param {number} timestamp */
function startOfDay(timestamp) {
  const date = new Date(timestamp);
  return new Date(date.getFullYear(), date.getMonth(), date.getDate()).getTime();
}

/** 原版 formatMemoryUpdatedAt：半小时内相对时间，其后今天 / 昨天 / 本周 / 日期。 @param {number} updatedAt @param {number} now */
function formatUpdatedAt(updatedAt, now) {
  const lang = locale.value;
  const elapsed = now - updatedAt;
  if (!Number.isFinite(updatedAt) || elapsed < MINUTE_MS) return t("memory.updated.justNow");
  const minutes = Math.floor(elapsed / MINUTE_MS);
  if (minutes < RELATIVE_MINUTES_LIMIT) return t("memory.updated.minutesAgo", { count: minutes });
  const today = startOfDay(now);
  const day = startOfDay(updatedAt);
  const time = new Intl.DateTimeFormat(lang, { hour: "2-digit", hourCycle: "h23", minute: "2-digit" }).format(updatedAt);
  if (day === today) return t("memory.updated.today", { time });
  const yesterday = new Date(today);
  yesterday.setDate(yesterday.getDate() - 1);
  if (day === yesterday.getTime()) return t("memory.updated.yesterday", { time });
  const todayDate = new Date(today);
  const weekStart = new Date(today);
  weekStart.setDate(todayDate.getDate() - ((todayDate.getDay() + 6) % 7));
  if (day >= weekStart.getTime()) {
    const weekday =
      lang === "zh-CN"
        ? t("memory.updated.weekdayZh", { weekday: "日一二三四五六"[new Date(updatedAt).getDay()] ?? "" })
        : new Intl.DateTimeFormat(lang, { weekday: "short" }).format(updatedAt);
    return t("memory.updated.weekday", { weekday, time });
  }
  const date = new Date(updatedAt);
  const withYear = date.getFullYear() !== todayDate.getFullYear();
  const dateText =
    lang === "zh-CN"
      ? t(withYear ? "memory.updated.dateYearMonthDay" : "memory.updated.dateMonthDay", {
          year: String(date.getFullYear()),
          month: String(date.getMonth() + 1),
          day: String(date.getDate()),
        })
      : new Intl.DateTimeFormat(lang, { day: "numeric", month: "short", ...(withYear ? { year: "numeric" } : {}) }).format(updatedAt);
  return t("memory.updated.date", { date: dateText, time });
}

export function MemorySettings() {
  void locale.value;
  const visible = visiblePane.value === "memory";
  const [enabled, setEnabled] = useState(/** @type {boolean|null} */ (null));
  const [state, setState] = useState(/** @type {"idle"|"loading"|"ready"|"error"} */ ("idle"));
  const [error, setError] = useState("");
  const [workspaces, setWorkspaces] = useState(/** @type {MemoryWorkspace[]} */ ([]));
  const [selectedId, setSelectedId] = useState(/** @type {string|null} */ (null));
  const request = useRef(0);

  const load = async () => {
    const id = ++request.current;
    setState("loading");
    setError("");
    try {
      const data = await getJson("/api/capabilities/memories");
      if (request.current !== id) return;
      setEnabled(!!data.enabled);
      setWorkspaces(data.workspaces || []);
      setState(data.enabled ? "ready" : "idle");
    } catch (failure) {
      if (request.current !== id) return;
      setWorkspaces([]);
      setSelectedId(null);
      setError(/** @type {Error} */ (failure).message);
      setState("error");
    }
  };
  // 每次打开设置、切到本分区时重读（智能体可能刚写过记忆）
  useEffect(() => {
    if (visible) load();
  }, [visible]);

  const toggle = async (/** @type {boolean} */ next) => {
    try {
      await sendJson("/api/capabilities/memories", { enabled: next }, "PUT");
    } catch (failure) {
      toast(/** @type {Error} */ (failure).message, "error");
      return;
    }
    setEnabled(next);
    if (next) load();
    else {
      request.current += 1;
      setWorkspaces([]);
      setSelectedId(null);
      setState("idle");
    }
  };

  const names = projects.value.map((project) => project.label);
  const shown = useMemo(() => displayWorkspaces(workspaces, names), [workspaces, names.join("\n")]);
  useEffect(() => {
    if (!shown.length) setSelectedId(null);
    else if (!selectedId || !shown.some((workspace) => workspace.id === selectedId)) setSelectedId(shown[0].id);
  }, [shown, selectedId]);
  const selected = shown.find((workspace) => workspace.id === selectedId);

  return html`<section class="st-section">
      <div class="st-row st-row-between">
        <span class="st-label st-label-wide">${t("memory.workspaceMemory")}<span class="st-sub">${t("memory.description")}</span></span>
        <${Switch} checked=${!!enabled} label=${t("memory.workspaceMemory")} disabled=${enabled === null} onChange=${toggle} />
      </div>
    </section>
    ${enabled
      ? html`<${MemoryViewer}
          state=${state}
          error=${error}
          workspaces=${shown}
          selected=${selected}
          onSelect=${setSelectedId}
          onRefresh=${load}
        />`
      : state === "error"
        ? html`<div class="st-alert">${error}</div>`
        : null}`;
}

/**
 * @param {{state:string,error:string,workspaces:MemoryWorkspace[],selected:MemoryWorkspace|undefined,onSelect:(id:string)=>void,onRefresh:()=>void}} props
 */
function MemoryViewer({ state, error, workspaces, selected, onSelect, onRefresh }) {
  const [search, setSearch] = useState("");
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), MINUTE_MS);
    return () => clearInterval(timer);
  }, []);
  if (error) return html`<div class="st-alert">${error}</div>`;
  if (state === "loading" && workspaces.length === 0) return html`<${Placeholder}>${t("memory.loading")}<//>`;
  if (!selected) return html`<${Placeholder}>${t("memory.empty")}<//>`;
  const query = search.trim().toLocaleLowerCase();
  const files = selected.files.filter((file) => file.name.toLocaleLowerCase().includes(query));
  return html`<section class="st-resource">
    <div class="st-toolbar">
      <div class="st-toolbar-start">
        <${ScopeMenu}
          value=${selected.id}
          includeUser=${false}
          options=${workspaces.map((workspace) => ({ key: workspace.id, label: workspace.label }))}
          onChange=${onSelect}
        />
        <span class="st-divider" aria-hidden="true"></span>
        <span class="st-count">${t("memory.count", { count: selected.files.length })}</span>
      </div>
      <${SearchInput} value=${search} placeholder=${t("memory.searchPlaceholder")} onInput=${setSearch} />
    </div>
    ${query && files.length === 0
      ? html`<div class="st-search-empty">${t("memory.searchEmpty")}</div>`
      : html`<div class="st-list-head">
            <h3>${t("memory.files")}</h3>
            <${RefreshButton} label=${t("memory.refresh")} busy=${state === "loading"} onClick=${onRefresh} />
          </div>
          <div class="st-list">
            ${files.map(
              (file) => html`<div class="st-list-row" key=${file.name}>
                <span class="st-list-icon"><${Icon} name="file-text" /></span>
                <span class="st-list-text">
                  <span class="st-list-name">${file.name}</span>
                  <span class="st-list-sub">${formatUpdatedAt(file.updatedAt, now)}</span>
                </span>
                <span class="st-list-actions"><${EditorButton} path=${file.path} /></span>
              </div>`,
            )}
          </div>`}
  </section>`;
}
