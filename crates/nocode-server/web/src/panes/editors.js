// @ts-check
// 打开方式：顶栏和设置页的「在编辑器中打开」分体按钮（原版 WorkspaceEditorButtonGroup）、
// 预览头部的「打开」分体按钮（原版 OpenSplitButton），以及文件树、对话里文件链接的右键菜单
// 共用的「打开方式」几项（原版 FileApplicationChoices）。技能详情、文件树和预览用 revealInFileManager 在文件管理器里显示。
import { signal } from "@preact/signals";
import { useEffect, useState } from "preact/hooks";
import { getJson, query, sendJson } from "../core/api.js";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { activeWorkspace } from "../core/store.js";
import { copyText, openMenu, toast, updateMenu } from "../core/ui.js";
import { splitFileLink } from "./links.js";

/** @typedef {{id:string,name:string,icon:string|null}} Editor */
/** @typedef {{id:string,name:string,is_default:boolean,icon:string|null}} FileApp */
/** @typedef {import("../core/ui.js").MenuItem} MenuItem */

const STORE_KEY = "nocode-last-editor-id";
/** 文件管理器排最前（原版 PINNED_OPEN_WITH_EDITOR_IDS）。 */
const PINNED = ["finder", "qspace", "qspace-pro", "explorer"];
/** 系统文件管理器的编辑器 id。 */
const FILE_MANAGERS = ["finder", "explorer"];
const MENU_WIDTH = 176;
/** 「打开方式」直接列几个应用，其余放进「更多打开方式」（原版 FileApplicationChoices）。 */
const DIRECT_APPS = 3;

const editors = signal(/** @type {Editor[]} */ ([]));
const selectedId = signal(readSelected());
/** 正在查的编辑器列表，同时要的共用一次请求。 @type {Promise<Editor[]>|null} */
let loadingEditors = null;

function readSelected() {
  try {
    return localStorage.getItem(STORE_KEY);
  } catch {
    return null;
  }
}

/** @param {Editor[]} list */
function sorted(list) {
  const pinned = PINNED.flatMap((id) => list.filter((editor) => editor.id === id));
  return [...pinned, ...list.filter((editor) => !PINNED.includes(editor.id))];
}

/** 装了的编辑器，文件管理器排最前。查到过就不再查。 @returns {Promise<Editor[]>} */
function loadEditors() {
  if (editors.peek().length) return Promise.resolve(editors.peek());
  loadingEditors ??= getJson("/api/editors").then(
    (list) => {
      loadingEditors = null;
      editors.value = sorted(list);
      return editors.peek();
    },
    (error) => {
      loadingEditors = null;
      throw error;
    },
  );
  return loadingEditors;
}

/** 在访达 / 资源管理器里显示文件。没有可用的文件管理器或打开失败时返回 false。 @param {string} path */
export async function revealInFileManager(path) {
  try {
    const manager = (await loadEditors()).find((editor) => FILE_MANAGERS.includes(editor.id));
    if (!manager) return false;
    await sendJson("/api/editors/open", { editor: manager.id, path });
    return true;
  } catch {
    return false;
  }
}

/** 在文件管理器里显示，打不开时提示。 @param {string} path */
export async function reveal(path) {
  if (!(await revealInFileManager(path))) toast(t("files.openFailed"), "error");
}

/** 「在 Finder 中打开」按平台的叫法（原版 getFileManagerLabel）。 */
export function fileManagerLabel() {
  if (/Mac|iPhone|iPad/.test(navigator.platform)) return t("files.revealInFinder");
  if (/Win/.test(navigator.platform)) return t("files.revealInExplorer");
  return t("files.revealInFileManager");
}

/** 能打开这个文件的应用：macOS 是系统关联的应用，别的平台是装了的编辑器。 @param {string} path @returns {Promise<FileApp[]>} */
function fileApps(path) {
  return getJson(`/api/editors/apps?${query({ path })}`);
}

/** 用 `fileApps` 给的应用打开文件，不给 `app` 就用系统默认应用；打不开时提示。 @param {string} path @param {string} [app] */
async function openFileIn(path, app) {
  try {
    await sendJson("/api/editors/open-with", app ? { path, app } : { path });
  } catch {
    toast(t("files.openFileFailed"), "error");
  }
}

