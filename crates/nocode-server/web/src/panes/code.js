// @ts-check
// 只读代码块：语法按需加载，超长只渲染前若干行。
import { useEffect, useMemo, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { t } from "../core/i18n.js";
import { ensureLanguage, highlightSync } from "../chat/highlight.js";

/**
 * @param {{text:string,lang?:string,limit?:number,numbered?:boolean,highlightLine?:number,firstLine?:number}} props
 */
export function CodeLines({ text, lang = "", limit = 2000, numbered, highlightLine, firstLine = 1 }) {
  const [ready, setReady] = useState(0);
  const [expanded, setExpanded] = useState(false);
  useEffect(() => {
    let live = true;
    ensureLanguage(lang).then(() => live && setReady((n) => n + 1));
    return () => {
      live = false;
    };
  }, [lang]);
  const lines = useMemo(() => text.split("\n"), [text]);
  const shown = expanded ? lines : lines.slice(0, limit);
  const body = useMemo(() => highlightSync(shown.join("\n"), lang), [shown, lang, ready]);
  if (!numbered) {
    return html`<div class="code-view">
      <pre><code class="hljs" dangerouslySetInnerHTML=${{ __html: body }}></code></pre>
      ${shown.length < lines.length
        ? html`<button class="link-btn" onClick=${() => setExpanded(true)}>${t("code.showAll", { count: lines.length })}</button>`
        : null}
    </div>`;
  }
  return html`<div class="code-view numbered">
    <div class="gutter" aria-hidden="true">
      ${shown.map((_, index) => html`<div class=${firstLine + index === highlightLine ? "hl" : ""}>${firstLine + index}</div>`)}
    </div>
    <pre><code class="hljs" dangerouslySetInnerHTML=${{ __html: body }}></code></pre>
  </div>`;
}
