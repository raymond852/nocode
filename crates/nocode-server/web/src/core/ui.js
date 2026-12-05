// @ts-check
// 通用界面件：弹出菜单、确认框、内容弹窗、提示条、悬停提示、锚定浮层、分隔条、复制。
import { signal } from "@preact/signals";
import { useEffect, useErrorBoundary, useLayoutEffect, useRef, useState } from "preact/hooks";
import { html } from "./html.js";
import { Icon } from "./icons.js";
import { t } from "./i18n.js";

/** @typedef {{label:string,icon?:string,image?:string,danger?:boolean,checked?:boolean,run?:()=>void,sub?:string,disabled?:boolean}} MenuItem */

/** @type {import("@preact/signals").Signal<{x:number,y:number,items:(MenuItem|null)[]}|null>} */
const menuState = signal(null);

/**
 * 打开右键/下拉菜单。`null` 项是分隔线。返回的句柄交给 `updateMenu`。
 * @param {MouseEvent|{x:number,y:number}} at @param {(MenuItem|null)[]} items
 */
export function openMenu(at, items) {
  const point = "clientX" in at ? { x: at.clientX, y: at.clientY } : at;
  const state = { x: point.x, y: point.y, items };
  menuState.value = state;
  return state;
}

/**
 * 换掉还开着的菜单的项（比如异步查到的应用列表）。菜单已经关掉或换成别的菜单时什么都不做。
 * @param {{x:number,y:number,items:(MenuItem|null)[]}} handle @param {(MenuItem|null)[]} items
 */
export function updateMenu(handle, items) {
  if (menuState.peek() === handle) menuState.value = { ...handle, items };
}

function closeMenu() {
  menuState.value = null;
}

function Menu() {
  const ref = useRef(/** @type {HTMLDivElement|null} */ (null));
  const state = menuState.value;
  useEffect(() => {
    if (!state || !ref.current) return;
    const box = ref.current.getBoundingClientRect();
    if (box.right > innerWidth - 8) ref.current.style.left = `${innerWidth - box.width - 8}px`;
    if (box.bottom > innerHeight - 8) ref.current.style.top = `${Math.max(8, innerHeight - box.height - 8)}px`;
  }, [state]);
  useEffect(() => {
    if (!state) return;
    const onDown = (/** @type {MouseEvent} */ e) => {
      if (!ref.current?.contains(/** @type {Node} */ (e.target))) closeMenu();
    };
    const onKey = (/** @type {KeyboardEvent} */ e) => {
      if (e.key === "Escape") closeMenu();
    };
    document.addEventListener("mousedown", onDown, true);
    document.addEventListener("keydown", onKey, true);
    return () => {
      document.removeEventListener("mousedown", onDown, true);
      document.removeEventListener("keydown", onKey, true);
    };
  }, [state]);
  if (!state) return null;
  return html`<div ref=${ref} class="ctx-menu" style=${{ left: `${state.x}px`, top: `${state.y}px` }} role="menu">
    ${state.items.map((item) =>
      item === null
        ? html`<div class="ctx-sep"></div>`
        : html`<button
            class=${"ctx-item" + (item.danger ? " danger" : "")}
            role="menuitem"
            disabled=${item.disabled}
            onClick=${() => {
              closeMenu();
              item.run?.();
            }}
          >
            ${item.image ? html`<img class="ctx-image" src=${item.image} alt="" />` : item.icon ? html`<${Icon} name=${item.icon} />` : null}
            <span class="ctx-label">${item.label}</span>
            ${item.sub ? html`<span class="ctx-sub">${item.sub}</span>` : null}
            ${item.checked ? html`<${Icon} name="check" class="ctx-check" />` : null}
          </button>`,
    )}
  </div>`;
}

/** @type {import("@preact/signals").Signal<any>} */
const dialogState = signal(null);

