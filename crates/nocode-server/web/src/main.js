// @ts-check
// 入口：工作台外壳、全局命令、启动顺序。
import { useEffect, useRef, useState } from "preact/hooks";
import { getJson, query } from "./core/api.js";
import { html, render } from "./core/html.js";
import { Icon } from "./core/icons.js";
import { t } from "./core/i18n.js";
import { commandCenter, registerCommands, startShortcuts, taskSearchOpen } from "./core/commands.js";
import {
  closeDesktopWindow,
  inDesktop,
  onDesktopCommand,
  onDesktopOpenSession,
  onDesktopSound,
  onWorkspaceAdded,
  reportUnread,
  startDesktopChrome,
  syncDesktopPrefs,
} from "./core/desktop.js";
import { playNotificationSound } from "./core/sound.js";
import { installFetchBridge } from "./core/http.js";
import { connection, onOpen, startRpc } from "./core/rpc.js";
import {
  activeSessionId,
  activeWorkspace,
  projectName,
  loadProjects,
  loadServerInfo,
  prefs,
  refreshSessions,
  serverInfo,
  sessionTitle,
  sessions,
  setPrefs,
  startIndexWatch,
} from "./core/store.js";
import { startTheme, switchTheme } from "./core/theme.js";
import { Floating, Overlays, Splitter, copyText, openMenu } from "./core/ui.js";
import { activeView, openSession, startSessionRouting } from "./chat/model.js";
import { Timeline } from "./chat/timeline.js";
import { Composer, composerApi } from "./composer/composer.js";
import { cycleEffort, cycleMode, requestModelMenu } from "./composer/pickers.js";
import { EditorButton, fileManagerLabel, reveal } from "./panes/editors.js";
import { CommandCenter, TaskSearch } from "./panes/palette.js";
import { FindBar, openFind } from "./chat/find.js";
import {
  closeTab,
  openFileChanges,
  openFileTree,
  openStatus,
  paneFullView,
  paneShowsChat,
  paneState,
  toggleSidePane,
} from "./panes/links.js";
import { SidePane } from "./panes/sidepane.js";
import { StatusPanel, panelShift } from "./panes/statusPanel.js";
import { TerminalPanel, startTerminals, toggleTerminal } from "./panes/terminal.js";
import { startWatch } from "./panes/watch.js";
import { openSettings } from "./settings/bridge.js";
import { Sidebar, addProject, newDraft, taskMenu } from "./sidebar/sidebar.js";

const SIDEBAR_MIN = 264;
const SIDEBAR_MAX_RATIO = 0.5;
/** 对话区窄于这两个宽度时依次收起右侧面板和侧栏（原版 WorkspaceShellLayout）。 */
const AUTO_COLLAPSE_SIDE_PANE = 480;
const AUTO_COLLAPSE_SIDEBAR = 360;
const AUTO_COLLAPSE_IDLE_MS = 300;
const TERMINAL_MIN = 120;

/** 按时段问候。 */
function greeting() {
  const hour = new Date().getHours();
  if (hour < 5) return t("empty.night");
  if (hour < 12) return t("empty.morning");
  if (hour < 18) return t("empty.afternoon");
  return t("empty.evening");
}

function EmptyState() {
  const leaf = projectName(activeWorkspace.value) || t("empty.currentProject");
  const chips = [
    [t("empty.chipSummary"), t("empty.chipSummaryPrompt", { project: leaf })],
    [t("empty.chipBug"), t("empty.chipBugPrompt")],
    [t("empty.chipScript"), t("empty.chipScriptPrompt")],
  ];
  return html`<div class="transcript-scroll">
    <div class="transcript draft">
      <div id="empty-state">
        <div class="greeting">${greeting()}</div>
        <div class="chips">
          ${chips.map(
            ([label, prompt]) => html`<button class="chip" title=${prompt} onClick=${() => composerApi.setText(prompt)}>${label}</button>`,
          )}
        </div>
      </div>
    </div>
  </div>`;
}

