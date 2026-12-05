// @ts-check
// 交互视图（内置 visualize skill）：解析回复里的 `::visualize{...}` 引用，把模型写的 HTML 片段放进沙箱 iframe 内联渲染。
// 引用解析移植自原版 assistantDirectiveParser 与 gen-ui references；宿主行为对齐原版 gen-ui page / GenUiCard / TweakPanel。
// 页面是 `sandbox="allow-scripts"` 的 srcdoc（不透明源，碰不到 /api 和 Tauri IPC），文档由服务端拼好；
// 页内运行时（nocode-core `gen_ui/runtime.js`）只经 MessageChannel 与这里通信。
import { computed, signal } from "@preact/signals";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { getJson, query, sendJson } from "../core/api.js";
import { rpc } from "../core/rpc.js";
import { prefs } from "../core/store.js";
import { openExternalUrl } from "../core/desktop.js";
import { HELD_CANCELLED, deliveryFor, heldQueueChoice } from "../composer/composer.js";
import { Markdown } from "./markdown.js";

/** @typedef {import("./model.js").TextItem} TextItem */
/** @typedef {import("./model.js").SessionView} SessionView */
/** @typedef {{path:string,title?:string,mode?:"wide"}} GenUiReference */
/**
 * @typedef {{kind:"text",text:string}
 *   |{kind:"ui",reference:GenUiReference,offset:number,raw:string}
 *   |{kind:"pending"|"invalid",raw:string}} GenUiPart
 */

// ---------- 引用解析 ----------