/**
 * 确认框。
 * @param {string} title
 * @param {string} text
 * @param {{ok?:string,danger?:boolean,alt?:string}} [opts] `alt` 是第二个选项，选中时结果为 "alt"。
 * @returns {Promise<boolean|"alt">}
 */
export function confirmDialog(title, text, opts = {}) {
  return new Promise((resolve) => {
    dialogState.value = { kind: "confirm", title, text, ...opts, resolve };
  });
}

/**
 * 单行输入框。
 * @param {string} title
 * @param {string} value
 * @param {{placeholder?:string}} [opts]
 * @returns {Promise<string|null>}
 */
export function promptDialog(title, value, opts = {}) {
  return new Promise((resolve) => {
    dialogState.value = { kind: "prompt", title, value, ...opts, resolve };
  });
}

function Dialog() {
  const state = dialogState.value;
  const input = useRef(/** @type {HTMLInputElement|null} */ (null));
  useEffect(() => {
    input.current?.focus();
    input.current?.select();
  }, [state]);
  if (!state) return null;
  const finish = (/** @type {any} */ value) => {
    dialogState.value = null;
    state.resolve(value);
  };
  const accept = () => finish(state.kind === "prompt" ? input.current?.value ?? "" : true);
  const dismiss = () => finish(state.kind === "prompt" ? null : false);
  return html`<div
    class="backdrop"
    onMouseDown=${(/** @type {MouseEvent} */ e) => e.target === e.currentTarget && dismiss()}
    onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
      if (e.key === "Escape") dismiss();
      if (e.key === "Enter" && !isComposing(e)) accept();
    }}
  >
    <div class="dialog" role="dialog" aria-modal="true">
      <div class="dialog-title">${state.title}</div>
      ${state.text ? html`<div class="dialog-text">${state.text}</div>` : null}
      ${state.kind === "prompt"
        ? html`<input ref=${input} type="text" value=${state.value} placeholder=${state.placeholder || ""} />`
        : null}
      <div class="confirm-actions">
        <button class="ghost-btn" onClick=${dismiss}>${t("common.cancel")}</button>
        ${state.alt ? html`<button class="confirm-btn danger" onClick=${() => finish("alt")}>${state.alt}</button>` : null}
        <button class=${"confirm-btn" + (state.danger ? " danger" : "")} onClick=${accept}>${state.ok || t("common.ok")}</button>
      </div>
    </div>
  </div>`;
}

/** @type {import("@preact/signals").Signal<{title:string,render:()=>any}|null>} */
const modalState = signal(null);

/** 内容弹窗：标题 + 任意内容，自带关闭按钮，Esc / 点遮罩关闭。 @param {string} title @param {()=>any} render */
export function openModal(title, render) {
  modalState.value = { title, render };
}

export function closeModal() {
  modalState.value = null;
}

function Modal() {
  const state = modalState.value;
  const box = useRef(/** @type {HTMLDivElement|null} */ (null));
  // 打开时把焦点移进来（先找输入框）；焦点还在弹窗外时 Esc 也要能关
  useEffect(() => {
    if (!state) return;
    const node = box.current;
    const field = node?.querySelector("textarea, input:not([type=checkbox]):not([type=radio])");
    /** @type {HTMLElement|null|undefined} */ (field || node)?.focus();
    const onKey = (/** @type {KeyboardEvent} */ e) => {
      if (e.key === "Escape" && !dialogState.peek()) closeModal();
    };
    document.addEventListener("keydown", onKey, true);
    return () => document.removeEventListener("keydown", onKey, true);
  }, [state]);
  if (!state) return null;
  return html`<div class="backdrop" onMouseDown=${(/** @type {MouseEvent} */ e) => e.target === e.currentTarget && closeModal()}>
    <div ref=${box} class="dialog modal" role="dialog" aria-modal="true" aria-label=${state.title} tabindex="-1">
      <div class="dialog-head">
        <div class="dialog-title">${state.title}</div>
        <button class="icon-btn" aria-label=${t("common.close")} onClick=${closeModal}><${Icon} name="x" /></button>
      </div>
      ${state.render()}
    </div>
  </div>`;
}

