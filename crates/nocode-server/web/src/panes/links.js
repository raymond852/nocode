// @ts-check
// 右侧面板的标签状态与跳转入口。放在叶子模块里，聊天区和面板互相调用时不成环。
import { batch, computed, signal } from "@preact/signals";
import { activeSessionId, activeWorkspace, prefs, setPrefs } from "../core/store.js";

/**
 * `plan` 是会话里第几个计划（见 statusModel.planEntries）；不给时计划标签显示最新的计划。
 * `openedAt` 是打开时间，标签总览里显示。
 * `parent` 是标签所属的任务：只在这个任务打开时显示（原版 ownerTaskId），子代理和辅助对话的标签都有。
 * 辅助对话标签的 `session` 是它自己的会话，`ordinal` 是同一个任务下的编号（「辅助对话 2」）。
 * @typedef {{id:string,kind:string,title:string,path?:string,line?:number,prompt?:string,callId?:string,plan?:number,openedAt?:number,parent?:string,session?:string,ordinal?:number}} PaneTab
 * @typedef {{tabs:PaneTab[],active:string|null}} PaneState
 * @typedef {{tab:PaneTab,closedAt:number}} ClosedTab
 */

const STORE_KEY = "nocode.panes";
/** 每个工作区记住几个最近关闭的标签（原版 RECENT_CLOSED_SIDE_PANE_TAB_LIMIT）。 */
const MAX_CLOSED = 8;

function loadPanes() {
  try {
    return JSON.parse(localStorage.getItem(STORE_KEY) || "{}");
  } catch {
    return {};
  }
}

/** 每个工作区一组标签，刷新后恢复。 */
const paneStates = signal(/** @type {Record<string,PaneState>} */ (loadPanes()));

/** 全屏视图：面板占满 sheet，对话成为第一个标签。 */
export const paneFullView = signal(false);
/** 全屏视图下当前看的是对话。 */
export const paneShowsChat = signal(false);

/** 标签属于当前任务（或不属于哪个任务）。 @param {PaneTab} tab @param {string|null} task */
const visibleIn = (tab, task) => !tab.parent || tab.parent === task;

/** 这个工作区里所有的标签，包括别的任务的。 */
const rawPane = computed(() => paneStates.value[activeWorkspace.value] || { tabs: [], active: null });

/**
 * 面板上显示的标签：别的任务的子代理、辅助对话标签藏起来，切回那个任务时原样回来。
 * 激活的标签被藏起来时显示最后一个可见的（原版 ownerTaskId 的过滤）。
 */
export const paneState = computed(() => {
  const state = rawPane.value;
  const task = activeSessionId.value;
  if (state.tabs.every((tab) => visibleIn(tab, task))) return state;
  const tabs = state.tabs.filter((tab) => visibleIn(tab, task));
  const active = tabs.some((tab) => tab.id === state.active) ? state.active : (tabs[tabs.length - 1]?.id ?? null);
  return { tabs, active };
});

/** 每个工作区最近关闭的标签，新的在前。和原版一样只在本页有效，不落盘。 */
const closedTabs = signal(/** @type {Record<string,ClosedTab[]>} */ ({}));

export const recentlyClosed = computed(() =>
  (closedTabs.value[activeWorkspace.value] || []).filter((entry) => visibleIn(entry.tab, activeSessionId.value)),
);

/** @param {(list:ClosedTab[])=>ClosedTab[]} update */
function updateClosed(update) {
  const workspace = activeWorkspace.peek();
  closedTabs.value = { ...closedTabs.peek(), [workspace]: update(closedTabs.peek()[workspace] || []) };
}

/** 每个工作区最近激活的预览标签的路径（标签里存的原样，可能是绝对路径）。 */
const lastPreview = signal(/** @type {Record<string,string>} */ ({}));

/** 文件树切过来时要定位的文件：最近激活、现在还开着的预览。 */
export const activePreviewPath = computed(() => {
  const path = lastPreview.value[activeWorkspace.value];
  return path && paneState.value.tabs.some((tab) => tab.kind === "preview" && tab.path === path) ? path : null;
});

