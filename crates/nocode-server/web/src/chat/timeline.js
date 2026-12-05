// @ts-check
// 对话时间线：已结束的轮按单元虚拟化（units.js），在跑的一轮照常流式渲染；贴底跟随只被用户自己的滚动打断。
import { computed } from "@preact/signals";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "preact/hooks";
import { html, memo } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { rpc } from "../core/rpc.js";
import { prefs, refreshSessions } from "../core/store.js";
import { Boundary, confirmDialog, copyText, isComposing, toast } from "../core/ui.js";
import { VirtualList } from "../core/virtual.js";
import { Markdown } from "./markdown.js";
import { GenUiReply, copyableText, useGenUiReply } from "./genui.js";
import { ToolGroup, ToolRow } from "./tools.js";
import { baseName } from "./toolkind.js";
import { buildUnits, estimateUnit } from "./units.js";
import { useTimelineFind } from "./find.js";
import { openFile, openFileChanges } from "../panes/links.js";
import { PromptInput } from "../composer/editor.js";
import { mentionIcon, parseMentions, skillTitle } from "../composer/mentions.js";
import { SelectionChip, splitSelections, withSelections } from "../composer/selections.js";
import { openSession } from "./model.js";
import { SelectionMenu } from "./selection.js";

/** 离底这么近算贴底：内容长了跟着往下滚。 */
const FOLLOW_SLACK = 48;
/** 滚轮、触摸、按键、拖滚动条之后这么久之内的滚动算用户滚的；跟随、测高补偿、跳转这些程序滚动不改变跟随。 */
const INTENT_MS = 300;
const SCROLL_KEYS = new Set(["ArrowUp", "ArrowDown", "PageUp", "PageDown", "Home", "End", " "]);

/** @typedef {import("./model.js").Item} Item */
/** @typedef {import("./model.js").SessionView} SessionView */
/** @typedef {import("./units.js").Unit} Unit */

/**
 * 用户消息里的提及按输入框的同一套写法渲染成 chip（原版 ConversationUserInputContent）：
 * 文件点了打开预览、对话点了打开对话；子代理、技能、命令只是标签，点了不跳。
 * @param {{text:string}} props
 */
function UserText({ text }) {
  return parseMentions(text, true).map((part) => {
    if (typeof part === "string") return part;
    const label = part.kind === "skill" ? skillTitle(part.label) : part.label;
    const className = `mention-chip mention-chip-${part.kind}`;
    const style = { "--mention-icon": mentionIcon(part.kind) };
    const target = part.target;
    if (part.kind === "file" && target) {
      return html`<button class=${className} style=${style} title=${target} onClick=${() => openFile(target)}>${label}</button>`;
    }
    if (part.kind === "session" && target) {
      return html`<button class=${className} style=${style} onClick=${() => openSession(target)}>${label}</button>`;
    }
    return html`<span class=${className} style=${style} title=${target}>${label}</span>`;
  });
}

/** 文件撤销的不安全原因 → 文案。 */
const UNSAFE_REASON_KEYS = /** @type {Record<string,string>} */ ({
  checkpoint_unreadable: "undo.reason.checkpointUnreadable",
  external_modified: "undo.reason.externalModified",
  file_read_failed: "undo.reason.fileReadFailed",
  unsupported_checkpoint: "undo.reason.unsupportedCheckpoint",
});

/** @param {{files:any[],title:string,unsafe?:boolean}} props */
function RewindFiles({ files, title, unsafe }) {
  return html`<div class="rewind-files">
    <div class="rewind-files-title">${title}</div>
    <ul>
      ${files.map(
        (file) => html`<li key=${file.path} title=${file.path}>
          <span class="cs-name">${baseName(file.path)}</span>
          <span class="rewind-file-note">
            ${unsafe
              ? UNSAFE_REASON_KEYS[file.reason]
                ? t(UNSAFE_REASON_KEYS[file.reason])
                : file.message || file.reason
              : t("undo.operationCount", { count: file.operation_count })}
          </span>
        </li>`,
      )}
    </ul>
  </div>`;
}

