// @ts-check
// 提及的写法（照原版 mentions/mentionMarkdown.ts）。输入框里的 chip、发出去的文字、气泡里的渲染都按这一套：
//   文件 `[名字](./相对路径)`，目录的目标以 `/` 结尾；技能 `[$名字](SKILL.md 的路径)`；
//   对话 `[#标题](#会话 id)`，没有标题时写 `#会话 id`；子代理 `@名字`；命令 `/名字`。
// 输入框只把链接写法还原成 chip；`@名字`、`/名字` 这类裸写法在输入框里是普通文字，在气泡里才渲染成 chip。
import { iconSvg } from "../core/icons.js";

/** @typedef {"file"|"dir"|"skill"|"session"|"agent"|"command"} MentionKind */
/**
 * 输入框里的一个 chip。`target` 是文件路径、技能路径或会话 id，给提示和点击用。
 * @typedef {{kind:MentionKind,label:string,markdown:string,target?:string}} Mention
 */

const LINK = /\[((?:\\.|[^\\\]])*)\]\((?:<((?:\\.|[^>])*?)>|((?:\\.|[^)])*))\)/g;
// 本机的会话 id 是「日期-时间-uuid」；原版的 `sess_`/`session_` 前缀照样认（同 core 的 session_refs.rs）
const SESSION_ID = String.raw`(?:(?:sess|session)_[A-Za-z0-9._-]+|[0-9]{8}-[0-9]{6}-[0-9a-f]+)`;
const SESSION_TARGET = new RegExp(`^#(${SESSION_ID})$`);
// `@` 后面带 `.` 或 `/` 的是改版前的文件写法（`@src/main.rs`），子代理的名字里没有这两个字符
const INLINE = new RegExp(
  String.raw`(^|\s)(\$[A-Za-z0-9._-]+|\/[A-Za-z0-9._-]+|@[A-Za-z0-9_-]+|@[^\s@]*[./][^\s@]*|#${SESSION_ID})(?=$|\s)`,
  "g",
);
const SCHEME = /^[A-Za-z][A-Za-z\d+.-]*:/;
// 链接目标是工作区里的路径才算文件：`[说明](https://…)` 这种普通链接照原样留着
const PATH_TARGET = /^(\.{0,2}\/)/;

