// @ts-check
// 任务内查找（原版 TaskFindDialog + useConversationTimelineFind）：查找栏浮在对话区顶部。
// 「对话」范围在时间线的单元数据上搜（虚拟化后没挂载的行也找得到），跳转时展开工作组、滚到那一轮，再在行里标出文字；
// 「文件变更」范围由 Git 面板接手，两边通过这里的 signal 通信。
import { computed, signal } from "@preact/signals";
import { useEffect, useMemo, useRef } from "preact/hooks";
import { marked } from "marked";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { findOpen } from "../core/commands.js";
import { isComposing } from "../core/ui.js";
import { openFileChanges } from "../panes/links.js";
import { copyableText } from "./genui.js";
import { parseMentions, skillTitle } from "../composer/mentions.js";
import { splitSelections } from "../composer/selections.js";

/** @typedef {import("./model.js").SessionView} SessionView */
/** @typedef {import("./units.js").Unit} Unit */
/** 一处命中：第几个单元（等于单元数时在活尾巴里）、哪一行、所在的工作组、行里第几处。 @typedef {{unit:number,row:string,work:string|null,n:number,key:string}} FindMatch */

/** 查找词，两个范围共用。 */
export const findQuery = signal("");
export const findScope = signal(/** @type {"conversation"|"changes"} */ ("conversation"));
/** 查找栏要定位的项：`nav` 每次导航加一，同一项再按一次也重新定位。 */
export const findTarget = signal({ index: 0, nav: 0 });
/** 当前范围的命中数和当前项，由时间线或 Git 面板回报；`nav` 是回报时已经处理到的那次导航。 */
export const findResult = signal({ count: 0, index: -1, nav: -1 });
/** 已经打开时再按 Cmd+F：把焦点带回输入框。 */
const focusRequest = signal(0);

/** 时间线的两种高亮：所有命中、当前项。Git 面板用自己的一对，两个范围切换时互不清掉。 */
const TIMELINE_NAMES = /** @type {const} */ (["nocode-find", "nocode-find-current"]);

export function openFind() {
  if (findOpen.peek()) focusRequest.value++;
  else findOpen.value = true;
}

/** @param {number} index */
function navigate(index) {
  findTarget.value = { index, nav: findTarget.peek().nav + 1 };
}

/** 查找词规范化：去掉首尾空白、小写、连续空白算一个。 @param {string} value */
export function normalizeQuery(value) {
  return value.trim().toLocaleLowerCase().replace(/\s+/g, " ");
}

/** @param {string} line */
const normalizeLine = (line) => line.toLocaleLowerCase().replace(/\s+/g, " ").trim();

const HIGHLIGHTS = /** @type {any} */ (globalThis.CSS)?.highlights;
const HighlightClass = /** @type {any} */ (globalThis).Highlight;

/** CSS Custom Highlight：不改 DOM。没有 range 就删掉这个名字。 @param {string} name @param {Range[]} ranges @param {number} [priority] */
export function setHighlight(name, ranges, priority = 0) {
  if (!HIGHLIGHTS || !HighlightClass) return;
  if (!ranges.length) {
    HIGHLIGHTS.delete(name);
    return;
  }
  const highlight = new HighlightClass(...ranges);
  highlight.priority = priority;
  HIGHLIGHTS.set(name, highlight);
}

/** 不算正文的部分：表单、代码块标题栏（语言名和按钮）、交互视图卡片、diff 的行号和正负号。 */
const SKIP = "input,textarea,select,[contenteditable='true'],[data-find-ignore],.code-head,.genui-card,.genui-notice,.diff-path,.diff-more,.ln,.sign";
const BLOCKS = new Set(["P", "LI", "PRE", "H1", "H2", "H3", "H4", "H5", "H6", "BLOCKQUOTE", "TD", "TH", "DT", "DD", "DIV", "TR", "UL", "OL", "TABLE", "SECTION", "DETAILS", "SUMMARY"]);
const SPACE = /\s/;

/**
 * 元素里查找词出现的位置。按块拼起文字（块之间断开，块内连续空白算一个），跨加粗、链接的命中也标得出来；
 * 切法和 `plainLines` 一致，第几处能对上单元数据里的第几处。
 * @param {Element} root
 * @param {string} query 已规范化
 * @returns {Range[]}
 */