/** 用装了的编辑器打开文件或目录。选过的下次默认用，打开失败也记住；失败时抛出服务端给的原因。 @param {Editor} editor @param {string} path */
async function openInEditor(editor, path) {
  selectedId.value = editor.id;
  try {
    localStorage.setItem(STORE_KEY, editor.id);
  } catch {
    // 存不了就只在这次运行里生效
  }
  await sendJson("/api/editors/open", { editor: editor.id, path });
}

/** 顶栏、设置页的按钮用：打不开时提示服务端给的原因。 @param {Editor} editor @param {string} path */
function openWith(editor, path) {
  openInEditor(editor, path).catch((error) => toast(/** @type {Error} */ (error).message, "error"));
}

/**
 * 「打开方式」那几项（原版 FileApplicationChoices）：直接列前三个，其余放进「更多打开方式」。
 * 文件列能打开它的应用，默认应用排最前、写成「在 X 中打开」；列表里没有默认应用时（Windows 和 Linux 列的是编辑器）
 * 再给「使用默认应用打开」。目录列装了的编辑器，文件管理器排最前，选了记住，顶栏的按钮下次默认用它。
 * 服务端不认这个路径（不在打开的工作区里、已经删了）时返回 null：那样打不开，也没法在文件管理器里显示。
 * @param {string} path 绝对路径 @param {boolean} isDir @param {{x:number,y:number}} at 「更多打开方式」在这里打开
 * @returns {Promise<MenuItem[]|null>}
 */
async function openWithChoices(path, isDir, at) {
  /** @type {MenuItem[]} */
  let choices;
  /** @type {MenuItem[]} */
  let fallback = [];
  try {
    // 目录也问一下：服务端认这个路径才列编辑器（目录给的应用列表是空的）
    const apps = [...(await fileApps(path))].sort((left, right) => Number(right.is_default) - Number(left.is_default));
    if (isDir) {
      choices = (await loadEditors()).map((editor) => ({
        label: editor.name,
        image: editor.icon ?? undefined,
        icon: "app-window",
        run: () => openInEditor(editor, path).catch(() => toast(t("files.openFailed"), "error")),
      }));
    } else {
      choices = apps.map((app) => ({
        label: app.is_default ? t("files.openInApplication", { application: app.name }) : app.name,
        image: app.icon ?? undefined,
        icon: "app-window",
        run: () => openFileIn(path, app.id),
      }));
      if (!apps.some((app) => app.is_default)) {
        fallback = [{ label: t("files.openDefaultApp"), icon: "external-link", run: () => openFileIn(path) }];
      }
    }
  } catch {
    return null;
  }
  const rest = choices.slice(DIRECT_APPS);
  return [
    ...choices.slice(0, DIRECT_APPS),
    ...(rest.length ? [{ label: t("files.moreOpenWith"), icon: "ellipsis", run: () => openMenu(at, rest) }] : []),
    ...fallback,
  ];
}

/**
 * 打开带「打开方式」的菜单。应用要现查：先显示「加载中」，查到了换上（原版 FileApplicationChoices 的 loading）。
 * @param {{x:number,y:number}} at @param {string} path 绝对路径 @param {boolean} isDir
 * @param {(choices:MenuItem[],openable:boolean)=>(MenuItem|null)[]} build 整个菜单，`choices` 放在它该在的位置；
 *   `openable` 是服务端认这个路径（查的时候先当它认）
 */
export function openWithMenu(at, path, isDir, build) {
  const menu = openMenu(at, build([{ label: t("common.loading"), icon: "loader", disabled: true }], true));
  openWithChoices(path, isDir, at).then((choices) => updateMenu(menu, build(choices ?? [], choices !== null)));
}

/**
 * 对话里文件链接的右键菜单（原版 MessageFileLink）：打开、打开方式、在文件管理器中打开、复制绝对路径、复制相对路径。
 * 原版还有「另存为」，没做。链接是相对工作区的路径或绝对路径，可能带 `:行号`；以 `/` 结尾的是目录。
 * @param {MouseEvent} e @param {string} link @param {()=>void} open 和点这个链接一样
 */
