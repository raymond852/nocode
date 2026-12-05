// @ts-check
// Markdown：marked + DOMPurify + highlight.js。流式时只重新解析尾块。
import { effect } from "@preact/signals";
import { useEffect, useRef, useState } from "preact/hooks";
import { marked } from "marked";
import DOMPurify from "dompurify";
import { html, memo } from "../core/html.js";
import { copyText } from "../core/ui.js";
import { t } from "../core/i18n.js";
import { escapeHtml, highlightAll, highlightSync, normalizeLang } from "./highlight.js";
import { fileLinkMenu } from "../panes/editors.js";
import { openFileLink } from "../panes/links.js";

/** 中日韩字符或全角标点：CommonMark 的左右侧规则在这些字符旁边会让 `**` 失效。 */
const CJK = /[　-〿぀-ヿ㐀-鿿가-힯＀-￯]/;

marked.use({
  gfm: true,
  breaks: false,
  tokenizer: {
    emStrong(src) {
      const match = /^\*\*(?=\S)([^\n]*?\S)\*\*(?!\*)/.exec(src);
      if (!match) return false;
      const inner = match[1];
      const following = src[match[0].length] || "";
      if (!CJK.test(inner[inner.length - 1]) && !CJK.test(following)) return false;
      return {
        type: "strong",
        raw: match[0],
        text: inner,
        tokens: this.lexer.inlineTokens(inner),
      };
    },
  },
  renderer: {
    code({ text, lang }) {
      const language = normalizeLang(lang || "");
      const body = highlightSync(text, language);
      const label = (lang || "text").split(/\s/)[0];
      return (
        `<div class="codeblock"><div class="code-head"><span class="lang">${escapeHtml(label)}</span>` +
        `<span class="code-actions"><button type="button" class="code-wrap">${t("md.wrap")}</button>` +
        `<button type="button" class="code-copy">${t("md.copy")}</button></span></div>` +
        `<pre><code class="hljs" data-lang="${escapeHtml(language)}">${body}</code></pre></div>`
      );
    },
    link({ href, title, tokens }) {
      const text = this.parser.parseInline(tokens);
      const titleAttr = title ? ` title="${escapeHtml(title)}"` : "";
      if (/^(https?:|mailto:)/i.test(href)) {
        return `<a href="${escapeHtml(href)}"${titleAttr} target="_blank" rel="noopener noreferrer">${text}</a>`;
      }
      if (/^[a-z][a-z0-9+.-]*:/i.test(href) && !href.startsWith("file:")) return text;
      return `<a href="#" data-file-link="${escapeHtml(href.replace(/^file:\/\//, ""))}"${titleAttr}>${text}</a>`;
    },
    // 远程图片不自动加载（桌面端 CSP 也会拦）：回复里的图片地址能把对话内容带到任意主机，
    // 改成链接，由用户决定要不要打开。data: 等内联图片照常走默认渲染
    image({ href, title, text, tokens }) {
      if (!/^https?:/i.test(href)) return false;
      const label = tokens ? this.parser.parseInline(tokens, this.parser.textRenderer) : text;
      const titleAttr = title ? ` title="${escapeHtml(title)}"` : "";
      return `<a href="${escapeHtml(href)}"${titleAttr} target="_blank" rel="noopener noreferrer">${label || escapeHtml(href)}</a>`;
    },
    table(token) {
      const rendered = marked.Renderer.prototype.table.call(this, token);
      return `<div class="md-table">${rendered}</div>`;
    },
  },
});

/** @param {any[]} tokens */
function renderTokens(tokens) {
  const raw = /** @type {string} */ (marked.parser(tokens));
  return DOMPurify.sanitize(raw, { ADD_ATTR: ["target", "data-file-link", "data-lang"] });
}

/** 增量解析器：已完结的块不再碰。 */
class BlockStream {
  constructor() {
    this.offset = 0;
    /** @type {{key:number,html:string}[]} */
    this.done = [];
    this.consumed = "";
  }

