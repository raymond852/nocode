// @ts-check
// 右侧标签页宿主：每个工作区一组标签，支持全屏视图。
import { useEffect, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { prefs, setPrefs } from "../core/store.js";
import { Boundary, Floating, Splitter, isComposing, relativeTime } from "../core/ui.js";
import { acquireView, activeView, releaseView } from "../chat/model.js";
import { newSideChat } from "../chat/selection.js";
import { Timeline } from "../chat/timeline.js";
import { Composer } from "../composer/composer.js";
import {
  closeTab,
  openFileChanges,
  openFileTree,
  openLauncher,
  openPlan,
  openStatus,
  openSubagents,
  paneFullView,
  paneShowsChat,
  paneState,
  recentlyClosed,
  reopenTab,
  selectTab,
  toggleSidePane,
} from "./links.js";
import { FilesPane } from "./files.js";
import { GitPane } from "./git.js";
import { PreviewPane } from "./preview.js";
import { PlanPane, StatusPane, SubagentPane, SubagentsPane } from "./status.js";

const MIN_WIDTH = 320;

const TAB_ICONS = /** @type {Record<string,string>} */ ({
  changes: "git-commit",
  files: "folder",
  preview: "file",
  subagents: "bot",
  subagent: "bot",
  sidechat: "message-square-text",
  plan: "map",
  status: "circle-dot",
  launcher: "plus",
});

/** @param {import("./links.js").PaneTab} tab */
function tabTitle(tab) {
  if (tab.kind === "preview" || tab.kind === "subagent" || (tab.kind === "plan" && tab.title)) return tab.title;
  // 同一个任务下的辅助对话按编号区分（原版「辅助对话 2」）
  if (tab.kind === "sidechat") return `${t("pane.sidechat")} ${tab.ordinal ?? 1}`;
  return t(`pane.${tab.kind}`);
}

/** 标题之外还能搜到的文字（原版 getSidePaneTabSearchHint）。 @param {import("./links.js").PaneTab} tab */
function tabHint(tab) {
  switch (tab.kind) {
    case "preview":
      return tab.path || "";
    case "subagent":
      return `${tab.title} ${tab.callId || ""}`;
    case "subagents":
      return "subagent directory";
    case "sidechat":
      return "side chat selection";
    case "plan":
      return "plan ExitPlanMode";
    case "changes":
      return "git diff";
    case "launcher":
      return "new tab launcher";
    default:
      return "";
  }
}

/** @param {string} value */
function normalizeSearch(value) {
  return value.trim().toLocaleLowerCase();
}

/** @typedef {{title:string,hint:string,type:string,all:string}} SearchFields */

/** @param {import("./links.js").PaneTab} tab @returns {SearchFields} */
function searchFields(tab) {
  const title = tabTitle(tab);
  const hint = tabHint(tab);
  const type = t(`pane.${tab.kind}`);
  return { title: normalizeSearch(title), hint: normalizeSearch(hint), type: normalizeSearch(type), all: normalizeSearch(`${title} ${hint} ${type}`) };
}

/**
 * 照原版 sidePaneTabSearch：每个词都要出现在标题、提示或种类里；
 * 标题前缀 120、标题里的词首 90、标题包含 70、提示 40、种类 20。
 * @param {SearchFields} fields @param {string[]} parts
 */
function searchScore(fields, parts) {
  if (!parts.every((part) => fields.all.includes(part))) return 0;
  return parts.reduce((score, part) => {
    if (fields.title.startsWith(part)) return score + 120;
    if (fields.title.split(/[\s/_.:-]+/).some((word) => word.startsWith(part))) return score + 90;
    if (fields.title.includes(part)) return score + 70;
    if (fields.hint.includes(part)) return score + 40;
    if (fields.type.includes(part)) return score + 20;
    return score + 1;
  }, 0);
}

/** 按分数排，同分保持原顺序。 @template {{fields:SearchFields}} T @param {T[]} items @param {string[]} parts @returns {T[]} */
function rankSearch(items, parts) {
  if (!parts.length) return items;
  return items
    .map((item, index) => ({ item, index, score: searchScore(item.fields, parts) }))
    .filter((entry) => entry.score > 0)
    .sort((a, b) => b.score - a.score || a.index - b.index)
    .map((entry) => entry.item);
}

/** @typedef {{tab:import("./links.js").PaneTab,fields:SearchFields,closedAt?:number}} OverviewItem */

/** 标签总览里的列表（原版 SidePaneTabOverview）。 @param {{onDone:()=>void}} props */
function TabOverviewPanel({ onDone }) {
  const [q, setQ] = useState("");
  const [selected, setSelected] = useState(0);
  const [, setNow] = useState(0);
  const input = useRef(/** @type {HTMLInputElement|null} */ (null));
  const list = useRef(/** @type {HTMLDivElement|null} */ (null));
  useEffect(() => {
    input.current?.focus();
    // 开着时每分钟刷新一次相对时间
    const timer = setInterval(() => setNow(Date.now()), 60_000);
    return () => clearInterval(timer);
  }, []);
  const { tabs, active } = paneState.value;
  const activeId = paneFullView.value && paneShowsChat.value ? null : active;
  const parts = normalizeSearch(q).split(/\s+/).filter(Boolean);
  /** @type {OverviewItem[]} */
  const openItems = rankSearch(tabs.map((tab) => ({ tab, fields: searchFields(tab) })), parts);
  /** @type {OverviewItem[]} */
  const closedItems = rankSearch(recentlyClosed.value.map((entry) => ({ tab: entry.tab, closedAt: entry.closedAt, fields: searchFields(entry.tab) })), parts);
  const items = [...openItems, ...closedItems];
  const current = Math.max(0, Math.min(selected, items.length - 1));
  useEffect(() => {
    list.current?.querySelector(".selected")?.scrollIntoView({ block: "nearest" });
  }, [current]);
  const choose = (/** @type {OverviewItem} */ item) => {
    if (item.closedAt === undefined) selectTab(item.tab.id);
    else reopenTab(item.tab.id);
    onDone();
  };
  const row = (/** @type {OverviewItem} */ item, /** @type {number} */ index) => {
    const { tab, closedAt } = item;
    const title = tabTitle(tab);
    const closed = closedAt !== undefined;
    return html`<div
      key=${(closed ? "c:" : "o:") + tab.id}
      role="option"
      aria-selected=${index === current}
      class=${"tab-overview-item" + (!closed && tab.id === activeId ? " active" : "") + (index === current ? " selected" : "")}
      title=${tab.path || ""}
      onClick=${() => choose(item)}
      onMouseMove=${() => index !== current && setSelected(index)}
    >
      <${Icon} name=${TAB_ICONS[tab.kind] || "file"} />
      <span class="tab-overview-title">${title}</span>
      <span class="tab-overview-time">${relativeTime(closed ? closedAt : tab.openedAt || Date.now())}</span>
      ${closed
        ? null
        : html`<button
            class="tab-overview-close"
            aria-label=${t("pane.closeTab", { title })}
            onMouseDown=${(/** @type {MouseEvent} */ e) => e.preventDefault()}
            onClick=${(/** @type {MouseEvent} */ e) => {
              e.stopPropagation();
              closeTab(tab.id);
            }}
          >
            <${Icon} name="x" />
          </button>`}
    </div>`;
  };
  return html`<input
      ref=${input}
      type="text"
      role="combobox"
      aria-expanded="true"
      aria-label=${t("pane.overview")}
      placeholder=${t("pane.searchTabs")}
      value=${q}
      onInput=${(/** @type {any} */ e) => {
        setQ(e.currentTarget.value);
        setSelected(0);
      }}
      onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
        if (isComposing(e)) return;
        if (e.key === "ArrowDown") {
          e.preventDefault();
          setSelected(Math.min(current + 1, items.length - 1));
        } else if (e.key === "ArrowUp") {
          e.preventDefault();
          setSelected(Math.max(current - 1, 0));
        } else if (e.key === "Enter" && items[current]) {
          e.preventDefault();
          choose(items[current]);
        }
      }}
    />
    <div class="tab-overview-list" ref=${list} role="listbox">
      ${items.length
        ? null
        : html`<div class="tab-overview-group">
            <div class="tab-overview-heading">${t("pane.openTabs")}</div>
            <div class="tab-overview-empty">${t("pane.noTabsFound")}</div>
          </div>`}
      ${openItems.length
        ? html`<div class="tab-overview-group" role="group" aria-label=${t("pane.openTabs")}>
            <div class="tab-overview-heading">${t("pane.openTabs")}</div>
            ${openItems.map((item, index) => row(item, index))}
          </div>`
        : null}
      ${closedItems.length
        ? html`<div class="tab-overview-group" role="group" aria-label=${t("pane.recentlyClosed")}>
            <div class="tab-overview-heading">${t("pane.recentlyClosed")}</div>
            ${closedItems.map((item, index) => row(item, openItems.length + index))}
          </div>`
        : null}
    </div>`;
}

/** 标签条最左边的总览按钮：搜索已打开和最近关闭的标签。 */
function TabOverview() {
  const button = useRef(/** @type {HTMLButtonElement|null} */ (null));
  const [open, setOpen] = useState(false);
  const close = () => setOpen(false);
  return html`<button
      ref=${button}
      class="icon-btn"
      aria-label=${t("pane.overview")}
      title=${t("pane.overview")}
      aria-haspopup="listbox"
      aria-expanded=${open}
      onClick=${() => setOpen(!open)}
    >
      <${Icon} name="chevrons-down" />
    </button>
    ${open
      ? html`<${Floating} anchor=${button.current} side="bottom" align="start" class="tab-overview" onDismiss=${close}>
          <${TabOverviewPanel} onDone=${close} />
        <//>`
      : null}`;
}

function Launcher() {
  const view = activeView.value;
  // 辅助对话从当前任务分出来：草稿、辅助对话、只读视图里没有
  const parent = view && !view.sideChat && !view.readOnly ? view.id : null;
  /** @type {{kind:string,run:()=>void,disabled?:boolean,hint?:string}[]} */
  const entries = [
    { kind: "changes", run: openFileChanges },
    { kind: "files", run: openFileTree },
    { kind: "status", run: openStatus },
    { kind: "subagents", run: openSubagents },
    { kind: "plan", run: () => openPlan() },
    // 固定入口每次都新开一个（原版 selection-side-conversation）
    { kind: "sidechat", run: () => parent && newSideChat(parent), disabled: !parent, hint: t("pane.sidechatHint") },
  ];
  return html`<div class="pane-launcher">
    ${entries.map(
      (entry) => html`<button key=${entry.kind} disabled=${entry.disabled} title=${entry.hint} onClick=${entry.run}>
        <${Icon} name=${TAB_ICONS[entry.kind]} />
        <span>${t(`pane.${entry.kind}`)}</span>
      </button>`,
    )}
  </div>`;
}

/**
 * 辅助对话（原版 selection-side-chat 标签）：自己的时间线和输入框，只显示边界之后的新对话。
 * 同一个会话的标签共用一个视图；会话已经没了（随父任务删掉）就关掉标签。
 * @param {{tab:import("./links.js").PaneTab}} props
 */
function SideChatPane({ tab }) {
  const [view] = useState(() => acquireView(tab.session || ""));
  useEffect(() => () => releaseView(view), []);
  const gone = view.gone.value;
  useEffect(() => {
    if (gone) closeTab(tab.id);
  }, [gone]);
  if (!view.loaded.value) return html`<div class="pane-hint">${t("common.loading")}</div>`;
  return html`<div class="side-chat-pane">
    <${Timeline} view=${view} surface="side" />
    <${Boundary}><${Composer} view=${view} slot="side" /><//>
  </div>`;
}

/** @param {{tab:import("./links.js").PaneTab}} props */
function TabBody({ tab }) {
  switch (tab.kind) {
    case "changes":
      return html`<${GitPane} />`;
    case "files":
      return html`<${FilesPane} />`;
    case "preview":
      return html`<${PreviewPane} key=${tab.path} tab=${tab} />`;
    case "subagents":
      return html`<${SubagentsPane} />`;
    case "subagent":
      return html`<${SubagentPane} key=${tab.id} tab=${tab} />`;
    case "sidechat":
      return html`<${SideChatPane} key=${tab.id} tab=${tab} />`;
    case "plan":
      return html`<${PlanPane} tab=${tab} />`;
    case "status":
      return html`<${StatusPane} />`;
    default:
      return html`<${Launcher} />`;
  }
}

/** 全屏视图盖住对话区；选中「对话」标签时只留标签条，对话区不重新挂载。 */
export function SidePane() {
  const open = prefs.value.sidePaneOpen;
  if (!open) return null;
  const { tabs, active } = paneState.value;
  const full = paneFullView.value;
  const showChat = full && paneShowsChat.value;
  const current = tabs.find((tab) => tab.id === active);
  const pane = html`<aside id="side-pane" class=${(full ? "full" : "") + (showChat ? " chat-tab" : "")} style=${full ? {} : { width: `${prefs.value.sidePaneWidth}px` }}>
    <div class="pane-tabs" role="tablist">
      <${TabOverview} />
      ${full
        ? html`<div class=${"pane-tab" + (showChat ? " active" : "")} role="tab" aria-selected=${showChat}>
            <button onClick=${() => (paneShowsChat.value = true)}><${Icon} name="messages-square" /><span>${t("pane.chat")}</span></button>
          </div>`
        : null}
      ${tabs.map(
        (tab) => html`<div key=${tab.id} class=${"pane-tab" + (tab.id === active && !showChat ? " active" : "")} role="tab" aria-selected=${tab.id === active && !showChat}>
          <button onClick=${() => selectTab(tab.id)} title=${tab.path || ""}>
            <${Icon} name=${TAB_ICONS[tab.kind] || "file"} /><span>${tabTitle(tab)}</span>
          </button>
          <button class="pane-tab-close" aria-label=${t("common.close")} onClick=${() => closeTab(tab.id)}><${Icon} name="x" /></button>
        </div>`,
      )}
      <button class="icon-btn" aria-label=${t("pane.new")} title=${t("pane.new")} onClick=${openLauncher}><${Icon} name="plus" /></button>
      <span class="spacer"></span>
      <button
        class="icon-btn"
        aria-label=${t("pane.fullView")}
        title=${t("pane.fullView")}
        onClick=${() => {
          paneFullView.value = !full;
          paneShowsChat.value = false;
        }}
      >
        <${Icon} name="expand" />
      </button>
      <button class="icon-btn" aria-label=${t("common.close")} onClick=${toggleSidePane}><${Icon} name="x" /></button>
    </div>
    ${showChat
      ? null
      : html`<div class="pane-body">${current ? html`<${TabBody} key=${current.id} tab=${current} />` : html`<${Launcher} />`}</div>`}
  </aside>`;
  if (full) return pane;
  return html`<${Splitter}
      axis="x"
      value=${prefs.value.sidePaneWidth}
      min=${MIN_WIDTH}
      max=${() => Math.round(innerWidth * 0.7)}
      invert=${true}
      label=${t("pane.resize")}
      onChange=${(/** @type {number} */ value) => setPrefs({ sidePaneWidth: value })}
    />
    ${pane}`;
}
