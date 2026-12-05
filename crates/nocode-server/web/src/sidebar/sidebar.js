// @ts-check
// 项目列表 + 选中项目的任务列表，运行/未读点由 session.status 驱动。
import { computed, signal } from "@preact/signals";
import { useEffect, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { deleteJson, getJson, query, sendJson } from "../core/api.js";
import {
  activeSessionId,
  activeWorkspace,
  conversationWorkspace,
  leafOf,
  loadProjects,
  patchSession,
  prefs,
  projects,
  refreshSessions,
  sessionTitle,
  sessions,
  sessionsLoaded,
  modeForWorkspace,
} from "../core/store.js";
import { confirmDialog, copyText, isComposing, openMenu, promptDialog, relativeTime, toast, updateMenu } from "../core/ui.js";
import { rpc } from "../core/rpc.js";
import { openSession } from "../chat/model.js";
import { draftMode } from "../composer/pickers.js";
import { fileManagerLabel, reveal } from "../panes/editors.js";
import { dropTaskTabs, openFileTree } from "../panes/links.js";
import { openSettings } from "../settings/bridge.js";
import { taskSearchOpen } from "../core/commands.js";
import { openWorkspaceDialog } from "../core/desktop.js";

const PAGE_SIZE = 20;

const projectAddOpen = signal(false);

/** 任务区当前过滤的项目；只影响侧栏展示，不抢占已打开任务的上下文。 */
const selectedProjectPath = signal("");

/** 打开任务或切换工作区时，让任务区跟随到对应项目。 */
activeWorkspace.subscribe((path) => {
  if (path) selectedProjectPath.value = path;
});

/** 添加项目：桌面端走原生目录框，结果由 workspace-added 事件带回来。 */
export function addProject() {
  if (!openWorkspaceDialog()) projectAddOpen.value = true;
}

/** 没有归属项目的任务都收进这个虚拟项目，它不会写进 projects.json。 */
const defaultProject = computed(() => ({
  path: conversationWorkspace.value,
  label: t("sidebar.defaultProject"),
  source: "default",
}));

const selectedProject = computed(() => {
  const path = selectedProjectPath.value;
  return projects.value.find((project) => project.path === path) || defaultProject.value;
});

/** 未归档任务按项目分组；不属于任何项目的进 Default，置顶单独成组。 */
const tree = computed(() => {
  const rows = sessions.value.filter((row) => !row.archived);
  const known = new Set(projects.value.map((project) => project.path));
  /** @type {Map<string,import("../core/store.js").SessionRow[]>} */
  const byProject = new Map();
  /** @type {import("../core/store.js").SessionRow[]} */
  const loose = [];
  for (const row of rows) {
    if (row.pinned) continue;
    if (row.workspace && known.has(row.workspace)) {
      byProject.set(row.workspace, [...(byProject.get(row.workspace) || []), row]);
    } else loose.push(row);
  }
  return { pinned: rows.filter((row) => row.pinned), byProject, loose };
});

/** 选中项目的任务；Default 收拢所有不属于任何项目的任务。 */
const selectedTasks = computed(() => {
  const project = selectedProject.value;
  if (project.source === "default") return tree.value.loose;
  return tree.value.byProject.get(project.path) || [];
});

const selectedLabel = computed(() => {
  const project = selectedProject.value;
  return project.source === "default" ? project.label : project.label || leafOf(project.path);
});

/** 回到某个工作区的草稿；不传则落到侧栏选中的项目。 @param {string} [workspace] */
export function newDraft(workspace) {
  const target = workspace || selectedProject.value.path;
  if (target) activeWorkspace.value = target;
  // 新任务沿用这个工作区上一次的权限模式；没有记录就保持现状。
  const mode = modeForWorkspace(target);
  if (mode) draftMode.value = mode;
  openSession(null);
}

/** @param {import("../core/store.js").SessionRow} row */
async function renameTask(row) {
  const title = await promptDialog(t("task.renameTitle"), row.title || "", { placeholder: t("task.renamePlaceholder") });
  if (title === null) return;
  await patchSession(row.id, { title: title.trim() });
}

/** @param {import("../core/store.js").SessionRow} row */
async function deleteTask(row) {
  const ok = await confirmDialog(t("task.deleteTitle"), t("task.deleteText", { title: sessionTitle(row) }), {
    ok: t("common.delete"),
    danger: true,
  });
  if (!ok) return;
  await deleteJson(`/api/sessions/${encodeURIComponent(row.id)}`);
  dropTaskTabs(row.id);
  if (activeSessionId.peek() === row.id) newDraft(row.workspace);
  refreshSessions();
}

/** 正在重启的任务：重复点击合到同一次，这期间菜单上显示「正在重启任务…」。 */
const restarting = new Set();

/** 重启任务：服务端停掉在跑的工作、从历史重新加载，开着它的窗口自己重新订阅。 @param {string} id */
async function restartTask(id) {
  if (restarting.has(id)) return;
  restarting.add(id);
  try {
    await rpc("session.restart", { session_id: id });
  } catch {
    toast(t("task.restartFailed"), "error");
  } finally {
    restarting.delete(id);
  }
}

/**
 * 任务菜单，顺序照原版 TaskActionMenuContent。侧栏（右键、行尾按钮）和标题栏的「更多」共用：
 * 归档、删除只在侧栏，重启只在标题栏（原版也是），`extra` 接在最后。
 * 任务路径和日志路径打开菜单后才去要，拿到之前这两项不能点。
 * @param {MouseEvent|{x:number,y:number}} at @param {import("../core/store.js").SessionRow} row
 * @param {{header?:boolean,extra?:(import("../core/ui.js").MenuItem|null)[]}} [options]
 */
export function taskMenu(at, row, { header = false, extra = [] } = {}) {
  const guard = (/** @type {Promise<any>} */ task) => task.catch((error) => toast(error.message, "error"));
  const archive = {
    label: t("task.archive"),
    icon: "archive",
    run: () =>
      guard(
        patchSession(row.id, { archived: true }).then(() => {
          if (activeSessionId.peek() === row.id) newDraft(row.workspace);
        }),
      ),
  };
  const pending = restarting.has(row.id);
  const restart = {
    label: pending ? t("task.restarting") : t("task.restart"),
    icon: "rotate-ccw",
    disabled: pending,
    run: () => restartTask(row.id),
  };
  /** @param {{session_file?:string|null,log_file?:string|null}} paths */
  const items = (paths) => [
    { label: row.pinned ? t("task.unpin") : t("task.pin"), icon: "pin", run: () => guard(patchSession(row.id, { pinned: !row.pinned })) },
    { label: t("task.rename"), icon: "pencil", run: () => guard(renameTask(row)) },
    ...(header ? [] : [archive]),
    {
      label: row.unread ? t("task.markRead") : t("task.markUnread"),
      icon: "circle-dot",
      run: () => guard(patchSession(row.id, { unread: !row.unread })),
    },
    ...(header ? [restart] : []),
    null,
    { label: fileManagerLabel(), icon: "folder-open", disabled: !row.workspace, run: () => reveal(row.workspace) },
    { label: t("task.copyPath"), icon: "copy", disabled: !row.workspace, run: () => copyText(row.workspace) },
    copyItem(t("task.copyTaskPath"), paths.session_file),
    copyItem(t("task.copyLogPath"), paths.log_file),
    { label: t("task.copyId"), icon: "copy", run: () => copyText(row.id) },
    { label: t("header.providerConfig"), icon: "package", run: () => openSettings("model") },
    ...extra,
    ...(header ? [] : [null, { label: t("common.delete"), icon: "trash", danger: true, run: () => guard(deleteTask(row)) }]),
  ];
  const menu = openMenu(at, items({}));
  getJson(`/api/sessions/${encodeURIComponent(row.id)}/paths`)
    .then((paths) => updateMenu(menu, items(paths)))
    .catch(() => {});
}

/** 复制一个路径的菜单项，还没有路径时不能点。 @param {string} label @param {string|null|undefined} path */
function copyItem(label, path) {
  return { label, icon: "copy", disabled: !path, run: () => path && copyText(path) };
}

/** @param {{row:import("../core/store.js").SessionRow}} props */
function TaskRow({ row }) {
  const active = activeSessionId.value === row.id;
  const running = row.status === "running" || row.status === "waiting";
  // 原版的前置标记：出错 > 未读 > 运行中 > 置顶
  const failed = !running && row.last_outcome === "error";
  const cls =
    "session-row" + (active ? " active" : "") + (row.unread ? " unread" : "") + (running ? " running" : "") + (failed ? " failed" : "");
  return html`<li
    class=${cls}
    role="button"
    tabindex="0"
    aria-current=${active ? "page" : undefined}
    onClick=${() => openSession(row.id)}
    onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
      if (e.key === "Enter" && !isComposing(e)) openSession(row.id);
    }}
    onContextMenu=${(/** @type {MouseEvent} */ e) => {
      e.preventDefault();
      taskMenu(e, row);
    }}
  >
    <span class="leading">
      ${row.pinned && !running && !row.unread && !failed ? html`<span class="pin"><${Icon} name="pin" /></span>` : html`<span class=${"dot" + (row.status === "waiting" ? " waiting" : "")}></span>`}
    </span>
    <span class="t-title">${sessionTitle(row)}</span>
    <span class="t-time">${relativeTime(row.updated_at_ms)}</span>
    <button
      class="icon-btn row-action"
      aria-label=${t("task.more")}
      onClick=${(/** @type {MouseEvent} */ e) => {
        e.stopPropagation();
        taskMenu(e, row);
      }}
    >
      <${Icon} name="ellipsis" />
    </button>
  </li>`;
}

/** @param {{rows:import("../core/store.js").SessionRow[],flat?:boolean}} props */
function TaskList({ rows, flat }) {
  const [limit, setLimit] = useState(PAGE_SIZE);
  return html`<ul class=${"project-tasks" + (flat ? " flat" : "")}>
    ${rows.slice(0, limit).map((row) => html`<${TaskRow} key=${row.id} row=${row} />`)}
    ${rows.length === 0 && sessionsLoaded.value ? html`<li class="project-empty">${t("project.noTasks")}</li>` : null}
    ${rows.length > limit
      ? html`<li><button class="show-more" onClick=${() => setLimit(limit + PAGE_SIZE)}>${t("project.showMore")}</button></li>`
      : null}
  </ul>`;
}

/**
 * 项目行：点击只切换任务区的过滤目标，不展开任务、不抢占当前对话。
 * @param {{project:import("../core/store.js").Project,selected:boolean,isDefault?:boolean}} props
 */
function ProjectRow({ project, selected, isDefault }) {
  const rows = isDefault ? tree.value.loose : tree.value.byProject.get(project.path) || [];
  const unread = !selected && rows.some((row) => row.unread);
  const label = isDefault ? t("sidebar.defaultProject") : project.label || leafOf(project.path);
  const icon = isDefault ? "messages-square" : selected ? "folder-open" : "folder";
  const select = () => {
    selectedProjectPath.value = project.path;
    // 草稿态下没有已打开的任务，切换项目时顺便把它设为新任务的落地目录。
    if (activeSessionId.peek() === null && project.path) activeWorkspace.value = project.path;
  };
  const menu = (/** @type {MouseEvent|{x:number,y:number}} */ at) => {
    /** @type {any[]} */
    const items = [{ label: t("project.newTask"), icon: "message-circle-plus", run: () => newDraft(project.path) }];
    if (isDefault) {
      openMenu(at, items);
      return;
    }
    items.push(
      {
        label: t("project.viewFiles"),
        icon: "folder-open",
        run: () => {
          activeWorkspace.value = project.path;
          openFileTree();
        },
      },
      { label: t("project.copyPath"), icon: "copy", run: () => copyText(project.path) },
      null,
      {
        label: t("project.remove"),
        icon: "trash",
        danger: true,
        disabled: project.source === "startup",
        run: async () => {
          const ok = await confirmDialog(t("project.removeTitle"), t("project.removeText", { name: label }), {
            ok: t("project.removeOk"),
            danger: true,
          });
          if (!ok) return;
          await sendJson("/api/projects", { path: project.path }, "DELETE").catch((error) => toast(error.message, "error"));
          await loadProjects();
        },
      },
    );
    openMenu(at, items);
  };
  return html`<li class="project-group">
    <div
      class=${"project-row" + (selected ? " active" : "")}
      role="button"
      tabindex="0"
      title=${isDefault ? label : project.path}
      onClick=${select}
      onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
        if (e.key === "Enter" && !isComposing(e)) select();
      }}
      onContextMenu=${(/** @type {MouseEvent} */ e) => {
        e.preventDefault();
        menu(e);
      }}
    >
      <${Icon} name=${icon} />
      <span class="project-name">${label}</span>
      ${unread ? html`<span class="project-unread"></span>` : null}
      ${isDefault
        ? null
        : html`<button
            class="icon-btn row-action"
            aria-label=${t("task.more")}
            onClick=${(/** @type {MouseEvent} */ e) => {
              e.stopPropagation();
              menu(e);
            }}
          >
            <${Icon} name="ellipsis" />
          </button>
          <button
            class="icon-btn row-action"
            aria-label=${t("project.viewFiles")}
            title=${t("project.viewFiles")}
            onClick=${(/** @type {MouseEvent} */ e) => {
              e.stopPropagation();
              activeWorkspace.value = project.path;
              openFileTree();
            }}
          >
            <${Icon} name="file" />
          </button>`}
      <button
        class="icon-btn row-action"
        aria-label=${t("project.newTask")}
        title=${t("project.newTask")}
        onClick=${(/** @type {MouseEvent} */ e) => {
          e.stopPropagation();
          newDraft(project.path);
        }}
      >
        <${Icon} name="plus" />
      </button>
    </div>
  </li>`;
}

/** 添加项目：手填路径或从子目录中选。 */
function ProjectAddDialog() {
  const [path, setPath] = useState("");
  const [dir, setDir] = useState(activeWorkspace.value);
  const [listing, setListing] = useState(/** @type {any} */ (null));
  const [status, setStatus] = useState({ text: "", tone: "" });
  const input = useRef(/** @type {HTMLInputElement|null} */ (null));
  useEffect(() => {
    input.current?.focus();
  }, []);
  useEffect(() => {
    let live = true;
    setListing(null);
    if (!dir) return;
    getJson(`/api/projects/children?${query({ path: dir })}`).then(
      (data) => live && setListing(data),
      (error) => live && setListing({ error: error.message }),
    );
    return () => {
      live = false;
    };
  }, [dir]);
  const close = () => {
    projectAddOpen.value = false;
  };
  const add = async (/** @type {string} */ target) => {
    const value = target.trim();
    if (!value) {
      setStatus({ text: t("project.pathRequired"), tone: "warning" });
      return;
    }
    setStatus({ text: t("project.adding"), tone: "" });
    const response = await fetch("/api/projects", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ path: value }),
    }).catch(() => null);
    if (!response) {
      setStatus({ text: t("project.addFailed", { error: "network" }), tone: "error" });
      return;
    }
    const body = await response.json().catch(() => ({}));
    if (response.ok) {
      await loadProjects();
      if (response.status === 201) {
        selectedProjectPath.value = body.path;
        close();
      } else setStatus({ text: body.duplicate ? t("project.duplicate") : t("project.added"), tone: "warning" });
      return;
    }
    setStatus({
      text: response.status === 400 ? t("project.badPath") : t("project.addFailed", { error: body.error || response.statusText }),
      tone: "error",
    });
  };
  const segments = dir.split("/").filter(Boolean);
  return html`<div
    class="backdrop"
    onMouseDown=${(/** @type {MouseEvent} */ e) => e.target === e.currentTarget && close()}
    onKeyDown=${(/** @type {KeyboardEvent} */ e) => e.key === "Escape" && close()}
  >
    <div class="dialog" role="dialog" aria-modal="true" style="width:560px">
      <header class="dialog-head">
        <div class="dialog-title">${t("project.addTitle")}</div>
        <button class="icon-btn" aria-label=${t("common.close")} onClick=${close}><${Icon} name="x" /></button>
      </header>
      <div class="pa-row">
        <input
          ref=${input}
          type="text"
          placeholder="/absolute/path/to/project"
          value=${path}
          onInput=${(/** @type {any} */ e) => setPath(e.currentTarget.value)}
          onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
            if (e.key === "Enter" && !isComposing(e)) add(path);
          }}
        />
        <button class="confirm-btn" onClick=${() => add(path)}>${t("project.add")}</button>
      </div>
      <div class=${"st-hint " + status.tone}>${status.text}</div>
      <div class="st-hint">${t("project.browseHint")}</div>
      <div class="pa-crumbs">
        ${segments.map(
          (segment, index) => html`<button onClick=${() => setDir("/" + segments.slice(0, index + 1).join("/"))}>
            ${segment}${index < segments.length - 1 ? " /" : ""}
          </button>`,
        )}
      </div>
      <ul id="project-add-list">
        ${listing === null ? html`<li class="pa-empty">${t("common.loading")}</li>` : null}
        ${listing?.error ? html`<li class="pa-empty">${t("project.browseFailed", { error: listing.error })}</li>` : null}
        ${listing && !listing.error && !listing.entries?.length ? html`<li class="pa-empty">${t("project.noChildren")}</li>` : null}
        ${(listing?.entries || []).map(
          (/** @type {any} */ entry) => html`<li class="pa-item" key=${entry.path}>
            <button class="pa-name" onClick=${() => setDir(entry.path)}><${Icon} name="folder" /><span>${entry.label}</span></button>
            <button class="pa-pick" onClick=${() => add(entry.path)}>${t("project.add")}</button>
          </li>`,
        )}
        ${listing?.truncated ? html`<li class="pa-empty">${t("project.truncated")}</li>` : null}
      </ul>
      <div class="confirm-actions"><button class="ghost-btn" onClick=${close}>${t("common.close")}</button></div>
    </div>
  </div>`;
}