export function textRanges(root, query) {
  if (!query) return [];
  /** @type {Text[]} */
  const nodes = [];
  /** 拼好的文字里每个字符来自第几个节点、节点里的位置；块之间的分隔是 -1。 @type {number[]} */
  const from = [];
  /** @type {number[]} */
  const at = [];
  let text = "";
  /** @type {Element|null} */
  let block = null;
  let space = true;
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    const parent = node.parentElement;
    const skipped = parent?.closest(SKIP);
    if (!parent || (skipped && root.contains(skipped))) continue;
    /** @type {Element} */
    let owner = parent;
    while (owner !== root && !BLOCKS.has(owner.tagName) && owner.parentElement) owner = owner.parentElement;
    if (owner !== block) {
      if (text) {
        text += "\n";
        from.push(-1);
        at.push(-1);
      }
      block = owner;
      space = true;
    }
    const data = /** @type {Text} */ (node).data;
    const index = nodes.push(/** @type {Text} */ (node)) - 1;
    for (let i = 0; i < data.length; i++) {
      const char = data[i];
      if (SPACE.test(char)) {
        if (space) continue;
        space = true;
        text += " ";
        from.push(index);
        at.push(i);
        continue;
      }
      space = false;
      // 小写后变长的字符（如 İ）每一位都记回同一个源位置
      const lower = char.toLocaleLowerCase();
      for (let k = 0; k < lower.length; k++) {
        text += lower[k];
        from.push(index);
        at.push(i);
      }
    }
  }
  /** @type {Range[]} */
  const ranges = [];
  for (let start = text.indexOf(query); start >= 0; start = text.indexOf(query, start + query.length)) {
    const end = start + query.length - 1;
    const range = document.createRange();
    range.setStart(nodes[from[start]], at[start]);
    range.setEnd(nodes[from[end]], at[end] + 1);
    ranges.push(range);
  }
  return ranges;
}

const ENTITIES = /** @type {Record<string,string>} */ ({ amp: "&", lt: "<", gt: ">", quot: '"', apos: "'", nbsp: " " });

/** @param {string} text */
function decode(text) {
  return text.replace(/&(#x[0-9a-f]+|#\d+|\w+);/gi, (whole, name) => {
    if (name[0] !== "#") return ENTITIES[name.toLowerCase()] ?? whole;
    const code = name[1] === "x" || name[1] === "X" ? parseInt(name.slice(2), 16) : parseInt(name.slice(1), 10);
    return Number.isFinite(code) && code <= 0x10ffff ? String.fromCodePoint(code) : whole;
  });
}

/** 行内 token → 显示出来的文字：链接只算文字，远程图片显示成链接，其余图片没有文字。 @param {any[]|undefined} tokens */
function inlineText(tokens) {
  let out = "";
  for (const token of tokens || []) {
    if (token.type === "image") out += /^https?:/i.test(token.href) ? token.text || token.href : "";
    else if (token.type === "html") out += token.text.replace(/<[^>]*>/g, "");
    else if (token.type === "br") continue;
    else if (token.tokens) out += inlineText(token.tokens);
    else if (typeof token.text === "string") out += decode(token.text);
  }
  return out;
}

/** 回复的 markdown → 渲染出来的一块块文字（和 `textRanges` 的分块对应）。 @param {string} markdown */
function plainLines(markdown) {
  /** @type {string[]} */
  const lines = [];
  /** @param {any[]|undefined} tokens */
  const walk = (tokens) => {
    for (const token of tokens || []) {
      switch (token.type) {
        case "space":
        case "hr":
        case "def":
          break;
        case "code":
          lines.push(token.text);
          break;
        case "list":
          for (const item of token.items) walk(item.tokens);
          break;
        case "table":
          for (const cell of token.header) lines.push(inlineText(cell.tokens));
          for (const row of token.rows) for (const cell of row) lines.push(inlineText(cell.tokens));
          break;
        case "blockquote":
          walk(token.tokens);
          break;
        case "html":
          lines.push(token.text.replace(/<[^>]*>/g, " "));
          break;
        default:
          lines.push(token.tokens ? inlineText(token.tokens) : decode(token.text || ""));
      }
    }
  };
  try {
    walk(marked.lexer(markdown));
  } catch {
    lines.push(markdown);
  }
  return lines;
}

/** 一块块文字 → 可搜的文字：每块规范化后按行拼起来（查找词里没有换行，命中不会跨块）。 @param {string[]} lines */
export function searchText(lines) {
  return lines.map(normalizeLine).filter(Boolean).join("\n");
}

/** 行 → 规范化后的可搜文字。按原文缓存，原文变了（流式）才重算。 @type {WeakMap<object,{source:string,text:string}>} */
const cache = new WeakMap();

