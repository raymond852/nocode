// @ts-check
// 工具条：模式，以及模型和思考强度的状态。模型菜单在 modelMenu.js，上下文用量在 contextUsage.js。
import { signal } from "@preact/signals";
import { useEffect, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon, iconSvg } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { rpc } from "../core/rpc.js";
import { activeWorkspace, serverInfo, setWorkspaceMode } from "../core/store.js";
import { confirmDialog, toast } from "../core/ui.js";
import { activeView } from "../chat/model.js";

/** 草稿（尚未建会话）的默认值，首条消息时带进 session.new。 */
export const draftMode = signal("build");
const draftModel = signal({ provider: "", model: "" });
const draftEffort = signal(/** @type {string|null} */ (null));
export const modelList = signal(/** @type {any[]} */ ([]));
/** 读到过一次模型清单：之前的空清单不代表没配模型。 */
export const modelsLoaded = signal(false);

const MODES = [
  { value: "build", icon: "hand" },
  { value: "plan", icon: "notepad-text" },
  { value: "edit", icon: "shield-check" },
  { value: "yolo", icon: "shield-alert" },
];

/** @typedef {import("../chat/model.js").SessionView} SessionView */

/**
 * 选择器作用的会话：辅助对话的输入框显式给出它的会话；不给（undefined）就是主输入框，跟着当前会话，null 是草稿。
 * 渲染里读要订阅，用 `viewOf`；点击、快捷键里用 `peekView`。
 * @param {SessionView|null|undefined} view
 */
const viewOf = (view) => (view === undefined ? activeView.value : view);
/** @param {SessionView|null|undefined} view */
const peekView = (view) => (view === undefined ? activeView.peek() : view);

/** 辅助对话的输入框按 slot 登记会话：快捷键作用在焦点所在的输入框上。 @type {Map<string,SessionView>} */
const slotViews = new Map();

/** 辅助对话的输入框挂载时登记，卸载时传 null。 @param {string} slot @param {SessionView|null} view */
export function registerSlotView(slot, view) {
  if (view) slotViews.set(slot, view);
  else slotViews.delete(slot);
}

/** 焦点所在的输入框。 */
function focusedSlot() {
  const host = document.activeElement?.closest("[data-composer-slot]");
  return (host instanceof HTMLElement && host.dataset.composerSlot) || "main";
}

/** 焦点在辅助对话的输入框里时是它的会话；否则 undefined（主输入框）。 */
function focusedView() {
  return slotViews.get(focusedSlot());
}

/** @param {SessionView|null} [view] */
export function currentMode(view) {
  return viewOf(view)?.mode.value ?? draftMode.value;
}

/** @param {SessionView|null} [view] */
export function currentModel(view) {
  const target = viewOf(view);
  if (target?.model.value) return { provider: target.provider.value, model: target.model.value };
  const draft = draftModel.value;
  if (draft.model) return draft;
  const info = serverInfo.value;
  return { provider: info?.provider || "", model: info?.model || "" };
}

/** 当前模型的思考档位，从低到高；不支持时为空。 @param {SessionView|null} [view] */
export function effortLevels(view) {
  const { provider, model } = currentModel(view);
  return modelList.value.find((m) => m.provider === provider && m.model === model)?.reasoning_levels || [];
}

/** 用户明确选的档位；没选或不属于当前模型时为 null。 @param {SessionView|null} [view] */
function currentEffort(view) {
  const target = viewOf(view);
  const effort = target ? target.effort.value : draftEffort.value;
  const levels = effortLevels(view);
  return effort && (!levels.length || levels.includes(effort)) ? effort : null;
}

/** 这一轮实际用的档位：没选就是模型最高档（与服务端 None 的解析一致），不支持时为 null。 @param {SessionView|null} [view] */
export function effectiveEffort(view) {
  return currentEffort(view) ?? effortLevels(view).at(-1) ?? null;
}

const NO_THOUGHT_LEVELS = new Set(["disabled", "false", "no", "none", "nothink", "no-think", "no_think", "off"]);

/** 关闭思考的档位：进度条不计它。 @param {string} value */
export function isNoThoughtLevel(value) {
  return NO_THOUGHT_LEVELS.has(value.trim().toLowerCase());
}

/** 档位值 → 词条。表外的是供应商自己的档位名，原样显示。 */
const EFFORT_LABELS = new Map([
  ...[...NO_THOUGHT_LEVELS].map((value) => [value, "off"]),
  ...["enable", "enabled", "on", "true"].map((value) => [value, "on"]),
  ...["low", "minimal", "medium", "high", "max", "ultra"].map((value) => [value, value]),
  ...["extra-high", "extra_high", "xhigh"].map((value) => [value, "xhigh"]),
]);

/** @param {string} value */
export function effortLabel(value) {
  const key = EFFORT_LABELS.get(value.trim().toLowerCase());
  return key ? t(`effort.${key}`) : value;
}

/** @param {string} mode @param {SessionView|null} [target] */
export async function setMode(mode, target) {
  if (mode === "yolo") {
    const ok = await confirmDialog(t("mode.yoloTitle"), t("mode.yoloText"), { ok: t("mode.yoloOk"), danger: true });
    if (!ok) return;
  }
  const view = peekView(target);
  if (!view) {
    draftMode.value = mode;
    // 草稿态也记一笔：这个工作区新建任务时沿用它。
    setWorkspaceMode(activeWorkspace.peek(), mode);
    return;
  }
  try {
    const result = await rpc("session.set_mode", { mode, session_id: view.id });
    const applied = result.mode || mode;
    view.mode.value = applied;
    setWorkspaceMode(view.workspace.peek(), applied);
  } catch (error) {
    toast(t("mode.failed", { error: /** @type {Error} */ (error).message }), "error");
  }
}