/** 文件撤销 / 对话 + 文件重置的预览：哪些能安全还原，哪些不能。 @param {{preview:any,description:string}} props */
function RewindPreview({ preview, description }) {
  const safe = preview.safe_files || [];
  const unsafe = preview.unsafe_files || [];
  return html`<div class="rewind-preview">
    <div>${description}</div>
    ${safe.length
      ? html`<${RewindFiles} files=${safe} title=${t("undo.safeTitle", { count: safe.length })} />`
      : html`<div>${t("undo.noSafeFiles")}</div>`}
    ${unsafe.length
      ? html`<${RewindFiles} files=${unsafe} unsafe title=${t("undo.unsafeTitle", { count: unsafe.length })} />`
      : null}
  </div>`;
}

/** 撤销一轮的文件改动。对话不动，模型下一轮读文件时才会看到。 @param {SessionView} view @param {string} messageId */
async function undoTurnFiles(view, messageId) {
  const target = { session_id: view.id, message_id: messageId };
  let preview;
  try {
    preview = await rpc("file_rewind.preview", target);
  } catch {
    toast(t("undo.error"), "error");
    return;
  }
  const body = html`<${RewindPreview} preview=${preview} description=${t("undo.description")} />`;
  if (!preview.can_apply) {
    await confirmDialog(t("undo.title"), body, { ok: t("common.close") });
    return;
  }
  if (!(await confirmDialog(t("undo.title"), body, { ok: t("undo.confirm"), danger: true }))) return;
  try {
    const result = await rpc("file_rewind.apply", target);
    if (result.applied) toast(result.response);
    else toast(t("undo.cannotApply"), "error");
  } catch (error) {
    toast(/** @type {Error} */ (error).message || t("undo.error"), "error");
  }
}

/** @param {SessionView} view @param {string} messageId */
async function forkAt(view, messageId) {
  try {
    const result = await rpc("session.fork", { session_id: view.id, target_message_id: messageId });
    refreshSessions();
    await openSession(result.session_id);
  } catch (error) {
    toast(t("fork.failed", { error: /** @type {Error} */ (error).message }), "error");
  }
}

/**
 * 编辑最后一条输入：截断这一轮，按新内容重跑。附件和划词注释保持原样。
 * 在跑的一轮会先被打断；重置文件要等它停下。编辑中的内容记在视图上，滚出视口再回来还在。
 * @param {{view:SessionView,item:import("./model.js").UserItem,hasFiles:boolean,onClose:()=>void}} props
 */
function EditBox({ view, item, hasFiles, onClose }) {
  const { visible, selections } = useMemo(() => splitSelections(item.text), [item.text]);
  const [initial] = useState(() => view.editing.peek()?.text ?? visible);
  const [text, setText] = useState(initial);
  const [sending, setSending] = useState(false);
  const prompt = useRef(/** @type {import("../composer/editor.js").PromptHandle|null} */ (null));
  const running = view.status.value !== "idle";
  const empty = !text.trim() && !item.images.length && !item.attachments.length && !selections.length;

  /** @param {string} value */
  const change = (value) => {
    setText(value);
    const editing = view.editing.peek();
    if (editing?.item === item) editing.text = value;
  };

  /** @param {"preserve"|"rewind"} workspaceMode */
  const send = async (workspaceMode) => {
    if (empty || sending) return;
    setSending(true);
    try {
      // 响应在新一轮结束时才到；截断成功后重新订阅换了条目，编辑框随之关上
      const result = await rpc("turn.edit", {
        session_id: view.id,
        target_message_id: item.messageId.peek(),
        text: withSelections(prompt.current?.getMarkdown() ?? text, selections),
        workspace_mode: workspaceMode,
      });
      if (result?.status !== "blocked") return;
      setSending(false);
      const body = html`<${RewindPreview} preview=${result.preview} description=${t("edit.conflictDescription")} />`;
      const ok = await confirmDialog(t("edit.conflictTitle"), body, { ok: t("edit.conversationOnly") });
      if (ok) await send("preserve");
    } catch (error) {
      setSending(false);
      toast(/** @type {Error} */ (error).message, "error");
    }
  };

  // 打开时内容还原成 chip，光标在末尾
  return html`<div class="edit-box">
    <${PromptInput}
      handle=${prompt}
      initial=${initial}
      label=${t("common.edit")}
      disabled=${sending}
      onChange=${change}
      onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
        if (isComposing(e)) return;
        if (e.key === "Escape") {
          // 这个 Esc 已经用掉了，不再关查找栏
          e.preventDefault();
          onClose();
        }
        if (e.key === "Enter" && !e.shiftKey) {
          e.preventDefault();
          e.stopPropagation();
          send("preserve");
        }
      }}
    />
    <div class="edit-actions">
      <${SelectionChip} selections=${selections} />
      <button class="ghost-btn small" onClick=${onClose}>${t("common.cancel")}</button>
      ${hasFiles
        ? html`<button
            class="ghost-btn small"
            disabled=${sending || running || empty}
            title=${running ? t("edit.resetFilesRunning") : t("edit.resetFilesTooltip")}
            onClick=${() => send("rewind")}
          >
            ${t("edit.resetFiles")}
          </button>`
        : null}
      <button class="confirm-btn small" disabled=${sending || empty} onClick=${() => send("preserve")}>
        ${t("edit.send")}
      </button>
    </div>
  </div>`;
}