/** 悬停多久显示工作区浮层、移开多久收起（移到浮层上不收）。 */
const CONTEXT_OPEN_MS = 300;
const CONTEXT_CLOSE_MS = 150;

/** 路径在家目录下时写成 `~/…`（原版 formatWorkspaceContextPath）。 @param {string} path */
function homeRelative(path) {
  const home = String(serverInfo.value?.home_dir || "").replace(/\/+$/, "");
  if (!home) return path;
  if (path === home) return "~";
  return path.startsWith(`${home}/`) ? `~${path.slice(home.length)}` : path;
}

/** 「最近活动」的时间，用原版状态面板的说法（sidePane.time.*）。 @param {number} ms */
function activityTime(ms) {
  const minutes = Math.max(0, Math.floor((Date.now() - ms) / 60_000));
  if (minutes < 1) return t("time.ago.justNow");
  if (minutes < 60) return t("time.ago.minutes", { count: minutes });
  if (minutes < 1440) return t("time.ago.hours", { count: Math.floor(minutes / 60) });
  return t("time.ago.days", { count: Math.floor(minutes / 1440) });
}

/**
 * 标题栏的工作区按钮。悬停、聚焦或点击时浮出工作区名和路径、任务的最近活动（每 60 秒刷新）、
 * 当前分支（游离时「游离 HEAD」，不是仓库不显示）。原版 WorkspaceHeaderSections 的上下文浮层。
 * @param {{workspace:string,name:string,row:import("./core/store.js").SessionRow|undefined}} props
 */
