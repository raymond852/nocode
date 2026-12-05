// @ts-check
// 上下文用量：工具条上的占用圆环，悬停展开容量、来源占比和平均缓存命中率（对齐原版 contextUsage.tsx）。
import { useEffect, useLayoutEffect, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { locale, t } from "../core/i18n.js";
import { activeView } from "../chat/model.js";

/** 来源色块：占比越大颜色越深，第五个起同色。 */
const TONES = [
  "var(--color-usage-chart-1)",
  "color-mix(in oklab, var(--color-usage-chart-1) 78%, var(--color-surface))",
  "color-mix(in oklab, var(--color-usage-chart-1) 58%, var(--color-surface))",
  "color-mix(in oklab, var(--color-usage-chart-1) 42%, var(--color-surface))",
  "color-mix(in oklab, var(--color-usage-chart-1) 28%, var(--color-surface))",
];
/** 认识的来源；字符数相同时按这个顺序排。 */
const SOURCES = [
  "messages",
  "system_prompt",
  "meta_user_context",
  "skills",
  "tool_prompt",
  "system_tool_schemas",
  "mcp_tool_schemas",
];
/** 命中率低于这个值不展示：缓存收益不明显时别分散对容量的注意力。 */
const CACHE_HIT_RATE_MIN = 0.78;
/** 收起动画时长，和样式里的一致。 */
const CLOSE_MS = 100;
const RING_RADIUS = 10;
const RING_LENGTH = 2 * Math.PI * RING_RADIUS;

/** @param {number} index */
const toneOf = (index) => TONES[Math.min(index, TONES.length - 1)];

/** 紧凑 token 数：中文万 / 亿，英文 K / M / B。 @param {number} value @param {number} [digits] */
function compactTokens(value, digits = 1) {
  return new Intl.NumberFormat(locale.value, {
    notation: Math.abs(value) >= 1000 ? "compact" : "standard",
    maximumFractionDigits: digits,
    minimumFractionDigits: 0,
  }).format(value);
}

/** @param {number} ratio */
function percent(ratio) {
  return new Intl.NumberFormat(locale.value, { style: "percent", maximumFractionDigits: 1 }).format(ratio);
}

/** 按来源合并字符数，大的在前。 @param {{source:string,chars:number}[]} breakdown */
function segmentsOf(breakdown) {
  /** @type {Map<string,number>} */
  const chars = new Map();
  for (const item of breakdown) {
    if (!SOURCES.includes(item.source) || !(item.chars > 0)) continue;
    chars.set(item.source, (chars.get(item.source) ?? 0) + item.chars);
  }
  let total = 0;
  for (const value of chars.values()) total += value;
  return [...chars]
    .map(([source, value]) => ({ source, chars: value, percent: value / total }))
    .sort((a, b) => b.chars - a.chars || SOURCES.indexOf(a.source) - SOURCES.indexOf(b.source));
}

/** 辅助对话的输入框给出 `view`，不给就是当前会话。 @param {{view?:import("../chat/model.js").SessionView}} props */
export function ContextMeter({ view: own }) {
  const view = own === undefined ? activeView.value : own;
  const context = view?.context.value;
  // 还没有占用（新会话、初始化）时不画，免得显示成误导性的 0%
  const visible = !!context && context.tokens > 0 && !!context.window;
  const [phase, setPhase] = useState(/** @type {"open"|"closing"|null} */ (null));
  const wrapRef = useRef(/** @type {HTMLDivElement|null} */ (null));
  const cardRef = useRef(/** @type {HTMLDivElement|null} */ (null));
  const timer = useRef(/** @type {ReturnType<typeof setTimeout>|undefined} */ (undefined));

  const show = () => {
    clearTimeout(timer.current);
    setPhase("open");
  };
  const close = () => {
    clearTimeout(timer.current);
    setPhase((current) => (current ? "closing" : null));
    timer.current = setTimeout(() => setPhase(null), CLOSE_MS);
  };
  // 原版不留关闭延迟；推迟一拍，让指针从圆环移进浮层时不算离开
  const hide = () => {
    clearTimeout(timer.current);
    timer.current = setTimeout(close, 0);
  };

  useEffect(() => () => clearTimeout(timer.current), []);

  // 圆环隐藏时收不到 pointerleave：直接收起，免得重新出现时浮层自己开着
  useEffect(() => {
    if (visible) return;
    clearTimeout(timer.current);
    setPhase(null);
  }, [visible]);

  // 居中对准圆环，碰到视口边缘就平移进来（Radix 的 shift，不留边距）
  useLayoutEffect(() => {
    const wrap = wrapRef.current;
    const card = cardRef.current;
    if (phase !== "open" || !wrap || !card) return;
    const anchor = wrap.getBoundingClientRect();
    const center = anchor.left + anchor.width / 2;
    const width = card.offsetWidth;
    const left = Math.max(0, Math.min(center - width / 2, innerWidth - width));
    card.style.left = `${left - anchor.left}px`;
    card.style.transformOrigin = `${center - left}px 100%`;
  }, [phase]);

  useEffect(() => {
    if (phase !== "open") return;
    const onKey = (/** @type {KeyboardEvent} */ e) => {
      if (e.key === "Escape") close();
    };
    const onDown = (/** @type {PointerEvent} */ e) => {
      if (!wrapRef.current?.contains(/** @type {Node} */ (e.target))) close();
    };
    document.addEventListener("keydown", onKey, true);
    document.addEventListener("pointerdown", onDown, true);
    return () => {
      document.removeEventListener("keydown", onKey, true);
      document.removeEventListener("pointerdown", onDown, true);
    };
  }, [phase]);

  if (!visible) return null;
  const { tokens, window: size, breakdown, hitRate } = context;
  const ratio = Math.min(Math.max(tokens / size, 0), 1);
  const full = new Intl.NumberFormat(locale.value);
  const label = t("contextUsage.label", { used: full.format(tokens), total: full.format(size) });
  const segments = segmentsOf(breakdown);
  const cache = hitRate !== null && hitRate >= CACHE_HIT_RATE_MIN ? percent(hitRate) : null;

  return html`<div
    ref=${wrapRef}
    class="context-usage"
    onPointerEnter=${(/** @type {PointerEvent} */ e) => e.pointerType !== "touch" && show()}
    onPointerLeave=${(/** @type {PointerEvent} */ e) => e.pointerType !== "touch" && hide()}
  >
    <button
      type="button"
      class="icon-btn context-trigger"
      aria-label=${label}
      onFocus=${show}
      onBlur=${hide}
      onPointerDown=${(/** @type {PointerEvent} */ e) => e.pointerType === "touch" && show()}
    >
      <svg viewBox="0 0 24 24" aria-hidden="true">
        <circle cx="12" cy="12" r=${RING_RADIUS} fill="none" stroke="currentColor" stroke-width="4" opacity="0.25" />
        <circle
          cx="12"
          cy="12"
          r=${RING_RADIUS}
          fill="none"
          stroke="currentColor"
          stroke-width="4"
          stroke-linecap="round"
          opacity="0.7"
          stroke-dasharray=${`${RING_LENGTH} ${RING_LENGTH}`}
          stroke-dashoffset=${RING_LENGTH * (1 - ratio)}
          transform="rotate(-90 12 12)"
        />
      </svg>
    </button>
    ${phase
      ? html`<div ref=${cardRef} class=${"context-card" + (phase === "closing" ? " closing" : "")}>
          <div class="context-head">
            <span class="context-title">${t("contextUsage.title")}</span>
            <span class="context-summary">${compactTokens(tokens)}/${compactTokens(size, 0)} (${percent(ratio)})</span>
          </div>
          <div class="context-bar">
            <div class=${"context-bar-fill" + (segments.length ? " segmented" : "")} style=${{ width: `${ratio * 100}%` }}>
              ${segments.map(
                (segment, index) =>
                  html`<span key=${segment.source} style=${{ background: toneOf(index), flexBasis: `${segment.percent * 100}%` }}></span>`,
              )}
            </div>
          </div>
          ${segments.length
            ? html`<div class="context-sources" aria-label=${t("contextUsage.sources")}>
                ${segments.map(
                  (segment, index) => html`<div class="context-source" key=${segment.source}>
                    <span class="context-swatch" style=${{ background: toneOf(index) }} aria-hidden="true"></span>
                    <span class="context-source-name">${t(`contextUsage.source.${segment.source}`)}</span>
                    <span class="context-source-value">${percent(segment.percent)}</span>
                  </div>`,
                )}
              </div>`
            : null}
          ${cache
            ? html`<div class=${"context-cache" + (segments.length ? " separated" : "")}>
                <span>${t("contextUsage.cacheHitRate")}</span>
                <span class="context-cache-value">${cache}</span>
              </div>`
            : null}
        </div>`
      : null}
  </div>`;
}