/** @param {{item:import("./model.js").UserItem,view:SessionView,latest?:boolean,hasFiles?:boolean}} props */
function UserRow({ item, view, latest, hasFiles }) {
  const messageId = item.messageId.value;
  // 辅助对话照原版不能编辑（editUserQuery 被挡）
  const editable = !!latest && !!messageId && !view.readOnly && !view.sideChat;
  const { visible, selections } = useMemo(() => splitSelections(item.text), [item.text]);
  if (editable && view.editing.value?.item === item) {
    return html`<div class="msg-user editing">
      <${EditBox} view=${view} item=${item} hasFiles=${!!hasFiles} onClose=${() => (view.editing.value = null)} />
    </div>`;
  }
  return html`<div class=${"msg-user" + (item.guide ? " guide" : "")}>
    ${item.guide ? html`<div class="guide-label">${t("queue.guided")}</div>` : null}
    ${item.automationId
      ? html`<div class="msg-origin"><${Icon} name="clock" /><span>${t("chat.message.sentByScheduledTask")}</span></div>`
      : null}
    ${item.images.length
      ? html`<div class="msg-images">
          ${item.images.map(
            (image) => html`<img src=${`data:${image.media_type};base64,${image.data}`} alt="" />`,
          )}
        </div>`
      : null}
    ${visible ? html`<div class="bubble" data-find data-selectable="user"><${UserText} text=${visible} /></div>` : null}
    ${item.attachments.length || selections.length
      ? html`<div class="msg-attachments">
          <${SelectionChip} selections=${selections} align="end" />
          ${item.attachments.map(
            (/** @type {any} */ file) => html`<button class="mention-session" onClick=${() => openFile(file.path)}>
              @${file.name || baseName(file.path)}
            </button>`,
          )}
        </div>`
      : null}
    <div class="msg-actions">
      ${editable
        ? html`<button class="icon-btn" title=${t("common.edit")} aria-label=${t("common.edit")} onClick=${() => (view.editing.value = { item, text: visible })}>
            <${Icon} name="pencil" />
          </button>`
        : null}
      <button class="icon-btn" title=${t("md.copy")} aria-label=${t("md.copy")} onClick=${() => copyText(visible)}>
        <${Icon} name="copy" />
      </button>
    </div>
  </div>`;
}

