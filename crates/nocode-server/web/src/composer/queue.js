// @ts-check
// 待发送队列：拖拽排序、立即发送、编辑、移除，以及暂停横幅。
import { useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { rpc } from "../core/rpc.js";
import { toast } from "../core/ui.js";
import { SelectionChip, splitSelections } from "./selections.js";

/** @param {string} method @param {string} sessionId @param {Record<string,any>} [params] */
function queueOp(method, sessionId, params = {}) {
  return rpc(method, { session_id: sessionId, ...params }).catch((error) => toast(error.message, "error"));
}

/** @param {{view:import("../chat/model.js").SessionView,composerEmpty:()=>boolean,restore:(item:any)=>void}} props */
export function QueuePanel({ view, composerEmpty, restore }) {
  const { items: all, auto_drain: autoDrain, pause_reason: reason } = view.queue.value;
  // 引导显示在对话里，这里只列排队项
  const items = all.filter((/** @type {any} */ item) => item.delivery !== "guide");
  const [dragging, setDragging] = useState(/** @type {string|null} */ (null));
  const [over, setOver] = useState(/** @type {string|null} */ (null));
  if (!items.length) return null;
  const edit = async (/** @type {any} */ item) => {
    if (!composerEmpty()) {
      toast(t("queue.editBlocked"), "error");
      return;
    }
    const removed = await queueOp("queue.delete_item", view.id, { queue_item_id: item.queue_item_id });
    if (removed?.ok) restore(item);
  };
  const pauseText =
    reason === "stopped" ? t("queue.pausedStopped") : reason === "error" ? t("queue.pausedError") : t("queue.paused");
  return html`<div class="queue-panel">
    <div class="queue-head">
      <span>${t("queue.title", { count: items.length })}</span>
    </div>
    ${!autoDrain
      ? html`<div class="queue-paused">
          <span>${pauseText}</span>
          <button class="ghost-btn small" title=${t("queue.resumeHint")} onClick=${() => queueOp("queue.set_auto_drain", view.id, { auto_drain: true })}>
            ${t("queue.resume")}
          </button>
        </div>`
      : null}
    <ul class="queue-list">
      ${items.map(
        (/** @type {any} */ item) => {
          const compact = item.kind === "compact";
          // 划词注释显示成 pill，不把块原样露出来
          const { visible, selections } = splitSelections(item.text || "");
          return html`<li
          key=${item.queue_item_id}
          class=${"queue-item" + (over === item.queue_item_id ? " over" : "")}
          draggable="true"
          onDragStart=${() => setDragging(item.queue_item_id)}
          onDragEnd=${() => {
            setDragging(null);
            setOver(null);
          }}
          onDragOver=${(/** @type {DragEvent} */ e) => {
            e.preventDefault();
            setOver(item.queue_item_id);
          }}
          onDrop=${(/** @type {DragEvent} */ e) => {
            e.preventDefault();
            if (dragging && dragging !== item.queue_item_id) {
              queueOp("queue.reorder_item", view.id, { queue_item_id: dragging, before_queue_item_id: item.queue_item_id });
            }
            setDragging(null);
            setOver(null);
          }}
        >
          <span class="grip" title=${t("queue.drag")}><${Icon} name="grip-vertical" /></span>
          <span class=${"queue-text" + (compact ? " mono" : "")}>
            ${visible || (selections.length ? "" : t("queue.attachmentsOnly", { count: item.attachments?.length ?? 0 }))}
          </span>
          <${SelectionChip} selections=${selections} />
          <button class="ghost-btn small" onClick=${() => queueOp("queue.send_now", view.id, { queue_item_id: item.queue_item_id })}>${t("queue.now")}</button>
          ${compact ? null : html`<button class="ghost-btn small" onClick=${() => edit(item)}>${t("queue.edit")}</button>`}
          <button class="icon-btn" title=${t("queue.remove")} aria-label=${t("queue.remove")} onClick=${() => queueOp("queue.delete_item", view.id, { queue_item_id: item.queue_item_id })}>
            <${Icon} name="x" />
          </button>
        </li>`;
        },
      )}
    </ul>
  </div>`;
}
