// @ts-check
// 虚拟列表：只渲染视口附近的行，几千行也不卡。
import { useLayoutEffect, useRef, useState } from "preact/hooks";
import { html } from "./html.js";

/**
 * 跳转用的句柄：`scrollToIndex` 把第几项滚到视口的上沿、中间或下沿（还没量过的按估算），
 * `indexOfKey` 查某一项现在排第几。
 * @typedef {{scrollToIndex:(index:number,align?:"start"|"center"|"end")=>void,indexOfKey:(key:string)=>number}} VirtualHandle
 */

/**
 * 只渲染视口附近的行，上下各多渲染 `overscan` 行。没量过的行按 `estimate` 算高（可以按内容给每行不同的估算），
 * 挂上后立刻实测：收起的行就是定高，展开变高的行也能对上。`sizeKeyOf` 区分同一行的不同形态（比如展开和收起），
 * 各记各的高度。行用 `top` 定位而不是 transform，行内 `position: sticky` 的标题仍以滚动容器为参照
 * （原版 GitPane 的做法）。
 *
 * 给了 `scroller` 就不自己滚：列表只是外部滚动容器里的一段内容（时间线：列表下面还有在跑的一轮）。
 * 视口上方的行量出来的高度和估算不同时，把滚动位置跟着挪，看着的内容不跳；`anchored()` 为真（贴底跟随）时不挪，由跟随负责。
 * @template T
 * @param {{
 *   items:T[],
 *   keyOf:(item:T)=>string,
 *   sizeKeyOf?:(item:T)=>string,
 *   estimate:number|((item:T)=>number),
 *   overscan?:number,
 *   class?:string,
 *   render:(item:T,index:number)=>any,
 *   scroller?:{current:HTMLElement|null},
 *   anchored?:()=>boolean,
 *   handle?:{current:VirtualHandle|null},
 * }} props
 */
