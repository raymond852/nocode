// @ts-check
// 划词注释（原版 conversationSelectionReference）：从对话里选中的原文，跟下一条消息一起发给模型。
// 按会话记在本页内存里，和原版一样不落盘；发出去时附成 `# userselect:` 块，气泡里拆出来显示成「N 条注释」。
import { signal } from "@preact/signals";
import { useEffect, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { Floating } from "../core/ui.js";

export const SELECTION_MAX_TEXT = 8000;
const SELECTION_MAX_COUNT = 8;
const SELECTION_MAX_TOTAL = 16000;

/**
 * 待发送的注释。`sessionId` / `rowKey` 是原文所在的会话和行（去重用，不发出去）；`agent` 是 Agent 工具行的子代理类型。
 * 从排队项拿回来的没有 `source`，来源说明只剩 `path` / `agent`。
 * @typedef {"user"|"assistant"|"reasoning"|"tool"} SelectionSource
 * @typedef {{id:string,sessionId:string,rowKey:string,source?:SelectionSource,text:string,agent?:string,path?:string}} Selection
 * 已发送消息里解析回来的：只有原文和来源说明。
 * @typedef {{text:string,path?:string,agent?:string,comment?:string}} SentSelection
 * @typedef {"single"|"count"|"total"} SelectionLimit
 */

/** @type {Selection[]} */
const EMPTY = [];

/** 每个会话待发送的注释，按目标会话 id。 */
const pending = signal(/** @type {Record<string,Selection[]>} */ ({}));
/** 上一次追加被限额挡住的原因：输入框上方提示，删掉一条、清空或再加成功就消失（原版 limitReason）。 */
const limits = signal(/** @type {Record<string,SelectionLimit>} */ ({}));

let seq = 0;

/** @param {string} sessionId */
export function selectionsOf(sessionId) {
  return pending.value[sessionId] || EMPTY;
}

/** @param {string} sessionId */
export function selectionLimit(sessionId) {
  return limits.value[sessionId] || null;
}

/** @param {string} sessionId @param {SelectionLimit|null} reason */
function setLimit(sessionId, reason) {
  if ((limits.peek()[sessionId] || null) === reason) return;
  const next = { ...limits.peek() };
  if (reason) next[sessionId] = reason;
  else delete next[sessionId];
  limits.value = next;
}

/** 换掉一个会话待发送的注释（发送时清空、失败时放回）。 @param {string} sessionId @param {Selection[]} list */
export function setSelections(sessionId, list) {
  const next = { ...pending.peek() };
  if (list.length) next[sessionId] = list;
  else delete next[sessionId];
  pending.value = next;
  setLimit(sessionId, null);
}

/** @param {Pick<Selection,"sessionId"|"rowKey"|"source"|"text">} item */
const dedupeKey = (item) => [item.sessionId, item.rowKey, item.source, item.text].join("\0");

/**
 * 给目标会话追加一条注释：同一行的同一段只算一条；超过条数、单条或总长的限额时整条拒绝，记下原因。
 * @param {string} sessionId 目标会话（主任务或辅助对话）
 * @param {Omit<Selection,"id">} input
 * @returns {{ok:true,duplicate:boolean}|{ok:false,reason:SelectionLimit}}
 */
export function addSelection(sessionId, input) {
  const current = pending.peek()[sessionId] || EMPTY;
  /** @type {SelectionLimit|null} */
  let reason = null;
  if (input.text.length > SELECTION_MAX_TEXT) reason = "single";
  else if (current.some((item) => dedupeKey(item) === dedupeKey(input))) return { ok: true, duplicate: true };
  else if (current.length >= SELECTION_MAX_COUNT) reason = "count";
  else if (current.reduce((sum, item) => sum + item.text.length, 0) + input.text.length > SELECTION_MAX_TOTAL) reason = "total";
  if (reason) {
    setLimit(sessionId, reason);
    return { ok: false, reason };
  }
  setSelections(sessionId, [...current, { ...input, id: `sel${++seq}` }]);
  return { ok: true, duplicate: false };
}

/**
 * 排队项拿回输入框编辑时，把它带的注释重新挂到会话上（原版 useComposerEditMode 还原引用）。
 * @param {string} sessionId @param {readonly SentSelection[]} sent
 */
export function restoreSelections(sessionId, sent) {
  setSelections(sessionId, sent.map((item) => ({ ...item, id: `sel${++seq}`, sessionId, rowKey: "" })));
}

/** @param {string} sessionId @param {string} id */
export function removeSelection(sessionId, id) {
  setSelections(sessionId, (pending.peek()[sessionId] || EMPTY).filter((item) => item.id !== id));
}

/**
 * 发出去的文字：可见文字后面空一行附上注释块（原版 buildPromptWithConversationSelections）。只发原文和来源，不发内部字段。
 * @param {string} visible @param {readonly (Selection|SentSelection)[]} list
 */
export function withSelections(visible, list) {
  if (!list.length) return visible;
  const items = list.map((item) => ({
    ...(item.path?.trim() ? { path: item.path } : {}),
    text: item.text,
    ...(item.agent ? { agent: item.agent } : {}),
  }));
  const block = ["# userselect:", "```userselect", JSON.stringify(items), "```"].join("\n");
  return visible ? `${visible}\n\n${block}` : block;
}

const BLOCK = /(?:\n\n)?# userselect:\n```userselect\n([\s\S]*?)\n```\s*$/;
const SENT_KEYS = new Set(["text", "path", "comment", "agent"]);

/** @param {unknown} value @returns {value is SentSelection} */
function isSent(value) {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const item = /** @type {Record<string,unknown>} */ (value);
  return (
    typeof item.text === "string" &&
    (!("path" in item) || (typeof item.path === "string" && item.path.trim().length > 0)) &&
    (!("comment" in item) || typeof item.comment === "string") &&
    (!("agent" in item) || typeof item.agent === "string") &&
    Object.keys(item).every((key) => SENT_KEYS.has(key))
  );
}

/**
 * 已发送的输入拆成可见文字和注释（原版 parsePromptConversationSelections）；块写坏了就整段当正文。
 * @param {string} text @returns {{visible:string,selections:SentSelection[]}}
 */
export function splitSelections(text) {
  const match = BLOCK.exec(text);
  if (!match) return { visible: text, selections: [] };
  try {
    const parsed = JSON.parse(match[1] ?? "[]");
    if (!Array.isArray(parsed) || !parsed.every(isSent)) return { visible: text, selections: [] };
    return { visible: text.slice(0, match.index).trimEnd(), selections: parsed };
  } catch {
    return { visible: text, selections: [] };
  }
}

/** 离开 pill 或列表后这么久才收起：指针从一个移到另一个不算离开。 */
const HIDE_DELAY_MS = 120;

/**
 * 注释 pill（原版 ConversationSelectionReferenceChip）：输入框和已发送的气泡共用。悬停或点开看每条原文，
 * 输入框里的能逐条删除或全部移除。
 * @param {{selections:readonly (Selection|SentSelection)[],align?:"start"|"end",onRemove?:(id:string)=>void,onRemoveAll?:()=>void}} props
 */
export function SelectionChip({ selections, align = "start", onRemove, onRemoveAll }) {
  const anchor = useRef(/** @type {HTMLDivElement|null} */ (null));
  const [open, setOpen] = useState(false);
  const timer = useRef(/** @type {ReturnType<typeof setTimeout>|undefined} */ (undefined));
  useEffect(() => () => clearTimeout(timer.current), []);
  if (!selections.length) return null;
  const show = () => {
    clearTimeout(timer.current);
    setOpen(true);
  };
  const hide = () => {
    clearTimeout(timer.current);
    timer.current = setTimeout(() => setOpen(false), HIDE_DELAY_MS);
  };
  const label = t("chat.selections.count", { count: selections.length });
  const removeLabel = t("chat.selections.remove");
  return html`<div
      ref=${anchor}
      class=${"selection-chip" + (onRemoveAll ? " removable" : "")}
      role="button"
      tabIndex="0"
      aria-label=${label}
      aria-expanded=${open}
      onPointerEnter=${(/** @type {PointerEvent} */ e) => e.pointerType !== "touch" && show()}
      onPointerLeave=${hide}
      onClick=${() => (open ? setOpen(false) : show())}
      onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
        if (e.key !== "Enter" && e.key !== " ") return;
        e.preventDefault();
        if (open) setOpen(false);
        else show();
      }}
    >
      <${Icon} name="quote" />
      <span class="selection-chip-label">${label}</span>
      ${onRemoveAll
        ? html`<button
            class="selection-chip-clear"
            aria-label=${t("chat.selections.removeAll")}
            title=${t("chat.selections.removeAll")}
            onClick=${(/** @type {MouseEvent} */ e) => {
              e.stopPropagation();
              setOpen(false);
              onRemoveAll();
            }}
          >
            <${Icon} name="x" />
          </button>`
        : null}
    </div>
    ${open && anchor.current
      ? html`<${Floating}
          anchor=${anchor.current}
          side="top"
          align=${align}
          offset=${6}
          class="selection-list"
          onDismiss=${() => setOpen(false)}
          onPointerEnter=${show}
          onPointerLeave=${hide}
        >
          ${selections.map((item, index) => {
            const id = "id" in item ? item.id : null;
            const origin =
              "source" in item && item.source
                ? [t(`chat.selections.type.${item.source}`), item.agent].filter(Boolean).join(" · ")
                : item.path || item.agent || "";
            return html`<div key=${id ?? `${index}:${item.text}`} class="selection-row">
              <${Icon} name="quote" />
              <div class="selection-row-body">
                <div class="selection-row-text" title=${item.text}>${item.text}</div>
                ${origin ? html`<div class="selection-row-origin">${origin}</div>` : null}
              </div>
              ${onRemove && id
                ? html`<button class="icon-btn" aria-label=${removeLabel} title=${removeLabel} onClick=${() => onRemove(id)}>
                    <${Icon} name="trash" />
                  </button>`
                : null}
            </div>`;
          })}
        <//>`
      : null}`;
}