/** @param {object} owner @param {string} source @param {(source:string)=>string[]} split */
function searchable(owner, source, split) {
  const hit = cache.get(owner);
  if (hit && hit.source === source) return hit.text;
  const text = searchText(split(source));
  cache.set(owner, { source, text });
  return text;
}

/** 用户输入：去掉划词注释块，提及按 chip 上显示的名字算。 @param {string} source */
const userLines = (source) => [
  parseMentions(splitSelections(source).visible, true)
    .map((part) => (typeof part === "string" ? part : part.kind === "skill" ? skillTitle(part.label) : part.label))
    .join(""),
];

/** 助手回复：去掉交互视图引用，按渲染后的文字算。 @param {string} source */
const replyLines = (source) => plainLines(copyableText(source));

/**
 * 只搜用户输入和助手文字（原版 conversationFindIndex），收起的工作组里的文字也算。
 * @param {Unit[]} units @param {any[]} tail @param {string} query @returns {FindMatch[]}
 */
function collectMatches(units, tail, query) {
  /** @type {FindMatch[]} */
  const out = [];
  /** @param {any[]} rows @param {number} unit @param {string|null} work */
  const scan = (rows, unit, work) => {
    for (const row of rows) {
      if (row.type === "work") {
        scan(row.rows, unit, row.key);
        continue;
      }
      let text = "";
      if (row.type === "user" && row.item.text) text = searchable(row.item, row.item.text, userLines);
      else if (row.type === "text") text = searchable(row.item, row.item.text.value, replyLines);
      if (!text) continue;
      let n = 0;
      for (let at = text.indexOf(query); at >= 0; at = text.indexOf(query, at + query.length)) {
        out.push({ unit, row: row.key, work, n, key: `${row.key}:${n}` });
        n++;
      }
    }
  };
  units.forEach((unit, index) => scan(unit.rows, index, null));
  scan(tail, units.length, null);
  return out;
}

/** @template T @param {T[]} items @param {(item:T)=>string} keyOf @returns {Map<string,T[]>} */
export function groupBy(items, keyOf) {
  /** @type {Map<string,T[]>} */
  const groups = new Map();
  for (const item of items) {
    const key = keyOf(item);
    const group = groups.get(key);
    if (group) group.push(item);
    else groups.set(key, [item]);
  }
  return groups;
}

/**
 * 给挂载着的命中上高亮：`mounted` 是挂着的一组组命中（一行、一个文件）和它们的正文节点。
 * 渲染出来的处数比数据里少时，当前项落在那一组的最后一处。返回当前项的 range。
 * @template {{n:number}} M
 * @param {[M[],Element][]} mounted
 * @param {string} needle
 * @param {M|null} current
 * @param {readonly [string,string]} names
 * @returns {Range|null}
 */
export function paintMatches(mounted, needle, current, names) {
  /** @type {Range[]} */
  const ranges = [];
  /** @type {Range|null} */
  let currentRange = null;
  for (const [group, root] of mounted) {
    const found = textRanges(root, needle);
    for (const item of group) {
      const range = found[item.n] ?? (item === current ? found.at(-1) : undefined);
      if (!range) continue;
      ranges.push(range);
      if (item === current) currentRange = range;
    }
  }
  setHighlight(names[0], ranges, 0);
  setHighlight(names[1], currentRange ? [currentRange] : [], 1);
  return currentRange;
}

/**
 * 把 range 或元素滚到滚动容器的正中。中间还有自己能滚的一层（限高的 diff 卡片）时先在那一层里居中，不然命中可能藏在里面。
 * @param {Element} box @param {Range|Element} target
 */
export function centerIn(box, target) {
  /** @type {Node|null} */
  let node = target instanceof Range ? target.commonAncestorContainer : target.parentElement;
  for (; node && node !== box && box.contains(node); node = node.parentNode) {
    if (!(node instanceof Element) || node.scrollHeight <= node.clientHeight) continue;
    if (/auto|scroll/.test(getComputedStyle(node).overflowY)) scrollToMiddle(node, target);
  }
  scrollToMiddle(box, target);
}

/** @param {Element} box @param {Range|Element} target */
function scrollToMiddle(box, target) {
  const rect = target.getBoundingClientRect();
  const frame = box.getBoundingClientRect();
  box.scrollTop += rect.top + rect.height / 2 - (frame.top + box.clientHeight / 2);
}