/** @param {{item:import("./model.js").TextItem,view:SessionView,turnEnd?:boolean,cut?:boolean}} props */
function TextRow({ item, view, turnEnd, cut }) {
  const streaming = item.streaming.value;
  const messageId = item.messageId.value;
  const running = view.status.value !== "idle";
  // 带交互视图引用的回复拆成正文 + 内联视图；其余回复照旧整段流式渲染。
  // 只读的子代理转录不挂交互视图：页面的状态和回传都按会话 id 走，子代理没有能接的会话
  const genUi = useGenUiReply(item) && !view.readOnly;
  return html`<div class="msg-reply">
    <div class=${"msg-assistant" + (streaming ? " streaming" : "")} data-find data-selectable="assistant">
      ${genUi ? html`<${GenUiReply} item=${item} view=${view} cut=${cut} />` : html`<${Markdown} text=${item.text} />`}
    </div>
    ${turnEnd && !streaming
      ? html`<div class="msg-actions">
          <button class="icon-btn" title=${t("md.copy")} aria-label=${t("md.copy")} onClick=${() => copyText(copyableText(item.text.peek()))}>
            <${Icon} name="copy" />
          </button>
          ${messageId && !view.readOnly && !view.sideChat
            ? html`<button
                class="icon-btn"
                title=${running ? t("fork.unavailable") : t("fork.action")}
                aria-label=${t("fork.action")}
                disabled=${running}
                onClick=${() => forkAt(view, messageId)}
              >
                <${Icon} name="git-branch" />
              </button>`
            : null}
        </div>`
      : null}
  </div>`;
}

/** @param {{item:import("./model.js").ReasoningItem,view:SessionView,stateKey:string}} props */
function ReasoningRow({ item, view, stateKey }) {
  const state = view.uiState(stateKey);
  const open = state.value ?? false;
  const streaming = item.streaming.value;
  const seconds = item.seconds.value;
  const label = streaming
    ? t("reasoning.active")
    : seconds === null
      ? t("reasoning.done")
      : seconds < 2
        ? t("reasoning.brief")
        : t("reasoning.lasted", { seconds });
  return html`<div class=${"tool reasoning" + (open ? " open" : "")}>
    <button class=${"tool-summary" + (streaming ? " running" : "") + (open ? " open" : "")} aria-expanded=${open} onClick=${() => (state.value = !open)}>
      <${Icon} name="brain" />
      <span class="kind">${label}</span>
      <${Icon} name="chevron-right" class="chev" />
    </button>
    ${open ? html`<div class="tool-body reasoning-body" data-selectable="reasoning">${item.text.value}</div>` : null}
  </div>`;
}

/** @param {{item:import("./model.js").MarkerItem,view:SessionView}} props */
function MarkerRow({ item, view }) {
  const info = item.info.value;
  if (item.tone === "fork") {
    // 原版 forkNotice：复制来的历史到此为止，点了回到父会话
    const parent = view.parentId.value;
    return html`<div class="turn-divider fork">
      <button class="label" disabled=${!parent} onClick=${() => parent && openSession(parent)}>
        <${Icon} name="git-branch" />${t("chat.message.fork.derivedFrom")}
      </button>
    </div>`;
  }
  /** @type {string} */
  let label;
  /** @type {string|undefined} */
  let title;
  if (item.tone === "compact") {
    const attempts = { attempt: info.attempt, max: info.max_attempts };
    if (info.status === "running") label = t("marker.compacting");
    else if (info.status === "retrying") {
      label = t("marker.compactRetrying", attempts);
      title = info.reason;
    } else if (info.status === "failed") {
      label = info.max_attempts > 1
        ? t("marker.compactFailedAttempts", { ...attempts, error: info.error || "" })
        : t("marker.compactFailed", { error: info.error || "" });
    } else if (info.status === "completed") {
      label = info.tokens_after
        ? t("marker.compactedTokens", { before: info.tokens_before, after: info.tokens_after })
        : t("marker.compacted");
    } else label = t("marker.compactSkipped");
  } else if (item.tone === "interrupted") label = t("marker.interrupted");
  else if (item.tone === "model") label = t("chat.modelChange.switched", { from: info.from, to: info.to });
  else label = info.message || "";
  if (item.tone === "warning") return html`<div class="notice warning"><${Icon} name="alert-triangle" />${label}</div>`;
  if (item.tone === "notice") return html`<div class="notice">${label}</div>`;
  return html`<div class="turn-divider"><span class="label" title=${title}>${label}</span></div>`;
}

