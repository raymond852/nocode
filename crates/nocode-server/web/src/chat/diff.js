// @ts-check
// 共用 diff：工具卡、Git 面板、权限提示都走这里。带行号、词级差异，语法已加载时着色。
import { html } from "../core/html.js";
import { t } from "../core/i18n.js";
import { highlightSync } from "./highlight.js";

/** @typedef {{type:"add"|"del"|"ctx"|"hunk",text:string,oldNo?:number,newNo?:number,parts?:{text:string,changed:boolean}[]}} DiffRow */

const MAX_LCS_LINES = 2000;
/** DiffView 最多画这么多行，任务内查找也只数这些。 */
export const MAX_ROWS = 4000;

/** 结尾换行不算一行。 @param {string} text */
function textLines(text) {
  if (!text) return [];
  const lines = text.split("\n");
  if (lines[lines.length - 1] === "") lines.pop();
  return lines;
}

/**
 * 行级 LCS；两侧过长时退化成整段替换。
 * @param {string} before @param {string} after
 * @returns {DiffRow[]}
 */
export function lineDiff(before, after) {
  const a = textLines(before);
  const b = textLines(after);
  /** @type {DiffRow[]} */
  const rows = [];
  let head = 0;
  while (head < a.length && head < b.length && a[head] === b[head]) head++;
  let tail = 0;
  while (tail < a.length - head && tail < b.length - head && a[a.length - 1 - tail] === b[b.length - 1 - tail]) tail++;
  const midA = a.slice(head, a.length - tail);
  const midB = b.slice(head, b.length - tail);
  const context = 3;
  const start = Math.max(0, head - context);
  for (let i = start; i < head; i++) rows.push({ type: "ctx", text: a[i], oldNo: i + 1, newNo: i + 1 });
  if (midA.length * midB.length > MAX_LCS_LINES * MAX_LCS_LINES) {
    midA.forEach((text, i) => rows.push({ type: "del", text, oldNo: head + i + 1 }));
    midB.forEach((text, i) => rows.push({ type: "add", text, newNo: head + i + 1 }));
  } else {
    const n = midA.length;
    const m = midB.length;
    const table = Array.from({ length: n + 1 }, () => new Uint32Array(m + 1));
    for (let i = n - 1; i >= 0; i--) {
      for (let j = m - 1; j >= 0; j--) {
        table[i][j] = midA[i] === midB[j] ? table[i + 1][j + 1] + 1 : Math.max(table[i + 1][j], table[i][j + 1]);
      }
    }
    let i = 0;
    let j = 0;
    while (i < n || j < m) {
      if (i < n && j < m && midA[i] === midB[j]) {
        rows.push({ type: "ctx", text: midA[i], oldNo: head + i + 1, newNo: head + j + 1 });
        i++;
        j++;
      } else if (i < n && (j === m || table[i + 1][j] >= table[i][j + 1])) {
        // 先删后加：与 git 的顺序一致，词级差异也按这个相邻关系配对
        rows.push({ type: "del", text: midA[i], oldNo: head + i + 1 });
        i++;
      } else {
        rows.push({ type: "add", text: midB[j], newNo: head + j + 1 });
        j++;
      }
    }
  }
  const oldTail = a.length - tail;
  const newTail = b.length - tail;
  for (let i = 0; i < Math.min(tail, context); i++) {
    rows.push({ type: "ctx", text: a[oldTail + i], oldNo: oldTail + i + 1, newNo: newTail + i + 1 });
  }
  return markWords(rows);
}

