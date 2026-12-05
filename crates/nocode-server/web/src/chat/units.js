// @ts-check
// 时间线的纯数据部分：条目 → 行（分组、每轮改动摘要、收起的过程）→ 按轮切成单元。
// 已结束的轮是虚拟列表里的一个单元；在跑的一轮是「活尾巴」，照常流式渲染、不进虚拟列表。
import { withoutGenUiSources } from "./genui.js";
import { changedFiles } from "./model.js";
import { groupOf, toolKind } from "./toolkind.js";

/** @typedef {import("./model.js").Item} Item */
/** 虚拟列表的一项：一轮的行。`key` 跟着这一轮开头的条目走，重新订阅后不变。 @typedef {{key:string,rows:any[]}} Unit */

/** @param {string} group @param {any} p */
function groupEnabled(group, p) {
  if (group === "explore") return p.groupExplore;
  if (group === "execute") return p.groupTerminal;
  return p.groupChanges;
}

/**
 * 条目 → 行，还没收起过程。
 * @param {Item[]} items
 * @param {any} p
 * @param {boolean} running
 */
function flatRows(items, p, running) {
  /** @type {any[]} */
  const rows = [];
  /** @type {any[]} */
  let run = [];
  /** @type {string|null} */
  let runGroup = null;
  /** @type {Item[]} */
  let turn = [];
  /** 这一轮的用户输入行：有文件改动时编辑框给出「对话 + 文件重置」。 @type {any[]} */
  let turnUsers = [];

  const flushRun = () => {
    if (run.length === 1) rows.push({ type: "tool", key: `t${run[0].key}`, item: run[0] });
    else if (run.length > 1) rows.push({ type: "group", key: `g${run[0].key}`, group: runGroup, tools: run });
    run = [];
    runGroup = null;
  };
  const flushTurn = () => {
    // 渲染成交互视图的 HTML 是对话输出，不算这一轮的文件改动
    const files = withoutGenUiSources(changedFiles(turn), turn);
    if (files.length) {
      // 撤销按这一轮里的任一条消息定位整轮。最后一条输入一定在轮末补上了 id
      const anchor = turn.findLast((item) => item.kind === "user");
      rows.push({ type: "changes", key: `c${turn[0].key}`, files, anchor });
      for (const row of turnUsers) row.hasFiles = true;
    }
    turn = [];
    turnUsers = [];
  };

  for (const item of items) {
    // 只是内部的模式切换，模式变化由输入框显示
    if (item.kind === "tool" && item.name === "EnterPlanMode") continue;
    // 待办默认只在状态面板里看，消息流里的 Todo 卡片由设置打开
    if (item.kind === "tool" && toolKind(item.name) === "todo" && !p.showTodoCards) continue;
    // 不显示的思考也不能把前后的工具隔成两组
    if (item.kind === "reasoning" && !p.showReasoning) continue;
    // 没有输入的一轮只在折叠时分段；改动摘要和撤销仍按输入算
    if (item.kind === "turn") {
      flushRun();
      rows.push({ type: "turn", key: `i${item.key}`, item });
      continue;
    }
    // fork 分隔线是复制来的历史的终点：上一轮的改动摘要画在它前面
    if (item.kind === "marker" && item.tone === "fork") {
      flushRun();
      if (turn.length) flushTurn();
      rows.push({ type: "marker", key: `i${item.key}`, item });
      continue;
    }
    if (item.kind === "user" && !item.guide) {
      flushRun();
      if (turn.length) flushTurn();
    }
    turn.push(item);
    if (item.kind === "tool") {
      const group = groupOf(toolKind(item.name));
      if (group && groupEnabled(group, p)) {
        if (runGroup !== group) flushRun();
        runGroup = group;
        run.push(item);
        continue;
      }
      flushRun();
      rows.push({ type: "tool", key: `t${item.key}`, item });
      continue;
    }
    flushRun();
    // 打断时还在写的回复：里面的交互视图引用不算完成
    if (item.kind === "marker" && item.tone === "interrupted" && rows.at(-1)?.type === "text") rows.at(-1).cut = true;
    const row = { type: item.kind, key: `i${item.key}`, item };
    if (item.kind === "user") turnUsers.push(row);
    rows.push(row);
  }
  flushRun();
  if (!running && turn.length) flushTurn();
  // 只有最后一条输入能编辑；每轮最后一段回复能分叉
  let replied = false;
  let latest = true;
  for (let index = rows.length - 1; index >= 0; index--) {
    const row = rows[index];
    if (row.type === "text" && !replied) {
      row.turnEnd = true;
      replied = true;
    } else if (row.type === "user") {
      row.latest = latest;
      latest = false;
      if (!row.item.guide) replied = false;
    } else if (row.type === "turn") {
      replied = false;
    }
  }
  return rows;
}