/** 稳定错误码或失败原因 → 本地化文案（`ProviderError::details`）。先看错误码，没有再看原因。 */
const ERROR_KEYS = /** @type {Record<string,string>} */ ({
  rate_limited: "error.rateLimited",
  context_exceeded: "error.contextExceeded",
  auth_error: "error.authFailed",
  auth_failed: "error.authFailed",
  missing_api_key: "error.missingKey",
  unknown_provider: "error.unknownProvider",
  server_error: "error.server",
  provider_overloaded: "error.overloaded",
  network_error: "error.network",
  proxy_error: "error.proxy",
  tls_error: "error.tls",
  model_request_timeout: "error.timeout",
  timeout: "error.timeout",
  stream_stalled: "error.timeout",
  stream_idle_timeout: "error.timeout",
});

/** 状态码和建议的等待，如「HTTP 529 · 建议 41 秒后再试」。 @param {import("./model.js").ErrorItem} item */
function errorMeta(item) {
  const parts = [];
  if (item.statusCode) parts.push(`HTTP ${item.statusCode}`);
  if (item.retryAfterMs) parts.push(t("error.retryAfter", { seconds: Math.ceil(item.retryAfterMs / 1000) }));
  return parts.join(" · ");
}

/**
 * 失败的这一轮还能重试时给出它的输入：失败可重试、输入仍是最后一条、当前空闲。辅助对话照原版不能重试。
 * @param {SessionView} view
 * @param {import("./model.js").ErrorItem} item
 */
function retryInput(view, item) {
  if (view.readOnly || view.sideChat || !item.retryable || !item.userMessageId || view.status.value !== "idle") return null;
  const user = /** @type {import("./model.js").UserItem|undefined} */ (
    view.items.value.findLast((entry) => entry.kind === "user")
  );
  return user && user.messageId.value === item.userMessageId ? user : null;
}

/** @param {{item:import("./model.js").ErrorItem,view:SessionView}} props */
function ErrorRow({ item, view }) {
  const [retrying, setRetrying] = useState(false);
  const key = (item.code && ERROR_KEYS[item.code]) || (item.reason && ERROR_KEYS[item.reason]);
  const meta = errorMeta(item);
  const input = retryInput(view, item);
  // 照原版：用编辑把原文重发一遍，附件保留、文件不动；截断后这一行随重新订阅消失
  const retry = async () => {
    if (!input || retrying) return;
    setRetrying(true);
    try {
      await rpc("turn.edit", {
        session_id: view.id,
        target_message_id: input.messageId.peek(),
        text: input.text,
        workspace_mode: "preserve",
      });
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    } finally {
      setRetrying(false);
    }
  };
  return html`<div class="error-banner" role="alert">
    <${Icon} name="alert-triangle" />
    <div class="error-text">
      <div>${key ? t(key) : item.message}</div>
      ${key ? html`<div class="error-raw">${item.message}</div>` : null}
      ${meta ? html`<div class="error-raw">${meta}</div>` : null}
    </div>
    ${input
      ? html`<button class="ghost-btn small error-retry" disabled=${retrying} onClick=${retry}>${t("chat.error.retry")}</button>`
      : null}
    <button class="icon-btn" title=${t("md.copy")} aria-label=${t("md.copy")} onClick=${() => copyText(item.message)}>
      <${Icon} name="copy" />
    </button>
  </div>`;
}

/** @param {{files:{path:string,added:number,removed:number}[],anchor?:import("./model.js").UserItem,view:SessionView,stateKey:string}} props */
function ChangesRow({ files, anchor, view, stateKey }) {
  const state = view.uiState(stateKey);
  const open = state.value ?? files.length <= 5;
  const added = files.reduce((sum, file) => sum + file.added, 0);
  const removed = files.reduce((sum, file) => sum + file.removed, 0);
  const messageId = view.readOnly ? null : anchor?.messageId.value;
  const running = view.status.value !== "idle";
  return html`<div class="change-summary">
    <div class="cs-head">
      <button class="cs-toggle" aria-expanded=${open} onClick=${() => (state.value = !open)}>
        <${Icon} name=${open ? "chevron-down" : "chevron-right"} />
        <span>${t("changes.summary", { count: files.length })}</span>
        <span class="stats"><span class="add">+${added}</span> <span class="del">-${removed}</span></span>
      </button>
      <span class="cs-actions">
        ${messageId
          ? html`<button class="link-btn" disabled=${running} title=${running ? t("edit.resetFilesRunning") : ""} onClick=${() => undoTurnFiles(view, messageId)}>
              ${t("undo.action")}
            </button>`
          : null}
        <button class="link-btn" onClick=${() => openFileChanges()}>${t("changes.review")}</button>
      </span>
    </div>
    ${open
      ? html`<ul class="cs-list">
          ${files.map(
            (file) => html`<li key=${file.path}>
              <button onClick=${() => openFile(file.path)} title=${file.path}>
                <span class="cs-name">${baseName(file.path)}</span>
                <span class="stats"><span class="add">+${file.added}</span> <span class="del">-${file.removed}</span></span>
              </button>
            </li>`,
          )}
        </ul>`
      : null}
  </div>`;
}