/** 这个标签是预览的话记成最近激活的预览。 @param {string|null|undefined} id */
function notePreview(id) {
  const tab = paneState.peek().tabs.find((entry) => entry.id === id);
  if (tab?.kind !== "preview" || !tab.path) return;
  const workspace = activeWorkspace.peek();
  if (lastPreview.peek()[workspace] !== tab.path) lastPreview.value = { ...lastPreview.peek(), [workspace]: tab.path };
}

function savePanes() {
  try {
    localStorage.setItem(STORE_KEY, JSON.stringify(paneStates.peek()));
  } catch {
    // 存不了就只在本页有效
  }
}

/** @param {(state:PaneState)=>PaneState} update */
function updatePane(update) {
  const workspace = activeWorkspace.peek();
  const current = paneStates.peek()[workspace] || { tabs: [], active: null };
  paneStates.value = { ...paneStates.peek(), [workspace]: update(current) };
  savePanes();
}

/** 删掉的任务带走它的子代理、辅助对话标签，不记进最近关闭（辅助对话随父任务一起删了）。 @param {string} task */
export function dropTaskTabs(task) {
  let changed = false;
  /** @type {Record<string,PaneState>} */
  const next = {};
  for (const [workspace, state] of Object.entries(paneStates.peek())) {
    const tabs = state.tabs.filter((tab) => tab.parent !== task);
    if (tabs.length === state.tabs.length) {
      next[workspace] = state;
      continue;
    }
    changed = true;
    const active = tabs.some((tab) => tab.id === state.active) ? state.active : (tabs[tabs.length - 1]?.id ?? null);
    next[workspace] = { tabs, active };
  }
  if (!changed) return;
  paneStates.value = next;
  savePanes();
}

/**
 * 打开（或聚焦）一个标签。重开最近关闭的标签时沿用它原来的打开时间。
 * @param {PaneTab} tab @param {number} [openedAt]
 */
function openTab(tab, openedAt = Date.now()) {
  batch(() => {
    const next = { ...tab, openedAt };
    // 离开的标签也记一下：刷新后恢复的预览没被激活过
    notePreview(paneState.peek().active);
    updatePane((state) => {
      // 启动页选中后让位给打开的内容
      const kept = tab.kind === "launcher" ? state.tabs : state.tabs.filter((entry) => entry.kind !== "launcher");
      const exists = kept.some((entry) => entry.id === tab.id);
      const tabs = exists ? kept.map((entry) => (entry.id === tab.id ? { ...entry, ...next } : entry)) : [...kept, next];
      return { tabs, active: tab.id };
    });
    notePreview(tab.id);
    // 又打开了就不再算最近关闭
    if (recentlyClosed.peek().some((entry) => entry.tab.id === tab.id)) {
      updateClosed((list) => list.filter((entry) => entry.tab.id !== tab.id));
    }
    paneShowsChat.value = false;
    if (!prefs.peek().sidePaneOpen) setPrefs({ sidePaneOpen: true });
  });
}

/** 关闭标签。X 按钮和 Cmd+W 都走这里，关掉的标签记进最近关闭（启动页不记）。 @param {string} id */
export function closeTab(id) {
  batch(() => {
    const tab = rawPane.peek().tabs.find((entry) => entry.id === id);
    if (tab && tab.kind !== "launcher") {
      const closedAt = Date.now();
      updateClosed((list) => [{ tab, closedAt }, ...list.filter((entry) => entry.tab.id !== id)].slice(0, MAX_CLOSED));
    }
    updatePane((state) => {
      // 激活的是它时退到左边那个看得见的标签
      const task = activeSessionId.peek();
      const index = state.tabs.findIndex((entry) => entry.id === id);
      const tabs = state.tabs.filter((entry) => entry.id !== id);
      const before = tabs.slice(0, Math.max(0, index)).filter((entry) => visibleIn(entry, task));
      const fallback = before[before.length - 1] ?? tabs.find((entry) => visibleIn(entry, task));
      const active = state.active === id ? (fallback?.id ?? null) : state.active;
      return { tabs, active };
    });
  });
}

