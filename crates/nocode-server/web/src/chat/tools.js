// @ts-check
// 结构化工具块：按工具类型选渲染器，连续的同类调用折叠成组。
import { useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { copyText } from "../core/ui.js";
import { activeWorkspace } from "../core/store.js";
import { agentColor, ensureAgentColors } from "../core/agentColors.js";
import { DiffView, diffStats, lineDiff, parseUnified } from "./diff.js";
import { langOf } from "./highlight.js";
import { StaticMarkdown } from "./markdown.js";
import { baseName, inputPath, isDeleteInput, isWriteTool, toolKind, unframedHandback } from "./toolkind.js";
import { fileLinkMenu } from "../panes/editors.js";
import { openFile, openSubagent } from "../panes/links.js";
import { CodeLines } from "../panes/code.js";

/** @typedef {import("./model.js").ToolItem} ToolItem */

const KIND_ICONS = /** @type {Record<string,string>} */ ({
  read: "file",
  search: "search",
  list: "folder",
  edit: "file-pen",
  execute: "terminal",
  web: "globe",
  browser: "globe",
  todo: "list-todo",
  skill: "sparkles",
  agent: "bot",
  ask: "circle-dot",
  plan: "map",
  mcp: "package",
  other: "wrench",
});

/** @param {string} status @param {boolean} [waiting] */
function statusLabel(status, waiting) {
  if (waiting) return t("tool.waiting");
  switch (status) {
    case "running":
      return t("tool.running");
    case "failed":
      return t("tool.failed");
    case "denied":
      return t("tool.denied");
    case "stopped":
      return t("tool.stopped");
    default:
      return t("tool.done");
  }
}

/** @param {string} text */
function firstLine(text) {
  const line = text.split("\n", 1)[0];
  return line.length > 120 ? line.slice(0, 120) + "…" : line;
}

/**
 * 一行标题：动词 + 细节。
 * @param {ToolItem} item @param {string} kind
 * @returns {{verb:string,detail:string,extra?:any}}
 */
function headline(item, kind) {
  const running = item.status.value === "running";
  const input = item.input.value || {};
  const path = inputPath(input);
  switch (kind) {
    case "read":
      return { verb: running ? t("tool.reading") : t("tool.read"), detail: path ? baseName(path) : item.summary };
    case "search":
      return { verb: running ? t("tool.searching") : t("tool.searched"), detail: input.pattern || input.query || item.summary };
    case "list":
      return { verb: t("tool.list"), detail: path || input.cwd || item.summary };
    case "edit": {
      const stats = editDiff(item, input);
      const extra = html`<span class="stats"><span class="add">+${stats.added}</span> <span class="del">-${stats.removed}</span></span>`;
      /** @type {string} */
      let verb;
      if (isDeleteInput(item.name, input)) verb = running ? t("tool.deleting") : t("tool.deleted");
      else if (isWriteTool(item.name)) verb = running ? t("tool.writing") : t("tool.written");
      else verb = running ? t("tool.editing") : t("tool.edited");
      const shown = item.fileDiff.value || input.old_string || input.content;
      return { verb, detail: path ? baseName(path) : item.summary, extra: shown ? extra : null };
    }
    case "execute":
      return { verb: running ? t("tool.executing") : t("tool.executed"), detail: firstLine(input.command || item.summary) };
    case "web":
      return { verb: running ? t("tool.fetching") : t("tool.fetched"), detail: input.url || item.summary };
    case "browser": {
      const name = item.name;
      if (name === "BrowserNavigate") return { verb: t("tool.browser.navigate"), detail: input.url || item.summary };
      if (name === "BrowserClick") return { verb: t("tool.browser.click"), detail: input.ref != null ? `#${input.ref}` : "" };
      if (name === "BrowserType") {
        const text = typeof input.text === "string" ? (input.text.length > 60 ? input.text.slice(0, 60) + "…" : input.text) : "";
        return { verb: t("tool.browser.type"), detail: text || `#${input.ref ?? ""}` };
      }
      if (name === "BrowserScroll") return { verb: t("tool.browser.scroll"), detail: input.direction || "" };
      if (name === "BrowserScreenshot") return { verb: t("tool.browser.screenshot"), detail: "" };
      return { verb: t("tool.browser.snapshot"), detail: "" };
    }
    case "todo":
      return { verb: running ? t("tool.updatingTodo") : t("tool.updatedTodo"), detail: "" };
    case "skill":
      return {
        verb: running ? t("tool.runningSkill") : t("tool.ranSkill"),
        detail: input.skill || input.name || t("tool.unknownSkill"),
      };
    case "agent":
      return { verb: input.subagent_type || "Agent", detail: input.description || item.summary };
    case "plan":
      return { verb: t("tool.plan"), detail: "" };
    case "ask": {
      // 原版 ask-question 渲染器：问着时显示问题，答完显示题数，什么都没答显示「已自动继续」
      const questions = Array.isArray(input.questions) ? input.questions : [];
      if (running) return { verb: t("question.asking"), detail: questions[0]?.question || "" };
      if (item.status.value !== "ok") return { verb: t("tool.question"), detail: questions[0]?.question || "" };
      const unanswered = isUnanswered(item.output.value || "");
      return {
        verb: t("question.asked"),
        detail: unanswered ? t("question.autoContinued") : t("question.count", { count: questions.length }),
      };
    }
    case "mcp": {
      const [, server, ...rest] = item.name.split("__");
      return { verb: server || "MCP", detail: rest.join("__") };
    }
    default:
      return { verb: item.name, detail: item.summary };
  }
}

const DONE_VERB_KINDS = new Set(["read", "search", "edit", "execute", "web", "browser", "todo", "skill"]);

/** @param {{text:string,failed?:boolean}} props */
function Output({ text, failed }) {
  return html`<pre class=${failed ? "failed" : ""}>${text}</pre>`;
}

/** @param {any} input */
function editRows(input) {
  if (typeof input?.content === "string") return lineDiff("", input.content);
  const edits = Array.isArray(input?.edits) ? input.edits : [input];
  return edits.flatMap((/** @type {any} */ edit) => lineDiff(edit?.old_string ?? "", edit?.new_string ?? ""));
}

/**
 * 后端给了整个文件改动前后的 diff 就用它（计数与行号都准）；运行中或旧会话按入参算。
 * @param {ToolItem} item @param {any} input
 */
function editDiff(item, input) {
  const diff = item.fileDiff.value;
  if (diff) {
    const rows = parseUnified(diff.patch);
    if (diff.truncated) rows.push({ type: "hunk", text: t("git.truncated") });
    return { rows, added: diff.additions, removed: diff.deletions };
  }
  const rows = editRows(input);
  return { rows, ...diffStats(rows) };
}

/** @param {{todos:any[]}} props */
export function TodoList({ todos }) {
  return html`<ul class="todo-list">
    ${todos.map((todo) => {
      const status = todo.status || "pending";
      const icon = status === "completed" ? "check-square" : status === "in_progress" ? "circle-dot" : "square";
      return html`<li class=${"todo " + status}>
        <${Icon} name=${icon} />
        <span>${status === "in_progress" ? todo.activeForm || todo.content : todo.content}</span>
      </li>`;
    })}
  </ul>`;
}

/** @param {{plan:string}} props */
export function PlanBody({ plan }) {
  const [raw, setRaw] = useState(false);
  return html`<div class="plan-card">
    <div class="plan-head">
      <div class="seg small">
        <button class=${raw ? "" : "active"} onClick=${() => setRaw(false)}>${t("plan.tabPlan")}</button>
        <button class=${raw ? "active" : ""} onClick=${() => setRaw(true)}>${t("plan.tabRaw")}</button>
      </div>
      <button class="ghost-btn small" onClick=${() => copyText(plan)}>${t("md.copy")}</button>
    </div>
    ${raw ? html`<pre class="plan-raw">${plan}</pre>` : html`<${StaticMarkdown} source=${plan} class="msg-assistant" />`}
  </div>`;
}

/** 模型拿到的「没有回答」原文开头（`ask_user.rs` 的 `NO_ANSWER_MESSAGE`）。 */
const NO_ANSWER_PREFIX = "The user did not provide answers to these questions.";

/** 提问结束时一题都没答（忽略或自动继续）。 @param {string} output */
function isUnanswered(output) {
  return output.startsWith(NO_ANSWER_PREFIX);
}

/**
 * 从结果原文里取每道题的回答：`"问题"="回答"`，后面跟下一题、预览、备注或句号
 * （`ask_user.rs` 的 `format_model_content`）。
 * @param {any[]} questions @param {string} output @returns {Record<string,string>}
 */
function askAnswers(questions, output) {
  /** @type {Record<string,string>} */
  const answers = {};
  if (isUnanswered(output)) return answers;
  for (const question of questions) {
    const key = `"${question.question}"="`;
    const at = output.indexOf(key);
    if (at < 0) continue;
    const rest = output.slice(at + key.length);
    const end = rest.search(/"(?=, "| selected preview:| user notes:|\. )/);
    if (end >= 0) answers[question.question] = rest.slice(0, end);
  }
  return answers;
}