/** @type {import("@preact/signals").Signal<{id:number,text:string,kind:string}[]>} */
const toasts = signal([]);
let toastId = 0;

/** @param {string} text @param {"info"|"error"} [kind] */
export function toast(text, kind = "info") {
  const id = ++toastId;
  toasts.value = [...toasts.value, { id, text, kind }];
  setTimeout(() => {
    toasts.value = toasts.value.filter((entry) => entry.id !== id);
  }, kind === "error" ? 6000 : 3000);
}

function Toasts() {
  return html`<div class="toasts" aria-live="polite">
    ${toasts.value.map((entry) => html`<div key=${entry.id} class=${"toast " + entry.kind}>${entry.text}</div>`)}
  </div>`;
}

/** 浮层贴着锚点放：`side` 是放在锚点哪一边，`align` 是沿那条边怎么对齐；放不下就翻到对面，再夹进视口。
 * @param {DOMRect} anchor @param {{width:number,height:number}} size
 * @param {"left"|"right"|"top"|"bottom"} side @param {"start"|"center"|"end"} align @param {number} offset */
function placeFloating(anchor, size, side, align, offset) {
  const margin = 8;
  const horizontal = side === "left" || side === "right";
  const along = (/** @type {number} */ start, /** @type {number} */ length, /** @type {number} */ extent) =>
    align === "start" ? start : align === "end" ? start + length - extent : start + (length - extent) / 2;
  let left = 0;
  let top = 0;
  if (horizontal) {
    const before = anchor.left - offset - size.width;
    const after = anchor.right + offset;
    const fitsBefore = before >= margin;
    const fitsAfter = after + size.width <= innerWidth - margin;
    left = side === "left" ? (fitsBefore || !fitsAfter ? before : after) : fitsAfter || !fitsBefore ? after : before;
    top = along(anchor.top, anchor.height, size.height);
  } else {
    const before = anchor.top - offset - size.height;
    const after = anchor.bottom + offset;
    const fitsBefore = before >= margin;
    const fitsAfter = after + size.height <= innerHeight - margin;
    top = side === "top" ? (fitsBefore || !fitsAfter ? before : after) : fitsAfter || !fitsBefore ? after : before;
    left = along(anchor.left, anchor.width, size.width);
  }
  left = Math.max(margin, Math.min(left, innerWidth - margin - size.width));
  top = Math.max(margin, Math.min(top, innerHeight - margin - size.height));
  return { left: Math.round(left), top: Math.round(top) };
}

/**
 * 锚定在某个元素旁的浮层（fixed 定位，不受祖先 overflow 裁切）。
 * `onDismiss` 给定时，点浮层和锚点以外的地方、按 Esc 都会调用它。
 * @param {{anchor:HTMLElement|null,side?:"left"|"right"|"top"|"bottom",align?:"start"|"center"|"end",offset?:number,class?:string,role?:string,onDismiss?:()=>void,onPointerEnter?:()=>void,onPointerLeave?:()=>void,children:any}} props
 */