export function Sidebar() {
  const pinned = tree.value.pinned;
  const selected = selectedProject.value;
  return html`<aside id="sidebar" style=${{ width: `${prefs.value.sidebarWidth}px`, minWidth: `${prefs.value.sidebarWidth}px` }}>
    <div class="sidebar-top-spacer" data-tauri-drag-region>
      <button class="icon-btn" title=${t("sidebar.newTask")} aria-label=${t("sidebar.newTask")} onClick=${() => newDraft()}>
        <${Icon} name="message-circle-plus" />
      </button>
    </div>
    <div class="list-header">
      <span class="title">${t("sidebar.projects")}</span>
      <button class="icon-btn" title=${t("sidebar.searchTasks")} aria-label=${t("sidebar.searchTasks")} onClick=${() => (taskSearchOpen.value = true)}>
        <${Icon} name="search" />
      </button>
      <button class="icon-btn" title=${t("project.addTitle")} aria-label=${t("project.addTitle")} onClick=${addProject}>
        <${Icon} name="folder-plus" />
      </button>
    </div>
    <ul id="session-list">
      ${projects.value.map(
        (project) =>
          html`<${ProjectRow}
            key=${project.path}
            project=${project}
            selected=${selected.source !== "default" && selected.path === project.path}
          />`,
      )}
      <${ProjectRow} key="__default__" project=${defaultProject.value} selected=${selected.source === "default"} isDefault=${true} />
      ${pinned.length
        ? html`<li class="pinned-group">
            <div class="group-label">${t("sidebar.pinned")}</div>
            <ul class="project-tasks flat">${pinned.map((row) => html`<${TaskRow} key=${row.id} row=${row} />`)}</ul>
          </li>`
        : null}
      <li class="task-section">
        <div class="list-header">
          <span class="title">
            ${t("sidebar.tasks")}<span class="task-scope" title=${selected.path}>${selectedLabel.value}</span>
          </span>
          <button
            class="icon-btn"
            title=${t("project.newTask")}
            aria-label=${t("project.newTask")}
            onClick=${() => newDraft(selected.path)}
          >
            <${Icon} name="message-circle-plus" />
          </button>
        </div>
        <${TaskList} key=${`${selected.source}:${selected.path}`} rows=${selectedTasks.value} flat=${true} />
      </li>
    </ul>
    <footer id="sidebar-footer">
      <button id="settings-open" class="icon-btn" title=${t("sidebar.settings")} aria-label=${t("sidebar.settings")} onClick=${() => openSettings()}>
        <${Icon} name="settings" />
      </button>
    </footer>
    ${projectAddOpen.value ? html`<${ProjectAddDialog} />` : null}
  </aside>`;
}


