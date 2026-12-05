// @ts-check
// 桌面壳桥接：页面跑在 Tauri 窗口里，原生能力都经这里。
// 普通浏览器（只用于测试）下调用都空转，界面其余部分照常。
import { locale } from "./i18n.js";
import { prefs } from "./store.js";

/** @returns {any} */
function tauri() {
  return /** @type {any} */ (window).__TAURI__ ?? null;
}

/** 壳在页面加载前注入的能力说明。 @returns {{closeToTray?:boolean,platform?:string,zoom?:number}} */
function shell() {
  return /** @type {any} */ (window).__NOCODE_DESKTOP__ ?? {};
}

export function inDesktop() {
  return !!tauri();
}

/** 这台机器有托盘，关窗才能驻留。 */
export function canCloseToTray() {
  return !!shell().closeToTray;
}

/** @param {string} command @param {Record<string,any>} [args] */
function invoke(command, args) {
  tauri()?.core.invoke(command, args).catch(() => {});
}

/** @param {string} name @param {(payload:any)=>void} handler */
function listen(name, handler) {
  tauri()?.event.listen(name, (/** @type {{payload:any}} */ event) => handler(event.payload));
}

export function syncDesktopPrefs() {
  const { notifications, closeToTray, keepAwake } = prefs.peek();
  invoke("desktop_sync_prefs", { prefs: { notifications, closeToTray, keepAwake, locale: locale.peek() } });
}

/** 系统通知点击后打开来源任务。 @param {(sessionId:string)=>void} open */
export function onDesktopOpenSession(open) {
  listen("open-session", open);
}

/** 菜单、托盘发来的命令。 @param {(command:string)=>void} run */
export function onDesktopCommand(run) {
  listen("desktop-command", run);
}

/** 系统通知已显示。 @param {()=>void} play */
export function onDesktopSound(play) {
  listen("notification-sound", play);
}

/** 原生目录框、`nocode://` 链接加了项目。 @param {(path:string)=>void} added */
export function onWorkspaceAdded(added) {
  listen("workspace-added", added);
}

/** Dock / 托盘未读数。 @param {number} count */
export function reportUnread(count) {
  invoke("desktop_set_unread", { count });
}

/** 没有内容可关时，Cmd/Ctrl+W 回落到关窗。 */
export function closeDesktopWindow() {
  invoke("desktop_close_window");
}

/** 弹原生目录框。 @returns {boolean} 普通浏览器下返回 false，由调用方走页面内的对话框 */
export function openWorkspaceDialog() {
  if (!inDesktop()) return false;
  invoke("desktop_open_workspace");
  return true;
}

/**
 * 弹原生目录框选一个文件夹，从 `directory` 开始。
 * @param {string} [directory] @returns {Promise<string|null>} 取消或不在桌面端时为 null
 */
export async function pickFolder(directory) {
  const shell = tauri();
  if (!shell?.core?.invoke) return null;
  try {
    return (await shell.core.invoke("desktop_pick_folder", { directory: directory || null })) ?? null;
  } catch {
    return null;
  }
}

/**
 * 用系统浏览器打开外部网址（交互视图里的链接）。壳只认 http(s)；
 * 普通浏览器下开新标签页（iframe 里的点击会把用户激活传给宿主页面）。
 * @param {string} url
 */
export async function openExternalUrl(url) {
  const shell = tauri();
  if (shell?.core?.invoke) {
    await shell.core.invoke("desktop_open_external", { url });
    return;
  }
  window.open(url, "_blank", "noopener,noreferrer");
}

/** 标记平台样式，并收掉 WebView 的浏览器右键菜单。 */
export function startDesktopChrome() {
  if (!inDesktop()) return;
  const root = document.documentElement;
  if (shell().platform === "macos") root.classList.add("platform-mac-desktop");
  root.style.setProperty("--desktop-zoom", String(shell().zoom ?? 1));
  document.addEventListener("contextmenu", (event) => {
    const target = event.target;
    if (!(target instanceof Element)) return;
    // 输入区要系统的粘贴，选中的文字要系统的复制
    if (target.closest("input, textarea, [contenteditable='true'], .xterm")) return;
    if (String(getSelection() ?? "") !== "") return;
    event.preventDefault();
  });
}
