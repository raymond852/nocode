// @ts-check
// 全局状态：服务信息、项目、会话索引、界面偏好。会话内容在 chat/model.js。
import { batch, computed, signal } from "@preact/signals";
import { getJson, sendJson } from "./api.js";
import { rpc, onNotification, onOpen } from "./rpc.js";

/** @typedef {{path:string,label:string,source:string}} Project */
/** `last_outcome`：最后一条命令的结局（completed / error / interrupted），出错时侧栏显示红点。
 * @typedef {{id:string,workspace?:string,title?:string,preview?:string,pinned:boolean,archived:boolean,unread:boolean,status:string,created_at?:string,updated_at_ms?:number,last_outcome?:string}} SessionRow */

export const serverInfo = signal(/** @type {any} */ (null));
export const projects = signal(/** @type {Project[]} */ ([]));
export const sessions = signal(/** @type {SessionRow[]} */ ([]));
export const activeWorkspace = signal("");
/** null = 草稿（首条消息发出时才建会话）。 */
export const activeSessionId = signal(/** @type {string|null} */ (null));

/** 服务端给的：每个工作区最近一个会话的权限模式。 */
const serverModes = signal(/** @type {Record<string,string>} */ ({}));
/** 本次运行里用户改过的：比服务端快照新，压在上面。 */
const localModes = signal(/** @type {Record<string,string>} */ ({}));
/** 工作区 → 权限模式；在同一个工作区新建任务时沿用它。 */
const workspaceModes = computed(() => ({ ...serverModes.value, ...localModes.value }));

/** 工作区路径归一：去掉尾部斜杠，和服务端给的键对得上。 @param {string} path */
function modeKey(path) {
  return path.replace(/\/+$/, "");
}

/**
 * 记下某个工作区最新的权限模式。
 * @param {string} path @param {string} mode
 */
export function setWorkspaceMode(path, mode) {
  const key = modeKey(path || "");
  if (!key || !mode) return;
  localModes.value = { ...localModes.value, [key]: mode };
}

/**
 * 某个工作区上一次的权限模式；没有记录返回 null。
 * @param {string} path
 */
export function modeForWorkspace(path) {
  return workspaceModes.value[modeKey(path || "")] || null;
}

const PREFS_KEY = "nocode.prefs";
const DEFAULT_PREFS = {
  showReasoning: true,
  /** 消息流里显示 Todo 工具卡片（待办总在状态面板里）。 */
  showTodoCards: false,
  groupExplore: true,
  groupTerminal: true,
  groupChanges: true,
  /** 运行中发送的默认去向：guide | queue。 */
  followup: "guide",
  notifications: true,
  notificationSound: true,
  /** 关窗时隐藏到托盘，只在有托盘的平台显示这个选项。 */
  closeToTray: true,
  keepAwake: false,
  terminalFontSize: 12,
  sidebarWidth: 264,
  sidebarCollapsed: false,
  sidePaneOpen: false,
  sidePaneWidth: 480,
  terminalOpen: false,
  terminalHeight: 260,
  /** 上次打开的工作区，下次启动时恢复。 */
  lastWorkspace: "",
};

function loadPrefs() {
  try {
    return { ...DEFAULT_PREFS, ...JSON.parse(localStorage.getItem(PREFS_KEY) || "{}") };
  } catch {
    return { ...DEFAULT_PREFS };
  }
}

export const prefs = signal(loadPrefs());

/** @param {Partial<typeof DEFAULT_PREFS>} patch */
export function setPrefs(patch) {
  prefs.value = { ...prefs.value, ...patch };
  try {
    localStorage.setItem(PREFS_KEY, JSON.stringify(prefs.value));
  } catch {
    // 隐私模式下存不了就只在内存里生效
  }
}

export const unconfigured = computed(() => {
  const info = serverInfo.value;
  return !!info && (info.provider === "unknown" || !info.provider);
});

