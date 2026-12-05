// @ts-check
// 划词浮层（原版 ConversationSelectionTooltip / SelectionActionMenu / useTextSelection）和辅助对话的入口：
// 在对话里选中一段原文，加进当前任务的输入框，或者拿到辅助对话里问。
import { useEffect, useLayoutEffect, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { t } from "../core/i18n.js";
import { rpc } from "../core/rpc.js";
import { toast } from "../core/ui.js";
import { SELECTION_MAX_TEXT, addSelection } from "../composer/selections.js";
import { activeSideChat, openSideChat } from "../panes/links.js";
import { sideView } from "./model.js";

/** @typedef {import("./model.js").SessionView} SessionView */
/** @typedef {import("../composer/selections.js").SelectionSource} SelectionSource */
/** @typedef {Omit<import("../composer/selections.js").Selection,"id">} SelectionInput */
/**
 * 选区的位置（视口坐标）和要加的注释；`input` 为 null 是超过了单条的字数，只显示提示。
 * @typedef {{center:number,top:number,bottom:number,input:SelectionInput|null}} MenuState
 */

/** 选区的端点落在这些元素里不弹（原版 CONVERSATION_SELECTION_EXCLUDED_SELECTOR）。 */
const EXCLUDED = ["button", "input", "textarea", "[role='button']", "[role='dialog']", ".composer-area", ".selection-menu"].join(",");
const SOURCES = new Set(["user", "assistant", "reasoning", "tool"]);
/** 浮层离视口边缘、离选区的距离（原版 useSelectionAnchoredPosition）。 */
const EDGE = 12;
const GAP = 8;
const MAX_WIDTH = 576;

/** 正在创建的辅助对话，按父任务：连点、连着划词提问都只建一个（原版 createSelectionSideChat）。 @type {Map<string,Promise<string|null>>} */
const creating = new Map();

/**
 * 给这个任务新开一个辅助对话并在侧栏打开（启动页的「辅助对话」也走这里）。失败时提示，返回 null。
 * @param {string} parent @returns {Promise<string|null>}
 */
export function newSideChat(parent) {
  const pending = creating.get(parent);
  if (pending) return pending;
  const created = rpc("session.side_chat", { parent_session_id: parent })
    .then((/** @type {{session_id:string}} */ result) => {
      openSideChat(result.session_id, parent);
      return result.session_id;
    })
    .catch((/** @type {Error} */ error) => {
      toast(error.message, "error");
      return null;
    })
    .finally(() => creating.delete(parent));
  creating.set(parent, created);
  return created;
}

/**
 * 「在辅助对话中提问」：侧栏正在看这个任务的辅助对话就接着用，没有就新开一个，再把原文加进它的输入框。
 * @param {string} parent @param {SelectionInput} input
 */
export async function askInSideChat(parent, input) {
  const current = activeSideChat(parent);
  const child = current ?? (await newSideChat(parent));
  if (!child) return;
  if (current) openSideChat(child, parent);
  addSelection(child, input);
}

/** @param {Node|null} node */
const elementOf = (node) => (node instanceof Element ? node : (node?.parentElement ?? null));

/**
 * 看看现在的选区能不能做成注释（原版 guardConversationSelectionCandidate）：只认同一行、同一块正文里的选区，
 * 两端都不在按钮、输入框、对话框里。
 * @param {HTMLElement} root @param {string} sessionId @returns {MenuState|null}
 */
function inspect(root, sessionId) {
  const selection = document.getSelection();
  if (!selection || selection.isCollapsed || selection.rangeCount !== 1) return null;
  const range = selection.getRangeAt(0);
  const start = elementOf(range.startContainer);
  const end = elementOf(range.endContainer);
  const row = /** @type {HTMLElement|null} */ (start?.closest(".row[data-key]") ?? null);
  if (!row || row !== end?.closest(".row[data-key]") || !root.contains(row)) return null;
  if (start?.closest(EXCLUDED) || end?.closest(EXCLUDED)) return null;
  const region = /** @type {HTMLElement|null} */ (start?.closest("[data-selectable]") ?? null);
  if (!region || region !== end?.closest("[data-selectable]") || !row.contains(region)) return null;
  const source = region.dataset.selectable || "";
  const text = selection.toString().trim();
  const rect = range.getBoundingClientRect();
  if (!SOURCES.has(source) || !text || (rect.width <= 0 && rect.height <= 0)) return null;
  const position = { center: rect.left + rect.width / 2, top: rect.top, bottom: rect.bottom };
  if (text.length > SELECTION_MAX_TEXT) return { ...position, input: null };
  // Agent 工具行是子代理的输出：带上子代理类型，模型才分得清来源
  const agent = region.dataset.agent;
  return {
    ...position,
    input: {
      sessionId,
      rowKey: row.dataset.key || "",
      source: /** @type {SelectionSource} */ (source),
      text,
      ...(agent ? { agent } : {}),
    },
  };
}

/**
 * 划词浮层。`root` 是时间线的滚动区；浮层挂在滚动区外面，点它不会重新检查选区。
 * 只读、辅助对话、有待处理的请求时不弹；辅助对话有待处理的请求时「在辅助对话中提问」不能点。
 * @param {{root:{current:HTMLElement|null},view:SessionView}} props
 */
export function SelectionMenu({ root, view }) {
  const enabled = !view.readOnly && !view.sideChat && !view.asks.value.length;
  const [state, setState] = useState(/** @type {MenuState|null} */ (null));
  const frame = useRef(0);
  const close = () => {
    cancelAnimationFrame(frame.current);
    setState(null);
  };

  useEffect(() => {
    close();
    const box = root.current;
    if (!box || !enabled) return;
    // 等这一帧的选区定下来再看（原版 useTextSelection）
    const schedule = () => {
      cancelAnimationFrame(frame.current);
      frame.current = requestAnimationFrame(() => setState(inspect(box, view.id)));
    };
    const onKey = (/** @type {KeyboardEvent} */ e) => (e.key === "Escape" ? close() : schedule());
    const onSelection = () => {
      if (document.getSelection()?.isCollapsed) close();
    };
    box.addEventListener("mouseup", schedule);
    box.addEventListener("touchend", schedule, { passive: true });
    document.addEventListener("keyup", onKey);
    document.addEventListener("selectionchange", onSelection);
    box.addEventListener("scroll", close, { passive: true, capture: true });
    addEventListener("resize", close);
    return () => {
      cancelAnimationFrame(frame.current);
      box.removeEventListener("mouseup", schedule);
      box.removeEventListener("touchend", schedule);
      document.removeEventListener("keyup", onKey);
      document.removeEventListener("selectionchange", onSelection);
      box.removeEventListener("scroll", close, true);
      removeEventListener("resize", close);
    };
  }, [enabled, view]);

  const side = activeSideChat(view.id);
  const sideBlocked = !!(side && sideView(side)?.asks.value.length);
  if (!enabled || !state) return null;
  const input = state.input;
  return html`<${MenuBox} state=${state}>
    ${input
      ? html`<button class="selection-menu-action" onClick=${() => {
            addSelection(view.id, input);
            close();
          }}>${t("chat.selections.addToTask")}</button>
          <div class="selection-menu-divider"></div>
          <button
            class="selection-menu-action"
            disabled=${sideBlocked}
            title=${sideBlocked ? t("chat.selections.sideBlocked") : undefined}
            onClick=${() => {
              if (sideBlocked) return;
              askInSideChat(view.id, input);
              close();
            }}
          >
            ${t("chat.selections.askInSideChat")}
          </button>`
      : html`<div class="selection-menu-warning">${t("chat.selections.limit.single")}</div>`}
  <//>`;
}

/**
 * 浮层放在选区上方居中，放不下翻到下方，钳在视口里。按下时阻止默认行为，点按钮不会把选区点没。
 * @param {{state:MenuState,children:any}} props
 */
function MenuBox({ state, children }) {
  const ref = useRef(/** @type {HTMLDivElement|null} */ (null));
  useLayoutEffect(() => {
    const menu = ref.current;
    if (!menu) return;
    const place = () => {
      const rect = menu.getBoundingClientRect();
      const left = Math.max(EDGE, Math.min(innerWidth - rect.width - EDGE, state.center - rect.width / 2));
      const above = state.top - rect.height - GAP >= EDGE;
      const top = above ? state.top - rect.height - GAP : state.bottom + GAP;
      menu.style.left = `${left}px`;
      menu.style.top = `${Math.max(EDGE, Math.min(innerHeight - rect.height - EDGE, top))}px`;
    };
    place();
    const observer = new ResizeObserver(place);
    observer.observe(menu);
    return () => observer.disconnect();
  }, [state]);
  /** @param {Event} e */
  const keep = (e) => e.preventDefault();
  return html`<div
    ref=${ref}
    class="selection-menu"
    role="toolbar"
    style=${{ maxWidth: `${Math.min(MAX_WIDTH, innerWidth - 2 * EDGE)}px` }}
    onPointerDown=${keep}
    onMouseDown=${keep}
  >
    ${children}
  </div>`;
}