/** @type {any} */
const Row = memo(function Row(/** @type {{row:any,asks:any[],view:SessionView}} */ { row, asks, view }) {
  switch (row.type) {
    case "user":
      return html`<${UserRow} item=${row.item} view=${view} latest=${row.latest} hasFiles=${row.hasFiles} />`;
    case "text":
      return html`<${TextRow} item=${row.item} view=${view} turnEnd=${row.turnEnd} cut=${row.cut} />`;
    case "reasoning":
      return html`<${ReasoningRow} item=${row.item} view=${view} stateKey=${row.key} />`;
    case "tool": {
      const running = row.item.status.value === "running";
      const waiting = asks.some((ask) => ask.kind === "permission" && ask.tool === row.item.name);
      const reviewing = running && asks.some((ask) => ask.kind === "plan");
      return html`<${ToolRow} item=${row.item} waiting=${waiting && running} reviewing=${reviewing} />`;
    }
    case "group":
      return html`<${ToolGroup} group=${row.group} tools=${row.tools} />`;
    case "marker":
      return html`<${MarkerRow} item=${row.item} view=${view} />`;
    case "error":
      return html`<${ErrorRow} item=${row.item} view=${view} />`;
    case "changes":
      return html`<${ChangesRow} files=${row.files} anchor=${row.anchor} view=${view} stateKey=${row.key} />`;
    case "work":
      return html`<${WorkRow} row=${row} asks=${asks} view=${view} />`;
    default:
      return null;
  }
});

/** @param {{rows:any[],asks:any[],view:SessionView}} props */
function Rows({ rows, asks, view }) {
  return rows.map(
    (row) => html`<div class="row" key=${row.key} data-row=${row.type} data-key=${row.key}><${Boundary}><${Row} row=${row} asks=${asks} view=${view} /><//></div>`,
  );
}

/** 「已工作」的时长：到秒，最多两段（「1 分 5 秒」）。 @param {number} ms */
function workDuration(ms) {
  let rest = Math.max(1, Math.round(ms / 1000));
  const parts = [];
  for (const [unit, size] of /** @type {[string,number][]} */ ([["day", 86400], ["hour", 3600], ["minute", 60], ["second", 1]])) {
    const count = Math.floor(rest / size);
    rest %= size;
    if (count) parts.push(t(`duration.${unit}`, { count }));
  }
  return parts.slice(0, 2).join(" ");
}

/** 「工作中」的计时：秒留一位小数（「1 分 5.3 秒」）。 @param {number} ms */
function elapsed(ms) {
  const tenths = Math.max(0, Math.round(ms / 100));
  const hours = Math.floor(tenths / 36000);
  const minutes = Math.floor((tenths % 36000) / 600);
  const parts = [];
  if (hours) parts.push(t("duration.hour", { count: hours }));
  if (hours || minutes) parts.push(t("duration.minute", { count: minutes }));
  parts.push(t("duration.second", { count: ((tenths % 600) / 10).toFixed(1) }));
  return parts.join(" ");
}

/**
 * 一段结束后收起来的过程：标题是用时，点开看思考、工具调用和中途的话。展开状态记在视图上（查找也会把它展开）。
 * @param {{row:any,asks:any[],view:SessionView}} props
 */