/** @param {string} path */
export function leafOf(path) {
  return path.replace(/\/+$/, "").split("/").pop() || path;
}

/** 非项目任务共用的工作目录；标题栏不显示它的真实目录名，侧栏把它们归到 Default。 */
export const conversationWorkspace = computed(() => serverInfo.value?.conversation_workspace || "");

/** 项目名；非项目任务为空。 @param {string} path */
export function projectName(path) {
  return path === conversationWorkspace.value ? "" : leafOf(path);
}

export async function loadServerInfo() {
  const info = await getJson("/api/server-info");
  serverInfo.value = info;
  serverModes.value = info.workspace_modes || {};
}

export async function loadProjects() {
  /** @type {Project[]} */
  let list;
  try {
    list = await getJson("/api/projects");
  } catch {
    // 只在拉取失败时退回启动时的工作区；空列表是真的没有项目（比如刚移除了最后一个）
    const workspaces = serverInfo.value?.workspaces || [];
    list = workspaces.map((/** @type {string} */ path) => ({ path, label: leafOf(path), source: "startup" }));
  }
  const conversation = conversationWorkspace.peek();
  const usable = (/** @type {string} */ path) => !!path && (path === conversation || list.some((p) => p.path === path));
  batch(() => {
    projects.value = list;
    if (usable(activeWorkspace.value)) return;
    const saved = prefs.peek().lastWorkspace;
    activeWorkspace.value = usable(saved) ? saved : list[0]?.path || conversation;
  });
}

let refreshTimer = 0;

/** 拉取会话索引。频繁事件合并成一次请求。 */
/** 首次列表到达前不显示「暂无任务」。 */
export const sessionsLoaded = signal(false);

export function refreshSessions() {
  clearTimeout(refreshTimer);
  refreshTimer = window.setTimeout(async () => {
    try {
      sessions.value = await getJson("/api/sessions");
      sessionsLoaded.value = true;
    } catch {
      // 断线时保留旧列表
    }
  }, 120);
}

/** @param {string} id @param {Partial<SessionRow>} patch */
export function patchRow(id, patch) {
  sessions.value = sessions.value.map((row) => (row.id === id ? { ...row, ...patch } : row));
}

/** @param {string} id @param {Record<string,any>} patch */
export async function patchSession(id, patch) {
  const updated = await sendJson(`/api/sessions/${encodeURIComponent(id)}`, patch, "PATCH");
  refreshSessions();
  return updated;
}

/** @param {SessionRow} row */
export function sessionTitle(row) {
  return row.title || row.preview || row.id.slice(0, 15);
}

/** 由 session.status 维护运行点：未读由服务端标记，这里只做即时反馈。 */
export function startIndexWatch() {
  onOpen(async () => {
    try {
      const { sessions: active } = await rpc("sessions.watch");
      batch(() => {
        const running = new Map(active.map((/** @type {any} */ s) => [s.session_id, s.status]));
        sessions.value = sessions.value.map((row) => ({ ...row, status: running.get(row.id) || "idle" }));
      });
    } catch {
      // 下次连上再同步
    }
    refreshSessions();
  });
  onNotification((method, params) => {
    if (method === "session.title_updated") {
      // 生成的标题常在一轮结束之后才到；没见过的会话等下次刷新
      if (params.title) patchRow(params.session_id, { title: params.title });
      return;
    }
    if (method !== "session.status") return;
    const known = sessions.value.some((row) => row.id === params.session_id);
    if (!known) {
      refreshSessions();
      return;
    }
    const finished = params.status === "idle" && !!params.outcome;
    const unread = finished && params.session_id !== activeSessionId.value;
    /** @type {Partial<SessionRow>} */
    const patch = { status: params.status };
    if (unread) patch.unread = true;
    // 结局已经落盘，列表刷新前先把出错点画上
    if (finished) patch.last_outcome = params.outcome === "failed" ? "error" : params.outcome;
    patchRow(params.session_id, patch);
    if (finished) refreshSessions();
  });
}