/** 提问卡片答完后的回顾（原版 `AskQuestionToolCallBlock`）。 @param {{questions:any[],output:string}} props */
function AskAnswers({ questions, output }) {
  const answers = askAnswers(questions, output);
  const none = t(Object.keys(answers).length ? "question.noAnswer" : "question.autoContinued");
  return html`<div class="tool-ask">
    ${questions.map(
      (question) => html`<div>
        <p class="q">${question.question}</p>
        <p class="a">${answers[question.question] ?? none}</p>
      </div>`,
    )}
    ${questions.length ? null : html`<p class="a">${none}</p>`}
  </div>`;
}

/** 读写文件卡片上的「在右侧打开」，右键是文件链接的菜单。 @param {{path:string,open:()=>void}} props */
function OpenRight({ path, open }) {
  return html`<button class="link-btn" onClick=${open} onContextMenu=${(/** @type {MouseEvent} */ e) => fileLinkMenu(e, path, open)}>
    ${t("tool.openRight")}
  </button>`;
}

/** @param {{item:ToolItem,kind:string}} props */
function ToolBody({ item, kind }) {
  const input = item.input.value || {};
  const output = item.output.value;
  const failed = item.status.value === "failed" || item.status.value === "denied";
  const path = inputPath(input);
  switch (kind) {
    case "read":
      return html`<div class="tool-file">
        ${path
          ? html`<${OpenRight} path=${path} open=${() => openFile(path, input.offset)} />`
          : null}
        ${failed
          ? html`<${Output} text=${output} failed=${true} />`
          : html`<${CodeLines} text=${output} lang=${langOf(path)} limit=${240} />`}
      </div>`;
    case "edit":
      return html`<div class="tool-file">
        ${path
          ? html`<${OpenRight} path=${path} open=${() => openFile(path)} />`
          : null}
        ${item.fileDiff.value || input.old_string !== undefined || input.content !== undefined || input.edits
          ? html`<${DiffView} rows=${editDiff(item, input).rows} path=${path} lang=${langOf(path)} />`
          : null}
        ${failed ? html`<${Output} text=${output} failed=${true} />` : null}
      </div>`;
    case "execute": {
      // 跑了两秒以上的命令每秒带来输出末尾，结束后换成完整结果
      const live = item.status.value === "running" ? item.progress.value?.output_tail : null;
      return html`<div class="tool-exec">
        <pre class="command">${input.command || item.summary}</pre>
        ${output
          ? html`<${Output} text=${output} failed=${failed} />`
          : live
            ? html`<${Output} text=${live} />`
            : item.status.value === "running"
              ? null
              : html`<div class="tool-empty">${t("tool.noOutput")}</div>`}
      </div>`;
    }
    case "todo":
      return html`<${TodoList} todos=${Array.isArray(input.todos) ? input.todos : []} />`;
    case "agent":
      return html`<div class="tool-agent">
        ${input.prompt ? html`<pre class="command">${input.prompt}</pre>` : null}
        ${output ? html`<${StaticMarkdown} source=${unframedHandback(output)} class="msg-assistant" />` : null}
        ${input.prompt
          ? html`<button class="link-btn" onClick=${() => openSubagent(item.callId, input.description || input.subagent_type || "Agent", input.prompt)}>
              ${t("subagent.viewTranscript")}
            </button>`
          : null}
      </div>`;
    case "plan": {
      const plan = input.plan || output;
      return plan ? html`<${PlanBody} plan=${plan} />` : null;
    }
    case "skill":
      return html`<div>
        ${input.args ? html`<div class="tool-kv"><span>${t("tool.args")}</span><code>${input.args}</code></div>` : null}
        ${output ? html`<${Output} text=${output} failed=${failed} />` : null}
      </div>`;
    case "ask":
      if (item.status.value === "running") return null;
      // 被拒、出错、停掉的看原文
      if (item.status.value !== "ok") return output ? html`<${Output} text=${output} failed=${failed} />` : null;
      return html`<${AskAnswers} questions=${Array.isArray(input.questions) ? input.questions : []} output=${output || ""} />`;
    case "mcp":
    case "other":
      return html`<div>
        <div class="tool-kv-title">${t("tool.args")}</div>
        <pre>${JSON.stringify(input, null, 2)}</pre>
        ${output
          ? html`<div class="tool-kv-title">${t("tool.result")}</div>
              <${Output} text=${output} failed=${failed} />`
          : null}
      </div>`;
    case "browser": {
      if (item.name === "BrowserScreenshot") {
        const image = item.images?.[0];
        return html`<div class="tool-shot">
          ${image ? html`<img src=${`data:${image.media_type};base64,${image.data}`} alt="screenshot" />` : null}
          ${output ? html`<div class="tool-empty">${output}</div>` : null}
        </div>`;
      }
      if (item.name === "BrowserSnapshot" && output) {
        return html`<${Output} text=${output} failed=${failed} />`;
      }
      return output ? html`<${Output} text=${output} failed=${failed} />` : null;
    }
    default:
      return output ? html`<${Output} text=${output} failed=${failed} />` : null;
  }
}