const TRIGGER = /(^|\s)([/$#¥￥])([^\s/@$#¥￥]*)$/;
// 中文句子里不打空格，`@` 紧跟汉字或全角标点也要触发；`@` 后面是路径，可以带 `/`
const AT_TRIGGER = /(^|[\s\p{Script=Han}　-〿＀-￯])(@)([^\s@$#¥￥]*)$/u;
// 但 `邮箱@example.com` 这种紧跟汉字的域名不算
const HAN = /\p{Script=Han}/u;
const DOMAIN_LIKE = /\S\.\S/;

/**
 * 光标前正在输入的 `/词`、`@词`、`$词`、`#词`。`¥`/`￥` 是部分输入法打出的 `$`。
 * @param {string} text @param {number} caret
 */
export function mentionTrigger(text, caret) {
  const before = text.slice(0, caret);
  const match = AT_TRIGGER.exec(before) ?? TRIGGER.exec(before);
  if (!match) return null;
  if (HAN.test(match[1]) && DOMAIN_LIKE.test(match[3])) return null;
  const trigger = match[2] === "¥" || match[2] === "￥" ? "$" : match[2];
  return { trigger, q: match[3], start: caret - match[3].length - 1 };
}

/** @param {string} label */
function escapeLabel(label) {
  return label.replace(/[\\[\]]/g, "\\$&");
}

/** @param {string} text */
function unescapeLabel(text) {
  return text.replace(/\\(.)/g, "$1");
}

/** 链接目标只还原标点的转义，路径里普通的反斜杠留着（同原版）。 @param {string} text */
function unescapeHref(text) {
  return text.replace(/\\([\\()[\]<>])/g, "$1");
}

/**
 * 链接目标：裸路径补成 `./路径`（原版说明：不补的话 `foo/bar.ts` 会被当成自定义协议），
 * 带空白或括号的用 `<…>` 包起来，免得链接在括号处断开。
 * @param {string} path
 */
function destination(path) {
  const href = PATH_TARGET.test(path) ? path : `./${path}`;
  return /[\s()<>]/.test(href) ? `<${href.replace(/[\\<>]/g, "\\$&")}>` : href.replace(/[\\()]/g, "\\$&");
}

/** @param {string} path @param {boolean} [isDir] @returns {Mention} */
export function fileMention(path, isDir = false) {
  const trimmed = path.trim().replace(/\/+$/, "");
  const label = trimmed.split("/").pop() || trimmed;
  return {
    kind: isDir ? "dir" : "file",
    label,
    target: trimmed,
    markdown: `[${escapeLabel(label)}](${destination(isDir ? `${trimmed}/` : trimmed)})`,
  };
}

/** 原版：技能引用指向 SKILL.md，模型看到后用 Skill 工具加载；拿不到路径时退回 `$名字`。 @param {string} name @param {string} [path] @returns {Mention} */
export function skillMention(name, path) {
  return { kind: "skill", label: name, target: path, markdown: path ? `[${escapeLabel(`$${name}`)}](${destination(path)})` : `$${name}` };
}

/** @param {string} id @param {string} [title] @returns {Mention} */
export function sessionMention(id, title) {
  const label = title?.trim() || id;
  return { kind: "session", label, target: id, markdown: label === id ? `#${id}` : `[${escapeLabel(`#${label}`)}](#${id})` };
}

/** @param {string} name @returns {Mention} */
export function agentMention(name) {
  return { kind: "agent", label: name, markdown: `@${name}` };
}

/** @param {string} name @returns {Mention} */
export function commandMention(name) {
  return { kind: "command", label: name, markdown: `/${name}` };
}

/**
 * 链接写法 → chip；认不出来的（普通网页链接、指向别处的链接）返回 null，照文字留着。
 * @param {string} raw @param {string} label @param {string} href @returns {Mention|null}
 */
function linkMention(raw, label, href) {
  const session = SESSION_TARGET.exec(href);
  if (session) return { kind: "session", label: label.replace(/^#/, ""), target: session[1], markdown: raw };
  if (label.startsWith("$")) return { kind: "skill", label: label.slice(1), target: href, markdown: raw };
  if (SCHEME.test(href) || !PATH_TARGET.test(href)) return null;
  const path = href.replace(/^\.\//, "");
  const isDir = /\/$/.test(path);
  return { kind: isDir ? "dir" : "file", label: label.replace(/^@/, ""), target: path.replace(/\/+$/, "") || path, markdown: raw };
}

/** 裸写法 → chip（只在气泡里用）。 @param {string} token @returns {Mention} */
function inlineMention(token) {
  const body = token.slice(1);
  if (token[0] === "$") return { kind: "skill", label: body, markdown: token };
  if (token[0] === "/") return { kind: "command", label: body, markdown: token };
  if (token[0] === "#") return { kind: "session", label: body, target: body, markdown: token };
  if (/^[A-Za-z0-9_-]+$/.test(body)) return { kind: "agent", label: body, markdown: token };
  return { kind: "file", label: body.split("/").pop() || body, target: body, markdown: token };
}

/**
 * 把文字拆成文字段和提及。`inline` 为 true 时连裸写法一起认（气泡），否则只认链接写法（输入框）。
 * @param {string} text @param {boolean} [inline]
 * @returns {(string|Mention)[]}
 */
export function parseMentions(text, inline = false) {
  /** @type {(string|Mention)[]} */
  const parts = [];
  /** @param {string} segment */
  const pushText = (segment) => {
    if (!segment) return;
    if (!inline) {
      parts.push(segment);
      return;
    }
    let cursor = 0;
    for (const match of segment.matchAll(INLINE)) {
      const start = (match.index ?? 0) + match[1].length;
      if (start > cursor) parts.push(segment.slice(cursor, start));
      parts.push(inlineMention(match[2]));
      cursor = start + match[2].length;
    }
    if (cursor < segment.length) parts.push(segment.slice(cursor));
  };
  let cursor = 0;
  for (const match of text.matchAll(LINK)) {
    const start = match.index ?? 0;
    const mention = linkMention(match[0], unescapeLabel(match[1]), unescapeHref(match[2] ?? match[3] ?? ""));
    if (!mention) continue;
    pushText(text.slice(cursor, start));
    parts.push(mention);
    cursor = start + match[0].length;
  }
  pushText(text.slice(cursor));
  return parts;
}

/** 原版 formatSkillMentionDisplayLabel：气泡里把 `code-review` 显示成 `Code Review`。 @param {string} label */
export function skillTitle(label) {
  const trimmed = label.trim();
  if (!trimmed || (trimmed.includes(" ") && !/[-_]/.test(trimmed))) return label;
  const words = trimmed.split(/[-_]/).filter(Boolean);
  return words.length ? words.map((word) => word[0].toUpperCase() + word.slice(1).toLowerCase()).join(" ") : label;
}

const ICONS = /** @type {Record<MentionKind,string>} */ ({
  file: "file-text",
  dir: "folder",
  skill: "wand-sparkles",
  session: "messages-square",
  agent: "bot",
  command: "terminal",
});

/** @type {Map<MentionKind,string>} */
const iconUrls = new Map();

/**
 * chip 的图标：做成 CSS 遮罩，不放进 chip 的文字节点（原版说明：图标元素会打断 Lexical 的选区映射）。
 * @param {MentionKind} kind
 */
export function mentionIcon(kind) {
  let url = iconUrls.get(kind);
  if (!url) {
    const svg = iconSvg(ICONS[kind]).replace("<svg ", '<svg xmlns="http://www.w3.org/2000/svg" ');
    url = `url("data:image/svg+xml,${encodeURIComponent(svg)}")`;
    iconUrls.set(kind, url);
  }
  return url;
}