/** 解析 `git diff` 的统一格式。 @param {string} text @returns {DiffRow[]} */
export function parseUnified(text) {
  /** @type {DiffRow[]} */
  const rows = [];
  let oldNo = 0;
  let newNo = 0;
  let inHunk = false;
  for (const line of text.split("\n")) {
    const hunk = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@(.*)$/.exec(line);
    if (hunk) {
      oldNo = Number(hunk[1]);
      newNo = Number(hunk[2]);
      inHunk = true;
      rows.push({ type: "hunk", text: line });
    } else if (!inHunk) {
      continue;
    } else if (line.startsWith("+")) {
      rows.push({ type: "add", text: line.slice(1), newNo: newNo++ });
    } else if (line.startsWith("-")) {
      rows.push({ type: "del", text: line.slice(1), oldNo: oldNo++ });
    } else if (line.startsWith(" ")) {
      rows.push({ type: "ctx", text: line.slice(1), oldNo: oldNo++, newNo: newNo++ });
    } else if (line.startsWith("diff --git")) {
      inHunk = false;
    }
  }
  return markWords(rows);
}

/** 相邻的等长删改块逐行做词级差异。 @param {DiffRow[]} rows */
function markWords(rows) {
  let i = 0;
  while (i < rows.length) {
    if (rows[i].type !== "del") {
      i++;
      continue;
    }
    let delEnd = i;
    while (delEnd < rows.length && rows[delEnd].type === "del") delEnd++;
    let addEnd = delEnd;
    while (addEnd < rows.length && rows[addEnd].type === "add") addEnd++;
    const count = delEnd - i;
    if (count === addEnd - delEnd) {
      for (let k = 0; k < count; k++) wordDiff(rows[i + k], rows[delEnd + k]);
    }
    i = addEnd;
  }
  return rows;
}

/** @param {DiffRow} del @param {DiffRow} add */
function wordDiff(del, add) {
  const a = del.text;
  const b = add.text;
  if (a.length > 400 || b.length > 400) return;
  let head = 0;
  while (head < a.length && head < b.length && a[head] === b[head]) head++;
  let tail = 0;
  while (tail < a.length - head && tail < b.length - head && a[a.length - 1 - tail] === b[b.length - 1 - tail]) tail++;
  // 几乎整行都变了时不标注，只会增加噪音
  if (head + tail < 3) return;
  del.parts = splitParts(a, head, tail);
  add.parts = splitParts(b, head, tail);
}

/** @param {string} text @param {number} head @param {number} tail */
function splitParts(text, head, tail) {
  return [
    { text: text.slice(0, head), changed: false },
    { text: text.slice(head, text.length - tail), changed: true },
    { text: text.slice(text.length - tail), changed: false },
  ].filter((part) => part.text);
}

/** @param {DiffRow[]} rows */
export function diffStats(rows) {
  let added = 0;
  let removed = 0;
  for (const row of rows) {
    if (row.type === "add") added++;
    if (row.type === "del") removed++;
  }
  return { added, removed };
}

/** @param {{row:DiffRow,lang:string}} props */
function Row({ row, lang }) {
  if (row.type === "hunk") return html`<div class="diff-row hunk"><span class="dl">${row.text}</span></div>`;
  const sign = row.type === "add" ? "+" : row.type === "del" ? "-" : " ";
  const cls = row.type === "add" ? " add" : row.type === "del" ? " del" : "";
  return html`<div class=${"diff-row" + cls}>
    <span class="ln">${row.oldNo ?? ""}</span>
    <span class="ln">${row.newNo ?? ""}</span>
    <span class="sign">${sign}</span>
    ${row.parts
      ? html`<span class="dl">${row.parts.map((part) => (part.changed ? html`<mark>${part.text}</mark>` : part.text))}</span>`
      : html`<span class="dl" dangerouslySetInnerHTML=${{ __html: highlightSync(row.text, lang) }}></span>`}
  </div>`;
}

/** @param {{rows:DiffRow[],path?:string,lang?:string,tall?:boolean}} props */
export function DiffView({ rows, path, lang = "", tall }) {
  const shown = rows.length > MAX_ROWS ? rows.slice(0, MAX_ROWS) : rows;
  return html`<div class=${"diff-card" + (tall ? " tall" : "")}>
    ${path ? html`<div class="diff-path">${path}</div>` : null}
    ${shown.map((row, index) => html`<${Row} key=${index} row=${row} lang=${lang} />`)}
    ${shown.length < rows.length ? html`<div class="diff-more">${t("diff.more", { count: rows.length - shown.length })}</div>` : null}
  </div>`;
}