export function Floating({ anchor, side = "bottom", align = "start", offset = 4, class: extra, role, onDismiss, onPointerEnter, onPointerLeave, children }) {
  const ref = useRef(/** @type {HTMLDivElement|null} */ (null));
  const [place, setPlace] = useState(/** @type {{left:number,top:number}|null} */ (null));
  useLayoutEffect(() => {
    const update = () => {
      const node = ref.current;
      if (!node || !anchor?.isConnected) return;
      const next = placeFloating(anchor.getBoundingClientRect(), { width: node.offsetWidth, height: node.offsetHeight }, side, align, offset);
      setPlace((prev) => (prev && prev.left === next.left && prev.top === next.top ? prev : next));
    };
    update();
    const observer = new ResizeObserver(update);
    if (ref.current) observer.observe(ref.current);
    addEventListener("resize", update);
    addEventListener("scroll", update, true);
    return () => {
      observer.disconnect();
      removeEventListener("resize", update);
      removeEventListener("scroll", update, true);
    };
  }, [anchor, side, align, offset]);
  useEffect(() => {
    if (!onDismiss) return;
    const onDown = (/** @type {MouseEvent} */ e) => {
      const target = /** @type {Node} */ (e.target);
      if (!ref.current?.contains(target) && !anchor?.contains(target)) onDismiss();
    };
    const onKey = (/** @type {KeyboardEvent} */ e) => {
      if (e.key === "Escape") onDismiss();
    };
    document.addEventListener("mousedown", onDown, true);
    document.addEventListener("keydown", onKey, true);
    return () => {
      document.removeEventListener("mousedown", onDown, true);
      document.removeEventListener("keydown", onKey, true);
    };
  }, [anchor, onDismiss]);
  return html`<div
    ref=${ref}
    class=${"floating " + (extra || "")}
    role=${role}
    style=${place ? { left: `${place.left}px`, top: `${place.top}px` } : { left: "0px", top: "0px", visibility: "hidden" }}
    onPointerEnter=${onPointerEnter}
    onPointerLeave=${onPointerLeave}
  >
    ${children}
  </div>`;
}

/** 悬停提示的延迟（毫秒）。 */
const TIP_DELAY = 300;

/** @type {import("@preact/signals").Signal<{text:string,anchor:HTMLElement,side:any}|null>} */
const tipState = signal(null);

/**
 * 悬停提示：带 `data-tip` 的元素悬停一会儿后在旁边（`data-tip-side`，默认上方）显示提示。
 * 只是视觉提示，按钮的可读名称仍然用 aria-label。
 */
function Tips() {
  useEffect(() => {
    /** @type {HTMLElement|null} */
    let current = null;
    // 按过的目标在指针离开前不再弹：按钮里换图标也会触发 pointerover
    /** @type {HTMLElement|null} */
    let pressed = null;
    let timer = 0;
    const tipTarget = (/** @type {Event} */ e) =>
      /** @type {HTMLElement|null} */ (/** @type {Element} */ (e.target).closest?.("[data-tip]") ?? null);
    const hide = () => {
      clearTimeout(timer);
      current = null;
      if (tipState.peek()) tipState.value = null;
    };
    const show = (/** @type {HTMLElement} */ el) => {
      if (current === el) return;
      hide();
      current = el;
      timer = window.setTimeout(() => {
        if (current !== el || !el.isConnected || !el.dataset.tip) return;
        tipState.value = { text: el.dataset.tip, anchor: el, side: el.dataset.tipSide || "top" };
      }, TIP_DELAY);
    };
    const onOver = (/** @type {Event} */ e) => {
      const el = tipTarget(e);
      if (!el) {
        if (current) hide();
      } else if (el !== pressed) show(el);
    };
    // 点击带来的聚焦不再弹提示，键盘聚焦才弹
    const onFocus = (/** @type {FocusEvent} */ e) => {
      const el = tipTarget(e);
      if (el && /** @type {Element} */ (e.target).matches?.(":focus-visible")) show(el);
    };
    const onOut = (/** @type {PointerEvent|FocusEvent} */ e) => {
      const next = /** @type {Node|null} */ (e.relatedTarget);
      if (e.type === "pointerout" && pressed && !(next && pressed.contains(next))) pressed = null;
      if (current && !(next && current.contains(next))) hide();
    };
    const onDown = (/** @type {PointerEvent} */ e) => {
      pressed = tipTarget(e);
      hide();
    };
    document.addEventListener("pointerover", onOver);
    document.addEventListener("pointerout", onOut);
    document.addEventListener("focusin", onFocus);
    document.addEventListener("focusout", onOut);
    document.addEventListener("pointerdown", onDown, true);
    return () => {
      hide();
      document.removeEventListener("pointerover", onOver);
      document.removeEventListener("pointerout", onOut);
      document.removeEventListener("focusin", onFocus);
      document.removeEventListener("focusout", onOut);
      document.removeEventListener("pointerdown", onDown, true);
    };
  }, []);
  const tip = tipState.value;
  if (!tip || !tip.anchor.isConnected) return null;
  return html`<${Floating} anchor=${tip.anchor} side=${tip.side} align="center" offset=${6} class="ui-tip" role="tooltip">${tip.text}<//>`;
}