function WorkRow({ row, asks, view }) {
  const state = view.uiState(row.key);
  const open = state.value ?? row.open;
  /** @type {import("./model.js").UserItem|import("./model.js").TurnItem|null} */
  const head = row.head;
  const endedAt = head?.endedAt.value ?? 0;
  const ms = head?.startedAt && endedAt > head.startedAt ? endedAt - head.startedAt : 0;
  const label = row.stopped
    ? t("work.stopped")
    : ms
      ? t("work.workedFor", { duration: workDuration(ms) })
      : t("work.worked");
  return html`<div class=${"work" + (open ? " open" : "")}>
    <button class="work-summary" aria-expanded=${open} onClick=${() => (state.value = !open)}>
      <span>${label}</span>
      <${Icon} name="chevron-right" class="chev" />
    </button>
    ${open ? html`<div class="work-body"><${Rows} rows=${row.rows} asks=${asks} view=${view} /></div>` : null}
  </div>`;
}

/** @param {Unit} unit */
const unitKey = (unit) => unit.key;

/**
 * `surface`：main 是当前会话（任务内查找和划词浮层只接它），side 是侧栏里的辅助对话，subagent 是侧栏里子代理的只读转录。
 * @param {{view:SessionView,surface?:"main"|"side"|"subagent"}} props
 */
export function Timeline({ view, surface = "main" }) {
  const scroller = useRef(/** @type {HTMLDivElement|null} */ (null));
  const content = useRef(/** @type {HTMLDivElement|null} */ (null));
  const list = useRef(/** @type {import("../core/virtual.js").VirtualHandle|null} */ (null));
  const following = useRef(true);
  const intent = useRef(0);
  const dragging = useRef(false);
  const data = useMemo(
    () => computed(() => buildUnits(view.items.value, prefs.value, view.turnRunning.value)),
    [view],
  );
  const { units, tail } = data.value;
  const [showJump, setShowJump] = useState(false);

  // 「回到底部」看的是位置：查找跳到最后一条时不跟随，但已经在底部，不用显示
  const syncJump = () => {
    const box = scroller.current;
    setShowJump(!following.current && !!box && box.scrollHeight - box.scrollTop - box.clientHeight > FOLLOW_SLACK);
  };

  /** @param {boolean} on */
  const follow = (on) => {
    following.current = on;
    const box = scroller.current;
    if (on && box) box.scrollTop = box.scrollHeight;
    syncJump();
  };

  // 在画第一帧之前贴底：虚拟列表先按估算排好，滚到底再量真实高度，跟着补到底
  useLayoutEffect(() => {
    const box = scroller.current;
    const inner = content.current;
    if (!box || !inner) return;
    following.current = true;
    setShowJump(false);
    const stick = () => {
      if (following.current) box.scrollTop = box.scrollHeight;
      else syncJump();
    };
    const observer = new ResizeObserver(stick);
    observer.observe(inner);
    // 队列面板、权限卡出现时滚动区变矮
    observer.observe(box);
    stick();
    const mark = () => {
      intent.current = performance.now();
    };
    /** @param {KeyboardEvent} e */
    const onKey = (e) => {
      const target = /** @type {HTMLElement|null} */ (e.target instanceof HTMLElement ? e.target : null);
      // 输入框里的方向键、空格不是滚动
      if (!SCROLL_KEYS.has(e.key) || target?.isContentEditable || target?.closest("input,textarea,select")) return;
      mark();
    };
    /** @param {PointerEvent} e 点在滚动容器自己身上（而不是内容上）就是在拖滚动条 */
    const onDown = (e) => {
      if (e.target === box) dragging.current = true;
    };
    const onUp = () => {
      dragging.current = false;
    };
    box.addEventListener("wheel", mark, { passive: true });
    box.addEventListener("touchmove", mark, { passive: true });
    box.addEventListener("pointerdown", onDown);
    addEventListener("keydown", onKey, true);
    addEventListener("pointerup", onUp);
    return () => {
      observer.disconnect();
      box.removeEventListener("wheel", mark);
      box.removeEventListener("touchmove", mark);
      box.removeEventListener("pointerdown", onDown);
      removeEventListener("keydown", onKey, true);
      removeEventListener("pointerup", onUp);
    };
  }, [view]);

  // 用户发出新消息时回到底部
  const items = view.items.value;
  useEffect(() => {
    if (items[items.length - 1]?.kind === "user") follow(true);
  }, [items.length]);

  // 只有用户自己的滚动改变跟随：滚到离底 48px 以内重新跟随，往上滚开就停
  const onScroll = () => {
    const box = scroller.current;
    if (!box) return;
    if (dragging.current || performance.now() - intent.current <= INTENT_MS) {
      following.current = box.scrollHeight - box.scrollTop - box.clientHeight <= FOLLOW_SLACK;
    }
    syncJump();
  };

  useTimelineFind({ enabled: surface === "main", view, units, tail, scroller, list, unfollow: () => follow(false) });

  const asks = view.asks.value;
  // 划词浮层挂在滚动区外面：点它不会触发滚动区的 mouseup 重新检查选区
  return html`${surface === "main" ? html`<${SelectionMenu} root=${scroller} view=${view} />` : null}
    <div class="transcript-scroll" ref=${scroller} onScroll=${onScroll}>
    <div class="transcript" ref=${content}>
      ${view.loadError.value ? html`<div class="error-banner" role="alert">${view.loadError.value}</div>` : null}
      ${units.length
        ? html`<${VirtualList}
            class="timeline-units"
            scroller=${scroller}
            items=${units}
            keyOf=${unitKey}
            estimate=${estimateUnit}
            overscan=${4}
            anchored=${() => following.current}
            handle=${list}
            render=${(/** @type {Unit} */ unit) => html`<div class="unit"><${Rows} rows=${unit.rows} asks=${asks} view=${view} /></div>`}
          />`
        : null}
      <${Rows} rows=${tail} asks=${asks} view=${view} />
      ${view.queue.value.items.filter((/** @type {any} */ item) => item.delivery === "guide").map((/** @type {any} */ guide) => {
        const { visible, selections } = splitSelections(guide.text);
        return html`<div class="row" key=${guide.queue_item_id} data-row="guide">
          <div class="msg-user guide">
            <div class="guide-label">${t("queue.guidePending")}</div>
            ${visible ? html`<div class="bubble"><${UserText} text=${visible} /></div>` : null}
            ${selections.length
              ? html`<div class="msg-attachments"><${SelectionChip} selections=${selections} align="end" /></div>`
              : null}
          </div>
        </div>`;
      })}
      <${RunningHint} view=${view} />
    </div>
    ${showJump
      ? html`<button class="jump-bottom" aria-label=${t("timeline.jumpBottom")} onClick=${() => follow(true)}>
          <${Icon} name="chevron-down" />
        </button>`
      : null}
  </div>`;
}

