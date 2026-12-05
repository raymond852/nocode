// @ts-check
// 输入框的模型入口：模型和思考强度合成一个按钮、一个菜单（对齐原版 ModelConfigSelect 的 Composer 合并入口）。
// 菜单从上到下：供应商（二级菜单切换）、当前供应商的模型、思考强度滑杆。选模型、调档都不关菜单。
import { useEffect, useLayoutEffect, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { commandShortcut } from "../core/commands.js";
import { providerInitial, providerLabel } from "../core/providers.js";
import { openSettings } from "../settings/bridge.js";
import {
  currentModel,
  effectiveEffort,
  effortLabel,
  effortLevels,
  isNoThoughtLevel,
  loadModels,
  modelList,
  modelMenuRequest,
  modelsLoaded,
  selectModel,
  setEffort,
  useOutsideClose,
} from "./pickers.js";

// 固定种子：重绘不重新随机，最高档的气泡错峰流动（取自原版）。
const EFFORT_BUBBLES = [
  { top: 4, size: 2, duration: 2.6, delay: -0.4 },
  { top: 14, size: 3, duration: 3.2, delay: -2.1 },
  { top: 8, size: 4, duration: 2.8, delay: -1.1 },
  { top: 18, size: 2, duration: 3.6, delay: -0.8 },
  { top: 3, size: 3, duration: 3, delay: -2.5 },
  { top: 12, size: 2, duration: 3.4, delay: -1.7 },
  { top: 6, size: 3, duration: 3.1, delay: -0.9 },
  { top: 17, size: 4, duration: 2.9, delay: -2.3 },
  { top: 10, size: 2, duration: 3.5, delay: -0.2 },
  { top: 2, size: 2, duration: 2.7, delay: -1.8 },
  { top: 15, size: 3, duration: 3.3, delay: -1.2 },
  { top: 7, size: 4, duration: 3.6, delay: -3.1 },
];

const HIGHSPEED_BUBBLES = Array.from({ length: 32 }, (_, index) => ({
  ...EFFORT_BUBBLES[index % EFFORT_BUBBLES.length],
  duration: (8 + (index % 5)) / 10,
  delay: -index * 0.137,
}));

/** 滑块直径：填充宽度和滑块位置都扣掉两端各半个。 */
const THUMB = 28;
/** 菜单离窗口边缘至少留这么多（原版 collisionPadding）。 */
const EDGE = 12;
/** 菜单与按钮、二级菜单与主菜单的间距。 */
const GAP = 4;
/** 合并入口打开时按钮至少这么宽，放得下「选择模型」。 */
const OPEN_MIN_WIDTH = 128;
/** 窄窗口放不下二级菜单：供应商列表改为在主菜单里原地展开。 */
const NARROW = "(max-width: 639px)";
/** 模型列表上下渐隐的高度，与样式里的一致。 */
const FADE = 24;
/** 指针离开供应商一行后，这么久内正往二级菜单去就不收起（原版 Radix 的 grace area）。 */
const GRACE_MS = 300;
const RANGE_KEYS = new Set(["Home", "End", "ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "PageUp", "PageDown"]);

/** GLM FlashX 与 Highspeed 共用蓝色视觉；只按模型名判定，避免误命中其他品牌。 @param {string} name */
function isGlmHighspeedModel(name) {
  return /glm/i.test(name) && /highspeed|flashx/i.test(name);
}

/** @param {any[]} models @returns {{provider:string,items:any[]}[]} */
function providerGroups(models) {
  /** @type {{provider:string,items:any[]}[]} */
  const groups = [];
  for (const entry of models) {
    let group = groups.find((g) => g.provider === entry.provider);
    if (!group) groups.push((group = { provider: entry.provider, items: [] }));
    group.items.push(entry);
  }
  return groups;
}

/**
 * 档位文字和进度：未选、关闭档都是零进度；模型没有档位时显示横线。
 * @param {string[]} levels @param {string|null} value
 */
function thoughtDisplay(levels, value) {
  if (!value || !levels.includes(value)) return { label: "—", progress: 0 };
  const thinking = levels.filter((level) => !isNoThoughtLevel(level));
  const progress = isNoThoughtLevel(value) ? 0 : ((thinking.indexOf(value) + 1) / thinking.length) * 100;
  return { label: effortLabel(value), progress };
}

function useNarrow() {
  const [narrow, setNarrow] = useState(() => matchMedia(NARROW).matches);
  useEffect(() => {
    const media = matchMedia(NARROW);
    const update = () => setNarrow(media.matches);
    media.addEventListener("change", update);
    return () => media.removeEventListener("change", update);
  }, []);
  return narrow;
}

/**
 * 列表能滚时，还有内容的那一头渐隐（原版 ScrollFadeViewport）；状态写在 data-scroll-mask 上。
 * 每次重绘都重量一遍：换供应商后列表内容会变。
 * @param {{current: HTMLElement|null}} ref
 */
function useScrollFade(ref) {
  useLayoutEffect(() => {
    const list = ref.current;
    if (!list) return;
    const update = () => {
      const max = list.scrollHeight - list.clientHeight;
      const top = max > 1 && list.scrollTop > 1;
      const bottom = max > 1 && list.scrollTop < max - 1;
      list.dataset.scrollMask = top && bottom ? "both" : top ? "top" : bottom ? "bottom" : "none";
    };
    update();
    list.addEventListener("scroll", update, { passive: true });
    const observer = new ResizeObserver(update);
    observer.observe(list);
    return () => {
      list.removeEventListener("scroll", update);
      observer.disconnect();
    };
  });
}

/**
 * 指针是否在「离开供应商一行的点 → 二级菜单近边」的三角区里；顶点往回让 5px，留点上下余量。
 * @param {{x:number,y:number}} from @param {PointerEvent} e @param {DOMRect} sub
 */
function inGrace(from, e, sub) {
  const toRight = sub.left >= from.x;
  const apex = from.x + (toRight ? -5 : 5);
  const edge = toRight ? sub.left : sub.right;
  const t = (e.clientX - apex) / (edge - apex);
  if (t < 0 || t > 1) return false;
  return e.clientY >= from.y + (sub.top - from.y) * t && e.clientY <= from.y + (sub.bottom - from.y) * t;
}

/**
 * 方向键在同一层菜单项之间移动焦点；到头不循环（与原版菜单一致）。
 * @param {KeyboardEvent} e @param {HTMLElement} box @param {string} selector
 */
function moveFocus(e, box, selector) {
  const items = /** @type {HTMLElement[]} */ ([...box.querySelectorAll(selector)]).filter(
    (el) => !(/** @type {HTMLButtonElement} */ (el).disabled),
  );
  if (!items.length) return false;
  const index = items.indexOf(/** @type {HTMLElement} */ (document.activeElement));
  /** @type {Record<string,number>} */
  const targets = {
    ArrowDown: index < 0 ? 0 : Math.min(index + 1, items.length - 1),
    ArrowUp: index < 0 ? items.length - 1 : Math.max(index - 1, 0),
    Home: 0,
    End: items.length - 1,
  };
  if (!(e.key in targets)) return false;
  e.preventDefault();
  items[targets[e.key]].focus();
  return true;
}

/** 文字变化时新文字从下方滚入（原版 RollingToolbarLabel）；首次渲染不动。 @param {{label:string}} props */
function RollingLabel({ label }) {
  const seen = useRef({ label, changed: false });
  if (seen.current.label !== label) seen.current = { label, changed: true };
  return html`<span class="rolling-label" title=${label}>
    <span key=${label} class=${"rolling-text" + (seen.current.changed ? " roll" : "")}>${label}</span>
  </span>`;
}

/** 按钮里的档位：宽时是文字，窄时收成一根竖条。 @param {{levels:string[],value:string|null,highspeed:boolean}} props */
function ThoughtIndicator({ levels, value, highspeed }) {
  const { label, progress } = thoughtDisplay(levels, value);
  return html`<span class="thought-label">${label}</span>
    <span class="thought-meter" data-highspeed=${highspeed} aria-hidden="true">
      <span class="thought-meter-fill" style=${{ height: `${progress}%` }}></span>
    </span>`;
}

/**
 * 思考强度滑杆：原生 range 管键盘和拖动，上面盖一层只看不点的轨道、档位点和滑块。
 * @param {{levels:string[],value:string|null,highspeed:boolean,modelKey:string,onChange:(level:string)=>void}} props
 */
function EffortSlider({ levels, value, highspeed, modelKey, onChange }) {
  const [hovered, setHovered] = useState(/** @type {number|null} */ (null));
  const index = value ? levels.indexOf(value) : -1;
  const last = levels.length - 1;
  const progress = index > 0 ? index / last : 0;
  const filled = index >= 0 && !isNoThoughtLevel(levels[index]);
  const max = filled && index === last;
  /** @param {number} next */
  const pick = (next) => {
    const level = levels[next];
    if (level && level !== value) onChange(level);
  };
  /** range 盖住了档位点，按坐标反馈悬停。 @param {PointerEvent} e */
  const hover = (e) => {
    const rect = /** @type {HTMLElement} */ (e.currentTarget).getBoundingClientRect();
    const track = rect.width - THUMB;
    const at = Math.round(((e.clientX - rect.left - THUMB / 2) / track) * last);
    const center = rect.left + THUMB / 2 + (track * at) / last;
    setHovered(e.pointerType !== "touch" && levels[at] && Math.abs(e.clientX - center) <= 10 ? at : null);
  };
  return html`<div class="effort-slider">
    <div key=${`${modelKey}|${levels.join(",")}`} class="effort-slider-visual" aria-hidden="true">
      <div class="effort-track">
        <div class="effort-track-border"></div>
        <div
          class="effort-fill"
          data-max=${max}
          data-highspeed=${highspeed}
          style=${{ width: filled ? `calc(${THUMB / 2}px + (100% - ${THUMB}px) * ${progress})` : "0" }}
        >
          ${max
            ? html`<div class="effort-bubbles">
                ${(highspeed ? HIGHSPEED_BUBBLES : EFFORT_BUBBLES).map(
                  (bubble) => html`<span
                    class="effort-bubble"
                    style=${{ top: `${bubble.top}px`, animationDuration: `${bubble.duration}s`, animationDelay: `${bubble.delay}s` }}
                  >
                    <span style=${{ width: `${bubble.size}px`, height: `${bubble.size}px` }}></span>
                  </span>`,
                )}
              </div>`
            : null}
        </div>
      </div>
      <div class="effort-stops">
        ${levels.map(
          (level, i) =>
            html`<span key=${level} class="effort-stop" data-filled=${filled && i <= index} data-hovered=${hovered === i}></span>`,
        )}
      </div>
      <div class="effort-thumb" style=${{ left: `calc((100% - ${THUMB}px) * ${progress})` }}></div>
    </div>
    <input
      type="range"
      class="effort-range"
      data-item="main"
      min="0"
      max=${last}
      step="1"
      value=${Math.max(0, index)}
      aria-label=${t("effort.heading")}
      aria-valuetext=${thoughtDisplay(levels, value).label}
      onPointerMove=${hover}
      onPointerLeave=${() => setHovered(null)}
      onInput=${(/** @type {any} */ e) => pick(Number(e.currentTarget.value))}
      onPointerUp=${(/** @type {any} */ e) => pick(Number(e.currentTarget.value))}
      onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
        // 方向键归滑杆，不让菜单拿去移动焦点
        if (e.key !== "Escape") e.stopPropagation();
      }}
      onKeyUp=${(/** @type {any} */ e) => {
        if (RANGE_KEYS.has(e.key)) pick(Number(e.currentTarget.value));
      }}
    />
  </div>`;
}

/**
 * 辅助对话的输入框给出 `view` 和它的 `slot`；元素 id 只留在主输入框上。
 * @param {{view?:import("../chat/model.js").SessionView,slot?:string}} props
 */
export function ModelPicker({ view, slot = "main" }) {
  const main = view === undefined;
  const [open, setOpen] = useState(false);
  const [providerOpen, setProviderOpen] = useState(false);
  const [pending, setPending] = useState(false);
  const [openWidth, setOpenWidth] = useState(0);
  const narrow = useNarrow();
  const close = () => {
    setOpen(false);
    setProviderOpen(false);
  };
  const ref = useOutsideClose(open, close);
  const buttonRef = useRef(/** @type {HTMLButtonElement|null} */ (null));
  const menuRef = useRef(/** @type {HTMLDivElement|null} */ (null));
  const subRef = useRef(/** @type {HTMLDivElement|null} */ (null));
  const listRef = useRef(/** @type {HTMLDivElement|null} */ (null));
  const providerRowRef = useRef(/** @type {HTMLButtonElement|null} */ (null));
  const focusSub = useRef(false);
  const graceFrom = useRef(/** @type {{x:number,y:number,time:number}|null} */ (null));
  const everOpened = useRef(false);
  // 只认挂载之后的新请求：换会话重建输入框时不能因为旧计数自己弹开
  const lastRequest = useRef(modelMenuRequest.peek().count);

  const show = () => {
    // 先量按钮再换成「选择模型」：打开后按钮宽度不跳
    setOpenWidth(buttonRef.current?.getBoundingClientRect().width || 0);
    everOpened.current = true;
    loadModels();
    setOpen(true);
  };
  // 思考强度的档位在模型列表里，进页面就要知道
  useEffect(() => {
    loadModels();
  }, []);
  // 快捷键打开和拿焦点都在绘制前做完：紧跟着按的方向键不会落进输入框
  useLayoutEffect(() => {
    const request = modelMenuRequest.value;
    if (request.count === lastRequest.current) return;
    lastRequest.current = request.count;
    // 焦点所在的输入框才打开
    if (request.slot === slot && !open) show();
  }, [modelMenuRequest.value]);
  useLayoutEffect(() => {
    // 这时菜单还没摆好位置，聚焦不能带着滚动
    if (open) menuRef.current?.focus({ preventScroll: true });
  }, [open]);

  // 菜单在按钮上方居中，左右碰到窗口边缘就挪回来
  useLayoutEffect(() => {
    if (!open) return;
    const place = () => {
      const wrap = ref.current;
      const menu = menuRef.current;
      if (!wrap || !menu) return;
      const box = wrap.getBoundingClientRect();
      const width = menu.offsetWidth;
      const left = Math.max(EDGE, Math.min(box.left + box.width / 2 - width / 2, innerWidth - EDGE - width));
      menu.style.left = `${left - box.left}px`;
      menu.style.maxHeight = `${Math.max(160, box.top - GAP - EDGE)}px`;
    };
    place();
    addEventListener("resize", place);
    return () => removeEventListener("resize", place);
  }, [open]);

  // 二级菜单顶边对齐主菜单，右边放不下就放左边，底边放不下就往上挪
  useLayoutEffect(() => {
    const menu = menuRef.current;
    const sub = subRef.current;
    if (!providerOpen || narrow || !menu || !sub) return;
    const box = menu.getBoundingClientRect();
    const toRight = box.right + GAP + sub.offsetWidth <= innerWidth - EDGE;
    sub.style.left = toRight ? `calc(100% + ${GAP + 1}px)` : "auto";
    sub.style.right = toRight ? "auto" : `calc(100% + ${GAP + 1}px)`;
    sub.style.maxHeight = `${innerHeight - 2 * EDGE}px`;
    const top = Math.max(EDGE, Math.min(box.top, innerHeight - EDGE - sub.offsetHeight));
    sub.style.top = `${top - box.top - 1}px`;
    if (focusSub.current) {
      focusSub.current = false;
      /** @type {HTMLElement|null} */ (sub.querySelector('[aria-checked="true"]') || sub.querySelector("[data-item]"))?.focus();
    }
  }, [providerOpen, narrow, modelList.value]);

  const current = currentModel(view);
  // 窄窗口展开供应商时模型列表让位，收起后是新的列表
  const listShown = open && !(narrow && providerOpen);
  useScrollFade(listRef);
  // 模型多时当前那个可能在列表下面：列表出现或换了供应商就从头显示，被盖住再把它滚到中间
  useLayoutEffect(() => {
    const list = listRef.current;
    if (!listShown || !list) return;
    list.scrollTop = 0;
    const item = /** @type {HTMLElement|null} */ (list.querySelector('[aria-checked="true"]'));
    if (!item) return;
    const top = item.getBoundingClientRect().top - list.getBoundingClientRect().top;
    if (top + item.offsetHeight > list.clientHeight - FADE) list.scrollTop = top - (list.clientHeight - item.offsetHeight) / 2;
  }, [listShown, current.provider]);

  const models = modelList.value;
  const groups = providerGroups(models);
  // 当前 provider 可能已经不在清单里（刚删掉 / 换过配置）：退回第一组，
  // 否则菜单里一个模型都没有，只能靠供应商二级菜单才能选。
  const group = groups.find((g) => g.provider === current.provider) ?? groups[0];
  const levels = effortLevels(view);
  const effort = effectiveEffort(view);
  const hasModel = Boolean(current.model);
  const highspeed = isGlmHighspeedModel(current.model);

  // 没配任何模型是正常状态：直接给设置入口，不展开空菜单
  if (modelsLoaded.value && !models.length) {
    return html`<div class="model-wrap" id=${main ? "model-wrap" : undefined}>
      <button class="model-manage" onClick=${() => openSettings("model")}>${t("model.manage")}</button>
    </div>`;
  }

  const manage = () => {
    close();
    openSettings("model");
  };
  /** @param {{provider:string,model:string}} target */
  const switchTo = async (target) => {
    setPending(true);
    try {
      await selectModel({ provider: target.provider, model: target.model }, view);
    } finally {
      setPending(false);
    }
  };
  /** 换供应商：同名模型优先，没有就用它的第一个。 @param {{provider:string,items:any[]}} target */
  const pickProvider = (target) => {
    if (pending) return;
    setProviderOpen(false);
    // 焦点回到供应商一行；窄窗口里这一行要等列表收起后才重新出现
    requestAnimationFrame(() => providerRowRef.current?.focus());
    if (target.provider === current.provider) return;
    const entry = target.items.find((m) => m.model === current.model) ?? target.items[0];
    if (entry) switchTo(entry);
  };
  /** 键盘打开时焦点进二级菜单，鼠标打开时留在原处。 */
  const openProviders = (/** @type {boolean} */ withFocus) => {
    focusSub.current = withFocus && !narrow;
    setProviderOpen(true);
  };

  const shortcut = commandShortcut("openModelMenu");
  const fullLabel = hasModel ? `${providerLabel(current.provider)}/${current.model}` : t("model.selectModel");
  const thought = hasModel ? thoughtDisplay(levels, effort).label : "";
  const openLabel = open && hasModel;
  const subItem = narrow ? "main" : "sub";

  const providerList = html`<div class="provider-list" role="group" aria-label=${t("model.provider")}>
      ${groups.map((g) => {
        const active = g.provider === current.provider;
        return html`<button
          key=${g.provider}
          class="mm-row mm-radio"
          role="menuitemradio"
          aria-checked=${active}
          data-item=${subItem}
          onClick=${() => pickProvider(g)}
        >
          <span class="provider-logo" aria-hidden="true">${providerInitial(g.provider)}</span>
          <span class="provider-sub-name">${providerLabel(g.provider)}</span>
          ${active ? html`<${Icon} name="check" class="mm-check" />` : null}
        </button>`;
      })}
    </div>
    <div class="mm-sep"></div>
    <button class="mm-row" role="menuitem" data-item=${subItem} onClick=${manage}>${t("model.manage")}</button>`;

  const providerRow = html`<button
    ref=${providerRowRef}
    class=${"mm-row provider-row" + (providerOpen ? " open" : "")}
    role="menuitem"
    data-item="main"
    aria-haspopup="menu"
    aria-expanded=${providerOpen}
    aria-label=${`${t("model.provider")}: ${group ? providerLabel(group.provider) : "—"}`}
    disabled=${!groups.length}
    onPointerEnter=${(/** @type {PointerEvent} */ e) => {
      if (!narrow && e.pointerType === "mouse") openProviders(false);
    }}
    onClick=${(/** @type {MouseEvent} */ e) => openProviders(e.detail === 0)}
    onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
      if (e.key === "ArrowRight" && !narrow) {
        e.preventDefault();
        openProviders(true);
      }
    }}
  >
    <span class="provider-title">
      ${group ? html`<span class="provider-logo" aria-hidden="true">${providerInitial(group.provider)}</span>` : null}
      <span class="provider-name">${group ? providerLabel(group.provider) : "—"}</span>
    </span>
    <${Icon} name="chevron-right" class="mm-chev" />
  </button>`;

  const modelRows = (group?.items || []).map((m) => {
    const active = group.provider === current.provider && m.model === current.model;
    return html`<button
      key=${m.model}
      class="mm-row mm-radio"
      role="menuitemradio"
      aria-checked=${active}
      data-item="main"
      onClick=${() => {
        if (!active && !pending) switchTo(m);
      }}
    >
      <span class="mm-row-main">
        <span class="mm-row-name" title=${m.model}>${m.model}</span>
        ${m.supports_image ? html`<span class="vision-badge" title=${t("model.vision")}>${t("model.vision")}</span>` : null}
      </span>
      ${active ? html`<${Icon} name="check" class="mm-check" />` : null}
    </button>`;
  });

  const effortSection = levels.length
    ? html`<div class="mm-sep"></div>
        <div class="effort-section">
          <div class="effort-heading">
            <span class="effort-heading-label">${t("effort.heading")}</span>
            <span class="effort-heading-value"><${RollingLabel} label=${thoughtDisplay(levels, effort).label} /></span>
            ${levels.length > 1 && commandShortcut("cycleThoughtLevel")
              ? html`<kbd class="shortcut-badge">${commandShortcut("cycleThoughtLevel")}</kbd>`
              : null}
          </div>
          ${levels.length > 1
            ? html`<${EffortSlider}
                levels=${levels}
                value=${effort}
                highspeed=${highspeed}
                modelKey=${`${current.provider}/${current.model}`}
                onChange=${(/** @type {string} */ level) => {
                  if (!pending) setEffort(level, view);
                }}
              />`
            : null}
        </div>`
    : null;

  return html`<div class="model-wrap" id=${main ? "model-wrap" : undefined} ref=${ref}>
    <button
      id=${main ? "model-pill" : undefined}
      ref=${buttonRef}
      class=${"model-trigger" + (hasModel ? "" : " empty") + (openLabel ? " open-label" : "")}
      style=${openLabel ? { width: `${Math.max(openWidth, OPEN_MIN_WIDTH)}px` } : undefined}
      title=${shortcut ? t("model.pillTitle", { shortcut }) : t("model.selectModel")}
      aria-label=${thought ? `${fullLabel} ${thought}` : fullLabel}
      aria-haspopup="menu"
      aria-expanded=${open}
      onClick=${() => (open ? close() : show())}
    >
      <span class="model-trigger-clip">
        ${openLabel
          ? html`<span key="open" class="model-trigger-frame roll">
              <span class="model-open-label">${t("model.selectModel")}</span>
            </span>`
          : html`<span key="closed" class=${"model-trigger-frame" + (everOpened.current ? " roll" : "")}>
              <span id=${main ? "model-label" : undefined} class="model-label"><${RollingLabel} label=${hasModel ? current.model : t("model.selectModel")} /></span>
              ${hasModel ? html`<${ThoughtIndicator} levels=${levels} value=${effort} highspeed=${highspeed} />` : null}
              <${Icon} name="chevron-down" class="chev" />
            </span>`}
      </span>
    </button>
    ${open
      ? html`<div
          id=${main ? "model-menu" : undefined}
          ref=${menuRef}
          class="model-menu"
          role="menu"
          tabindex="-1"
          aria-label=${t("model.selectModel")}
          onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
            if (e.key === "Escape") {
              close();
              // 焦点回到这个菜单所在的输入框
              /** @type {HTMLElement|null|undefined} */ (ref.current?.closest(".composer")?.querySelector(".prompt"))?.focus();
              return;
            }
            moveFocus(e, /** @type {HTMLElement} */ (e.currentTarget), '[data-item="main"]');
          }}
          onPointerMove=${(/** @type {PointerEvent} */ e) => {
            const target = /** @type {HTMLElement} */ (e.target);
            if (target.closest(".provider-row")) {
              graceFrom.current = { x: e.clientX, y: e.clientY, time: e.timeStamp };
              return;
            }
            if (!providerOpen || narrow || target.closest(".provider-sub")) return;
            // 指到主菜单别的地方，二级菜单就收起；刚离开供应商一行、正斜着往二级菜单去的不算
            const from = graceFrom.current;
            const sub = subRef.current?.getBoundingClientRect();
            if (from && sub && e.timeStamp - from.time < GRACE_MS && inGrace(from, e, sub)) return;
            setProviderOpen(false);
          }}
        >
          ${narrow && providerOpen
            ? html`<button class="mm-row" role="menuitem" data-item="main" onClick=${() => setProviderOpen(false)}>
                  <${Icon} name="chevron-left" />${t("common.back")}
                </button>
                <div class="mm-sep"></div>
                ${providerList}`
            : html`${providerRow}
                ${providerOpen && !narrow
                  ? html`<div
                      ref=${subRef}
                      class="provider-sub"
                      role="menu"
                      aria-label=${t("model.provider")}
                      onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
                        if (e.key === "ArrowLeft") {
                          e.preventDefault();
                          setProviderOpen(false);
                          providerRowRef.current?.focus();
                        } else if (e.key !== "Escape") {
                          moveFocus(e, /** @type {HTMLElement} */ (e.currentTarget), '[data-item="sub"]');
                        }
                        if (e.key !== "Escape") e.stopPropagation();
                      }}
                    >
                      ${providerList}
                    </div>`
                  : null}
                <div class="mm-sep"></div>
                <div class="mm-label">${t("model.models")}</div>
                <div ref=${listRef} class="mm-list" role="group" aria-label=${t("model.models")}>${modelRows}</div>
                ${effortSection}`}
        </div>`
      : null}
  </div>`;
}
