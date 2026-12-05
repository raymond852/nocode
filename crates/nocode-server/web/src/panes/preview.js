// @ts-check
// 只读文件查看：代码、Markdown 渲染/源码、图片和 SVG。
import { useEffect, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { getJson, query } from "../core/api.js";
import { activeWorkspace } from "../core/store.js";
import { copyText } from "../core/ui.js";
import { StaticMarkdown } from "../chat/markdown.js";
import { langOf } from "../chat/highlight.js";
import { composerApi } from "../composer/composer.js";
import { fileMention } from "../composer/mentions.js";
import { CodeLines } from "./code.js";
import { OpenFileButton } from "./editors.js";
import { openFileTree } from "./links.js";
import { fsRevision } from "./watch.js";

const PAGE_BYTES = 1024 * 1024;

/** 绝对路径 → 工作区相对路径。 @param {string} workspace @param {string} path */
function relative(workspace, path) {
  const prefix = workspace.endsWith("/") ? workspace : `${workspace}/`;
  return path.startsWith(prefix) ? path.slice(prefix.length) : path;
}

/** @param {{tab:import("./links.js").PaneTab}} props */
export function PreviewPane({ tab }) {
  const workspace = activeWorkspace.value;
  const path = relative(workspace, tab.path || "");
  const [file, setFile] = useState(/** @type {any} */ (null));
  const [error, setError] = useState(/** @type {string|null} */ (null));
  const [raw, setRaw] = useState(false);
  useEffect(() => {
    let live = true;
    getJson(`/api/workspace/file?${query({ workspace, path, offset: 0, length: PAGE_BYTES })}`).then(
      (data) => {
        if (!live) return;
        setFile(data);
        setError(null);
      },
      (failure) => live && setError(failure.message),
    );
    return () => {
      live = false;
    };
  }, [workspace, path, fsRevision.value]);
  const loadMore = async () => {
    try {
      const data = await getJson(
        `/api/workspace/file?${query({ workspace, path, offset: file.next_offset, length: PAGE_BYTES })}`,
      );
      setFile({ ...file, content: file.content + data.content, next_offset: data.next_offset });
    } catch (failure) {
      setError(/** @type {Error} */ (failure).message);
    }
  };
  if (error) return html`<div class="pane-hint error">${t("preview.failed")} ${error}</div>`;
  if (!file) return html`<div class="pane-hint">${t("common.loading")}</div>`;
  const text = file.kind !== "binary" && file.kind !== "image";
  const isMarkdown = text && /\.(md|markdown|mdx)$/i.test(path);
  const isSvg = text && /\.svg$/i.test(path);
  const more = text && file.total > file.next_offset;
  // 工作区里的文件才能在文件树里定位；打开方式由服务端判断能不能打开
  const absolute = (tab.path || "").startsWith("/");
  const inside = !absolute || path !== tab.path;
  const full = absolute ? tab.path || "" : `${workspace.replace(/\/+$/, "")}/${path}`;
  const head = html`<div class="preview-head">
    <span class="preview-path" title=${path}>${path}</span>
    ${inside
      ? html`<button class="icon-btn" title=${t("files.revealInTree")} aria-label=${t("files.revealInTree")} onClick=${openFileTree}><${Icon} name="list-tree" /></button>`
      : null}
    ${isMarkdown || isSvg
      ? html`<div class="seg small">
          <button class=${raw ? "" : "active"} onClick=${() => setRaw(false)}>${t("preview.rendered")}</button>
          <button class=${raw ? "active" : ""} onClick=${() => setRaw(true)}>${t("preview.source")}</button>
        </div>`
      : null}
    <button class="ghost-btn small" onClick=${() => composerApi.insertMention(fileMention(path))}>${t("files.addToChat")}</button>
    ${text ? html`<button class="ghost-btn small" onClick=${() => copyText(file.content)}>${t("md.copy")}</button>` : null}
    <${OpenFileButton} path=${full} relative=${inside ? path : null} />
  </div>`;
  if (file.kind === "binary") {
    return html`<div class="preview-pane">${head}<div class="pane-hint">${t("preview.unavailable")}</div></div>`;
  }
  if (file.kind === "image") {
    return html`<div class="preview-pane">
      ${head}
      <div class="preview-scroll">
        <div class="preview-image"><img src=${`data:${file.mime};base64,${file.data_base64}`} alt=${path} /></div>
      </div>
    </div>`;
  }
  return html`<div class="preview-pane">
    ${head}
    <div class="preview-scroll">
      ${isMarkdown && !raw
        ? html`<${StaticMarkdown} source=${file.content} class="msg-assistant preview-md" />`
        : isSvg && !raw
          ? html`<div class="preview-image"><img src=${`data:image/svg+xml;charset=utf-8,${encodeURIComponent(file.content)}`} alt=${path} /></div>`
          : html`<${CodeLines} text=${file.content} lang=${langOf(path)} numbered=${true} limit=${200000} highlightLine=${tab.line} />`}
      ${more ? html`<button class="link-btn" onClick=${loadMore}>${t("preview.loadMore", { size: Math.round(file.total / 1024) })}</button>` : null}
    </div>
  </div>`;
}
