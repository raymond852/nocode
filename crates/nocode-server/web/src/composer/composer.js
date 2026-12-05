// @ts-check
// 输入框：草稿优先发送（首条消息才建会话）、IME 安全回车、斜杠与提及面板、附件、运行中投递。
import { useEffect, useMemo, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon, iconSvg } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { getJson, query } from "../core/api.js";
import { rpc } from "../core/rpc.js";
import { activeWorkspace, prefs, serverInfo, sessionTitle, sessions, unconfigured } from "../core/store.js";
import { Boundary, confirmDialog, isComposing, openMenu, toast } from "../core/ui.js";
import { activeView, createSession } from "../chat/model.js";
import { AskDock } from "../chat/asks.js";
import { openSettings } from "../settings/bridge.js";
import { MAX_CHAT_ATTACHMENTS, addFiles, fromWire, toWire } from "./attachments.js";
import { ContextMeter } from "./contextUsage.js";
import { getDraft, setDraft } from "./drafts.js";
import { PromptInput } from "./editor.js";
import { agentMention, commandMention, fileMention, parseMentions, sessionMention, skillMention } from "./mentions.js";
import { ModePicker, currentMode, currentModel, effectiveEffort, registerSlotView } from "./pickers.js";
import { ModelPicker } from "./modelMenu.js";
import { QueuePanel } from "./queue.js";
import {
  SelectionChip,
  removeSelection,
  restoreSelections,
  selectionLimit,
  selectionsOf,
  setSelections,
  splitSelections,
  withSelections,
} from "./selections.js";
import { dispatchSlash, loadCommands } from "./slash.js";

const SEARCH_DELAY_MS = 120;
const IS_APPLE = /Mac|iPhone|iPad/.test(navigator.platform);

/** 跨模块写输入框：文件树、预览、空状态、技能页。 */
export const composerApi = {
  /** @type {(mention:import("./mentions.js").Mention)=>void} */
  insertMention: () => {},
  /** @type {(text:string)=>void} */
  setText: () => {},
  focus: () => {},
};

/** 运行中 Enter 的投递方式：修饰键反转默认值（guide → queue，queue → start_now）。
 * @param {string} followup @param {boolean} reversed */
export function deliveryFor(followup, reversed) {
  if (!reversed) return followup === "queue" ? "queue" : "guide";
  return followup === "queue" ? "startNow" : "queue";
}

/** 暂停队列确认框被取消：内容放回输入框，不算出错。 */
export const HELD_CANCELLED = new Error("cancelled");

/**
 * 队列暂停时新消息不能悄悄越过排队项，先问用户怎么处理它们。交互视图发消息也走这里。
 * @param {import("../chat/model.js").SessionView} session
 */
export async function heldQueueChoice(session) {
  const { items, auto_drain: autoDrain } = session.queue.peek();
  if (autoDrain || !items.length || session.status.peek() !== "idle") return {};
  const answer = await confirmDialog(
    t("queue.sendConfirm.title"),
    t("queue.sendConfirm.description", { count: items.length }),
    { ok: t("queue.sendConfirm.keep"), alt: t("queue.sendConfirm.clear") },
  );
  if (!answer) throw HELD_CANCELLED;
  return {
    held_queue_disposition: answer === "alt" ? "clearQueueAndSend" : "keepQueueAndSend",
    expected_held_queue_item_ids: items.map((/** @type {any} */ item) => item.queue_item_id),
  };
}

/**
 * 各触发符的候选，和原版一致：`@` 文件和对话，`#` 对话，`$` 技能，`/` 命令、技能、子代理。
 * 命令只有写在开头才会执行，所以 `/` 不在开头时只给技能和子代理。`view` 是输入框的会话（草稿为 null）。
 * @param {string} trigger @param {string} q @param {string} workspace @param {boolean} [atStart]
 * @param {import("../chat/model.js").SessionView|null} [view]
 */