export function fileLinkMenu(e, link, open) {
  const workspace = activeWorkspace.peek().replace(/\/+$/, "");
  const { path } = splitFileLink(link);
  if (!path || (!path.startsWith("/") && !workspace)) return;
  e.preventDefault();
  const isDir = path.length > 1 && path.endsWith("/");
  const bare = path.replace(/\/+$/, "") || path;
  const absolute = bare.startsWith("/") ? bare : `${workspace}/${bare.replace(/^(\.\/)+/, "")}`;
  const relative = workspace && absolute.startsWith(`${workspace}/`) ? absolute.slice(workspace.length + 1) : null;
  openWithMenu({ x: e.clientX, y: e.clientY }, absolute, isDir, (choices, openable) => [
    { label: t("files.open"), icon: isDir ? "folder-open" : "panel-right", run: open },
    ...choices,
    ...(openable ? [null, { label: fileManagerLabel(), icon: "folder-open", run: () => reveal(absolute) }] : []),
    null,
    { label: t("files.copyAbsolute"), icon: "copy", run: () => copyText(absolute) },
    ...(relative ? [{ label: t("files.copyRelative"), icon: "copy", run: () => copyText(relative) }] : []),
  ]);
}

/** @param {{path?:string}} props 缺省打开当前项目。 */
export function EditorButton({ path } = {}) {
  useEffect(() => {
    loadEditors().catch(() => {});
  }, []);
  const list = editors.value;
  const selected = list.find((editor) => editor.id === selectedId.value) ?? list[0];
  const target = path ?? activeWorkspace.value;
  if (!selected || !target) return null;
  const label = t("header.openInEditor", { editor: selected.name });
  const pick = (/** @type {MouseEvent} */ e) => {
    const box = /** @type {HTMLElement} */ (e.currentTarget).getBoundingClientRect();
    openMenu(
      { x: box.right - MENU_WIDTH, y: box.bottom + 4 },
      list.map((editor) => ({
        label: editor.name,
        image: editor.icon ?? undefined,
        icon: "folder-open",
        checked: editor.id === selected.id,
        run: () => openWith(editor, target),
      })),
    );
  };
  return html`<div class="editor-group">
    <button class="editor-open" title=${label} aria-label=${label} onClick=${() => openWith(selected, target)}>
      ${selected.icon ? html`<img class="editor-icon" src=${selected.icon} alt="" />` : html`<${Icon} name="folder-open" />`}
    </button>
    <button class="editor-pick" title=${t("header.selectOpenApp")} aria-label=${t("header.selectOpenApp")} onClick=${pick}>
      <${Icon} name="chevron-down" />
    </button>
  </div>`;
}

/**
 * 预览头部的「打开」分体按钮（原版 OpenSplitButton 的 openDefaultOnPrimary）：主按钮用默认应用打开，
 * 认得默认应用时带它的图标、提示「在 X 中打开」，否则提示「使用默认应用打开」；
 * 下拉是打开方式、在文件管理器中打开、复制路径（原版还有「另存为」，没做）。服务端查不了这个文件时不显示。
 * @param {{path:string,relative?:string|null}} props `path` 是绝对路径；给了 `relative` 才有「复制相对路径」
 */
export function OpenFileButton({ path, relative }) {
  const [apps, setApps] = useState(/** @type {FileApp[]|false} */ ([]));
  useEffect(() => {
    let live = true;
    setApps([]);
    fileApps(path).then(
      (list) => live && setApps(list),
      () => live && setApps(false),
    );
    return () => {
      live = false;
    };
  }, [path]);
  if (apps === false) return null;
  const app = apps.find((entry) => entry.is_default) ?? null;
  const title = app ? t("files.openInApplication", { application: app.name }) : t("files.openDefaultApp");
  const pick = (/** @type {MouseEvent} */ e) => {
    const box = /** @type {HTMLElement} */ (e.currentTarget).getBoundingClientRect();
    openWithMenu({ x: box.right - MENU_WIDTH, y: box.bottom + 4 }, path, false, (choices) => [
      ...choices,
      ...(choices.length ? [null] : []),
      { label: fileManagerLabel(), icon: "folder-open", run: () => reveal(path) },
      { label: t("files.copyAbsolute"), icon: "copy", run: () => copyText(path) },
      ...(relative ? [{ label: t("files.copyRelative"), icon: "copy", run: () => copyText(relative) }] : []),
    ]);
  };
  return html`<div class="editor-group open-file">
    <button class="editor-open" title=${title} aria-label=${title} onClick=${() => openFileIn(path, app?.id)}>
      ${app?.icon ? html`<img class="editor-icon" src=${app.icon} alt="" />` : html`<${Icon} name="external-link" />`}
      <span>${t("files.open")}</span>
    </button>
    <button class="editor-pick" title=${t("header.selectOpenApp")} aria-label=${t("header.selectOpenApp")} onClick=${pick}>
      <${Icon} name="chevron-down" />
    </button>
  </div>`;
}