/** 重开一个最近关闭的标签。 @param {string} id */
export function reopenTab(id) {
  const entry = recentlyClosed.peek().find((item) => item.tab.id === id);
  if (!entry) return;
  // 辅助对话的编号可能已经被同一任务新开的占了
  const tab = entry.tab.kind === "sidechat" ? { ...entry.tab, ordinal: nextOrdinal(entry.tab.parent, entry.tab.ordinal) } : entry.tab;
  openTab(tab, entry.tab.openedAt);
}

/** @param {string} id */
export function selectTab(id) {
  batch(() => {
    notePreview(paneState.peek().active);
    updatePane((state) => ({ ...state, active: id }));
    notePreview(id);
    paneShowsChat.value = false;
  });
}

export function toggleSidePane() {
  const open = !prefs.peek().sidePaneOpen;
  setPrefs({ sidePaneOpen: open });
  if (open && !paneState.peek().tabs.length) openLauncher();
}

export function openLauncher() {
  openTab({ id: "launcher", kind: "launcher", title: "" });
}

/** @param {string} path @param {number} [line] */
export function openFile(path, line) {
  openTab({ id: `preview:${path}`, kind: "preview", title: path.split("/").pop() || path, path, line });
}

/** 文件链接可能带 `:行号`（`:列号`）或 `#L行号`。 @param {string} link @returns {{path:string,line?:number}} */
export function splitFileLink(link) {
  const match = /^(.*?)(?::(\d+)(?::\d+)?|#L(\d+))?$/.exec(link);
  return { path: match?.[1] || link, line: Number(match?.[2] || match?.[3] || 0) || undefined };
}

/** @param {string} link */
export function openFileLink(link) {
  const { path, line } = splitFileLink(link);
  openFile(path, line);
}

export function openFileChanges() {
  openTab({ id: "changes", kind: "changes", title: "" });
}

export function openFileTree() {
  openTab({ id: "files", kind: "files", title: "" });
}

export function openStatus() {
  openTab({ id: "status", kind: "status", title: "" });
}

export function openSubagents() {
  openTab({ id: "subagents", kind: "subagents", title: "" });
}

/** 子代理详情属于当前任务。 @param {string} callId @param {string} title @param {string} prompt */
export function openSubagent(callId, title, prompt) {
  openTab({ id: `subagent:${callId}`, kind: "subagent", title, callId, prompt, parent: activeSessionId.peek() ?? undefined });
}

/**
 * 同一个任务下的辅助对话最小的空闲编号（原版 getNextSelectionSideChatOrdinal）；`keep` 没被占时沿用它。
 * @param {string|undefined} parent @param {number} [keep]
 */
function nextOrdinal(parent, keep) {
  const used = new Set(rawPane.peek().tabs.filter((tab) => tab.kind === "sidechat" && tab.parent === parent).map((tab) => tab.ordinal));
  if (keep && !used.has(keep)) return keep;
  let ordinal = 1;
  while (used.has(ordinal)) ordinal++;
  return ordinal;
}

/** 打开（或切到）一个辅助对话的标签；已经开着就沿用原来的编号。 @param {string} session @param {string} parent */
export function openSideChat(session, parent) {
  const id = `sidechat:${session}`;
  const existing = rawPane.peek().tabs.find((tab) => tab.id === id);
  openTab({ id, kind: "sidechat", title: "", session, parent, ordinal: existing?.ordinal ?? nextOrdinal(parent) });
}

/** 侧栏当前看的辅助对话，要是它属于这个任务的话（划词「在辅助对话中提问」接着用它）。 @param {string} parent */
export function activeSideChat(parent) {
  const { tabs, active } = paneState.value;
  const tab = tabs.find((entry) => entry.id === active);
  return tab?.kind === "sidechat" && tab.parent === parent ? tab.session ?? null : null;
}

/** 打开计划标签。给了 `index` 就显示会话里的第几个计划。 @param {number} [index] @param {string} [title] */
export function openPlan(index, title) {
  openTab({ id: "plan", kind: "plan", title: title || "", plan: index });
}