/**
 * 摘要行里的细进度条（原版 `ToolCallProgressIndicator`）：有总数时按比例，否则来回扫；说明跟在后面。
 * Bash 的进度只有输出尾窗，不画条。
 * @param {{progress:any}} props
 */
function ProgressIndicator({ progress }) {
  const { total, message } = progress;
  const known = typeof progress.progress === "number";
  if (!known && !message && total === undefined) return null;
  const fraction = known && total > 0 ? Math.min(1, Math.max(0, progress.progress / total)) : null;
  return html`<span class="tool-progress" role="progressbar" aria-valuemin="0" aria-valuemax="1" aria-valuenow=${fraction ?? undefined}>
    <span class="tool-progress-dot">·</span>
    <span class="tool-progress-track">
      ${fraction === null
        ? html`<span class="tool-progress-sweep"></span>`
        : html`<span class="tool-progress-fill" style=${`width:${Math.round(fraction * 100)}%`}></span>`}
    </span>
    ${message ? html`<span class="tool-progress-message">${message}</span>` : null}
  </span>`;
}

/** @param {{item:ToolItem,waiting?:boolean,reviewing?:boolean}} props */
export function ToolRow({ item, waiting, reviewing }) {
  const kind = toolKind(item.name);
  // 计划与待办默认展开；计划审阅卡开着时正文已在卡里，这一行先收起。用户点过就听用户的
  const [toggled, setOpen] = useState(/** @type {boolean|null} */ (null));
  const open = toggled ?? (kind === "todo" || (kind === "plan" && !reviewing));
  const status = item.status.value;
  const running = status === "running";
  const hasStatus = status === "failed" || status === "denied" || status === "stopped" || waiting;
  const head = headline(item, kind);
  const { detail, extra } = head;
  // 没做成的调用不能说「已编辑」：退回工具名，结果看后面的状态
  const verb = !running && hasStatus && DONE_VERB_KINDS.has(kind) ? item.name : head.verb;
  // 子代理卡片按设置里的颜色标出身份（原版 Agent 卡片）；名字还没流式出来时不上色
  const agentName = kind === "agent" ? item.input.value?.subagent_type : "";
  if (agentName) ensureAgentColors(activeWorkspace.value);
  return html`<div class=${"tool" + (open ? " open" : "")}>
    <button
      class=${"tool-summary" + (running ? " running" : "") + (open ? " open" : "") + (agentName ? " agent" : "")}
      style=${agentName ? `--agent-color:${agentColor(agentName)}` : undefined}
      aria-expanded=${open}
      aria-label=${open ? t("tool.collapse") : t("tool.expand")}
      onClick=${() => setOpen(!open)}
    >
      <${Icon} name=${KIND_ICONS[kind] || "wrench"} />
      <span class="kind">${verb}</span>
      ${detail ? html`<span class="detail" title=${detail}>${detail}</span>` : null}
      ${extra}
      ${running && item.progress.value && kind !== "execute" ? html`<${ProgressIndicator} progress=${item.progress.value} />` : null}
      ${hasStatus
        ? html`<span class=${"status" + (status === "failed" || status === "denied" ? " failed" : "")}>${statusLabel(status, waiting)}</span>`
        : null}
      <${Icon} name="chevron-right" class="chev" />
    </button>
    ${open
      ? html`<div class="tool-body" data-selectable="tool" data-agent=${agentName || undefined}><${ToolBody} item=${item} kind=${kind} /></div>`
      : null}
  </div>`;
}