/** Ctrl+Shift+M：焦点所在的输入框切到下一个模式。 */
export function cycleMode() {
  const view = focusedView();
  const order = ["plan", "edit", "yolo", "build"];
  setMode(order[(order.indexOf(currentMode(view)) + 1) % order.length], view);
}

export async function loadModels() {
  try {
    const result = await rpc("models.list", {});
    modelList.value = result.models || [];
    modelsLoaded.value = true;
  } catch (error) {
    toast(t("model.loadFailed", { error: /** @type {Error} */ (error).message }), "error");
  }
}

/** 先改界面再等服务端：拖滑杆时每一档都要立刻跟手。 @param {string|null} effort @param {SessionView|null} [target] */
export async function setEffort(effort, target) {
  const view = peekView(target);
  if (!view) {
    draftEffort.value = effort;
    return;
  }
  const previous = view.effort.peek();
  view.effort.value = effort;
  try {
    const result = await rpc("session.set_effort", { session_id: view.id, effort: effort ?? undefined });
    view.effort.value = result.effort ?? null;
  } catch (error) {
    view.effort.value = previous;
    toast(t("effort.failed", { error: /** @type {Error} */ (error).message }), "error");
  }
}

/** Ctrl+T：焦点所在的输入框按模型声明的顺序切到下一档，最高档之后回到第一档；不足两档时不动。 */
export async function cycleEffort() {
  const view = focusedView();
  if (!modelList.peek().length) await loadModels();
  const levels = effortLevels(view);
  if (levels.length < 2) return;
  const index = levels.indexOf(effectiveEffort(view));
  setEffort(levels[index === -1 ? 0 : (index + 1) % levels.length], view);
}

/**
 * 换了模型，原来的档位就不作数：回到新模型的最高档（服务端 set_model 同样清掉）。
 * @param {{provider:string,model:string}} target @param {SessionView|null} [session]
 */
export async function selectModel(target, session) {
  const view = peekView(session);
  if (!view) {
    const draft = currentModel(null);
    if (draft.provider !== target.provider || draft.model !== target.model) draftEffort.value = null;
    draftModel.value = target;
    return;
  }
  try {
    const result = await rpc("session.set_model", { ...target, session_id: view.id });
    const provider = result.provider || target.provider;
    const model = result.model || target.model;
    if (provider !== view.provider.peek() || model !== view.model.peek()) view.effort.value = null;
    view.provider.value = provider;
    view.model.value = model;
  } catch (error) {
    toast(t("model.failed", { error: /** @type {Error} */ (error).message }), "error");
  }
}

/** 点外面收起。 @param {boolean} open @param {()=>void} close */
export function useOutsideClose(open, close) {
  const ref = useRef(/** @type {HTMLDivElement|null} */ (null));
  useEffect(() => {
    if (!open) return;
    const onDown = (/** @type {MouseEvent} */ e) => {
      if (!ref.current?.contains(/** @type {Node} */ (e.target))) close();
    };
    const onKey = (/** @type {KeyboardEvent} */ e) => {
      if (e.key === "Escape") close();
    };
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [open]);
  return ref;
}

/** 辅助对话的输入框给出 `view`；元素 id 只留在主输入框上。 @param {{view?:SessionView}} props */
export function ModePicker({ view }) {
  const [open, setOpen] = useState(false);
  const ref = useOutsideClose(open, () => setOpen(false));
  const mode = currentMode(view);
  const info = MODES.find((m) => m.value === mode) || MODES[0];
  const main = view === undefined;
  return html`<div class="mode-wrap" id=${main ? "mode-wrap" : undefined} ref=${ref}>
    <button
      id=${main ? "mode-pill" : undefined}
      class=${"mode-pill" + (mode === "yolo" ? " warn" : "")}
      title=${t("mode.pillTitle", { label: t(`mode.${mode}`), desc: t(`mode.${mode}Desc`) })}
      aria-label=${t("mode.switch")}
      aria-expanded=${open}
      onClick=${() => setOpen(!open)}
    >
      <${Icon} name=${info.icon} />
      <span id=${main ? "mode-label" : undefined} class="mode-label">${t(`mode.${mode}`)}</span>
      <${Icon} name="chevron-down" class="chev" />
    </button>
    ${open
      ? html`<div id=${main ? "mode-menu" : undefined} class="mode-menu" role="menu">
          ${MODES.map(
            (m) => html`<button
              class=${"mm-item" + (m.value === mode ? " active" : "")}
              role="menuitemradio"
              aria-checked=${m.value === mode}
              onClick=${() => {
                setOpen(false);
                setMode(m.value, view);
              }}
            >
              <span class="check" dangerouslySetInnerHTML=${{ __html: m.value === mode ? iconSvg("check") : "" }}></span>
              <span class="mm-icon" dangerouslySetInnerHTML=${{ __html: iconSvg(m.icon) }}></span>
              <span class="mm-text">
                <span class="mm-name">${t(`mode.${m.value}`)}</span>
                <span class="mm-desc">${t(`mode.${m.value}Desc`)}</span>
              </span>
            </button>`,
          )}
        </div>`
      : null}
  </div>`;
}

/** 由 Ctrl+M 打开模型菜单：`slot` 是焦点所在的输入框，只有它的菜单打开。 */
export const modelMenuRequest = signal({ count: 0, slot: "main" });

export function requestModelMenu() {
  modelMenuRequest.value = { count: modelMenuRequest.peek().count + 1, slot: focusedSlot() };
}

/** @param {number} value */
export function formatTokens(value) {
  if (value >= 1_000_000) return `${(value / 1_000_000).toFixed(1)}M`;
  if (value >= 1000) return `${(value / 1000).toFixed(value >= 10000 ? 0 : 1)}K`;
  return String(value);
}