const CANONICAL = "::visualize";
const START = /(?<!:):{2}visualize\s*\{/g;
// 旧的 Unicode 形式：U+E200 visualize U+E202 {json} U+E201（私用区字符，写成码点免得被编辑器吞掉）
const MARK_OPEN = String.fromCharCode(0xe200);
const MARK_CLOSE = String.fromCharCode(0xe201);
const LEGACY_START = `${MARK_OPEN}visualize${String.fromCharCode(0xe202)}`;
const NUL = String.fromCharCode(0);
const FILE_NAME = /^[a-z0-9]+(?:-[a-z0-9]+)*\.html$/;
// 引用字段都是字符串；完整字符串后面还可能停在 key、冒号、value 或逗号处。只认 JSON 参数前缀，
// 不能把缺了右括号之后的普通正文一起藏掉
const JSON_STRING = String.raw`"(?:[^"\\\r\n]|\\.)*"`;
const JSON_PARAMETER_PREFIX = new RegExp(
  String.raw`^\s*(?:${JSON_STRING}\s*:\s*${JSON_STRING}\s*,\s*)*(?:${JSON_STRING}(?:\s*:\s*(?:${JSON_STRING})?)?)?\s*$`,
);

/** 引号内的 `}` 不算结束。 @param {string} content @param {number} open */
function findClosingBrace(content, open) {
  /** @type {string|null} */
  let quote = null;
  let escaped = false;
  for (let index = open + 1; index < content.length; index++) {
    const character = content[index];
    if (quote !== null) {
      if (escaped) escaped = false;
      else if (character === "\\") escaped = true;
      else if (character === quote) quote = null;
      continue;
    }
    if (character === '"' || character === "'") quote = character;
    else if (character === "}") return index;
  }
  return -1;
}

/** @param {string} source @param {number} start @param {string} quote */
function parseQuotedValue(source, start, quote) {
  let value = "";
  for (let index = start + 1; index < source.length; index++) {
    const character = source[index];
    if (character === quote) return { next: index + 1, value };
    if (character !== "\\" || index + 1 >= source.length) {
      value += character;
      continue;
    }
    const escaped = source[index + 1];
    // 不是 JSON：未知转义保留反斜杠，Windows 路径不会被改坏
    value += escaped === quote || escaped === "\\" ? escaped : `\\${escaped}`;
    index++;
  }
  return null;
}

/** `key="value"` 形式的参数；不是这种形式时返回 null，交给 JSON 解码。 @param {string} source */
function parseParameters(source) {
  /** @type {Record<string,string>} */
  const parameters = {};
  const isSpace = (/** @type {string|undefined} */ character) => character !== undefined && /\s/.test(character);
  const isSeparator = (/** @type {string|undefined} */ character) => character !== undefined && /[\s,]/.test(character);
  let index = 0;
  while (index < source.length) {
    while (index < source.length && isSeparator(source[index])) index++;
    if (index >= source.length) return parameters;
    const name = /^[a-zA-Z_][a-zA-Z\d_-]*/.exec(source.slice(index))?.[0];
    if (!name) return null;
    index += name.length;
    while (index < source.length && isSpace(source[index])) index++;
    if (source[index] !== "=") return null;
    index++;
    while (index < source.length && isSpace(source[index])) index++;
    if (index >= source.length) return null;
    let value;
    const quote = source[index];
    if (quote === '"' || quote === "'") {
      const parsed = parseQuotedValue(source, index, quote);
      if (!parsed) return null;
      value = parsed.value;
      index = parsed.next;
    } else {
      const from = index;
      while (index < source.length && !isSeparator(source[index])) index++;
      value = source.slice(from, index);
      if (!value) return null;
    }
    if (index < source.length && !isSeparator(source[index])) return null;
    parameters[name] = value;
  }
  return parameters;
}

/** @param {string} content */
function extractDirectives(content) {
  /** @type {{start:number,end:number,raw:string,parameters:Record<string,string>|null}[]} */
  const directives = [];
  if (!content.trim()) return directives;
  let consumed = 0;
  for (const match of content.matchAll(START)) {
    const start = match.index ?? 0;
    if (start < consumed) continue;
    const open = start + match[0].lastIndexOf("{");
    const close = findClosingBrace(content, open);
    if (close < 0) continue;
    consumed = close + 1;
    directives.push({
      start,
      end: close + 1,
      raw: content.slice(start, close + 1),
      parameters: parseParameters(content.slice(open + 1, close)),
    });
  }
  return directives;
}

/** @param {Array<[number,number]>} ranges */
function mergeRanges(ranges) {
  /** @type {Array<[number,number]>} */
  const merged = [];
  for (const [start, end] of [...ranges].sort((left, right) => left[0] - right[0])) {
    const previous = merged.at(-1);
    if (previous && start <= previous[1]) previous[1] = Math.max(previous[1], end);
    else merged.push([start, end]);
  }
  return merged;
}

/** 代码块、`<code>` / `<pre>`、行内代码：这些地方写的引用只是示例。 @param {string} content */
function findMarkdownCodeRanges(content) {
  /** @type {Array<[number,number]>} */
  const ranges = [];
  /** @type {Array<[number,number]>} */
  const fenced = [];
  /** @type {{character:string,length:number,start:number}|null} */
  let fence = null;
  let lineStart = 0;
  while (lineStart < content.length) {
    const newline = content.indexOf("\n", lineStart);
    const lineEnd = newline < 0 ? content.length : newline + 1;
    const line = content.slice(lineStart, newline < 0 ? content.length : newline);
    const marker = /^ {0,3}(`{3,}|~{3,})/.exec(line)?.[1];
    if (marker) {
      if (!fence) {
        fence = { character: marker[0], length: marker.length, start: lineStart };
      } else if (marker[0] === fence.character && marker.length >= fence.length) {
        fenced.push([fence.start, lineEnd]);
        fence = null;
      }
    }
    lineStart = lineEnd;
  }
  if (fence) fenced.push([fence.start, content.length]);
  ranges.push(...fenced);
  for (const match of content.matchAll(/<(code|pre)(?:\s[^>]*)?>[\s\S]*?<\/\1\s*>/gi)) {
    const start = match.index ?? 0;
    ranges.push([start, start + match[0].length]);
  }
  const isFenced = (/** @type {number} */ index) => fenced.some(([start, end]) => index >= start && index < end);
  for (let index = 0; index < content.length; index++) {
    if (content[index] !== "`" || isFenced(index)) continue;
    let length = 1;
    while (content[index + length] === "`") length++;
    const closing = content.indexOf("`".repeat(length), index + length);
    if (closing < 0 || isFenced(closing)) {
      index += length - 1;
      continue;
    }
    ranges.push([index, closing + length]);
    index = closing + length - 1;
  }
  return mergeRanges(ranges);
}

/** @param {number} start @param {number} end @param {Array<[number,number]>} ranges */
function overlaps(start, end, ranges) {
  return ranges.some(([from, to]) => start < to && end > from);
}

/** @param {number} index @param {Array<[number,number]>} ranges */
function insideRanges(index, ranges) {
  return ranges.some(([from, to]) => index >= from && index < to);
}

/** 缺了右括号、但后面仍像参数的半截引用（流式中正在写）。 @param {string} content @param {Array<[number,number]>} ranges */
function findUnclosedStart(content, ranges) {
  /** @type {number|null} */
  let unclosed = null;
  for (const match of content.matchAll(START)) {
    const start = match.index ?? 0;
    const open = start + match[0].lastIndexOf("{");
    if (overlaps(start, open + 1, ranges) || findClosingBrace(content, open) >= 0) continue;
    // 闭合引号后又出现普通正文时参数解析会失败，原文照常显示，免得缺失的 `}` 把后文吞掉
    const prefix = content.slice(open + 1);
    /** @type {string|null} */
    let quote = null;
    let escaped = false;
    for (const character of prefix) {
      if (quote !== null) {
        if (escaped) escaped = false;
        else if (character === "\\") escaped = true;
        else if (character === quote) quote = null;
      } else if (character === '"' || character === "'") {
        quote = character;
      }
    }
    if (
      JSON_PARAMETER_PREFIX.test(prefix) ||
      parseParameters(prefix) !== null ||
      quote !== null ||
      /(?:^|[\s,])[a-zA-Z_][a-zA-Z\d_-]*\s*(?:=\s*)?$/.test(prefix)
    ) {
      unclosed = start;
    }
  }
  return unclosed;
}

/** 流式尾部刚写出 `::vis` 这类前缀时先藏住。 @param {string} content @param {Array<[number,number]>} ranges */
function findPrefixStart(content, ranges) {
  // 能匹配的只有末尾一小段：要么就是 `::visualize` 的前缀，要么是它加上空白
  const floor = Math.max(0, content.trimEnd().length - CANONICAL.length);
  for (let index = content.length - 1; index >= floor; index--) {
    if (content[index] !== ":" || content[index - 1] === ":" || overlaps(index, index + 1, ranges)) continue;
    const suffix = content.slice(index);
    if (
      suffix.startsWith("::") &&
      (CANONICAL.startsWith(suffix) || (suffix.startsWith(CANONICAL) && /^\s*$/.test(suffix.slice(CANONICAL.length))))
    ) {
      return index;
    }
  }
  return null;
}

/** 与执行端约定的线上格式：绝对路径、没有 `..`、小写连字符的 html 文件名。 @param {unknown} path */
function validPath(path) {
  if (typeof path !== "string" || path.length < 1 || path.length > 4096) return false;
  if (path.includes(NUL) || /[\r\n]/.test(path)) return false;
  const segments = path.split(/[\\/]/);
  return (
    /^(?:\/|[A-Za-z]:[\\/]|\\\\)/.test(path) &&
    !segments.includes("..") &&
    FILE_NAME.test(segments.at(-1) ?? "")
  );
}

/** 严格 schema：只许 path、可选 title（≤250）、可选 mode "wide"。 @param {unknown} value @returns {GenUiReference|null} */
function parseReference(value) {
  if (!isRecord(value)) return null;
  if (Object.keys(value).some((key) => key !== "path" && key !== "title" && key !== "mode")) return null;
  const { path, title, mode } = value;
  if (!validPath(path)) return null;
  if (title !== undefined && (typeof title !== "string" || title.length > 250)) return null;
  if (mode !== undefined && mode !== "wide") return null;
  /** @type {GenUiReference} */
  const reference = { path: /** @type {string} */ (path) };
  if (typeof title === "string") reference.title = title;
  if (mode === "wide") reference.mode = "wide";
  return reference;
}

/**
 * 把回复切成正文和引用。没完成的回复里引用都是 pending，并藏住尾部写了一半的前缀。
 * @param {string} text @param {boolean} completed @returns {GenUiPart[]}
 */
function projectGenUiReferences(text, completed) {
  const ranges = findMarkdownCodeRanges(text);
  /** @type {GenUiPart[]} */
  const parts = [];
  // 模型读到 Unicode 示例也会写成 ::visualize；JSON 参数在这里解码，再走同一个严格 schema
  /** @type {{start:number,end:number,decode:()=>unknown}[]} */
  const candidates = extractDirectives(text).map((directive) => ({
    start: directive.start,
    end: directive.end,
    decode: () => directive.parameters ?? JSON.parse(directive.raw.slice(directive.raw.indexOf("{"))),
  }));
  const unclosed = findUnclosedStart(text, ranges);
  if (unclosed !== null) candidates.push({ start: unclosed, end: text.length, decode: () => null });
  for (let start = text.indexOf(LEGACY_START); start >= 0; start = text.indexOf(LEGACY_START, start + LEGACY_START.length)) {
    const end = text.indexOf(MARK_CLOSE, start + LEGACY_START.length);
    candidates.push({
      start,
      end: end < 0 ? text.length : end + 1,
      decode: () => (end < 0 ? null : JSON.parse(text.slice(start + LEGACY_START.length, end))),
    });
  }
  let cursor = 0;
  for (const candidate of candidates.sort((left, right) => left.start - right.start)) {
    const { start, end } = candidate;
    if (insideRanges(start, ranges) || start < cursor) continue;
    if (start > cursor) parts.push({ kind: "text", text: text.slice(cursor, start) });
    cursor = end;
    const raw = text.slice(start, end);
    if (!completed) {
      parts.push({ kind: "pending", raw });
      continue;
    }
    let reference = null;
    try {
      reference = parseReference(candidate.decode());
    } catch {
      // 坏 JSON 和 schema 不符一样算无效引用
    }
    parts.push(reference ? { kind: "ui", reference, offset: start, raw } : { kind: "invalid", raw });
  }
  let tailEnd = text.length;
  if (!completed) {
    const prefix = findPrefixStart(text, ranges);
    if (prefix !== null && prefix >= cursor) tailEnd = prefix;
    const index = text.lastIndexOf(MARK_OPEN);
    if (index >= cursor && !insideRanges(index, ranges) && LEGACY_START.startsWith(text.slice(index))) {
      tailEnd = Math.min(tailEnd, index);
    }
  }
  const tail = text.slice(cursor, tailEnd);
  if (tail) parts.push({ kind: "text", text: tail });
  return parts;
}

/** 回复里可能有引用（含流式中刚写出的 `::` 前缀）。 @param {string} text */
function mayContainGenUi(text) {
  return text.includes(CANONICAL) || text.includes(MARK_OPEN) || /::[a-z]*\s*$/.test(text.slice(-24));
}

/** 流式中的可见正文：引用和写了一半的前缀都藏起来。 @param {string} text */
function streamingView(text) {
  if (!mayContainGenUi(text)) return { visible: text, pending: false };
  let visible = "";
  let pending = false;
  for (const part of projectGenUiReferences(text, false)) {
    if (part.kind === "text") visible += part.text;
    else pending = true;
  }
  return { visible, pending };
}

/** 复制回复时去掉完整的引用行（它们只对宿主有意义）。 @param {string} text */
export function copyableText(text) {
  if (!text.includes(CANONICAL) && !text.includes(MARK_OPEN)) return text;
  const parts = projectGenUiReferences(text, true);
  if (!parts.some((part) => part.kind === "ui")) return text;
  return parts
    .map((part) => (part.kind === "text" ? part.text : part.kind === "ui" ? "" : part.raw))
    .join("")
    .replace(/\n{3,}/g, "\n\n")
    .trim();
}

/** 回复里完整引用到的 HTML 文件（只用于去重，不挂载页面）。 @param {string} text */
function collectGenUiSourcePaths(text) {
  return [
    ...new Set(
      projectGenUiReferences(text, true).flatMap((part) => (part.kind === "ui" ? [part.reference.path] : [])),
    ),
  ];
}

/** @param {string} path @param {readonly string[]} sources */
function matchesGenUiSourcePath(path, sources) {
  const normalize = (/** @type {string} */ value) => value.replace(/\\/g, "/").replace(/\/+/g, "/");
  const candidate = normalize(path);
  return sources.some((source) => normalize(source) === candidate);
}

/**
 * 每轮改动摘要里去掉本轮回复渲染成交互视图的 HTML：那是对话输出，不是项目改动。
 * @template {{path:string}} F
 * @param {F[]} files @param {import("./model.js").Item[]} items @returns {F[]}
 */
export function withoutGenUiSources(files, items) {
  if (!files.length) return files;
  /** @type {Set<string>} */
  const sources = new Set();
  for (const item of items) {
    if (item.kind !== "text") continue;
    const text = item.text.peek();
    if (text.includes(CANONICAL) || text.includes(MARK_OPEN)) {
      for (const path of collectGenUiSourcePaths(text)) sources.add(path);
    }
  }
  if (!sources.size) return files;
  const list = [...sources];
  return files.filter((file) => !matchesGenUiSourcePath(file.path, list));
}

// ---------- 小工具 ----------

/** @param {unknown} value @returns {value is Record<string,any>} */
function isRecord(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

/** @param {Record<string,unknown>} value @param {string[]} keys */
function hasOnly(value, keys) {
  return Object.keys(value).every((key) => keys.includes(key));
}

/** @param {unknown} value @param {number} min @param {number} max */
function isText(value, min, max) {
  return typeof value === "string" && value.length >= min && value.length <= max;
}

/** @param {unknown} value @returns {value is number} */
function isFiniteNumber(value) {
  return typeof value === "number" && Number.isFinite(value);
}

/** @param {unknown} error */
function messageOf(error) {
  return error instanceof Error ? error.message : String(error);
}

// ---------- 主题投影 ----------

const SANS =
  'ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, "PingFang SC", "Microsoft YaHei", sans-serif';
const MONO =
  'ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", "Courier New", monospace';

/**
 * 页面变量 ← NoCode token（兜底值）。对应原版 PLUGIN_UI_STYLE_VARIABLE_SOURCES。NoCode 的配色取自原版 zai 主题，
 * 原版的 primary / primary-foreground / secondary 在这里是 brand / foreground-inverse / tooltip-tag。
 * @type {[string,string,string][]}
 */
const STYLE_SOURCES = [
  ["--color-background-primary", "--color-background", "#ffffff"],
  ["--color-background-secondary", "--color-panel", "#f5f5f5"],
  ["--color-background-tertiary", "--color-surface", "#ededed"],
  ["--color-background-inverse", "--color-brand", "#0a0a0a"],
  ["--color-background-ghost", "--color-hover", "#e5e5e5"],
  ["--color-background-info", "--color-accent", "#f0f9ff"],
  ["--color-background-danger", "--color-destructive", "#dc2626"],
  ["--color-background-success", "--color-success", "#16a34a"],
  ["--color-background-warning", "--color-warning", "#ca8a04"],
  ["--color-background-disabled", "--color-tooltip-tag", "#d4d4d4"],
  ["--color-text-primary", "--color-foreground", "#404040"],
  ["--color-text-secondary", "--color-foreground-subtle", "#737373"],
  ["--color-text-tertiary", "--color-foreground-subtlest", "#a3a3a3"],
  ["--color-text-inverse", "--color-foreground-inverse", "#fafafa"],
  ["--color-text-ghost", "--color-foreground-subtlest", "#a3a3a3"],
  ["--color-text-info", "--color-brand", "#38bdf8"],
  ["--color-text-danger", "--color-destructive", "#dc2626"],
  ["--color-text-success", "--color-success", "#16a34a"],
  ["--color-text-warning", "--color-warning", "#ca8a04"],
  ["--color-text-disabled", "--color-foreground-subtlest", "#a3a3a3"],
  ["--color-border-primary", "--color-border", "rgba(10, 10, 10, 0.1)"],
  ["--color-border-secondary", "--color-border-hover", "rgba(10, 10, 10, 0.2)"],
  ["--color-border-tertiary", "--color-border", "rgba(10, 10, 10, 0.1)"],
  ["--color-border-inverse", "--color-brand", "#0a0a0a"],
  ["--color-border-ghost", "--color-surface", "rgba(10, 10, 10, 0.03)"],
  ["--color-border-info", "--color-brand", "#38bdf8"],
  ["--color-border-danger", "--color-destructive", "#dc2626"],
  ["--color-border-success", "--color-success", "#16a34a"],
  ["--color-border-warning", "--color-warning", "#ca8a04"],
  ["--color-border-disabled", "--color-tooltip-tag", "#d4d4d4"],
  ["--color-ring-primary", "--color-brand", "#38bdf8"],
  ["--color-ring-secondary", "--color-border-hover", "rgba(10, 10, 10, 0.2)"],
  ["--color-ring-inverse", "--color-brand", "#0a0a0a"],
  ["--color-ring-info", "--color-brand", "#38bdf8"],
  ["--color-ring-danger", "--color-destructive", "#dc2626"],
  ["--color-ring-success", "--color-success", "#16a34a"],
  ["--color-ring-warning", "--color-warning", "#ca8a04"],
  ["--font-sans", "--font-sans", SANS],
  ["--font-mono", "--font-mono", MONO],
];

/** 固定值的标准变量（原版同样没有来源 token）。 */
const STYLE_CONSTANTS = {
  "--font-weight-normal": "400",
  "--font-weight-medium": "500",
  "--font-weight-semibold": "600",
  "--font-weight-bold": "700",
  "--font-heading-lg-size": "24px",
  "--font-heading-xl-size": "30px",
  "--font-heading-2xl-size": "36px",
  "--font-heading-3xl-size": "48px",
  "--font-text-xs-line-height": "1.5",
  "--font-text-sm-line-height": "1.5",
  "--font-text-md-line-height": "1.5",
  "--font-text-lg-line-height": "1.5",
  "--font-heading-xs-line-height": "1.25",
  "--font-heading-sm-line-height": "1.25",
  "--font-heading-md-line-height": "1.25",
  "--font-heading-lg-line-height": "1.2",
  "--font-heading-xl-line-height": "1.2",
  "--font-heading-2xl-line-height": "1.1",
  "--font-heading-3xl-line-height": "1.1",
  "--border-radius-xs": "2px",
  "--border-radius-sm": "4px",
  "--border-radius-md": "6px",
  "--border-radius-lg": "8px",
  "--border-radius-xl": "12px",
  "--border-radius-full": "9999px",
  "--border-width-regular": "1px",
  "--shadow-hairline": "0 0 0 1px rgba(0, 0, 0, 0.05)",
  "--shadow-sm": "0 1px 2px rgba(0, 0, 0, 0.05)",
  "--shadow-md": "0 4px 6px -1px rgba(0, 0, 0, 0.1)",
  "--shadow-lg": "0 10px 15px -3px rgba(0, 0, 0, 0.1)",
};

/** Gen UI 控件用的中性色（原版 readGenUiStyleContext），不随品牌强调色变。 @type {[string,string][]} */
const CONTROL_SOURCES = [
  ["--gen-ui-primary", "--color-brand"],
  ["--gen-ui-primary-foreground", "--color-foreground-inverse"],
  ["--gen-ui-secondary", "--color-tooltip-tag"],
  ["--gen-ui-foreground-subtlest", "--color-foreground-subtlest"],
  ["--gen-ui-card", "--color-card"],
  ["--gen-ui-card-border", "--color-border"],
  ["--gen-ui-input", "--color-input"],
  ["--gen-ui-input-focused", "--color-input"],
  ["--gen-ui-input-border", "--color-border"],
  ["--gen-ui-input-border-hover", "--color-border-hover"],
  ["--gen-ui-input-border-focused", "--color-border-hover"],
  ["--gen-ui-hover", "--color-hover"],
  ["--gen-ui-selected", "--color-selected"],
  ["--gen-ui-border", "--color-border"],
  ["--gen-ui-border-hover", "--color-border-hover"],
];

/** 服务端只收这样的值（frame.rs `valid_token_value`）；读到别的就用兜底。 @param {string} value */
function safeTokenValue(value) {
  return (
    value.length > 0 &&
    value.length <= 200 &&
    !/[\x00-\x1f\x7f-\x9f<>{};\\]/.test(value) &&
    !value.includes("/*") &&
    !value.includes("*/") &&
    value.split('"').length % 2 === 1 &&
    value.split("'").length % 2 === 1
  );
}

/** @returns {Record<string,string>} */
function readTokens() {
  const style = getComputedStyle(document.documentElement);
  const read = (/** @type {string} */ name) => {
    const value = style.getPropertyValue(name).replace(/\s+/g, " ").trim();
    return safeTokenValue(value) ? value : "";
  };
  const size = Number.parseFloat(read("--ui-font-size")) || 14;
  /** @type {Record<string,string>} */
  const tokens = {};
  for (const [name, source, fallback] of STYLE_SOURCES) tokens[name] = read(source) || fallback;
  Object.assign(tokens, STYLE_CONSTANTS, {
    // 原版 Gen UI 按正文字号覆盖这几级
    "--font-text-xs-size": `${size - 4}px`,
    "--font-text-sm-size": `${size - 2}px`,
    "--font-text-md-size": `${size}px`,
    "--font-text-lg-size": `${size + 2}px`,
    "--font-heading-xs-size": `${size}px`,
    "--font-heading-sm-size": `${size + 2}px`,
    "--font-heading-md-size": `${size + 4}px`,
  });
  for (const [name, source] of CONTROL_SOURCES) {
    const value = read(source);
    if (value) tokens[name] = value;
  }
  return tokens;
}

/** @returns {{theme:"light"|"dark",tokens:Record<string,string>}} */
function hostContext() {
  return { theme: document.documentElement.dataset.theme === "light" ? "light" : "dark", tokens: readTokens() };
}

// ---------- 调整设计（Tweak）：注册表，对应原版 gen-ui/app/tweaks.ts 与 tweakProtocol ----------

const TWEAK_COLOR = /^#(?:[\da-f]{3}|[\da-f]{4}|[\da-f]{6}|[\da-f]{8})$/i;

/** @param {any} control @param {unknown} candidate */
function isAnnotationValue(control, candidate) {
  switch (control.type) {
    case "range":
      return isFiniteNumber(candidate) && candidate >= control.min && candidate <= control.max;
    case "color":
      return typeof candidate === "string" && TWEAK_COLOR.test(candidate);
    case "toggle":
      return typeof candidate === "boolean";
    case "select":
      return typeof candidate === "string" && control.options.some((/** @type {any} */ option) => option.value === candidate);
    default:
      return false;
  }
}

/** @param {unknown} control */
function validControl(control) {
  if (!isRecord(control)) return false;
  const common = ["type", "callback", "label", "reference", "currentValue"];
  if (
    !isText(control.callback, 1, 128) ||
    !isText(control.label, 1, 120) ||
    (control.reference !== undefined && !isText(control.reference, 0, 160))
  ) {
    return false;
  }
  switch (control.type) {
    case "range":
      return (
        hasOnly(control, [...common, "min", "max", "step"]) &&
        isFiniteNumber(control.currentValue) &&
        isFiniteNumber(control.min) &&
        isFiniteNumber(control.max) &&
        isFiniteNumber(control.step) &&
        control.step > 0
      );
    case "color":
      return hasOnly(control, common) && typeof control.currentValue === "string" && TWEAK_COLOR.test(control.currentValue);
    case "toggle":
      return hasOnly(control, common) && typeof control.currentValue === "boolean";
    case "select":
      return (
        hasOnly(control, [...common, "options"]) &&
        isText(control.currentValue, 0, 120) &&
        Array.isArray(control.options) &&
        control.options.length >= 1 &&
        control.options.length <= 12 &&
        control.options.every(
          (/** @type {unknown} */ option) =>
            isRecord(option) && hasOnly(option, ["label", "value"]) && isText(option.label, 1, 120) && isText(option.value, 0, 120),
        )
      );
    default:
      return false;
  }
}

/** @param {unknown} value */
function validAnnotationControls(value) {
  if (!isRecord(value) || !hasOnly(value, ["controlsMode", "controls"]) || value.controlsMode !== "replace") return false;
  const { controls } = value;
  if (!Array.isArray(controls) || controls.length < 1 || controls.length > 12 || !controls.every(validControl)) return false;
  return (
    new Set(controls.map((control) => control.callback)).size === controls.length &&
    controls.every((control) => isAnnotationValue(control, control.currentValue)) &&
    JSON.stringify(value).length <= 16384
  );
}

/** @param {unknown} target */
function validTarget(target) {
  if (!isRecord(target) || !hasOnly(target, ["id", "label", "selector", "tagName", "rect"])) return false;
  const { rect } = target;
  return (
    isText(target.id, 1, 128) &&
    isText(target.label, 1, 80) &&
    isText(target.selector, 0, 1024) &&
    isText(target.tagName, 1, 120) &&
    isRecord(rect) &&
    hasOnly(rect, ["x", "y", "width", "height"]) &&
    isFiniteNumber(rect.x) &&
    isFiniteNumber(rect.y) &&
    isFiniteNumber(rect.width) &&
    rect.width >= 0 &&
    isFiniteNumber(rect.height) &&
    rect.height >= 0
  );
}

/** @param {unknown} input @returns {any} */
function parseTweakMessage(input) {
  if (isRecord(input)) {
    const id = (/** @type {unknown} */ value) => isText(value, 1, 128);
    switch (input.type) {
      case "register":
      case "update":
        if (
          hasOnly(input, ["type", "registrationId", "annotationControls", "targets"]) &&
          id(input.registrationId) &&
          validAnnotationControls(input.annotationControls) &&
          Array.isArray(input.targets) &&
          input.targets.length === 1 &&
          validTarget(input.targets[0])
        ) {
          return input;
        }
        break;
      case "dispose":
        if (hasOnly(input, ["type", "registrationId"]) && id(input.registrationId)) return input;
        break;
      case "select":
        if (hasOnly(input, ["type", "registrationId", "targetId"]) && id(input.registrationId) && id(input.targetId)) return input;
        break;
      case "escape":
        if (hasOnly(input, ["type"])) return input;
        break;
    }
  }
  throw new Error("Invalid Tweak message");
}

/** 页面里的 Tweak 绑定在宿主这边登记；控件 UI 由宿主渲染，取值经 annotation 推回页面预览。 */
function createTweakRegistry() {
  /** @type {Map<string, any>} */
  const registrations = new Map();
  /** @type {{registrationId:string,targetId:string}|null} */
  let selection = null;
  // 同一容器重复注册时只认最后一个
  const owners = () => {
    const latest = new Map();
    for (const entry of registrations.values()) latest.set(entry.targets[0].id, entry);
    return [...latest.values()];
  };
  return {
    /** @param {unknown} input */
    handle(input) {
      const message = parseTweakMessage(input);
      if (message.type === "escape") {
        selection = null;
        return {};
      }
      if (message.type === "dispose") {
        registrations.delete(message.registrationId);
        if (selection?.registrationId === message.registrationId) selection = null;
        return {};
      }
      if (message.type === "select") {
        if (
          !owners().some(
            (entry) => entry.registrationId === message.registrationId && entry.targets[0].id === message.targetId,
          )
        ) {
          throw new Error("Tweak target is no longer available");
        }
        selection = { registrationId: message.registrationId, targetId: message.targetId };
        return {};
      }
      const previous = registrations.get(message.registrationId);
      if (
        message.type === "register"
          ? previous || registrations.size >= 64
          : !previous || previous.targets[0].id !== message.targets[0].id
      ) {
        throw new Error("Invalid Tweak registration generation");
      }
      const others = new Set(
        [...registrations.values()]
          .filter((entry) => entry.registrationId !== message.registrationId)
          .flatMap((entry) => entry.annotationControls.controls.map((/** @type {any} */ control) => control.callback)),
      );
      if (message.annotationControls.controls.some((/** @type {any} */ control) => others.has(control.callback))) {
        throw new Error("Duplicate Tweak callback");
      }
      registrations.set(message.registrationId, message);
      return { annotationControls: message.annotationControls };
    },
    /** 面板分组：每个容器一组，控件 id 就是回调名。 */
    groups() {
      return owners().map((entry) => ({
        title: entry.targets[0].label,
        controls: entry.annotationControls.controls.map((/** @type {any} */ control) => {
          const { callback: id, currentValue: value, ...rest } = control;
          return { ...rest, id, value, type: control.type === "range" ? "slider" : control.type };
        }),
      }));
    },
    /** @param {Record<string,unknown>} values */
    annotation(values) {
      return {
        active: false,
        selection,
        changes: owners().flatMap((entry) => {
          const annotationControlChanges = entry.annotationControls.controls.flatMap((/** @type {any} */ control) => {
            const value = values[control.callback];
            return value !== control.currentValue && isAnnotationValue(control, value)
              ? [{ callback: control.callback, previousValue: control.currentValue, value }]
              : [];
          });
          return annotationControlChanges.length
            ? [{ registrationId: entry.registrationId, targetId: entry.targets[0].id, annotationControlChanges }]
            : [];
        }),
      };
    },
  };
}

// ---------- 页面（一张卡片一个 iframe） ----------

const HANDSHAKE_MS = 15_000;
const INITIAL_HEIGHT = 240;
const MAX_HEIGHT = 10_000;
const LINK_INTERVAL_MS = 1000;

/** height 是正文里卡片的高度（放大期间不动），contentHeight 是页面最近报告的内容高度。
 * @typedef {{phase:"idle"|"loading"|"ready"|"error",error:string,height:number,contentHeight:number,groups:any[],tweakValues:Record<string,any>,previewOriginal:boolean,hovered:boolean,escapes:number}} PageSnapshot */

/** @type {PageSnapshot} */
const EMPTY_SNAPSHOT = {
  phase: "idle",
  error: "",
  height: INITIAL_HEIGHT,
  contentHeight: INITIAL_HEIGHT,
  groups: [],
  tweakValues: {},
  previewOriginal: false,
  hovered: false,
  escapes: 0,
};

/** 活着的页面：状态广播、主题推送都按它找。 @type {Set<GenUiPage>} */
const livePages = new Set();
/** 握手：iframe 的 window → 页面。 @type {Map<Window, GenUiPage>} */
const framePages = new Map();

// 页内运行时一加载就向父窗口打招呼；只认我们自己建的 iframe
addEventListener("message", (event) => {
  const page = framePages.get(/** @type {Window} */ (event.source));
  const data = event.data;
  if (page && isRecord(data) && data.type === "nocode-gen-ui-hello") page.connect();
});

/** @type {MutationObserver|null} */
let themeObserver = null;
let lastContext = "";

/** 切主题、改字号时把新的变量推给所有页面。 */
function watchTheme() {
  if (themeObserver) return;
  lastContext = JSON.stringify(hostContext());
  themeObserver = new MutationObserver(() => {
    const context = hostContext();
    const key = JSON.stringify(context);
    if (key === lastContext) return;
    lastContext = key;
    for (const page of livePages) page.post({ type: "context", ...context });
  });
  themeObserver.observe(document.documentElement, { attributes: true, attributeFilter: ["class", "style", "data-theme"] });
}

/** @param {string} sessionId @param {string} path @param {unknown} state */
function broadcastState(sessionId, path, state) {
  for (const page of livePages) {
    if (page.view.id === sessionId && page.path === path) page.receiveState(state);
  }
}

/** 队列暂停且有排队项时，发送前会先弹出处理方式的确认框（`heldQueueChoice`）。 @param {SessionView} view */
function needsHeldChoice(view) {
  const { items, auto_drain: autoDrain } = view.queue.peek();
  return !autoDrain && items.length > 0 && view.status.peek() === "idle";
}

/** @param {string} sessionId @param {string} tail */
function sessionUrl(sessionId, tail) {
  return `/api/sessions/${encodeURIComponent(sessionId)}/gen-ui/${tail}`;
}

class GenUiPage {
  /** @param {SessionView} view @param {GenUiReference} reference */
  constructor(view, reference) {
    this.view = view;
    this.reference = reference;
    /** 服务端规范化后的路径，读写状态都用它。 */
    this.path = reference.path;
    this.snapshot = signal(EMPTY_SNAPSHOT);
    /** @type {HTMLElement|null} */
    this.host = null;
    /** @type {HTMLIFrameElement|null} */
    this.iframe = null;
    /** @type {Window|null} */
    this.frameWindow = null;
    /** @type {MessagePort|null} */
    this.port = null;
    this.connected = false;
    /** 每次加载换一代：旧 iframe 的迟到消息、迟到回包都丢掉。 */
    this.epoch = 0;
    this.handshake = 0;
    /** @type {Promise<unknown>} */
    this.saves = Promise.resolve();
    this.sending = false;
    this.lastLink = 0;
    this.stateRevision = 0;
    this.tweaks = createTweakRegistry();
    this.expanded = false;
    this.disposed = false;
    /** 组件接管：可编辑的发送确认框。 @type {(prompt:string)=>Promise<string|null>} */
    this.confirm = async () => null;
    /** 组件接管：收起放大视图。 */
    this.collapse = () => {};
    livePages.add(this);
    watchTheme();
  }

  /** @param {Partial<PageSnapshot>} patch */
  update(patch) {
    if (!this.disposed) this.snapshot.value = { ...this.snapshot.peek(), ...patch };
  }

  /** @param {unknown} error */
  fail(error) {
    this.update({ phase: "error", error: messageOf(error) });
  }

  /** 承载 iframe 的元素：放大时也不搬动它（搬动 DOM 会重载页面）。 @param {HTMLElement|null} host */
  attach(host) {
    this.host = host;
  }

  /** 滚到附近才加载。 */
  start() {
    if (this.snapshot.peek().phase === "idle") void this.load();
  }

  async load() {
    const epoch = ++this.epoch;
    this.teardownFrame();
    this.tweaks = createTweakRegistry();
    this.update({ phase: "loading", error: "", groups: [], tweakValues: {}, previewOriginal: false, hovered: false });
    try {
      const { theme, tokens } = hostContext();
      const body = await sendJson(sessionUrl(this.view.id, "frame"), { path: this.reference.path, theme, tokens });
      if (epoch !== this.epoch || this.disposed) return;
      if (!this.host) throw new Error("Gen UI host is unavailable");
      this.path = typeof body.path === "string" ? body.path : this.reference.path;
      this.mountFrame(String(body.html ?? ""));
      this.handshake = window.setTimeout(() => {
        if (epoch === this.epoch && this.snapshot.peek().phase === "loading") {
          this.fail(new Error("Gen UI handshake timed out"));
        }
      }, HANDSHAKE_MS);
    } catch (error) {
      if (epoch === this.epoch) this.fail(error);
    }
  }

  /** @param {string} source */
  mountFrame(source) {
    const iframe = document.createElement("iframe");
    // 不给 allow-same-origin：页面是不透明源，拿不到宿主的 /api 和 IPC
    iframe.setAttribute("sandbox", "allow-scripts");
    iframe.setAttribute("referrerpolicy", "no-referrer");
    iframe.title = this.reference.title || t("genUi.title");
    iframe.srcdoc = source;
    this.iframe = iframe;
    this.connected = false;
    /** @type {HTMLElement} */ (this.host).append(iframe);
    this.frameWindow = iframe.contentWindow;
    if (this.frameWindow) framePages.set(this.frameWindow, this);
  }

  teardownFrame() {
    window.clearTimeout(this.handshake);
    this.port?.close();
    this.port = null;
    this.connected = false;
    if (this.frameWindow) framePages.delete(this.frameWindow);
    this.frameWindow = null;
    this.iframe?.remove();
    this.iframe = null;
  }

  /** 握手只做一次：页面自己再发招呼也拿不到第二个端口。 */
  connect() {
    const target = this.iframe?.contentWindow;
    if (this.connected || !target || this.disposed) return;
    this.connected = true;
    const channel = new MessageChannel();
    const epoch = this.epoch;
    channel.port1.onmessage = (event) => {
      if (epoch === this.epoch) this.receive(event.data);
    };
    this.port = channel.port1;
    target.postMessage({ type: "nocode-gen-ui-connect" }, "*", [channel.port2]);
  }

  /** @param {any} message */
  post(message) {
    try {
      this.port?.postMessage(message);
    } catch {
      // 页面已经关了
    }
  }

  /** @param {unknown} data */
  receive(data) {
    if (!isRecord(data)) return;
    switch (data.type) {
      case "ready":
        void this.ready();
        break;
      case "size":
        this.resize(data.width, data.height);
        break;
      case "request":
        void this.request(data);
        break;
      case "presentation":
        if (typeof data.hovered === "boolean") this.update({ hovered: data.hovered });
        if (data.escape === true) this.update({ escapes: this.snapshot.peek().escapes + 1 });
        break;
      case "scroll-to":
        this.scrollTo(data.top);
        break;
    }
  }

  async ready() {
    window.clearTimeout(this.handshake);
    const epoch = this.epoch;
    const revision = this.stateRevision;
    this.update({ phase: "ready", error: "" });
    // 文档里带着打开时的主题和状态；这里补上之后的变化，不让迟到的查询盖掉期间收到的广播
    this.post({ type: "context", ...hostContext() });
    try {
      const body = await getJson(`${sessionUrl(this.view.id, "state")}?${query({ path: this.path })}`);
      if (epoch === this.epoch && revision === this.stateRevision) this.post({ type: "context", state: body.state ?? null });
    } catch {
      // 用文档里的状态
    }
  }

  /** @param {unknown} width @param {unknown} height */
  resize(width, height) {
    if (width === 0 || !isFiniteNumber(height)) return;
    const next = Math.max(0, Math.min(MAX_HEIGHT, Math.ceil(height)));
    // 页面的根不滚动，iframe 总和内容一样高；放大后宽度变了，内容高度跟着变，
    // 但正文里的占位保持原高，时间线不跳
    this.update(this.expanded ? { contentHeight: next } : { height: next, contentHeight: next });
  }

  /** 页内 `#锚点`：滚动对话（放大时滚动放大视图）让目标出现在顶部。 @param {unknown} top */
  scrollTo(top) {
    const iframe = this.iframe;
    if (!iframe || !isFiniteNumber(top)) return;
    const scroller = this.expanded ? iframe.parentElement : iframe.closest(".transcript-scroll");
    if (!scroller) return;
    const offset = iframe.getBoundingClientRect().top - scroller.getBoundingClientRect().top;
    scroller.scrollTo({ top: scroller.scrollTop + offset + top - 12, behavior: "smooth" });
  }

  /** @param {Record<string,any>} data */
  async request(data) {
    const { id, method, params, activation } = data;
    if (typeof id !== "number") return;
    const epoch = this.epoch;
    let response;
    try {
      const result = await this.handle(String(method), params, activation === true);
      response = { type: "response", id, ok: true, result: result ?? {} };
    } catch (error) {
      response = { type: "response", id, ok: false, error: messageOf(error) };
    }
    if (epoch === this.epoch) this.post(response);
  }

  /** @param {string} method @param {unknown} params @param {boolean} activation */
  async handle(method, params, activation) {
    const input = isRecord(params) ? params : {};
    switch (method) {
      case "state":
        if (!hasOnly(input, ["state"])) throw new Error("Invalid state request");
        await this.saveState(input.state);
        return {};
      case "follow-up": {
        if (!hasOnly(input, ["prompt", "title"])) throw new Error("Invalid follow-up request");
        const prompt = typeof input.prompt === "string" ? input.prompt.trim() : "";
        if (!prompt || prompt.length > 64 * 1024) throw new Error("Follow-up prompts must be non-empty and at most 64 KiB");
        if (input.title !== undefined && !isText(input.title, 0, 250)) {
          throw new Error("Follow-up titles must be at most 250 characters");
        }
        await this.followUp(prompt, false, activation);
        return {};
      }
      case "open-external":
        if (!hasOnly(input, ["href"])) throw new Error("Invalid link request");
        await this.openLink(input.href, activation);
        return {};
      case "tweak":
        return this.tweak(params);
      default:
        throw new Error(`Unsupported Gen UI request: ${method}`);
    }
  }

  assertReady() {
    if (this.disposed || !this.port || this.snapshot.peek().phase !== "ready") {
      throw new Error("Gen UI is no longer active");
    }
  }

  /** 按卡片串行落盘；成功后先把新状态推给同会话同文件的所有页面（唯一的状态投影），再确认。 @param {unknown} state */
  saveState(state) {
    const epoch = this.epoch;
    const save = this.saves
      .catch(() => undefined)
      .then(async () => {
        if (epoch !== this.epoch || this.disposed) throw new Error("Gen UI instance was closed");
        const record = await sendJson(sessionUrl(this.view.id, "state"), { path: this.path, state }, "PUT");
        broadcastState(this.view.id, this.path, record.state ?? null);
      });
    this.saves = save;
    return save;
  }

  /** @param {unknown} state */
  receiveState(state) {
    this.stateRevision++;
    this.post({ type: "context", state });
  }

  /**
   * 发给模型。页面报告了真实的用户激活、且焦点就在这个 iframe 上时直接发；否则弹可编辑的确认框。
   * 一次只发一条，先等状态保存完。
   * @param {string} prompt @param {boolean} hostGesture 宿主自己的按钮（调整设计的提交） @param {boolean} [activation]
   */
  async followUp(prompt, hostGesture, activation = false) {
    this.assertReady();
    if (this.sending) throw new Error("A follow-up is already pending");
    this.sending = true;
    try {
      let text = prompt;
      if (!hostGesture && !(activation && document.activeElement === this.iframe)) {
        const confirmed = await this.confirm(text);
        if (!confirmed?.trim()) throw new Error("Follow-up cancelled");
        text = confirmed.trim();
      }
      await this.saves.catch(() => undefined);
      this.assertReady();
      const view = this.view;
      // 放大视图在顶层，会盖住应用的确认框
      if (needsHeldChoice(view)) this.collapse();
      let held;
      try {
        held = await heldQueueChoice(view);
      } catch (error) {
        throw error === HELD_CANCELLED ? new Error("Follow-up cancelled") : error;
      }
      this.assertReady();
      await rpc("turn.submit", {
        session_id: view.id,
        text,
        attachments: [],
        delivery: deliveryFor(prefs.peek().followup, false),
        ...held,
      });
    } finally {
      this.sending = false;
    }
  }

  /** 外链：只认绝对 http(s)，要真实的用户激活，限频。 @param {unknown} href @param {boolean} activation */
  async openLink(href, activation) {
    this.assertReady();
    let url;
    try {
      url = new URL(String(href));
    } catch {
      throw new Error("External links require an absolute HTTP(S) URL");
    }
    if (url.protocol !== "https:" && url.protocol !== "http:") {
      throw new Error("External links require an absolute HTTP(S) URL");
    }
    if (!activation || document.activeElement !== this.iframe) throw new Error("External links require a user gesture");
    const now = Date.now();
    if (now - this.lastLink < LINK_INTERVAL_MS) throw new Error("External links can be opened at most once per second");
    this.lastLink = now;
    await openExternalUrl(url.href);
  }

  /** @param {unknown} message */
  tweak(message) {
    const result = this.tweaks.handle(message);
    const groups = this.tweaks.groups();
    const previous = this.snapshot.peek().tweakValues;
    const values = Object.fromEntries(
      groups.flatMap((group) => group.controls.map((/** @type {any} */ control) => [control.id, previous[control.id] ?? control.value])),
    );
    this.update({ groups, tweakValues: values });
    this.projectTweaks();
    return result;
  }

  projectTweaks() {
    const { previewOriginal, tweakValues } = this.snapshot.peek();
    this.post({ type: "context", annotation: this.tweaks.annotation(previewOriginal ? {} : tweakValues) });
  }

  /** @param {Record<string,any>} values */
  setTweaks(values) {
    this.update({ tweakValues: { ...this.snapshot.peek().tweakValues, ...values }, previewOriginal: false });
    this.projectTweaks();
  }

  /** @param {boolean} original */
  previewTweaks(original) {
    this.update({ previewOriginal: original });
    this.projectTweaks();
  }

  /** 提交是宿主自己的按钮，不再确认。 @param {Record<string,any>} values */
  async submitTweaks(values) {
    const groups = this.snapshot.peek().groups.map((group) => ({
      title: group.title,
      controls: group.controls
        .filter((/** @type {any} */ control) => Object.hasOwn(values, control.id))
        .map((/** @type {any} */ control) => ({
          label: control.label,
          reference: control.reference,
          original: control.value,
          value: values[control.id],
          ...(control.type === "slider" ? { unit: control.unit } : {}),
        })),
    }));
    await this.followUp(
      `Update the Gen UI file ${this.path} with these design settings:\n${JSON.stringify(groups)}`,
      true,
    );
  }

  dispose() {
    this.disposed = true;
    this.epoch++;
    livePages.delete(this);
    this.teardownFrame();
  }
}

/** 卡片滚到对话视口附近时才建 iframe。 @param {Element} node @param {()=>void} run */
function whenNearViewport(node, run) {
  const root = node.closest(".transcript-scroll");
  if (typeof IntersectionObserver !== "function" || !root) {
    run();
    return () => {};
  }
  const observer = new IntersectionObserver(
    (entries) => {
      if (!entries.some((entry) => entry.isIntersecting)) return;
      observer.disconnect();
      run();
    },
    { root, rootMargin: "800px 0px" },
  );
  observer.observe(node);
  return () => observer.disconnect();
}

/** `<input type=color>` 只认 #rrggbb。 @param {unknown} value */
function colorInputValue(value) {
  const hex = String(value).slice(1);
  if (hex.length === 3 || hex.length === 4) return `#${[...hex.slice(0, 3)].map((character) => character + character).join("")}`;
  return `#${hex.slice(0, 6)}`;
}

// ---------- 组件 ----------

/**
 * 回复里可能有交互视图引用：只有这些回复走拆分渲染。流式中一旦出现就不再切回，免得来回重建正文。
 * @param {TextItem} item
 */
export function useGenUiReply(item) {
  const hint = useMemo(() => {
    let seen = false;
    return computed(() => (seen ||= mayContainGenUi(item.text.value)));
  }, [item]);
  return hint.value;
}

/** @param {{text:string}} props */
function Notice({ text }) {
  return html`<div class="genui-notice">${text}</div>`;
}

/** 完成后的一段正文：沿用流式 Markdown 的块结构，样式和普通回复一致。 @param {{text:string}} props */
function TextPart({ text }) {
  const source = useMemo(() => signal(text), [text]);
  return html`<${Markdown} text=${source} />`;
}

/**
 * 带引用的回复。流式中只渲染可见正文（引用和写了一半的前缀藏起来）并提示稍后显示；
 * 完成后正文、交互视图、无效引用提示按原文顺序排开。被打断的回复不加载交互视图。
 * @param {{item:TextItem,view:SessionView,cut?:boolean}} props
 */
export function GenUiReply({ item, view, cut }) {
  const streaming = item.streaming.value;
  const live = useMemo(() => {
    const projection = computed(() => streamingView(item.text.value));
    return {
      visible: computed(() => projection.value.visible),
      pending: computed(() => projection.value.pending),
    };
  }, [item]);
  const source = streaming ? "" : item.text.value;
  const completed = !streaming && !cut;
  const parts = useMemo(() => (streaming ? [] : projectGenUiReferences(source, completed)), [streaming, source, completed]);
  if (streaming) {
    return html`<${Markdown} text=${live.visible} />${live.pending.value ? html`<${Notice} text=${t("genUi.waiting")} />` : null}`;
  }
  return parts.map((part, index) => {
    if (part.kind === "text") return html`<${TextPart} key=${`t${index}`} text=${part.text} />`;
    if (part.kind === "ui") return html`<${GenUiCard} key=${`u${part.offset}`} reference=${part.reference} view=${view} />`;
    return html`<${Notice} key=${`s${index}`} text=${t(part.kind === "pending" ? "genUi.incomplete" : "genUi.invalid")} />`;
  });
}

/** @param {{reference:GenUiReference,view:SessionView}} props */
function GenUiCard({ reference, view }) {
  const page = useMemo(() => new GenUiPage(view, reference), [view, reference.path]);
  const frame = useRef(/** @type {HTMLDivElement|null} */ (null));
  const stage = useRef(/** @type {HTMLDivElement|null} */ (null));
  const viewport = useRef(/** @type {HTMLDivElement|null} */ (null));
  const expandButton = useRef(/** @type {HTMLButtonElement|null} */ (null));
  const resolver = useRef(/** @type {((value:string|null)=>void)|null} */ (null));
  const [expanded, setExpanded] = useState(false);
  const [tweaksOpen, setTweaksOpen] = useState(false);
  const [draft, setDraft] = useState(/** @type {string|null} */ (null));
  const snapshot = page.snapshot.value;
  const title = reference.title || t("genUi.title");

  useLayoutEffect(() => {
    page.attach(viewport.current);
    page.confirm = (prompt) =>
      new Promise((done) => {
        resolver.current?.(null);
        resolver.current = done;
        setDraft(prompt);
      });
    page.collapse = () => setExpanded(false);
    return () => {
      resolver.current?.(null);
      resolver.current = null;
      page.dispose();
    };
  }, [page]);

  useEffect(() => {
    const node = frame.current;
    return node ? whenNearViewport(node, () => page.start()) : undefined;
  }, [page]);

  // 页面里按 Escape
  useEffect(() => {
    if (snapshot.escapes) setExpanded(false);
  }, [snapshot.escapes]);

  // 放大：把承载 iframe 的元素送进 top layer（Popover API），不搬动 DOM，页面不重载；
  // 行上的 content-visibility 会裁掉 fixed 定位，top layer 不受影响
  useLayoutEffect(() => {
    const node = stage.current;
    if (!expanded || !node) return;
    try {
      node.setAttribute("popover", "manual");
      node.showPopover();
    } catch {
      node.removeAttribute("popover");
      setExpanded(false);
      return;
    }
    page.expanded = true;
    const onKey = (/** @type {KeyboardEvent} */ event) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      if (event.target instanceof Element && event.target.closest("dialog")) return;
      setExpanded(false);
    };
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("keydown", onKey);
      try {
        node.hidePopover();
      } catch {
        // 已经不在 top layer
      }
      node.removeAttribute("popover");
      page.expanded = false;
      // 工具栏在卡片底部；放大期间对话可能滚动或增长，还焦点时不要把对话滚过去
      expandButton.current?.focus({ preventScroll: true });
    };
  }, [expanded, page]);

  /** 点遮罩收起：遮罩的事件落在承载元素自己身上。 @param {PointerEvent} event */
  const onStagePointerDown = (event) => {
    const node = /** @type {HTMLElement} */ (event.currentTarget);
    if (!expanded || event.target !== node) return;
    const box = node.getBoundingClientRect();
    if (event.clientX < box.left || event.clientX > box.right || event.clientY < box.top || event.clientY > box.bottom) {
      setExpanded(false);
    }
  };

  /** @param {string|null} value */
  const finish = (value) => {
    const done = resolver.current;
    resolver.current = null;
    setDraft(null);
    done?.(value);
  };

  const ready = snapshot.phase === "ready";
  const failed = snapshot.phase === "error";
  const panel = tweaksOpen && snapshot.groups.length ? html`<${TweakPanel} page=${page} snapshot=${snapshot} />` : null;
  /** @param {boolean} inStage */
  const toolbar = (inStage) => html`<div
    class=${inStage ? "genui-stage-actions" : "genui-toolbar"}
    role="toolbar"
    aria-label=${title}
    data-visible=${String(snapshot.hovered || tweaksOpen)}
  >
    ${snapshot.groups.length
      ? html`<button
          class="icon-btn"
          title=${t("genUi.tweak")}
          aria-label=${t("genUi.tweak")}
          aria-pressed=${String(tweaksOpen)}
          onClick=${() => setTweaksOpen(!tweaksOpen)}
        >
          <${Icon} name="sliders-horizontal" />
        </button>`
      : null}
    <button
      ref=${inStage ? undefined : expandButton}
      class="icon-btn"
      title=${t(inStage ? "genUi.collapse" : "genUi.expand")}
      aria-label=${t(inStage ? "genUi.collapse" : "genUi.expand")}
      onClick=${() => setExpanded(!inStage)}
    >
      <${Icon} name=${inStage ? "x" : "maximize-2"} />
    </button>
  </div>`;

  // 子元素顺序固定（承载 iframe 的 viewport 永远是第一个），只用 CSS 调显示顺序，免得 DOM 移动重载页面
  return html`<section class="genui-card" data-phase=${snapshot.phase}>
    ${failed
      ? html`<div class="genui-status" role="status">
          <div class="genui-status-line">${t("genUi.failed")}</div>
          ${snapshot.error ? html`<div class="genui-status-detail">${snapshot.error}</div>` : null}
          <div><button class="ghost-btn genui-retry" onClick=${() => void page.load()}>${t("genUi.retry")}</button></div>
        </div>`
      : null}
    <div ref=${frame} class="genui-frame" style=${{ height: failed ? "0px" : `${snapshot.height}px` }}>
      <div
        ref=${stage}
        class=${"genui-stage" + (expanded ? " expanded" : "")}
        style=${{ "--genui-content-height": `${snapshot.contentHeight}px` }}
        onPointerDown=${onStagePointerDown}
      >
        <div ref=${viewport} class="genui-viewport"></div>
        <div class="genui-stage-head">
          <div class="genui-stage-title" title=${title}>${reference.title || ""}</div>
          ${expanded ? toolbar(true) : null}
        </div>
        <div class="genui-stage-panel">${expanded ? panel : null}</div>
      </div>
      ${!ready && !failed
        ? html`<div class="genui-status genui-loading" role="status">
            <div class="genui-status-line"><${Icon} name="loader" class="genui-spin" />${t("genUi.loading")}</div>
          </div>`
        : null}
      ${ready ? toolbar(false) : null}
    </div>
    ${expanded ? null : panel}
    <${FollowUpDialog} draft=${draft} title=${title} onInput=${setDraft} onFinish=${finish} />
  </section>`;
}

/**
 * 页面想发消息但没有真实的用户手势：给用户看、可以改，确认后才发。
 * 用原生 `<dialog>`：模态框在 top layer，不会被行的 content-visibility 裁掉，也盖得住放大视图。
 * @param {{draft:string|null,title:string,onInput:(value:string)=>void,onFinish:(value:string|null)=>void}} props
 */
function FollowUpDialog({ draft, title, onInput, onFinish }) {
  const ref = useRef(/** @type {HTMLDialogElement|null} */ (null));
  const field = useRef(/** @type {HTMLTextAreaElement|null} */ (null));
  const open = draft !== null;
  useLayoutEffect(() => {
    const dialog = ref.current;
    if (!dialog) return;
    if (open && !dialog.open) {
      dialog.showModal();
      field.current?.focus();
    } else if (!open && dialog.open) {
      dialog.close();
    }
  }, [open]);
  const send = () => {
    if (draft?.trim()) onFinish(draft);
  };
  return html`<dialog
    ref=${ref}
    class="genui-confirm"
    aria-label=${t("genUi.confirm")}
    onCancel=${(/** @type {Event} */ event) => {
      event.preventDefault();
      onFinish(null);
    }}
    onClose=${() => {
      if (open) onFinish(null);
    }}
  >
    ${open
      ? html`<div class="dialog">
          <div class="dialog-title">${t("genUi.confirm")}</div>
          <div class="dialog-text">${title}</div>
          <textarea
            ref=${field}
            rows="6"
            value=${draft}
            onInput=${(/** @type {InputEvent} */ event) => onInput(/** @type {HTMLTextAreaElement} */ (event.currentTarget).value)}
            onKeyDown=${(/** @type {KeyboardEvent} */ event) => {
              if (event.key === "Enter" && (event.metaKey || event.ctrlKey) && !event.isComposing) {
                event.preventDefault();
                send();
              }
            }}
          ></textarea>
          <div class="confirm-actions">
            <button class="ghost-btn" onClick=${() => onFinish(null)}>${t("common.cancel")}</button>
            <button class="confirm-btn" disabled=${!draft?.trim()} onClick=${send}>${t("genUi.send")}</button>
          </div>
        </div>`
      : null}
  </dialog>`;
}

/** 「调整设计」面板（原版 TweakPanel）：改动实时预览，提交时发给模型改文件。 @param {{page:GenUiPage,snapshot:PageSnapshot}} props */
function TweakPanel({ page, snapshot }) {
  const { groups, tweakValues: values, previewOriginal: preview } = snapshot;
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const original = Object.fromEntries(
    groups.flatMap((group) => group.controls).map((/** @type {any} */ control) => [control.id, control.value]),
  );
  /** @param {string} id @param {string|number|boolean} value */
  const change = (id, value) => page.setTweaks({ ...values, [id]: value });
  /** @param {any} control */
  const input = (control) => {
    const value = values[control.id];
    if (control.type === "select") {
      return html`<select
        aria-label=${control.label}
        value=${String(value)}
        onChange=${(/** @type {Event} */ event) => change(control.id, /** @type {HTMLSelectElement} */ (event.currentTarget).value)}
      >
        ${control.options.map((/** @type {any} */ option) => html`<option key=${option.value} value=${option.value}>${option.label}</option>`)}
      </select>`;
    }
    if (control.type === "toggle") {
      return html`<input
        type="checkbox"
        aria-label=${control.label}
        checked=${Boolean(value)}
        onChange=${(/** @type {Event} */ event) => change(control.id, /** @type {HTMLInputElement} */ (event.currentTarget).checked)}
      />`;
    }
    if (control.type === "color") {
      return html`<input
        type="color"
        aria-label=${control.label}
        value=${colorInputValue(value)}
        onInput=${(/** @type {Event} */ event) => change(control.id, /** @type {HTMLInputElement} */ (event.currentTarget).value)}
      />`;
    }
    return html`<input
      type="range"
      aria-label=${control.label}
      min=${control.min}
      max=${control.max}
      step=${control.step ?? 1}
      value=${String(value)}
      onInput=${(/** @type {Event} */ event) => change(control.id, Number(/** @type {HTMLInputElement} */ (event.currentTarget).value))}
    />`;
  };
  const submit = async () => {
    setBusy(true);
    setError("");
    try {
      await page.submitTweaks(values);
    } catch (reason) {
      setError(messageOf(reason));
    } finally {
      setBusy(false);
    }
  };
  return html`<div class="genui-tweaks">
    ${groups.map(
      (group, index) => html`<fieldset key=${index}>
        <legend>${group.title}</legend>
        <div class="genui-tweak-grid">
          ${group.controls.map(
            (/** @type {any} */ control) => html`<label key=${control.id} class="genui-tweak">
              <span class="genui-tweak-label">${control.label}</span>
              ${input(control)}
              ${control.type === "slider" ? html`<output>${values[control.id]}${control.unit ?? ""}</output>` : null}
            </label>`,
          )}
        </div>
      </fieldset>`,
    )}
    <div class="genui-tweak-actions">
      <button class="ghost-btn" onClick=${() => page.setTweaks(original)}>${t("genUi.reset")}</button>
      <button class="ghost-btn" aria-pressed=${String(preview)} onClick=${() => page.previewTweaks(!preview)}>
        ${t("genUi.original")}
      </button>
      <button class="confirm-btn" disabled=${busy} onClick=${submit}>${t("genUi.submit")}</button>
    </div>
    ${error ? html`<p role="alert" class="genui-error">${error}</p>` : null}
  </div>`;
}