  /** @param {string} text */
  update(text) {
    if (!text.startsWith(this.consumed)) {
      this.offset = 0;
      this.done = [];
      this.consumed = "";
    }
    const tail = text.slice(this.offset);
    const tokens = marked.lexer(tail);
    // 最后一个 token 可能还在增长；前面的都已被后续内容封口
    for (const token of tokens.slice(0, -1)) {
      if (token.type !== "space") {
        const rendered = renderTokens(withLinks([token], tokens));
        this.done.push({ key: this.done.length, html: rendered });
      }
      this.offset += token.raw.length;
    }
    this.consumed = text.slice(0, this.offset);
    const last = tokens[tokens.length - 1];
    const blocks = [...this.done];
    if (last && last.type !== "space") {
      blocks.push({ key: this.done.length, html: renderTokens(withLinks([last], tokens)) });
    }
    return blocks;
  }
}

/** @param {any[]} slice @param {any} tokens */
function withLinks(slice, tokens) {
  /** @type {any} */ (slice).links = tokens.links;
  return slice;
}

/** @type {any} */
const Block = memo(function Block(/** @type {{html:string}} */ { html: rendered }) {
  const ref = useRef(/** @type {HTMLDivElement|null} */ (null));
  useEffect(() => {
    if (ref.current) highlightAll(ref.current);
  }, [rendered]);
  return html`<div class="md-block" ref=${ref} dangerouslySetInnerHTML=${{ __html: rendered }}></div>`;
});

/** 代码块复制 / 折行 / 文件链接：事件委托。 @param {MouseEvent} e */
function onMarkdownClick(e) {
  const target = /** @type {HTMLElement} */ (e.target);
  const copy = target.closest(".code-copy");
  if (copy) {
    const code = copy.closest(".codeblock")?.querySelector("pre code")?.textContent || "";
    copyText(code);
    return;
  }
  const wrap = target.closest(".code-wrap");
  if (wrap) {
    wrap.closest(".codeblock")?.classList.toggle("wrap");
    return;
  }
  const link = /** @type {HTMLElement|null} */ (target.closest("[data-file-link]"));
  if (link) {
    e.preventDefault();
    openFileLink(link.dataset.fileLink || "");
  }
}

/** 文件链接的右键菜单：打开方式、复制路径（见 `fileLinkMenu`）。 @param {MouseEvent} e */
function onMarkdownContextMenu(e) {
  const link = /** @type {HTMLElement|null} */ (/** @type {HTMLElement} */ (e.target).closest("[data-file-link]"));
  if (!link) return;
  const target = link.dataset.fileLink || "";
  fileLinkMenu(e, target, () => openFileLink(target));
}

/**
 * 流式 Markdown。`text` 变化时按帧合并，只重建尾块。
 * @param {{text:import("@preact/signals").Signal<string>,class?:string}} props
 */
export function Markdown({ text, class: extra }) {
  const stream = useRef(/** @type {BlockStream|null} */ (null));
  if (!stream.current) stream.current = new BlockStream();
  const [blocks, setBlocks] = useState(() => /** @type {BlockStream} */ (stream.current).update(text.peek()));
  useEffect(() => {
    let frame = 0;
    let timer = 0;
    const flush = () => {
      frame = 0;
      clearTimeout(timer);
      timer = 0;
      setBlocks(/** @type {BlockStream} */ (stream.current).update(text.peek()));
    };
    const dispose = effect(() => {
      void text.value;
      if (frame) return;
      frame = requestAnimationFrame(flush);
      // 后台标签页不跑 rAF，但切回来前内容也要跟上
      timer = window.setTimeout(flush, 500);
    });
    return () => {
      dispose();
      cancelAnimationFrame(frame);
      clearTimeout(timer);
    };
  }, [text]);
  return html`<div class=${"md " + (extra || "")} onClick=${onMarkdownClick} onContextMenu=${onMarkdownContextMenu}>
    ${blocks.map((block) => html`<${Block} key=${block.key} html=${block.html} />`)}
  </div>`;
}

/** 一次性渲染（预览、计划、子代理）。 @param {string} source */
function renderMarkdown(source) {
  return renderTokens(marked.lexer(source || ""));
}

/** @param {{source:string,class?:string}} props */
export function StaticMarkdown({ source, class: extra }) {
  const rendered = renderMarkdown(source);
  const ref = useRef(/** @type {HTMLDivElement|null} */ (null));
  useEffect(() => {
    if (ref.current) highlightAll(ref.current);
  }, [rendered]);
  return html`<div
    ref=${ref}
    class=${"md " + (extra || "")}
    onClick=${onMarkdownClick}
    onContextMenu=${onMarkdownContextMenu}
    dangerouslySetInnerHTML=${{ __html: rendered }}
  ></div>`;
}