export function VirtualList({ items, keyOf, sizeKeyOf = keyOf, estimate, overscan = 14, class: extra, render, scroller: outer, anchored, handle }) {
  const own = useRef(/** @type {HTMLDivElement|null} */ (null));
  const body = useRef(/** @type {HTMLDivElement|null} */ (null));
  const sizes = useRef(/** @type {Map<string,number>} */ (new Map()));
  const [view, setView] = useState({ top: 0, height: 0 });
  const [, setMeasured] = useState(0);
  const rows = useRef(/** @type {ResizeObserver|null} */ (null));
  /** 最近一次渲染的布局，给观察者和句柄用。 */
  const layout = useRef({ items, offsets: /** @type {number[]} */ ([0]) });
  const props = useRef({ anchored, sizeKeyOf, estimate });
  props.current = { anchored, sizeKeyOf, estimate };

  const scrollNode = () => (outer ? outer.current : own.current);
  /** 列表在滚动内容里的位置：外部容器里上面可能还有别的内容。 */
  const bodyTop = () => {
    const node = scrollNode();
    const inner = body.current;
    if (!node || !inner || !outer) return 0;
    return inner.getBoundingClientRect().top - node.getBoundingClientRect().top + node.scrollTop;
  };
  /** @param {T} item */
  const guess = (item) => {
    const { estimate: value } = props.current;
    return typeof value === "function" ? value(item) : value;
  };

  // 视口位置：滚动、容器尺寸变化
  useLayoutEffect(() => {
    const node = scrollNode();
    if (!node) return;
    const update = () => {
      const top = node.scrollTop - bodyTop();
      setView((prev) => (prev.top === top && prev.height === node.clientHeight ? prev : { top, height: node.clientHeight }));
    };
    update();
    const resize = new ResizeObserver(update);
    resize.observe(node);
    if (body.current && outer) resize.observe(body.current);
    node.addEventListener("scroll", update, { passive: true });
    return () => {
      resize.disconnect();
      node.removeEventListener("scroll", update);
    };
  }, [outer]);

  /**
   * 记下量到的高度。视口上方的行变了高度时返回要挪的距离。
   * @param {HTMLElement} row
   */
  const record = (row) => {
    const key = row.dataset.sizeKey;
    if (!key || !row.isConnected) return null;
    const height = row.offsetHeight;
    const known = sizes.current.has(key);
    const index = Number(row.dataset.index);
    const before = sizes.current.get(key) ?? guess(layout.current.items[index]);
    if (known && height === before) return null;
    sizes.current.set(key, height);
    const node = scrollNode();
    const top = layout.current.offsets[index] ?? 0;
    const above = !!node && top + before <= node.scrollTop - bodyTop();
    return above ? height - before : 0;
  };

  /** @param {number} shift */
  const settle = (shift) => {
    const node = scrollNode();
    if (shift && node && !props.current.anchored?.()) node.scrollTop += shift;
    setMeasured((n) => n + 1);
  };

  // 行高：渲染出来的行都观察着，内容异步变化（比如 diff 加载完）也能量到
  useLayoutEffect(() => {
    rows.current = new ResizeObserver((entries) => {
      let changed = false;
      let shift = 0;
      for (const entry of entries) {
        const moved = record(/** @type {HTMLElement} */ (entry.target));
        if (moved === null) continue;
        changed = true;
        shift += moved;
      }
      if (changed) settle(shift);
    });
    return () => rows.current?.disconnect();
  }, []);

  // 每次渲染后：新挂上的行立刻量（不等观察者下一帧报，免得按估算的位置先画一帧），并交给观察者；移出 DOM 的行观察者自己会丢掉
  useLayoutEffect(() => {
    const observer = rows.current;
    if (!observer || !body.current) return;
    let changed = false;
    let shift = 0;
    for (const row of /** @type {HTMLCollectionOf<HTMLElement>} */ (body.current.children)) {
      observer.observe(row);
      if (sizes.current.has(row.dataset.sizeKey || "")) continue;
      const moved = record(row);
      if (moved === null) continue;
      changed = true;
      shift += moved;
    }
    if (changed) settle(shift);
  });

  const count = items.length;
  const offsets = new Array(count + 1);
  offsets[0] = 0;
  for (let index = 0; index < count; index++) offsets[index + 1] = offsets[index] + (sizes.current.get(sizeKeyOf(items[index])) ?? guess(items[index]));
  layout.current = { items, offsets };
  if (handle) {
    handle.current = {
      scrollToIndex(index, align = "start") {
        const node = scrollNode();
        const { offsets: at } = layout.current;
        if (!node || index < 0 || index >= at.length - 1) return;
        const size = at[index + 1] - at[index];
        const top = bodyTop() + at[index];
        const target = align === "center" ? top - (node.clientHeight - size) / 2 : align === "end" ? top + size - node.clientHeight : top;
        node.scrollTop = Math.max(0, target);
      },
      indexOfKey(key) {
        return layout.current.items.findIndex((item) => keyOf(item) === key);
      },
    };
  }
  // 第一个底边越过视口顶部的行
  let low = 0;
  let high = count;
  while (low < high) {
    const mid = (low + high) >> 1;
    if (offsets[mid + 1] <= view.top) low = mid + 1;
    else high = mid;
  }
  let end = low;
  while (end < count && offsets[end] < view.top + view.height) end++;
  const start = Math.max(0, low - overscan);
  end = Math.min(count, end + overscan);

  const list = html`<div class=${"vlist-body" + (outer && extra ? ` ${extra}` : "")} ref=${body} style=${{ height: `${offsets[count]}px` }}>
    ${items.slice(start, end).map((item, offset) => {
      const index = start + offset;
      return html`<div key=${keyOf(item)} class="vlist-row" data-size-key=${sizeKeyOf(item)} data-index=${index} style=${{ top: `${offsets[index]}px` }}>${render(item, index)}</div>`;
    })}
  </div>`;
  if (outer) return list;
  return html`<div class=${"vlist" + (extra ? ` ${extra}` : "")} ref=${own}>${list}</div>`;
}