async function searchMentions(trigger, q, workspace, atStart = false, view = null) {
  const needle = q.toLowerCase();
  const hit = (/** @type {string|undefined} */ name) => !needle || !!name?.toLowerCase().includes(needle);
  const sessionItems = () =>
    sessions.peek()
      .filter((row) => !row.archived && hit(sessionTitle(row)))
      .slice(0, 8)
      .map((row) => ({ kind: "session", icon: "messages-square", title: sessionTitle(row), sub: row.id, mention: sessionMention(row.id, sessionTitle(row)) }));
  if (trigger === "#") return sessionItems();
  if (trigger === "@") {
    /** @type {any[]} */
    const files = [];
    try {
      const data = await getJson(`/api/workspace/files?${query({ workspace, q, limit: 20 })}`);
      for (const entry of data.entries || []) {
        files.push({ kind: "file", icon: entry.is_dir ? "folder" : "file-text", title: entry.path, mention: fileMention(entry.path, entry.is_dir) });
      }
    } catch {
      // 搜索失败时仍展示对话
    }
    return [...files, ...sessionItems()];
  }
  /** @type {any[]} */
  const skills = [];
  try {
    const data = await getJson(`/api/capabilities/skills?${query({ workspace })}`);
    for (const skill of data.skills || []) {
      // 原版的技能引用：链接指向 SKILL.md，模型看到后用 Skill 工具加载；停用的不列
      if (skill.enabled !== false && hit(skill.name)) skills.push({ kind: "skill", icon: "sparkles", title: `$${skill.name}`, sub: skill.description, mention: skillMention(skill.name, skill.path) });
    }
  } catch {
    // 拿不到技能时仍展示其它分类
  }
  if (trigger === "$") return skills;
  /** @type {any[]} */
  const commands = [];
  if (atStart) {
    for (const command of await loadCommands(workspace, view?.id ?? null, !!view?.sideChat)) {
      if (hit(command.name)) commands.push({ kind: "command", icon: "terminal", title: `/${command.name}`, sub: command.description, mention: commandMention(command.name) });
    }
  }
  /** @type {any[]} */
  const agents = [];
  try {
    const data = await getJson(`/api/settings/subagents?${query({ workspace })}`);
    for (const agent of data.subagents || []) {
      if (hit(agent.name)) agents.push({ kind: "agent", icon: "bot", title: `@${agent.name}`, sub: agent.description, mention: agentMention(agent.name) });
    }
  } catch {
    // 同上
  }
  return [...commands, ...skills, ...agents];
}

const GROUP_LABEL = /** @type {Record<string,string>} */ ({
  file: "mention.files",
  skill: "mention.skills",
  command: "mention.commands",
  agent: "mention.subagents",
  session: "mention.sessions",
});

/**
 * 主输入框上的元素带 id，辅助对话的输入框里同一个元素只用 class（样式两边一样）。
 * @param {boolean} main @param {string} id
 */
const mainId = (main, id) => (main ? id : undefined);

/** @param {{items:any[],selected:number,onPick:(item:any)=>void,onHover:(index:number)=>void,empty:string,grouped?:boolean,main:boolean}} props */
function PickerPanel({ items, selected, onPick, onHover, empty, grouped, main }) {
  const list = useRef(/** @type {HTMLDivElement|null} */ (null));
  useEffect(() => {
    list.current?.querySelector(".selected")?.scrollIntoView({ block: "nearest" });
  }, [selected]);
  /** @type {string|null} */
  let lastKind = null;
  return html`<div id=${mainId(main, "mention-panel")} class="mention-panel" ref=${list} role="listbox">
    ${items.length
      ? items.map((item, index) => {
          const header = grouped && item.kind !== lastKind ? t(GROUP_LABEL[item.kind] || item.kind) : null;
          lastKind = item.kind;
          return html`${header ? html`<div class="cm-group-title">${header}</div>` : null}
            <button
              class=${"mention-item" + (index === selected ? " selected" : "")}
              role="option"
              aria-selected=${index === selected}
              onMouseDown=${(/** @type {MouseEvent} */ e) => e.preventDefault()}
              onClick=${() => onPick(item)}
              onMouseMove=${() => index !== selected && onHover(index)}
            >
              <${Icon} name=${item.icon} />
              <span class="mention-path">${item.title}</span>
              ${item.sub ? html`<span class="mention-sub">${item.sub}</span>` : null}
            </button>`;
        })
      : html`<div class="mention-empty">${empty}</div>`}
  </div>`;
}