/**
 * 在跑的时候底部常驻「工作中」和计时；等用户确认、压缩上下文时不显示。
 * 重试 / 恢复时换成提示，只显示第几次重试：等待时长是事件发出那一刻的快照，不会倒数，显示出来像卡住了。
 * @param {{view:SessionView}} props
 */
function RunningHint({ view }) {
  const retry = view.retry.value;
  if (retry) {
    const text = t("retry.reconnecting", { attempt: retry.attempt, max: Math.max(retry.max_retries, retry.attempt) });
    return html`<div class="notice" title=${retry.reason || retry.error || ""}>${text}</div>`;
  }
  const compacting = [...view.compactions.values()].some((marker) => marker.info.value.status === "running");
  if (view.status.value !== "running" || view.asks.value.length || compacting) return null;
  // 每一轮重新计时
  const startedAt = view.turnStartedAt.value;
  return html`<${Working} key=${startedAt} startedAt=${startedAt} />`;
}

/** 不知道开始时间（旧服务端回放出来的一轮）就从出现时算。 @param {{startedAt:number}} props */
function Working({ startedAt }) {
  const [since] = useState(() => startedAt || Date.now());
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), 100);
    return () => clearInterval(timer);
  }, []);
  return html`<div class="working" role="status">
    <span class="working-pixels" aria-hidden="true">
      <span></span><span></span><span></span><span></span><span></span><span></span><span></span><span></span><span></span>
    </span>
    <span class="working-label">${t("work.working")}</span>
    <span class="working-time">${elapsed(now - since)}</span>
  </div>`;
}