/** 全局浮层挂载点。 */
export function Overlays() {
  return html`<${Menu} /><${Dialog} /><${Modal} /><${Toasts} /><${Tips} />`;
}

/**
 * 一块界面渲染失败时只丢这一块：工具入参来自模型，形状不可信。
 * @param {{children:any}} props
 */
export function Boundary({ children }) {
  const [error] = useErrorBoundary((failure) => console.error(failure));
  if (error) return html`<div class="render-error" role="alert">${t("common.renderFailed", { error: String(error?.message || error) })}</div>`;
  return children;
}

/** 输入法组合中的按键不算提交：WKWebView 提交候选的 Enter 上 isComposing 可能为 false，要再看 keyCode 229。
 * @param {KeyboardEvent} e */
export function isComposing(e) {
  return e.isComposing || e.keyCode === 229;
}

/** @param {string} text */
export async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    toast(t("common.copied"));
  } catch {
    toast(t("common.copyFailed"), "error");
  }
}

/**
 * 拖动/键盘调整尺寸的分隔条。
 * @param {{axis:"x"|"y",value:number,min:number,max:()=>number,invert?:boolean,step?:number,onChange:(v:number)=>void,label:string}} props
 */
export function Splitter({ axis, value, min, max, invert, step = 16, onChange, label }) {
  const clamp = (/** @type {number} */ v) => Math.round(Math.min(max(), Math.max(min, v)));
  const onPointerDown = (/** @type {PointerEvent} */ e) => {
    e.preventDefault();
    const start = axis === "x" ? e.clientX : e.clientY;
    const origin = value;
    const target = /** @type {HTMLElement} */ (e.currentTarget);
    target.setPointerCapture(e.pointerId);
    const move = (/** @type {PointerEvent} */ ev) => {
      const delta = (axis === "x" ? ev.clientX : ev.clientY) - start;
      onChange(clamp(origin + (invert ? -delta : delta)));
    };
    const up = () => {
      target.removeEventListener("pointermove", move);
      target.removeEventListener("pointerup", up);
      target.removeEventListener("pointercancel", up);
    };
    target.addEventListener("pointermove", move);
    target.addEventListener("pointerup", up);
    target.addEventListener("pointercancel", up);
  };
  const onKeyDown = (/** @type {KeyboardEvent} */ e) => {
    const forward = axis === "x" ? "ArrowRight" : "ArrowDown";
    const backward = axis === "x" ? "ArrowLeft" : "ArrowUp";
    if (e.key !== forward && e.key !== backward) return;
    e.preventDefault();
    const direction = (e.key === forward ? 1 : -1) * (invert ? -1 : 1);
    onChange(clamp(value + direction * step));
  };
  return html`<div
    class=${"splitter " + axis}
    role="separator"
    tabindex="0"
    aria-orientation=${axis === "x" ? "vertical" : "horizontal"}
    aria-valuenow=${value}
    aria-valuemin=${min}
    aria-label=${label}
    onPointerDown=${onPointerDown}
    onKeyDown=${onKeyDown}
  ></div>`;
}

/** @param {number|undefined} ms */
export function relativeTime(ms) {
  if (!ms) return "";
  const seconds = Math.max(0, (Date.now() - ms) / 1000);
  if (seconds < 60) return t("time.justNow");
  if (seconds < 3600) return t("time.minutes", { count: Math.floor(seconds / 60) });
  if (seconds < 86400) return t("time.hours", { count: Math.floor(seconds / 3600) });
  return t("time.days", { count: Math.floor(seconds / 86400) });
}