function WorkspaceButton({ workspace, name, row }) {
  const trigger = useRef(/** @type {HTMLButtonElement|null} */ (null));
  const timer = useRef(0);
  const [open, setOpen] = useState(false);
  const [branch, setBranch] = useState(/** @type {string|null} */ (null));
  const [, setNow] = useState(0);
  const later = (/** @type {boolean} */ next) => {
    clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setOpen(next), next ? CONTEXT_OPEN_MS : CONTEXT_CLOSE_MS);
  };
  useEffect(() => () => clearTimeout(timer.current), []);
  useEffect(() => {
    if (!open) return;
    let live = true;
    setBranch(null);
    getJson(`/api/git/status?${query({ workspace })}`)
      .then((status) => live && setBranch(status?.is_repo ? status.branch || t("git.detached") : null))
      .catch(() => {});
    const tick = window.setInterval(() => setNow(Date.now()), 60_000);
    return () => {
      live = false;
      clearInterval(tick);
    };
  }, [open, workspace]);
  return html`<button
      ref=${trigger}
      class="workspace-button"
      aria-label=${name}
      aria-expanded=${open}
      onPointerEnter=${() => later(true)}
      onPointerLeave=${() => later(false)}
      onFocus=${() => setOpen(true)}
      onBlur=${() => setOpen(false)}
      onClick=${() => {
        clearTimeout(timer.current);
        setOpen(true);
      }}
    >
      <${Icon} name="folder" />
      <span id="workspace-name">${name}</span>
    </button>
    ${open
      ? html`<${Floating}
          anchor=${trigger.current}
          side="bottom"
          align="start"
          offset=${6}
          class="workspace-context"
          role="tooltip"
          onPointerEnter=${() => later(true)}
          onPointerLeave=${() => later(false)}
          onDismiss=${() => setOpen(false)}
        >
          <div class="workspace-context-head">
            <${Icon} name="folder" />
            <span class="workspace-context-text">
              <span class="workspace-context-name">${name}</span>
              <span class="workspace-context-path">${homeRelative(workspace)}</span>
            </span>
          </div>
          ${row?.updated_at_ms
            ? html`<div class="workspace-context-row">
                <${Icon} name="clock" />
                <span>${t("workspace.lastActivity", { time: activityTime(row.updated_at_ms) })}</span>
              </div>`
            : null}
          ${branch
            ? html`<div class="workspace-context-row branch">
                <${Icon} name="git-branch" />
                <span>${branch}</span>
              </div>`
            : null}
        <//>`
      : null}`;
}

function Header() {
  const view = activeView.value;
  const row = sessions.value.find((entry) => entry.id === activeSessionId.value);
  const state = connection.value;
  const stateText = state === "open" ? t("conn.open") : state === "connecting" ? t("conn.connecting") : t("conn.closed");
  const name = projectName(activeWorkspace.value);
  const more = (/** @type {MouseEvent} */ e) => {
    const box = /** @type {HTMLElement} */ (e.currentTarget).getBoundingClientRect();
    const at = { x: box.right - 220, y: box.bottom + 4 };
    const panes = [
      null,
      { label: t("pane.changes"), icon: "git-commit", run: openFileChanges },
      { label: t("pane.files"), icon: "folder", run: openFileTree },
      { label: t("pane.status"), icon: "circle-dot", run: openStatus },
    ];
    if (row) {
      taskMenu(at, row, { header: true, extra: panes });
      return;
    }
    // 草稿还没有任务：只有工作区级的几项
    const workspace = activeWorkspace.peek();
    openMenu(at, [
      { label: fileManagerLabel(), icon: "folder-open", disabled: !workspace, run: () => reveal(workspace) },
      { label: t("task.copyPath"), icon: "copy", disabled: !workspace, run: () => copyText(workspace) },
      { label: t("header.providerConfig"), icon: "package", run: () => openSettings("model") },
      ...panes,
    ]);
  };
  return html`<header id="topbar" data-tauri-drag-region="deep">
    <div class="left">
      <button
        id="sidebar-toggle"
        class="icon-btn"
        title=${t("command.toggleSidebar")}
        aria-label=${t("command.toggleSidebar")}
        aria-pressed=${!prefs.value.sidebarCollapsed}
        onClick=${() => setPrefs({ sidebarCollapsed: !prefs.value.sidebarCollapsed })}
      >
        <${Icon} name="panel-left" />
      </button>
      ${name ? html`<${WorkspaceButton} workspace=${activeWorkspace.value} name=${name} row=${row} />` : null}
      <span id="thread-title" class="title">${row ? sessionTitle(row) : ""}</span>
    </div>
    <div class="right">
      <button
        class="topbar-search"
        title=${t("header.search")}
        aria-label=${t("header.search")}
        onClick=${() => (commandCenter.value = { scope: "all" })}
      >
        <${Icon} name="search" />
        <span class="label">${t("header.search")}</span>
        <span class="shortcut">⌘K</span>
      </button>
      <span id="conn-status" class=${"conn" + (state === "open" ? " ok" : state === "closed" ? " bad" : "")} title=${stateText}>
        <span class="dot"></span>
        ${state === "open" ? null : html`<span class="text">${stateText}</span>`}
      </span>
      ${view?.status.value === "waiting" ? html`<span class="status-chip">${t("header.waiting")}</span>` : null}
      <${EditorButton} />
      <button class="icon-btn" title=${t("command.toggleTerminal")} aria-label=${t("command.toggleTerminal")} aria-pressed=${prefs.value.terminalOpen} onClick=${toggleTerminal}>
        <${Icon} name="terminal" />
      </button>
      <button class="icon-btn" title=${t("command.toggleSidePane")} aria-label=${t("command.toggleSidePane")} aria-pressed=${prefs.value.sidePaneOpen} onClick=${toggleSidePane}>
        <${Icon} name="panel-right" />
      </button>
      <button class="icon-btn" title=${t("header.more")} aria-label=${t("header.more")} onClick=${more}><${Icon} name="ellipsis" /></button>
    </div>
  </header>`;
}

function App() {
  const view = activeView.value;
  const p = prefs.value;
  // 只响应用户改变窗口尺寸：手动打开面板后不能又被策略关回去；停手后才算，拖动窗口时不重排
  useEffect(() => {
    /** @type {ReturnType<typeof setTimeout>|undefined} */
    let timer;
    const collapse = () => {
      const current = prefs.peek();
      const width = document.querySelector(".chat-col")?.getBoundingClientRect().width;
      if (width === undefined || paneFullView.peek()) return;
      if (current.sidePaneOpen && width < AUTO_COLLAPSE_SIDE_PANE) {
        setPrefs({ sidePaneOpen: false });
        requestAnimationFrame(() => requestAnimationFrame(collapse));
      } else if (!current.sidebarCollapsed && width < AUTO_COLLAPSE_SIDEBAR) {
        setPrefs({ sidebarCollapsed: true });
      }
    };
    const onResize = () => {
      clearTimeout(timer);
      timer = setTimeout(collapse, AUTO_COLLAPSE_IDLE_MS);
    };
    addEventListener("resize", onResize);
    return () => {
      clearTimeout(timer);
      removeEventListener("resize", onResize);
    };
  }, []);
  useEffect(() => {
    document.body.classList.toggle("draft", !view);
  }, [view]);
  const full = paneFullView.value && p.sidePaneOpen;
  const pane = paneState.value;
  // 全屏看辅助对话时它有自己的输入框，主任务的输入框不再浮在上面
  const sideChatTab = full && !paneShowsChat.value && pane.tabs.find((tab) => tab.id === pane.active)?.kind === "sidechat";
  const cls = "workbench" + (full ? " full-view" : "") + (full && paneShowsChat.value ? " chat-tab" : "") + (sideChatTab ? " side-chat" : "");
  return html`
    ${p.sidebarCollapsed
      ? null
      : html`<${Sidebar} />
          <${Splitter}
            axis="x"
            value=${p.sidebarWidth}
            min=${SIDEBAR_MIN}
            max=${() => Math.round(innerWidth * SIDEBAR_MAX_RATIO)}
            label=${t("sidebar.resize")}
            onChange=${(/** @type {number} */ value) => setPrefs({ sidebarWidth: value })}
          />`}
    <main id="content">
      <section id="sheet">
        <${Header} />
        <div class=${cls}>
          <div class="chat-col">
            <div class=${"chat-main" + (view && panelShift.value ? " status-shift" : "")}>
              <${FindBar} />
              ${view ? html`<${StatusPanel} key=${view.id} view=${view} />` : null}
              ${view ? html`<${Timeline} key=${view.id} view=${view} />` : html`<${EmptyState} />`}
              <${Composer} />
            </div>
            ${p.terminalOpen
              ? html`<${Splitter}
                  axis="y"
                  value=${p.terminalHeight}
                  min=${TERMINAL_MIN}
                  max=${() => Math.round(innerHeight * 0.7)}
                  invert=${true}
                  label=${t("terminal.resize")}
                  onChange=${(/** @type {number} */ value) => setPrefs({ terminalHeight: value })}
                />`
              : null}
            <${TerminalPanel} />
          </div>
          <${SidePane} />
        </div>
      </section>
    </main>
    <${CommandCenter} />
    <${TaskSearch} />
    <${Overlays} />
  `;
}

/** @param {number} delta */
function stepConversation(delta) {
  const rows = sessions.peek().filter((row) => !row.archived);
  if (!rows.length) return;
  const index = rows.findIndex((row) => row.id === activeSessionId.peek());
  const next = rows[(index + delta + rows.length) % rows.length];
  if (next) openSession(next.id);
}

/** 先关侧栏里的当前标签，没有可关的才回落到关窗。 */
function closeActiveContext() {
  const { active } = paneState.peek();
  const paneOpen = prefs.peek().sidePaneOpen;
  if (paneOpen && active) closeTab(active);
  else if (inDesktop()) closeDesktopWindow();
  else if (paneOpen) toggleSidePane();
}

function installCommands() {
  registerCommands([
    { id: "openCommandCenter", keys: ["CmdOrCtrl+k", "CmdOrCtrl+Shift+p"], run: () => (commandCenter.value = commandCenter.peek() ? null : { scope: "all" }) },
    { id: "openSettings", keys: ["CmdOrCtrl+,"], run: () => openSettings() },
    { id: "findInTask", keys: ["CmdOrCtrl+f"], run: openFind },
    { id: "searchTasks", keys: ["CmdOrCtrl+Alt+f"], run: () => (taskSearchOpen.value = true) },
    { id: "toggleSidebar", keys: ["CmdOrCtrl+b"], run: () => setPrefs({ sidebarCollapsed: !prefs.peek().sidebarCollapsed }) },
    { id: "switchTheme", keys: ["CmdOrCtrl+Shift+l"], run: switchTheme },
    { id: "toggleTerminal", keys: ["CmdOrCtrl+j"], run: toggleTerminal },
    { id: "toggleSidePane", keys: ["CmdOrCtrl+Alt+b"], run: toggleSidePane },
    {
      id: "toggleSidePaneFullView",
      keys: ["CmdOrCtrl+Shift+f"],
      run: () => {
        if (!prefs.peek().sidePaneOpen) toggleSidePane();
        paneFullView.value = !paneFullView.peek();
      },
    },
    { id: "previousConversation", keys: ["CmdOrCtrl+Shift+["], run: () => stepConversation(-1) },
    { id: "nextConversation", keys: ["CmdOrCtrl+Shift+]"], run: () => stepConversation(1) },
    { id: "navigateBack", keys: ["CmdOrCtrl+["], run: () => history.back() },
    { id: "navigateForward", keys: ["CmdOrCtrl+]"], run: () => history.forward() },
    { id: "openModelMenu", keys: ["Ctrl+m"], run: requestModelMenu },
    { id: "cycleSessionMode", keys: ["Ctrl+Shift+m"], run: cycleMode },
    { id: "cycleThoughtLevel", keys: ["Ctrl+t"], run: cycleEffort },
    { id: "newTask", keys: ["CmdOrCtrl+n"], run: () => newDraft() },
    { id: "openWorkspace", keys: ["CmdOrCtrl+o"], run: addProject },
    { id: "closeActiveContext", keys: ["CmdOrCtrl+w"], run: closeActiveContext },
    { id: "viewChanges", keys: [], run: openFileChanges },
    { id: "viewFiles", keys: [], run: openFileTree },
    { id: "viewStatus", keys: [], run: openStatus },
  ]);
}

/** `?token=` 换成 cookie，之后的 /api 和 /ws 都带上。 */
function adoptToken() {
  const url = new URL(location.href);
  const token = url.searchParams.get("token");
  if (!token) return;
  document.cookie = `nocode_lite_token=${encodeURIComponent(token)}; path=/; SameSite=Strict`;
  url.searchParams.delete("token");
  history.replaceState(null, "", url);
}

function startDesktopBridge() {
  startDesktopChrome();
  onDesktopOpenSession((id) => openSession(id));
  onDesktopSound(playNotificationSound);
  onDesktopCommand((command) => {
    if (command === "newTask") newDraft();
    else if (command === "closeActiveContext") closeActiveContext();
  });
  onWorkspaceAdded(async (path) => {
    await loadProjects();
    newDraft(path);
  });
  syncDesktopPrefs();
}

async function boot() {
  installFetchBridge();
  adoptToken();
  startTheme();
  installCommands();
  startShortcuts();
  startSessionRouting();
  startIndexWatch();
  startTerminals();
  startWatch();
  startDesktopBridge();
  try {
    await loadServerInfo();
    await loadProjects();
  } catch {
    // 下面的界面仍可显示连接状态
  }
  activeWorkspace.subscribe((path) => {
    if (path && path !== prefs.peek().lastWorkspace) setPrefs({ lastWorkspace: path });
  });
  document.documentElement.lang = document.documentElement.lang || "zh-CN";
  render(html`<${App} />`, /** @type {HTMLElement} */ (document.getElementById("app")));
  onOpen(() => {
    refreshSessions();
    loadServerInfo().catch(() => {});
  });
  startRpc();
  let lastUnread = -1;
  sessions.subscribe((rows) => {
    const unread = rows.filter((row) => row.unread && !row.archived).length;
    if (unread !== lastUnread) reportUnread(unread);
    lastUnread = unread;
  });
}

boot();