/** 一段里算过程的行，结束后收进「已工作」。 */
const WORK_ROWS = new Set(["text", "reasoning", "tool", "group"]);

/** @param {any} row */
const startsTurn = (row) => (row.type === "user" && !row.item.guide) || row.type === "turn";

/**
 * 结束了的一段（一轮的开头或引导到下一段之间）把思考、工具调用和中途的话收起来；最后一段回复和其后的标记、错误、改动摘要留在外面。
 * 在跑的一轮整轮展开。没有输入的一轮只有分段行，不显示。
 * @param {any[]} rows
 * @param {boolean} running
 */
function foldWork(rows, running) {
  const live = running ? Math.max(0, rows.findLastIndex(startsTurn)) : rows.length;
  /** @type {any[]} */
  const out = [];
  /** @type {any[]} */
  let segment = [];
  /** @type {import("./model.js").UserItem|import("./model.js").TurnItem|null} */
  let head = null;
  for (const row of rows.slice(0, live)) {
    if (row.type !== "user" && row.type !== "turn") {
      segment.push(row);
      continue;
    }
    out.push(...foldSegment(segment, head, !!row.item.guide));
    if (row.type === "user") out.push(row);
    segment = [];
    head = row.item;
  }
  out.push(...foldSegment(segment, head, false), ...rows.slice(live).filter((row) => row.type !== "turn"));
  return out;
}

/**
 * @param {any[]} segment
 * @param {import("./model.js").UserItem|import("./model.js").TurnItem|null} head
 * @param {boolean} guided 被引导截断：这一段本来就没有回复
 */
function foldSegment(segment, head, guided) {
  const last = segment.findLastIndex((row) => WORK_ROWS.has(row.type));
  // 以回复收尾时回复留在外面；以工具收尾（被打断、出错）就整段都是过程
  const end = segment[last]?.type === "text" ? last : last + 1;
  if (end <= 0) return segment;
  const stopped = segment.some((row) => row.type === "marker" && row.item.tone === "interrupted");
  const failed = segment.some((row) => row.type === "error");
  const work = {
    type: "work",
    key: `w${segment[0].key}`,
    rows: segment.slice(0, end),
    head,
    stopped,
    // 没有回复、被打断或出错时，过程本身就是要看的结果
    open: (end > last && !guided) || stopped || failed,
  };
  return [work, ...segment.slice(end)];
}

/**
 * 时间线的单元：已结束的每一轮一个，在跑的一轮单独给出（`tail`）。
 * 先按完整的条目算行（只有最后一条输入能编辑这类标记要看全局），再按轮切开、各自收起过程。
 * @param {Item[]} items
 * @param {any} p
 * @param {boolean} running
 * @returns {{units:Unit[],tail:any[]}}
 */
export function buildUnits(items, p, running) {
  /** @type {any[][]} */
  const chunks = [];
  /** @type {any[]} */
  let chunk = [];
  for (const row of flatRows(items, p, running)) {
    if (startsTurn(row) && chunk.length) {
      chunks.push(chunk);
      chunk = [];
    }
    chunk.push(row);
  }
  if (chunk.length) chunks.push(chunk);
  const live = running ? chunks.pop() || [] : [];
  return {
    units: chunks.map((rows) => ({ key: `u${rows[0].key}`, rows: foldWork(rows, false) })),
    tail: foldWork(live, true),
  };
}

/** 估算用的行高和每行字数：时间线最宽 896px、14px 字。 */
const LINE = 22;
const CHARS_PER_LINE = 80;

/** @param {string} text */
function textHeight(text) {
  let lines = 0;
  for (const line of text.split("\n")) lines += Math.max(1, Math.ceil(line.length / CHARS_PER_LINE));
  return lines * LINE;
}

/** @param {any} row */
function rowHeight(row) {
  switch (row.type) {
    case "user":
      return 56 + (row.item.text ? textHeight(row.item.text) : 0) + (row.item.images.length ? 120 : 0);
    case "text":
      return 16 + textHeight(row.item.text.peek());
    case "changes":
      return 40 + Math.min(row.files.length, 5) * 26;
    case "error":
      return 64;
    default:
      return 30;
  }
}

/** 单元的估算高度：量过之前先按内容粗算，滚动条和跳转的落点不至于差太远。 @param {Unit} unit */
export function estimateUnit(unit) {
  let height = 12;
  for (const row of unit.rows) height += rowHeight(row) + 12;
  return height;
}