/** 「添加上下文」弹层。 @param {{workspace:string,main:boolean,onInsert:(mention:import("./mentions.js").Mention)=>void,onFiles:(files:File[])=>void,onClose:()=>void}} props */
function ContextMenu({ workspace, main, onInsert, onFiles, onClose }) {
  const [q, setQ] = useState("");
  const [items, setItems] = useState(/** @type {any[]|null} */ (null));
  const [selected, setSelected] = useState(0);
  const input = useRef(/** @type {HTMLInputElement|null} */ (null));
  const file = useRef(/** @type {HTMLInputElement|null} */ (null));
  useEffect(() => {
    input.current?.focus();
  }, []);
  useEffect(() => {
    let live = true;
    const timer = setTimeout(async () => {
      const found = await searchMentions("@", q, workspace);
      if (live) {
        setItems(found.filter((item) => item.kind === "file" || item.kind === "session").slice(0, 20));
        setSelected(0);
      }
    }, SEARCH_DELAY_MS);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [q, workspace]);
  const all = [{ kind: "attach", icon: "paperclip", title: t("context.attach"), sub: t("context.attachHint") }, ...(items || [])];
  const pick = (/** @type {any} */ item) => {
    if (item.kind === "attach") file.current?.click();
    else {
      onInsert(item.mention);
      onClose();
    }
  };
  return html`<div id=${mainId(main, "context-menu")} class="context-menu">
    <div class="cm-head">${t("context.title")}</div>
    <input
      id=${mainId(main, "context-search")}
      class="context-search"
      ref=${input}
      type="text"
      autocomplete="off"
      placeholder=${t("context.search")}
      value=${q}
      onInput=${(/** @type {any} */ e) => setQ(e.currentTarget.value)}
      onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
        if (isComposing(e)) return;
        if (e.key === "ArrowDown") {
          e.preventDefault();
          setSelected(Math.min(selected + 1, all.length - 1));
        } else if (e.key === "ArrowUp") {
          e.preventDefault();
          setSelected(Math.max(selected - 1, 0));
        } else if (e.key === "Enter") {
          e.preventDefault();
          if (all[selected]) pick(all[selected]);
        } else if (e.key === "Escape") onClose();
      }}
    />
    <div id=${mainId(main, "context-list")} class="cm-list">
      ${all.map(
        (item, index) => html`<button class=${"cm-item" + (index === selected ? " selected" : "")} onClick=${() => pick(item)} onMouseMove=${() => setSelected(index)}>
          <${Icon} name=${item.icon} />
          ${item.kind === "file"
            ? html`<span class="cm-path">${item.title}</span>`
            : html`<span class="cm-text"><span class="cm-title">${item.title}</span>${item.sub ? html`<span class="cm-sub">${item.sub}</span>` : null}</span>`}
        </button>`,
      )}
      ${items === null ? html`<div class="cm-empty">${t("context.searching")}</div>` : null}
    </div>
    <div class="cm-foot"><code>@</code><span>${t("context.footFiles")}</span><code>#</code><span>${t("context.footSessions")}</span></div>
    <input
      ref=${file}
      type="file"
      multiple
      class="hidden"
      onChange=${(/** @type {any} */ e) => {
        onFiles([...e.currentTarget.files]);
        e.currentTarget.value = "";
        onClose();
      }}
    />
  </div>`;
}

/** @param {{attachments:any[],onRemove:(id:string)=>void}} props */
function AttachmentChips({ attachments, onRemove }) {
  if (!attachments.length) return null;
  return html`<div class="attach-chips">
    ${attachments.map(
      (a) => html`<span key=${a.id} class=${"attach-chip" + (a.status === "uploading" ? " uploading" : "")}>
        ${a.kind === "image" && a.data
          ? html`<img src=${`data:${a.media_type};base64,${a.data}`} alt=${a.name} />`
          : html`<${Icon} name="file-text" />`}
        <span class="attach-name">${a.name}</span>
        <button aria-label=${t("attach.remove", { name: a.name })} onClick=${() => onRemove(a.id)}><${Icon} name="x" /></button>
      </span>`,
    )}
  </div>`;
}

function SetupCard() {
  const reason = serverInfo.value?.resolve_error;
  return html`<div id="setup-card">
    <div class="setup-title">${t("setup.title")}</div>
    ${reason ? html`<div class="setup-reason">${t("setup.reason", { reason })}</div>` : null}
    <p class="setup-detail">${t("setup.detail")}</p>
    <div class="confirm-actions"><button class="confirm-btn" onClick=${() => openSettings("model")}>${t("setup.openSettings")}</button></div>
  </div>`;
}

/**
 * `slot`：main 是主输入框（跟着当前会话，草稿时 view 为 null）；side 是侧栏辅助对话的输入框，view 固定是那个会话。
 * @param {{draftKey:string,view:import("../chat/model.js").SessionView|null,slot:string}} props
 */
function ComposerBody({ draftKey, view, slot }) {
  const main = slot === "main";
  const initial = useMemo(() => getDraft(draftKey), [draftKey]);
  const [text, setText] = useState(initial.text);
  const [attachments, setAttachmentState] = useState(initial.attachments);
  const attachmentsRef = useRef(attachments);
  const [panel, setPanel] = useState(/** @type {any} */ (null));
  const [contextOpen, setContextOpen] = useState(false);
  const [dragOver, setDragOver] = useState(false);
  const prompt = useRef(/** @type {import("./editor.js").PromptHandle|null} */ (null));
  const textRef = useRef(initial.text);
  const triggerRef = useRef(/** @type {import("./editor.js").Trigger|null} */ (null));
  // 按 Esc 收起的触发词：同一个词接着打字不再弹，换了词或光标离开才恢复
  const dismissed = useRef("");
  const searchTimer = useRef(0);
  const workspace = activeWorkspace.value;
  const status = view?.status.value ?? "idle";
  const running = status !== "idle";
  // 划词注释按会话记：随下一条消息发出去
  const selections = view ? selectionsOf(view.id) : [];
  const limit = view ? selectionLimit(view.id) : null;

  // 草稿随改随存：发出去以后输入框换 key 卸载，等 effect 再存就来不及了
  const updateAttachments = (/** @type {any[]} */ next) => {
    attachmentsRef.current = next;
    setAttachmentState(next);
    setDraft(draftKey, { text: textRef.current, attachments: next });
  };

  /** @param {string} value */
  const onChange = (value) => {
    textRef.current = value;
    setText(value);
    setDraft(draftKey, { text: value, attachments: attachmentsRef.current });
    // 斜杠命令弹出的选择器：接着打字就收起（同原来的输入框）
    setPanel((/** @type {any} */ current) => (current?.picker ? null : current));
  };

  // 文件树、预览、空状态写的是主输入框；辅助对话的输入框只登记它的会话，快捷键跟着焦点走
  useEffect(() => {
    if (!main) {
      registerSlotView(slot, view);
      return () => registerSlotView(slot, null);
    }
    composerApi.insertMention = (mention) => prompt.current?.insertMention(mention);
    composerApi.setText = (value) => prompt.current?.setMarkdown(value);
    composerApi.focus = () => prompt.current?.focus();
  }, []);

  /** @param {import("./editor.js").Trigger|null} trigger */
  const onTrigger = (trigger) => {
    triggerRef.current = trigger;
    clearTimeout(searchTimer.current);
    const token = trigger ? `${trigger.key}:${trigger.start}` : "";
    if (token !== dismissed.current) dismissed.current = "";
    if (!trigger || dismissed.current) {
      setPanel((/** @type {any} */ current) => (current?.picker ? current : null));
      return;
    }
    const slash = trigger.trigger === "/";
    setPanel((/** @type {any} */ current) => (current && !current.picker ? current : { items: [], selected: 0, empty: t("mention.searching"), grouped: true }));
    searchTimer.current = window.setTimeout(async () => {
      const found = await searchMentions(trigger.trigger, trigger.q, workspace, trigger.atStart, main ? activeView.peek() : view);
      if (triggerRef.current !== trigger) return;
      setPanel({
        items: found,
        selected: 0,
        empty: slash ? t("slash.none") : t("mention.none", { query: trigger.q }),
        grouped: true,
      });
    }, slash ? 0 : SEARCH_DELAY_MS);
  };

  /** @param {any} item */
  const applyPick = (item) => {
    setPanel(null);
    if (item.command !== undefined) prompt.current?.setMarkdown(item.command);
    else prompt.current?.replaceTrigger(item.mention);
  };

  /** @param {string} body @param {any[]} files @param {string|undefined} delivery */
  const submitTo = async (body, files, delivery) => {
    let target = main ? activeView.peek() : view;
    if (!target) {
      const { provider, model } = currentModel();
      const fromDraft = draftKey.startsWith("w:");
      target = await createSession({
        workspace,
        mode: currentMode(),
        provider: fromDraft ? provider : undefined,
        model: fromDraft ? model : undefined,
        // 按界面上显示的档位建会话，不让服务端拿上一个会话留下的档位去套新模型
        effort: effectiveEffort(),
      });
    }
    const session = target;
    const held = await heldQueueChoice(session);
    rpc("turn.submit", {
      session_id: session.id,
      text: body,
      attachments: files.map(toWire),
      delivery,
      ...held,
    }).catch((error) => session.addError(error.message));
  };

  /** @param {boolean} reversed @param {string} [forced] */
  const submit = async (reversed, forced) => {
    const body = (prompt.current?.getMarkdown() ?? textRef.current).trim();
    const files = attachmentsRef.current;
    const session = main ? activeView.peek() : view;
    const quoted = session ? selectionsOf(session.id) : [];
    if (!body && !files.length && !quoted.length) return;
    if (files.some((a) => a.status === "uploading")) {
      toast(t("attach.uploading"));
      return;
    }
    const delivery = forced || deliveryFor(prefs.peek().followup, reversed);
    prompt.current?.setMarkdown("");
    updateAttachments([]);
    setPanel(null);
    // 注释只跟真正发出去的消息走：斜杠命令自己处理掉的（/compact 之类）不带走
    /** @param {string} text */
    const send = (text) => {
      if (session && quoted.length) setSelections(session.id, []);
      return submitTo(withSelections(text, quoted), files, delivery);
    };
    try {
      const consumed =
        body.startsWith("/") &&
        (await dispatchSlash(body, {
          view: session,
          hasAttachments: files.length > 0,
          workspace,
          send,
          pick: (picker) =>
            setPanel({
              // 选中项把它的命令放进输入框，回车执行
              items: picker.items.map((/** @type {any} */ item) => ({
                kind: "session",
                icon: "messages-square",
                title: item.primary,
                sub: item.secondary,
                command: item.command,
              })),
              selected: 0,
              empty: picker.emptyMessage || picker.title,
              grouped: false,
              picker: true,
            }),
        }));
      if (!consumed) await send(body);
    } catch (error) {
      prompt.current?.setMarkdown(body);
      updateAttachments(files);
      if (session && quoted.length) setSelections(session.id, quoted);
      if (error !== HELD_CANCELLED) toast(/** @type {Error} */ (error).message, "error");
    }
  };

  const stop = () => {
    if (view) rpc("interrupt", { session_id: view.id }).catch(() => {});
  };

  /** 捕获阶段，先于编辑器：面板开着时方向键、Enter、Tab、Esc 归面板；Enter 发送，Shift+Enter 换行。 @param {KeyboardEvent} e */
  const onKeyDown = (e) => {
    if (isComposing(e)) return;
    /** @param {()=>void} run */
    const take = (run) => {
      e.preventDefault();
      e.stopPropagation();
      run();
    };
    if (panel) {
      if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        const delta = e.key === "ArrowDown" ? 1 : -1;
        const count = panel.items.length || 1;
        take(() => setPanel({ ...panel, selected: (panel.selected + delta + count) % count }));
        return;
      }
      if ((e.key === "Enter" || e.key === "Tab") && panel.items[panel.selected]) {
        take(() => applyPick(panel.items[panel.selected]));
        return;
      }
      if (e.key === "Escape") {
        const trigger = triggerRef.current;
        take(() => {
          dismissed.current = trigger ? `${trigger.key}:${trigger.start}` : "";
          setPanel(null);
        });
        return;
      }
    }
    if (e.key === "Enter" && !e.shiftKey) take(() => submit(running && (IS_APPLE ? e.metaKey : e.ctrlKey)));
  };

  const addAttachments = (/** @type {File[]} */ files) => addFiles(files, workspace, () => attachmentsRef.current, updateAttachments);

  /** @param {DragEvent} e */
  const onDrop = (e) => {
    setDragOver(false);
    const data = e.dataTransfer;
    const mention = data?.getData("application/x-nocode-mention");
    const files = [...(data?.files || [])];
    const text = data?.getData("text/plain");
    if (!mention && !files.length && !text) return;
    // 编辑器自己不接拖进来的东西（Lexical 的纯文本模式会拦掉），都在这里插
    e.preventDefault();
    if (mention) {
      const parts = parseMentions(mention.trim());
      if (parts.length === 1 && typeof parts[0] !== "string") prompt.current?.insertMention(parts[0]);
      else prompt.current?.insertMarkdown(mention);
    } else if (files.length) addAttachments(files);
    else if (text) prompt.current?.insertMarkdown(text);
    prompt.current?.focus();
  };

  const followupMenu = (/** @type {MouseEvent} */ e) => {
    const target = /** @type {HTMLElement} */ (e.currentTarget).getBoundingClientRect();
    openMenu({ x: target.left, y: target.top - 112 }, [
      { label: t("followup.guide"), run: () => submit(false, "guide") },
      { label: t("followup.startNow"), run: () => submit(false, "startNow") },
      { label: t("followup.queue"), run: () => submit(false, "queue") },
    ]);
  };

  const canSend = !!(text.trim() || attachments.length || selections.length);
  const showStop = running && !canSend;

  return html`
    ${view ? html`<${QueuePanel} view=${view} composerEmpty=${() => !textRef.current.trim()} restore=${(/** @type {any} */ item) => {
      const { visible, selections: quoted } = splitSelections(item.text || "");
      prompt.current?.setMarkdown(visible);
      updateAttachments((item.attachments || []).map(fromWire));
      if (quoted.length) restoreSelections(view.id, quoted);
    }} />` : null}
    <div
      id=${mainId(main, "composer")}
      class=${"composer" + (dragOver ? " drag-over" : "")}
      onDragOver=${(/** @type {DragEvent} */ e) => {
        e.preventDefault();
        setDragOver(true);
      }}
      onDragLeave=${() => setDragOver(false)}
      onDrop=${onDrop}
    >
      ${panel
        ? html`<${PickerPanel}
            items=${panel.items}
            selected=${panel.selected}
            empty=${panel.empty}
            grouped=${panel.grouped}
            main=${main}
            onPick=${applyPick}
            onHover=${(/** @type {number} */ index) => setPanel({ ...panel, selected: index })}
          />`
        : null}
      ${contextOpen
        ? html`<${ContextMenu}
            workspace=${workspace}
            main=${main}
            onInsert=${(/** @type {import("./mentions.js").Mention} */ mention) => prompt.current?.insertMention(mention)}
            onFiles=${addAttachments}
            onClose=${() => setContextOpen(false)}
          />`
        : null}
      ${limit ? html`<div class="selection-limit" role="alert">${t(`chat.selections.limit.${limit}`)}</div>` : null}
      ${view && selections.length
        ? html`<div class="attach-chips">
            <${SelectionChip}
              selections=${selections}
              onRemove=${(/** @type {string} */ id) => removeSelection(view.id, id)}
              onRemoveAll=${() => setSelections(view.id, [])}
            />
          </div>`
        : null}
      <${AttachmentChips} attachments=${attachments} onRemove=${(/** @type {string} */ id) => updateAttachments(attachments.filter((a) => a.id !== id))} />
      <${PromptInput}
        handle=${prompt}
        id=${mainId(main, "prompt")}
        inputClass="prompt"
        initial=${initial.text}
        placeholder=${t("composer.placeholder")}
        onChange=${onChange}
        onTrigger=${onTrigger}
        onKeyDown=${onKeyDown}
        onPasteFiles=${addAttachments}
        onBlur=${() => setTimeout(() => setPanel(null), 150)}
      />
      <div class="toolbar">
        <div class="left">
          <button
            id=${mainId(main, "add-context")}
            class="add-context-btn"
            title=${t("context.title")}
            aria-label=${t("context.title")}
            aria-expanded=${contextOpen}
            disabled=${attachments.length >= MAX_CHAT_ATTACHMENTS}
            onClick=${() => setContextOpen(!contextOpen)}
          >
            <${Icon} name="plus" />
          </button>
          <${ModePicker} view=${main ? undefined : view} />
        </div>
        <div class="right">
          <${ContextMeter} view=${main ? undefined : view} />
          <${ModelPicker} view=${main ? undefined : view} slot=${slot} />
          ${running && canSend
            ? html`<button class="icon-btn" aria-label=${t("followup.menu")} title=${t("followup.menu")} onClick=${followupMenu}>
                <${Icon} name="chevron-down" />
              </button>`
            : null}
          <button
            id=${mainId(main, "send")}
            class="send"
            title=${showStop ? t("composer.stop") : t("composer.send")}
            aria-label=${showStop ? t("composer.stop") : t("composer.send")}
            disabled=${!canSend && !showStop}
            onClick=${() => (showStop ? stop() : submit(false))}
          >
            <span class="icon" dangerouslySetInnerHTML=${{ __html: iconSvg(showStop ? "square" : "arrow-up") }}></span>
          </button>
        </div>
      </div>
    </div>
  `;
}

/**
 * 主输入框跟着当前会话（不传 props）；侧栏的辅助对话传自己的 `view` 和 `slot`，草稿按会话分开。
 * @param {{view?:import("../chat/model.js").SessionView,slot?:string}} props
 */
export function Composer({ view: own, slot = "main" }) {
  const main = slot === "main";
  const view = main ? activeView.value : own ?? null;
  const key = view ? `s:${view.id}` : `w:${activeWorkspace.value}`;
  return html`<div id=${mainId(main, "composer-area")} class="composer-area" data-composer-slot=${slot}>
    ${main && unconfigured.value ? html`<${SetupCard} />` : null}
    ${view ? html`<${Boundary}><${AskDock} view=${view} main=${main} /><//>` : null}
    <${ComposerBody} key=${key} draftKey=${key} view=${view} slot=${slot} />
  </div>`;
}