/** @param {ToolItem[]} tools */
function exploreSummary(tools) {
  let files = 0;
  let searches = 0;
  let lists = 0;
  let fetches = 0;
  for (const tool of tools) {
    const kind = toolKind(tool.name);
    if (kind === "read") files++;
    else if (kind === "search") searches++;
    else if (kind === "list") lists++;
    else fetches++;
  }
  const parts = [];
  if (files) parts.push(t("group.files", { count: files }));
  if (searches) parts.push(t("group.searches", { count: searches }));
  if (lists) parts.push(t("group.lists", { count: lists }));
  if (fetches) parts.push(t("group.fetches", { count: fetches }));
  return parts.join(t("group.sep"));
}

/** @param {{group:string,tools:ToolItem[]}} props */
export function ToolGroup({ group, tools }) {
  const [open, setOpen] = useState(false);
  const running = tools.some((tool) => tool.status.value === "running");
  const failed = tools.filter((tool) => tool.status.value === "failed" || tool.status.value === "denied").length;
  const stopped = tools.filter((tool) => tool.status.value === "stopped").length;
  /** @type {string} */
  let title;
  /** @type {string} */
  let detail;
  if (group === "explore") {
    title = t("group.explore");
    detail = exploreSummary(tools);
  } else if (group === "execute") {
    title = t("group.terminal");
    detail = t("group.commands", { count: tools.length });
  } else {
    const files = new Set(tools.map((tool) => inputPath(tool.input.value)));
    title = t("group.changes");
    detail = t("group.files", { count: files.size });
  }
  const icon = group === "explore" ? "search" : group === "execute" ? "terminal" : "file-pen";
  return html`<div class=${"tool tool-group" + (open ? " open" : "")}>
    <button class=${"tool-summary" + (running ? " running" : "") + (open ? " open" : "")} aria-expanded=${open} onClick=${() => setOpen(!open)}>
      <${Icon} name=${icon} />
      <span class="kind">${title}</span>
      <span class="detail">${detail}</span>
      ${failed ? html`<span class="status failed">${t("group.failed", { count: failed })}</span>` : null}
      ${stopped ? html`<span class="status">${t("group.stopped", { count: stopped })}</span>` : null}
      <${Icon} name="chevron-right" class="chev" />
    </button>
    ${open
      ? html`<div class="tool-children">${tools.map((tool) => html`<${ToolRow} key=${tool.key} item=${tool} />`)}</div>`
      : null}
  </div>`;
}