/**
 * 一个查找范围的公共部分（时间线、Git 面板各一个）：按导航算当前项（不是新的导航时跟住原来那一处，前面多了命中也不跳走），
 * 回报计数，该跳的时候调 `jump`，DOM 变了（行挂上、卸下，流式追加）重新上高亮，关掉、换词时清掉高亮。
 * 输入新词或导航之后，第一处命中出来就跳过去（Git 面板的 diff 可能还在拉）；`jumpOnMount` 决定刚挂上时要不要跳。
 * `settling` 期间（diff 还在拉）照原版按序号取当前项，前面补上了命中就换过去重新跳，拉完再跟住。
 * `jump` 拿到的 `alive()` 在又有新的跳转、查找关掉之后变成 false。
 * @template {{key:string,n:number}} M
 * @param {{
 *   active:boolean,
 *   needle:string,
 *   matches:M[],
 *   root:{current:Element|null},
 *   names:readonly [string,string],
 *   jumpOnMount:boolean,
 *   settling?:boolean,
 *   paint:(current:M|null)=>Range|null,
 *   jump:(match:M,alive:()=>boolean)=>void,
 * }} options
 */
export function useFindScope({ active, needle, matches, root, names, jumpOnMount, settling = false, paint, jump }) {
  const target = active ? findTarget.value : findTarget.peek();
  const last = useRef({ nav: target.nav, needle, key: "" });
  const pending = useRef(jumpOnMount);
  const ticket = useRef(0);
  const prev = last.current;
  const fresh = target.nav !== prev.nav || needle !== prev.needle;
  let index = -1;
  if (matches.length) {
    if (!fresh && !settling) index = matches.findIndex((match) => match.key === prev.key);
    if (index < 0) index = target.index >= 0 && target.index < matches.length ? target.index : 0;
  }
  const match = index >= 0 ? matches[index] : null;
  const latest = useRef({ match, paint });
  latest.current = { match, paint };

  useEffect(() => {
    const clear = () => {
      ticket.current++;
      setHighlight(names[0], []);
      setHighlight(names[1], []);
    };
    const node = root.current;
    if (!active || !needle || !node) {
      clear();
      return;
    }
    const observer = new MutationObserver(() => latest.current.paint(latest.current.match));
    observer.observe(node, { childList: true, subtree: true, characterData: true });
    return () => {
      observer.disconnect();
      clear();
    };
  }, [active, needle]);

  useEffect(() => {
    if (fresh || (settling && match && match.key !== prev.key)) pending.current = true;
    last.current = { nav: target.nav, needle, key: match?.key ?? "" };
    if (!active) {
      pending.current = false;
      return;
    }
    const result = findResult.peek();
    if (result.count !== matches.length || result.index !== index || result.nav !== target.nav) {
      findResult.value = { count: matches.length, index, nav: target.nav };
    }
    if (!pending.current || !match) {
      paint(match);
      return;
    }
    pending.current = false;
    const mine = ++ticket.current;
    jump(match, () => mine === ticket.current);
  });
}

/**
 * 时间线这一侧：在单元数据上算命中；跳转时取消跟随、展开工作组、滚到那一轮，等行挂上再把那一处居中。
 * 刚挂上时不跳：查找栏开着切到别的会话，不该把新会话滚走。
 * @param {{
 *   enabled:boolean,
 *   view:SessionView,
 *   units:Unit[],
 *   tail:any[],
 *   scroller:{current:HTMLElement|null},
 *   list:{current:import("../core/virtual.js").VirtualHandle|null},
 *   unfollow:()=>void,
 * }} options
 */
export function useTimelineFind({ enabled, view, units, tail, scroller, list, unfollow }) {
  const active = enabled && findOpen.value && findScope.value === "conversation";
  const needle = active ? normalizeQuery(findQuery.value) : "";
  // 读流式文字的 signal：查找开着时回复长了命中跟着变
  const found = useMemo(() => computed(() => (needle ? collectMatches(units, tail, needle) : [])), [units, tail, needle]);
  const matches = found.value;
  /** @param {FindMatch|null} current */
  const paint = (current) => {
    const box = scroller.current;
    if (!box) return null;
    const byRow = groupBy(matches, (match) => match.row);
    /** @type {[FindMatch[],Element][]} */
    const mounted = [];
    for (const row of box.querySelectorAll(".row[data-key]")) {
      const group = byRow.get(/** @type {HTMLElement} */ (row).dataset.key || "");
      const root = group ? row.querySelector("[data-find]") : null;
      if (group && root) mounted.push([group, root]);
    }
    return paintMatches(mounted, needle, current, TIMELINE_NAMES);
  };
  useFindScope({
    active,
    needle,
    matches,
    root: scroller,
    names: TIMELINE_NAMES,
    jumpOnMount: false,
    paint,
    jump(goal, alive) {
      unfollow();
      if (goal.work) {
        const open = view.uiState(goal.work);
        if (open.peek() !== true) open.value = true;
      }
      let tries = 0;
      const step = () => {
        if (!alive()) return;
        const box = scroller.current;
        const row = box?.querySelector(`.row[data-key="${CSS.escape(goal.row)}"] [data-find]`);
        if (!box || !row) {
          // 没挂载：按估算滚到那一轮附近，挂上、量过之后再找
          if (goal.unit < units.length && tries % 3 === 0) list.current?.scrollToIndex(goal.unit, "center");
          if (++tries < 40) setTimeout(step, 16);
          return;
        }
        centerIn(box, paint(goal) || row);
      };
      step();
    },
  });
}

