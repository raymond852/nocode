// @ts-check
// 文件树：懒加载目录，Git 状态着色，搜索走索引接口。展开的目录按工作区记住，切过来时定位到最近激活的预览；
// 展开的目录行粘在顶上，滚到深处也看得出在哪个目录里（原版 WorkspaceFileTreeStickyFolders，这里只用 CSS）。
import { batch, signal } from "@preact/signals";
import { useEffect, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { getJson, query } from "../core/api.js";
import { activeWorkspace } from "../core/store.js";
import { copyText } from "../core/ui.js";
import { composerApi } from "../composer/composer.js";
import { fileMention } from "../composer/mentions.js";
import { fileManagerLabel, openWithMenu, reveal } from "./editors.js";
import { activePreviewPath, openFile } from "./links.js";
import { fsRevision } from "./watch.js";

/** @typedef {{name:string,path:string,is_dir:boolean}} Entry */
/** @typedef {{expanded:Set<string>,selected:string|null}} TreeState */
/** @typedef {"nearest"|"center"} Align */

/** 和 `.tree-row` 的高度一致：粘住的目录行按层级往下错开这么多。 */
const ROW_HEIGHT = 26;
/** @type {TreeState} */
const EMPTY_TREE = { expanded: new Set(), selected: null };

/** 每个工作区展开了哪些目录、选中哪一行，切走再回来还在。 */
const trees = signal(/** @type {Record<string,TreeState>} */ ({}));
/** 等着滚进视野的行：定位时设上，目录都加载完、行滚过去以后清掉。 */
const pendingScroll = signal(/** @type {{workspace:string,path:string,align:Align}|null} */ (null));
/** 正在加载的目录数。降到 0 时 `treeSettled` 加一：上面的目录后加载完会把行挤下去，等都稳定了再滚。 */
let loadingDirs = 0;
const treeSettled = signal(0);

/** @param {string} workspace */
function treeOf(workspace) {
  return trees.value[workspace] || EMPTY_TREE;
}

/** @param {string} workspace @param {(tree:TreeState)=>TreeState} update */
function updateTree(workspace, update) {
  trees.value = { ...trees.peek(), [workspace]: update(trees.peek()[workspace] || EMPTY_TREE) };
}

/** @param {string} workspace @param {string} path */
function toggleDir(workspace, path) {
  batch(() => {
    updateTree(workspace, (tree) => {
      const expanded = new Set(tree.expanded);
      if (!expanded.delete(path)) expanded.add(path);
      return { expanded, selected: path };
    });
    // 用户自己动了树，没滚完的定位就不再抢滚动条
    pendingScroll.value = null;
  });
}

/** @param {string} workspace @param {string} path */
function showFile(workspace, path) {
  batch(() => {
    updateTree(workspace, (tree) => ({ ...tree, selected: path }));
    openFile(path);
  });
}

/**
 * 定位到一行（原版 WorkspaceFileTree 的定位）：展开祖先目录（`self` 时连它自己），选中它，
 * 渲染出来后滚进视野。路径被忽略或已删除时，加载到缺的那一层就静默停下（见 `Directory`）。
 * @param {string} workspace @param {string} path @param {{self?:boolean,align?:Align}} [options]
 */
function locate(workspace, path, { self = false, align = "nearest" } = {}) {
  const parts = path.split("/");
  const dirs = parts.slice(0, self ? parts.length : -1).map((_, index) => parts.slice(0, index + 1).join("/"));
  batch(() => {
    updateTree(workspace, (tree) => ({ expanded: new Set([...tree.expanded, ...dirs]), selected: path }));
    pendingScroll.value = { workspace, path, align };
  });
}

/**
 * 把一行滚进视野。位置按它外面那层 div 算：粘住的目录行量出来的是粘住的位置。
 * 滚到上面时让开它上面粘着的那几层祖先目录。
 * @param {HTMLElement} scroller @param {HTMLElement} row @param {Align} align
 */
function scrollToRow(scroller, row, align) {
  const holder = /** @type {HTMLElement} */ (row.parentElement);
  const top = holder.getBoundingClientRect().top - scroller.getBoundingClientRect().top + scroller.scrollTop;
  const stuck = Number(row.dataset.depth || 0) * ROW_HEIGHT;
  if (align === "center") scroller.scrollTop = top - (scroller.clientHeight - ROW_HEIGHT) / 2;
  else if (top - stuck < scroller.scrollTop) scroller.scrollTop = top - stuck;
  else if (top + ROW_HEIGHT > scroller.scrollTop + scroller.clientHeight) scroller.scrollTop = top + ROW_HEIGHT - scroller.clientHeight;
}

/** 预览标签里的路径换成文件树的相对路径；不在工作区里返回 null。 @param {string} workspace @param {string} path */
function treePath(workspace, path) {
  const root = workspace.replace(/\/+$/, "");
  const rel = path.startsWith("/") ? (path.startsWith(`${root}/`) ? path.slice(root.length + 1) : "") : path.replace(/^\.\//, "");
  return rel && !rel.split("/").some((part) => !part || part === "." || part === "..") ? rel : null;
}

/** @param {string} workspace @param {string} path */
function fullPath(workspace, path) {
  return `${workspace.replace(/\/+$/, "")}/${path}`;
}

/**
 * 右键菜单，顺序照原版。「打开」和点这一行一样。「打开方式」要现查（见 `openWithMenu`）：
 * 文件列能打开它的应用，文件夹列装了的编辑器。
 * @param {string} workspace @param {Entry} entry @param {MouseEvent} e @param {()=>void} open
 */
function entryMenu(workspace, entry, e, open) {
  e.preventDefault();
  const path = fullPath(workspace, entry.path);
  openWithMenu({ x: e.clientX, y: e.clientY }, path, entry.is_dir, (choices) => [
    { label: t("files.open"), icon: entry.is_dir ? "folder-open" : "panel-right", run: open },
    ...choices,
    null,
    { label: fileManagerLabel(), icon: "folder-open", run: () => reveal(path) },
    { label: t("files.copyAbsolute"), icon: "copy", run: () => copyText(path) },
    { label: t("files.copyRelative"), icon: "copy", run: () => copyText(entry.path) },
    null,
    { label: t("files.addToChat"), icon: "message-circle-plus", run: () => composerApi.insertMention(fileMention(entry.path, entry.is_dir)) },
  ]);
}

/** 拖进输入框变成文件 chip；拖到别处是它的 markdown 写法。 @param {DragEvent} e @param {Entry} entry */
function startDrag(e, entry) {
  const { markdown } = fileMention(entry.path, entry.is_dir);
  e.dataTransfer?.setData("application/x-nocode-mention", markdown);
  e.dataTransfer?.setData("text/plain", markdown);
}

/** @param {{workspace:string,dir:string,depth:number,changes:Map<string,string>}} props */
function Directory({ workspace, dir, depth, changes }) {
  const [entries, setEntries] = useState(/** @type {Entry[]|null} */ (null));
  const [error, setError] = useState(/** @type {string|null} */ (null));
  useEffect(() => {
    let live = true;
    loadingDirs++;
    getJson(`/api/workspace/tree?${query({ workspace, dir })}`)
      .then(
        (data) => {
          if (!live) return;
          setEntries(data.entries || []);
          setError(null);
        },
        (failure) => live && setError(failure.message),
      )
      .finally(() => {
        if (!--loadingDirs) treeSettled.value++;
      });
    return () => {
      live = false;
    };
  }, [workspace, dir, fsRevision.value]);
  // 定位的路径在这一层断了（被忽略、已删除、读不了）就停下
  useEffect(() => {
    const pending = pendingScroll.peek();
    if (!pending || pending.workspace !== workspace || !(entries || error)) return;
    const prefix = dir ? `${dir}/` : "";
    if (!pending.path.startsWith(prefix)) return;
    const next = prefix + pending.path.slice(prefix.length).split("/")[0];
    if (error || !entries?.some((entry) => entry.path === next)) pendingScroll.value = null;
  }, [entries, error]);
  if (error) return html`<div class="pane-hint error" style=${{ paddingLeft: `${depth * 14 + 12}px` }}>${error}</div>`;
  if (!entries) return html`<div class="pane-hint" style=${{ paddingLeft: `${depth * 14 + 12}px` }}>${t("common.loading")}</div>`;
  return entries.map((entry) => html`<${TreeNode} key=${entry.path} workspace=${workspace} entry=${entry} depth=${depth} changes=${changes} />`);
}

/** @param {{workspace:string,entry:Entry,depth:number,changes:Map<string,string>}} props */
function TreeNode({ workspace, entry, depth, changes }) {
  const tree = treeOf(workspace);
  const open = entry.is_dir && tree.expanded.has(entry.path);
  const change = changes.get(entry.path);
  const dirty = entry.is_dir && !change && [...changes.keys()].some((path) => path.startsWith(`${entry.path}/`));
  // 展开的目录行粘在顶上，按层级往下错开，深的压在浅的下面
  const style = { paddingLeft: `${depth * 14 + 8}px`, ...(open ? { top: `${depth * ROW_HEIGHT}px`, zIndex: 100 - depth } : {}) };
  const activate = () => (entry.is_dir ? toggleDir(workspace, entry.path) : showFile(workspace, entry.path));
  return html`<div>
    <button
      class=${"tree-row" + (entry.is_dir ? " dir" : "") + (open ? " open" : "") + (tree.selected === entry.path ? " selected" : "")}
      style=${style}
      data-path=${entry.path}
      data-depth=${depth}
      aria-expanded=${entry.is_dir ? open : undefined}
      draggable="true"
      onDragStart=${(/** @type {DragEvent} */ e) => startDrag(e, entry)}
      onClick=${activate}
      onContextMenu=${(/** @type {MouseEvent} */ e) => entryMenu(workspace, entry, e, activate)}
    >
      <${Icon} name=${entry.is_dir ? (open ? "folder-open" : "folder") : "file"} />
      <span class=${"tree-name " + (change || (dirty ? "modified" : ""))}>${entry.name}</span>
      ${change || dirty ? html`<span class="tree-dot"></span>` : null}
    </button>
    ${open ? html`<div class="tree-children"><${Directory} workspace=${workspace} dir=${entry.path} depth=${depth + 1} changes=${changes} /></div>` : null}
  </div>`;
}

export function FilesPane() {
  const workspace = activeWorkspace.value;
  const [q, setQ] = useState("");
  const [results, setResults] = useState(/** @type {Entry[]|null} */ (null));
  const [changes, setChanges] = useState(/** @type {Map<string,string>} */ (new Map()));
  const scroller = useRef(/** @type {HTMLDivElement|null} */ (null));
  const preview = activePreviewPath.value;
  const pending = pendingScroll.value;
  // 只在有待定位的行时跟着目录加载重画
  const settled = pending ? treeSettled.value : 0;
  useEffect(() => {
    let live = true;
    getJson(`/api/git/status?${query({ workspace })}`).then(
      (data) => {
        if (live) setChanges(new Map((data.files || []).map((/** @type {any} */ file) => [file.path, file.kind])));
      },
      () => live && setChanges(new Map()),
    );
    return () => {
      live = false;
    };
  }, [workspace, fsRevision.value]);
  useEffect(() => {
    const needle = q.trim();
    if (!needle) {
      setResults(null);
      return;
    }
    let live = true;
    const timer = setTimeout(() => {
      getJson(`/api/workspace/files?${query({ workspace, q: needle, limit: 100 })}`).then(
        (data) => live && setResults(data.entries || []),
        () => live && setResults([]),
      );
    }, 120);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [q, workspace]);
  // 切过来（面板挂载）时定位到最近激活的预览（原版 activePreviewPath）
  useEffect(() => {
    const path = preview && treePath(workspace, preview);
    if (path) locate(workspace, path);
    return () => {
      pendingScroll.value = null;
    };
  }, [workspace, preview]);
  // 行渲染出来就滚过去；还有目录在加载就等下一次稳定再滚一遍，那时才算定位完
  useEffect(() => {
    if (!pending || pending.workspace !== workspace) return;
    const frame = requestAnimationFrame(() => {
      const node = scroller.current;
      const row = node?.querySelector(`.tree-row[data-path="${CSS.escape(pending.path)}"]`);
      if (!node || !(row instanceof HTMLElement)) return;
      scrollToRow(node, row, pending.align);
      if (!loadingDirs) pendingScroll.value = null;
    });
    return () => cancelAnimationFrame(frame);
  }, [pending, settled, workspace]);
  /** 搜索结果里点目录：清空搜索，在树里定位并展开它（原版滚到正中）。 @param {string} path */
  const revealDir = (path) => {
    setQ("");
    locate(workspace, path, { self: true, align: "center" });
  };
  return html`<div class="files-pane">
    <input class="git-find" type="text" placeholder=${t("files.search")} value=${q} onInput=${(/** @type {any} */ e) => setQ(e.currentTarget.value)} />
    <div class="tree-scroll" ref=${scroller}>
      ${results
        ? results.length
          ? results.map((entry) => {
              const activate = () => (entry.is_dir ? revealDir(entry.path) : showFile(workspace, entry.path));
              return html`<button
                key=${entry.path}
                class="tree-row"
                draggable="true"
                onDragStart=${(/** @type {DragEvent} */ e) => startDrag(e, entry)}
                onClick=${activate}
                onContextMenu=${(/** @type {MouseEvent} */ e) => entryMenu(workspace, entry, e, activate)}
              >
                <${Icon} name=${entry.is_dir ? "folder" : "file"} /><span class="tree-name">${entry.path}</span>
              </button>`;
            })
          : html`<div class="pane-hint">${t("files.noResults")}</div>`
        : html`<${Directory} workspace=${workspace} dir="" depth=${0} changes=${changes} />`}
    </div>
  </div>`;
}