/** 任务内查找栏。 */
export function FindBar() {
  if (!findOpen.value) return null;
  return html`<${FindBarInner} />`;
}

function closeFind() {
  findOpen.value = false;
}

function FindBarInner() {
  const input = useRef(/** @type {HTMLInputElement|null} */ (null));
  const query = findQuery.value;
  const scope = findScope.value;
  const { count, index } = findResult.value;
  const total = normalizeQuery(query) ? count : 0;
  const current = index >= 0 && index < total ? index : 0;
  const focus = focusRequest.value;

  useEffect(() => {
    requestAnimationFrame(() => input.current?.focus());
  }, [focus]);

  useEffect(() => {
    // 照原版挂在 window 冒泡阶段：已经被别的浮层、编辑框用掉的 Esc 不管
    /** @param {KeyboardEvent} e */
    const onKey = (e) => {
      if (e.defaultPrevented || e.key !== "Escape") return;
      e.preventDefault();
      closeFind();
    };
    addEventListener("keydown", onKey);
    return () => {
      removeEventListener("keydown", onKey);
      // 关上就回到初始状态：下次打开是空的「对话」范围
      findQuery.value = "";
      findScope.value = "conversation";
      findResult.value = { count: 0, index: -1, nav: -1 };
      navigate(0);
    };
  }, []);

  /** @param {number} delta */
  const move = (delta) => {
    if (!total) return;
    // 连按时上一次导航可能还没回报（回报在下一帧）：接着最新的导航往下数，不然几次按键算成一次
    const target = findTarget.peek();
    const result = findResult.peek();
    const base = result.nav === target.nav ? Math.max(result.index, 0) : target.index;
    navigate((base + delta + total) % total);
  };
  const toggleScope = () => {
    const next = scope === "conversation" ? "changes" : "conversation";
    findScope.value = next;
    findResult.value = { count: 0, index: -1, nav: -1 };
    navigate(0);
    if (next === "changes") openFileChanges();
  };
  const placeholder = t(`find.placeholder.${scope}`);
  return html`<div class="find-bar" role="dialog" aria-modal="false" aria-label=${t("find.title")}>
    <${Icon} name="search" class="find-icon" />
    <input
      ref=${input}
      type="text"
      aria-label=${placeholder}
      placeholder=${placeholder}
      value=${query}
      onInput=${(/** @type {any} */ e) => {
        findQuery.value = e.currentTarget.value;
        navigate(0);
      }}
      onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
        if (isComposing(e)) return;
        const delta = e.key === "ArrowUp" ? -1 : e.key === "ArrowDown" ? 1 : e.key === "Enter" ? (e.shiftKey ? -1 : 1) : 0;
        if (!delta) return;
        e.preventDefault();
        move(delta);
      }}
    />
    <span class="find-count">${total ? `${current + 1}/${total}` : "0/0"}</span>
    <span class="find-actions">
      <button class="icon-btn" title=${t("find.previous")} aria-label=${t("find.previous")} disabled=${!total} onClick=${() => move(-1)}>
        <${Icon} name="arrow-up" />
      </button>
      <button class="icon-btn" title=${t("find.next")} aria-label=${t("find.next")} disabled=${!total} onClick=${() => move(1)}>
        <${Icon} name="arrow-down" />
      </button>
      <button
        class="icon-btn"
        title=${t("find.scope.tooltip")}
        aria-label=${t(scope === "conversation" ? "find.scope.changes" : "find.scope.conversation")}
        onClick=${toggleScope}
      >
        <${Icon} name=${scope === "conversation" ? "message-circle" : "file-diff"} />
      </button>
    </span>
    <span class="find-close">
      <button class="icon-btn" title=${t("common.close")} aria-label=${t("common.close")} onClick=${closeFind}>
        <${Icon} name="x" />
      </button>
    </span>
  </div>`;
}
