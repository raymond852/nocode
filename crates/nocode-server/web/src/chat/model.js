// @ts-check
// 会话视图：转录 + 事件折叠成时间线条目。流式字段是条目自带的 signal，一个 delta 只重绘一行。
import { batch, signal } from "@preact/signals";
import { splitDataUrl } from "../composer/attachments.js";
import { getJson } from "../core/api.js";
import { onNotification, onOpen, rpc } from "../core/rpc.js";
import { activeSessionId, activeWorkspace, patchRow, refreshSessions, sessions, setWorkspaceMode } from "../core/store.js";
import { goalTodosFromTranscript, nextIteration } from "./statusModel.js";
import { isWriteTool, toolKind } from "./toolkind.js";

/**
 * 消息 id 是编辑、分叉、撤销的目标：转录里自带，流式条目在一轮结束时补上。
 * 一条输入开始一段：`startedAt` / `endedAt` 是这一段的起止（毫秒，0 = 不知道），「已工作」的时长由它们算。
 * @typedef {{kind:"user",key:string,text:string,images:any[],attachments:any[],guide?:boolean,automationId?:string,messageId:import("@preact/signals").Signal<string|null>,startedAt:number,endedAt:import("@preact/signals").Signal<number>}} UserItem
 * 没有输入的一轮（后台通知、子 agent 回信、目标续跑）也开始一段：不显示，只分段计时。
 * @typedef {{kind:"turn",key:string,startedAt:number,endedAt:import("@preact/signals").Signal<number>}} TurnItem
 * @typedef {{kind:"text",key:string,text:import("@preact/signals").Signal<string>,streaming:import("@preact/signals").Signal<boolean>,messageId:import("@preact/signals").Signal<string|null>}} TextItem
 * @typedef {{kind:"reasoning",key:string,text:import("@preact/signals").Signal<string>,streaming:import("@preact/signals").Signal<boolean>,startedAt:number,seconds:import("@preact/signals").Signal<number|null>}} ReasoningItem
 * `progress`：运行中最新的 tool.progress（Bash 的输出尾窗、MCP 的进度），结束时清掉。
 * @typedef {{kind:"tool",key:string,callId:string,name:string,summary:string,input:import("@preact/signals").Signal<any>,status:import("@preact/signals").Signal<string>,output:import("@preact/signals").Signal<string>,images:any[],fileDiff:import("@preact/signals").Signal<FileDiff|null>,progress:import("@preact/signals").Signal<any>}} ToolItem
 * @typedef {{additions:number,deletions:number,patch:string,truncated?:boolean}} FileDiff
 * @typedef {{kind:"marker",key:string,tone:string,info:import("@preact/signals").Signal<any>}} MarkerItem
 * `userMessageId`：失败这一轮已经落盘的输入，重试时重发它。
 * @typedef {{kind:"error",key:string,message:string,code?:string,reason?:string,statusCode?:number,retryAfterMs?:number,retryable:boolean,userMessageId?:string}} ErrorItem
 * @typedef {UserItem|TurnItem|TextItem|ReasoningItem|ToolItem|MarkerItem|ErrorItem} Item
 */

/** 划词辅助对话的 task_type：继承父任务的上下文，不能编辑、重试、分叉，没有目标命令。 */
export const SIDE_CHAT = "selection_side_chat";

/** 订阅的会话不存在（错误码，同服务端 ErrorCode::SessionNotFound）。 */
const SESSION_NOT_FOUND = -32002;

const SYSTEM_REMINDER = "<system-reminder>";
const USER_STOPPED = "The user doesn't want to proceed with this tool use.";
const DENIED = "permission denied";

let keySeq = 0;
/**
 * 回放转录时按消息序号给 key（`h<序号>.<n>`）：重新订阅、轮询子代理转录后行的 key 不变，
 * 不重新挂载，展开状态和量过的高度都还在。实时条目用递增的 `k<n>`。
 * @type {{index:number,n:number}|null}
 */
let replayKey = null;
const nextKey = () => (replayKey ? `h${replayKey.index}.${replayKey.n++}` : `k${++keySeq}`);

const emptyQueue = () => ({
  items: /** @type {any[]} */ ([]),
  auto_drain: true,
  pause_reason: /** @type {string|null} */ (null),
  revision: 0,
});

/** @param {string} output @param {boolean} ok */
function statusOf(output, ok) {
  if (ok) return "ok";
  if (output.startsWith(USER_STOPPED)) return "stopped";
  if (output.startsWith(DENIED)) return "denied";
  return "failed";
}

/** @param {string} from @param {string} to @returns {MarkerItem} */
function modelMarker(from, to) {
  return { kind: "marker", key: nextKey(), tone: "model", info: signal({ from, to }) };
}

/** turn.failed 和转录里的失败标记共用。 @param {any} p @returns {ErrorItem} */
function errorItem(p) {
  return {
    kind: "error",
    key: nextKey(),
    message: p.error || "",
    code: p.code,
    reason: p.reason,
    statusCode: p.status_code,
    retryAfterMs: p.retry_after_ms,
    retryable: !!p.retryable,
    userMessageId: p.user_message_id,
  };
}

/** @param {any} message */
function blocksOf(message) {
  const content = message.content;
  if (typeof content === "string") return [{ type: "text", text: content }];
  return Array.isArray(content) ? content : [];
}

export class SessionView {
  /** @param {string} id @param {{readOnly?:boolean}} [options] */
  constructor(id, { readOnly = false } = {}) {
    this.id = id;
    this.items = signal(/** @type {Item[]} */ ([]));
    this.status = signal("idle");
    this.workspace = signal("");
    this.mode = signal("build");
    this.provider = signal("");
    this.model = signal("");
    this.effort = signal(/** @type {string|null} */ (null));
    this.queue = signal(emptyQueue());
    this.asks = signal(/** @type {any[]} */ ([]));
    this.todos = signal(/** @type {any[]} */ ([]));
    this.subagents = signal(/** @type {any[]} */ ([]));
    /** 本进程里这个会话的后台任务（后台 Bash、子 agent）。 */
    this.tasks = signal(/** @type {any[]} */ ([]));
    /** 浏览器操作状态（agent 标签页 / 暂停），来自 browser.state 与启动时的 status 查询。 */
    this.browser = signal(/** @type {any} */ (null));
    /** 上下文占用。`breakdown`：最近一次主回合请求按来源的字符数；`hitRate`：平均缓存命中率。 */
    this.context = signal({
      tokens: 0,
      window: /** @type {number|null} */ (null),
      breakdown: /** @type {{source:string,chars:number}[]} */ ([]),
      hitRate: /** @type {number|null} */ (null),
    });
    /** 活动分支上各次主回合请求的输入 token（含缓存读写）与缓存命中 token 之和。 */
    this.cacheTokens = { input: 0, read: 0 };
    this.retry = signal(/** @type {any} */ (null));
    /** turn.started 到 turn.completed / turn.failed 之间。手动压缩也让会话忙，但不算一轮。 */
    this.turnRunning = signal(false);
    /** 在跑的一轮从何时开始（毫秒，0 = 不知道）。 */
    this.turnStartedAt = signal(0);
    this.goal = signal(/** @type {any} */ (null));
    /** 当前目标的完成校验，按发生顺序；同一次校验的后续状态就地替换。 */
    this.goalChecks = signal(/** @type {import("./statusModel.js").GoalCheck[]} */ ([]));
    /** 当前目标各次迭代最后写下的待办：迭代号 → 待办。 */
    this.goalTodos = signal(/** @type {Map<number,any[]>} */ (new Map()));
    this.loaded = signal(false);
    this.loadError = signal(/** @type {string|null} */ (null));
    /** 会话文件已经没了：辅助对话随父任务一起删掉后，它的标签据此关掉。 */
    this.gone = signal(false);
    /** 订阅回复之前收到的事件已包含在快照里，丢弃。 */
    this.subscribing = false;
    /** 回放时不计时。 */
    this.replaying = false;
    /** @type {TextItem|null} */
    this.openText = null;
    /** @type {ReasoningItem|null} */
    this.openReasoning = null;
    /** @type {Map<string,ToolItem>} */
    this.tools = new Map();
    /** @type {Map<string,MarkerItem>} */
    this.compactions = new Map();
    /** 上一轮实际用的模型：下一轮换了才在轮顶画「模型已切换」（原版只在切换后真正发出的一轮画）。 */
    this.lastTurnModel = "";
    /** fork 出来的会话的父会话：时间线上「从对话中派生」点了回到它。 */
    this.parentId = signal(/** @type {string|null} */ (null));
    /** 会话种类（订阅结果的 task_type）：`fork`、`selection_side_chat`；普通会话为 null。 */
    this.taskType = signal(/** @type {string|null} */ (null));
    /** 只读视图（子代理的转录）：不能编辑、重试、分叉、撤销。 */
    this.readOnly = readOnly;
    /** 行的界面状态（展开、收起），按行的 key 记：虚拟列表卸载了行也不丢。 @type {Map<string,import("@preact/signals").Signal<any>>} */
    this.ui = new Map();
    /** 正在编辑的输入和编辑框里的内容。重新订阅后条目换了新的，编辑框自然关上。 */
    this.editing = signal(/** @type {{item:UserItem,text:string}|null} */ (null));
  }

  /** 划词辅助对话。 */
  get sideChat() {
    return this.taskType.value === SIDE_CHAT;
  }

  /** 一行的界面状态；没动过是 null。 @param {string} key */
  uiState(key) {
    let state = this.ui.get(key);
    if (!state) {
      state = signal(null);
      this.ui.set(key, state);
    }
    return state;
  }

  /** @param {Item} item */
  push(item) {
    this.items.value = [...this.items.value, item];
  }

  /** 记一次请求的缓存用量。`input_tokens` 不含缓存，分母要把缓存读写加回去。 @param {any} usage */
  countCache(usage) {
    const read = usage?.cache_read_input_tokens || 0;
    const input = (usage?.input_tokens || 0) + read + (usage?.cache_creation_input_tokens || 0);
    if (input <= 0) return;
    this.cacheTokens.input += input;
    this.cacheTokens.read += read;
  }

  hitRate() {
    const { input, read } = this.cacheTokens;
    return input > 0 ? read / input : null;
  }

  /** @param {any} result session.subscribe 的结果 */
  hydrate(result) {
    batch(() => {
      this.openText = null;
      this.openReasoning = null;
      this.tools = new Map();
      this.compactions = new Map();
      this.todos.value = [];
      this.subagents.value = [];
      this.tasks.value = [];
      this.asks.value = [];
      this.retry.value = null;
      this.turnRunning.value = false;
      this.turnStartedAt.value = 0;
      this.workspace.value = result.workspace || "";
      this.parentId.value = result.parent_session_id ?? null;
      this.taskType.value = result.task_type ?? null;
      this.editing.value = null;
      this.status.value = result.status || "idle";
      this.mode.value = result.mode || "build";
      this.provider.value = result.provider || "";
      this.model.value = result.model || "";
      this.effort.value = result.effort ?? null;
      this.queue.value = { ...emptyQueue(), ...result.queue };
      this.goal.value = result.goal ?? null;
      // 在跑的目标命令会回放整次运行的事件，其中的校验先不算：待办要按回放到那一刻的迭代号归位
      const replayedChecks = new Set(
        (result.events || []).filter((event) => event.method === "goal.verification").map((event) => event.params?.verification_id),
      );
      this.goalChecks.value = (result.goal_verifications || []).filter((check) => !replayedChecks.has(check.verification_id));
      this.cacheTokens = { input: 0, read: 0 };
      for (const message of result.messages || []) {
        if (message.role === "assistant") this.countCache(message.meta?.usage);
      }
      this.context.value = {
        tokens: result.context_tokens || 0,
        window: result.context_window ?? null,
        breakdown: result.breakdown || [],
        hitRate: this.hitRate(),
      };
      this.items.value = this.fromTranscript(result.messages || []);
      this.goalTodos.value = goalTodosFromTranscript(result.messages || [], this.goal.peek(), this.goalChecks.peek());
      this.replaying = true;
      for (const event of result.events || []) this.apply(event.method, event.params || {});
      this.replaying = false;
      // 后台子 agent 的工具结果只是启动回执，真实状态看任务快照
      for (const task of result.tasks || []) this.noteTask(task);
      // 转录里没有结果的工具：没有在飞 turn 时就是被打断了
      if (this.status.value === "idle") {
        for (const tool of this.tools.values()) {
          if (tool.status.value === "running") tool.status.value = "stopped";
        }
      }
      this.loaded.value = true;
      this.loadError.value = null;
      this.gone.value = false;
    });
  }

  /** @param {any[]} messages @returns {Item[]} */
  fromTranscript(messages) {
    try {
      return this.transcriptItems(messages);
    } finally {
      replayKey = null;
    }
  }

  /** @param {any[]} messages @returns {Item[]} */
  transcriptItems(messages) {
    /** @type {Item[]} */
    const items = [];
    /** 当前这一段的开头：之后每条消息把它的结束时间往后推。 @type {UserItem|TurnItem|null} */
    let head = null;
    /** 这一段已经比过模型了。 */
    let modelChecked = false;
    let lastModel = "";
    for (const [index, message] of messages.entries()) {
      replayKey = { index, n: 0 };
      // 一段的模型看它的第一条回复：和上一段不同时，标记插在这一段开头
      if (message.role === "assistant" && message.meta?.model && !modelChecked) {
        modelChecked = true;
        const model = message.meta.model;
        if (lastModel && model !== lastModel && head) items.splice(items.indexOf(head), 0, modelMarker(lastModel, model));
        lastModel = model;
      }
      if (message.type === "turn") {
        // 和输入同一轮送达的通知、一次送达的多条通知都不另起一段
        if (head && items[items.length - 1] === head) continue;
        head = { kind: "turn", key: nextKey(), startedAt: Date.parse(message.timestamp ?? "") || 0, endedAt: signal(0) };
        items.push(head);
        modelChecked = false;
        continue;
      }
      if (message.type === "compaction") {
        items.push({
          kind: "marker",
          key: nextKey(),
          tone: "compact",
          info: signal({ status: "completed", trigger: message.trigger, tokens_before: message.tokens_before }),
        });
        continue;
      }
      if (message.type === "interrupted") {
        items.push({ kind: "marker", key: nextKey(), tone: "interrupted", info: signal({}) });
        continue;
      }
      if (message.type === "failed") {
        items.push(errorItem(message));
        continue;
      }
      if (message.type === "fork") {
        items.push({ kind: "marker", key: nextKey(), tone: "fork", info: signal({}) });
        continue;
      }
      // 以后加的标记这个版本不认识：跳过，不能当成一条输入画出来
      if (message.type) continue;
      const blocks = blocksOf(message);
      const at = Date.parse(message.meta?.timestamp ?? "") || 0;
      if (message.role === "assistant") this.assistantBlocks(blocks, items, message.meta?.id ?? null, at);
      else {
        const user = this.userBlocks(blocks, items, message.meta, at);
        if (user) {
          head = user;
          // 一轮中途的引导和这一轮同一个模型
          if (!user.guide) modelChecked = false;
          continue;
        }
      }
      if (head && at) head.endedAt.value = at;
    }
    this.lastTurnModel = lastModel;
    return items;
  }

  /** @param {any[]} blocks @param {Item[]} items @param {string|null} id @param {number} at 消息时间（毫秒，0 = 不知道） */
  assistantBlocks(blocks, items, id, at) {
    /** @type {TextItem|null} */
    let lastText = null;
    for (const block of blocks) {
      if (block.type === "text" && block.text) {
        lastText = { kind: "text", key: nextKey(), text: signal(block.text), streaming: signal(false), messageId: signal(null) };
        items.push(lastText);
      } else if (block.type === "thinking" && block.thinking) {
        items.push({
          kind: "reasoning",
          key: nextKey(),
          text: signal(block.thinking),
          streaming: signal(false),
          startedAt: 0,
          seconds: signal(null),
        });
      } else if (block.type === "tool_use") {
        const tool = this.makeTool(block.id, block.name, "", block.input);
        items.push(tool);
        this.noteToolInput(tool, block.input, at);
      }
    }
    // 一条消息的多段文本合起来是一个回复，入口挂在最后一段
    if (lastText) lastText.messageId.value = id;
  }

  /** 返回新建的输入条目；只有工具结果时没有。 @param {any[]} blocks @param {Item[]} items @param {any} meta @param {number} at */
  userBlocks(blocks, items, meta, at) {
    const texts = [];
    const images = [];
    for (const block of blocks) {
      if (block.type === "tool_result") {
        const tool = this.tools.get(block.tool_use_id);
        if (tool) {
          const output = typeof block.content === "string" ? block.content : "";
          tool.output.value = output;
          tool.images = block.images || [];
          tool.fileDiff.value = meta?.data?.fileDiffs?.[block.tool_use_id] ?? null;
          tool.status.value = statusOf(output, !block.is_error);
          this.finishSubagent(block.tool_use_id, !block.is_error, output);
        }
      } else if (block.type === "text" && block.text && !block.text.startsWith(SYSTEM_REMINDER)) {
        texts.push(block.text);
      } else if (block.type === "image") {
        images.push(block);
      }
    }
    if (!texts.length && !images.length) return null;
    /** @type {UserItem} */
    const user = {
      kind: "user",
      key: nextKey(),
      text: texts.join("\n"),
      images,
      attachments: Array.isArray(meta?.data?.attachments) ? meta.data.attachments : [],
      guide: meta?.source === "guide",
      automationId: meta?.data?.automationId,
      messageId: signal(meta?.id ?? null),
      startedAt: at,
      endedAt: signal(0),
    };
    items.push(user);
    return user;
  }

  /** @param {string} callId @param {string} name @param {string} summary @param {any} input */
  makeTool(callId, name, summary, input) {
    /** @type {ToolItem} */
    const tool = {
      kind: "tool",
      key: nextKey(),
      callId,
      name,
      summary,
      input: signal(input ?? null),
      status: signal("running"),
      output: signal(""),
      images: [],
      fileDiff: signal(null),
      progress: signal(null),
    };
    this.tools.set(callId, tool);
    return tool;
  }

  /** 转录里没有 todos / subagent 事件，从工具入参恢复。 @param {ToolItem} tool @param {any} input @param {number} at 调用时间（毫秒，0 = 不知道） */
  noteToolInput(tool, input, at) {
    const kind = toolKind(tool.name);
    if (kind === "todo" && Array.isArray(input?.todos)) this.todos.value = input.todos;
    if (kind === "agent") {
      this.subagents.value = [
        ...this.subagents.value,
        {
          call_id: tool.callId,
          subagent_type: input?.subagent_type || "general-purpose",
          description: input?.description || "",
          prompt: input?.prompt,
          status: "running",
          output: "",
          startedAt: at,
        },
      ];
    }
  }

  /** @param {string} callId @param {boolean} ok @param {string} output */
  finishSubagent(callId, ok, output) {
    // 后台启动回执不是结束，结束由 task.updated / subagent.finished 带来
    if (ok && output.startsWith("Async agent launched successfully.")) return;
    this.subagents.value = this.subagents.value.map((entry) =>
      entry.call_id === callId ? { ...entry, status: ok ? "completed" : "failed", output } : entry,
    );
  }

  /** 后台任务快照：更新任务表，子 agent 同步它的状态。 @param {any} task */
  noteTask(task) {
    const others = this.tasks.value.filter((entry) => entry.task_id !== task.task_id);
    this.tasks.value = [...others, task];
    if (task.task_type !== "local_agent" || !task.tool_use_id) return;
    const status =
      task.status === "running" || task.status === "pending" ? "running" : task.status === "completed" ? "completed" : "failed";
    this.subagents.value = this.subagents.value.map((entry) =>
      entry.call_id === task.tool_use_id ? { ...entry, status } : entry,
    );
  }

  closeReasoning() {
    const open = this.openReasoning;
    if (!open) return;
    open.streaming.value = false;
    if (open.startedAt) open.seconds.value = Math.max(1, Math.round((Date.now() - open.startedAt) / 1000));
    this.openReasoning = null;
  }

  closeText() {
    const open = this.openText;
    if (!open) return;
    open.streaming.value = false;
    this.openText = null;
  }

  closeStreams() {
    this.closeReasoning();
    this.closeText();
  }

  /** 流式中断：未完成的尾巴不算数，重试会重新输出。 */
  dropStreams() {
    const drop = new Set(/** @type {Item[]} */ ([this.openText, this.openReasoning].filter(Boolean)));
    this.openText = null;
    this.openReasoning = null;
    if (drop.size) this.items.value = this.items.value.filter((item) => !drop.has(item));
  }

  /** @param {boolean} interrupted */
  settleTools(interrupted) {
    for (const tool of this.tools.values()) {
      if (tool.status.value === "running") tool.status.value = interrupted ? "stopped" : "ok";
      tool.progress.value = null;
    }
  }

  /** @param {string} method @param {any} p */
  apply(method, p) {
    switch (method) {
      case "turn.started": {
        this.closeStreams();
        this.retry.value = null;
        // 调用 id 只在一轮内唯一：有的服务商每轮都从 call_0 数起
        this.tools = new Map();
        if (p.mode) this.mode.value = p.mode;
        if (p.provider) this.provider.value = p.provider;
        if (p.model) this.model.value = p.model;
        // 回放时收到事件的时刻不算数，用服务端记的开始时间；输入先于 turn.started 到，回放出来的输入补上它
        const startedAt = p.started_at || (this.replaying ? 0 : Date.now());
        this.turnRunning.value = true;
        this.turnStartedAt.value = startedAt;
        const items = this.items.peek();
        const input = items[items.length - 1];
        const previousModel = this.lastTurnModel;
        if (p.model) this.lastTurnModel = p.model;
        const switched = previousModel && p.model && p.model !== previousModel ? modelMarker(previousModel, p.model) : null;
        if (input?.kind === "user" && !input.guide) {
          if (!input.startedAt) input.startedAt = startedAt;
          if (switched) this.items.value = [...items.slice(0, -1), switched, input];
        } else {
          if (switched) this.push(switched);
          // 后台通知、子 agent 回信、目标续跑开的一轮没有输入，自己开一段
          this.push({ kind: "turn", key: nextKey(), startedAt, endedAt: signal(0) });
        }
        break;
      }
      case "user.message": {
        this.closeStreams();
        const attachments = p.attachments || [];
        const images = attachments.flatMap((/** @type {any} */ a) => (a.content && splitDataUrl(a.content)) || []);
        this.push({
          kind: "user",
          key: nextKey(),
          text: p.text || "",
          images,
          attachments: attachments.filter((/** @type {any} */ a) => a.path).map((/** @type {any} */ a) => ({ path: a.path, name: a.filename })),
          automationId: p.automation_id,
          messageId: signal(null),
          startedAt: this.replaying ? 0 : Date.now(),
          endedAt: signal(0),
        });
        break;
      }
      case "guide.delivered":
        this.closeStreams();
        // 引导开始新的一段，上一段到这里为止
        this.endSegment();
        this.push({
          kind: "user",
          key: nextKey(),
          text: p.text || "",
          images: [],
          attachments: [],
          guide: true,
          messageId: signal(null),
          startedAt: this.replaying ? 0 : Date.now(),
          endedAt: signal(0),
        });
        break;
      case "reasoning.delta": {
        this.closeText();
        this.retry.value = null;
        if (!this.openReasoning) {
          /** @type {ReasoningItem} */
          const item = {
            kind: "reasoning",
            key: nextKey(),
            text: signal(""),
            streaming: signal(true),
            startedAt: this.replaying ? 0 : Date.now(),
            seconds: signal(null),
          };
          this.openReasoning = item;
          this.push(item);
        }
        this.openReasoning.text.value += p.text;
        break;
      }
      case "message.delta": {
        this.closeReasoning();
        this.retry.value = null;
        if (!this.openText) {
          /** @type {TextItem} */
          const item = { kind: "text", key: nextKey(), text: signal(""), streaming: signal(true), messageId: signal(null) };
          this.openText = item;
          this.push(item);
        }
        this.openText.text.value += p.text;
        break;
      }
      case "message.completed": {
        this.closeReasoning();
        if (this.openText) {
          if (p.text) this.openText.text.value = p.text;
          this.closeText();
        } else if (p.text) {
          const last = this.items.value[this.items.value.length - 1];
          if (last?.kind !== "text" || last.text.peek() !== p.text) {
            this.push({ kind: "text", key: nextKey(), text: signal(p.text), streaming: signal(false), messageId: signal(null) });
          }
        }
        break;
      }
      case "tool.started": {
        this.closeStreams();
        this.retry.value = null;
        const existing = this.tools.get(p.call_id);
        if (existing) {
          if (p.input) existing.input.value = p.input;
          break;
        }
        const tool = this.makeTool(p.call_id, p.name, p.summary || "", p.input);
        this.push(tool);
        break;
      }
      case "tool.progress": {
        const tool = this.tools.get(p.call_id);
        if (tool?.status.peek() === "running") tool.progress.value = p;
        break;
      }
      case "tool.finished": {
        const tool = this.tools.get(p.call_id);
        if (tool) {
          batch(() => {
            tool.output.value = p.output || "";
            tool.fileDiff.value = p.file_diff ?? null;
            if (p.images?.length) tool.images = p.images;
            tool.status.value = statusOf(p.output || "", p.ok);
            tool.progress.value = null;
          });
        }
        break;
      }
      case "browser.state": {
        // 扩展级事件（extension_connected 等）不带 session_id，给设置页轮询看
        if (p.session_id && p.session_id !== this.id) break;
        this.browser.value = { ...p };
        break;
      }
      case "todos.updated":
        this.todos.value = Array.isArray(p.todos) ? p.todos : [];
        this.noteGoalTodos();
        break;
      case "subagent.started":
        if (!this.subagents.value.some((entry) => entry.call_id === p.call_id)) {
          // 事件不带开始时间：实时收到的就是现在，回放的不知道
          const startedAt = this.replaying ? 0 : Date.now();
          this.subagents.value = [...this.subagents.value, { ...p, status: "running", output: "", startedAt }];
        }
        break;
      case "subagent.finished":
        this.finishSubagent(p.call_id, p.ok, p.output || "");
        break;
      case "task.updated":
        this.noteTask(p);
        break;
      case "permission.request":
        this.asks.value = [...this.asks.value, { ...p, kind: "permission" }];
        break;
      case "question.request":
        this.asks.value = [...this.asks.value, { ...p, kind: "question" }];
        break;
      case "question.auto_resolution":
        // 轮到它倒计时，或者停表了：换掉这一项，卡片的作答进度不受影响
        this.asks.value = this.asks.value.map((ask) =>
          ask.request_id === p.request_id ? { ...ask, auto_resolution: p.auto_resolution } : ask,
        );
        break;
      case "plan.request":
        this.asks.value = [...this.asks.value, { ...p, kind: "plan" }];
        break;
      case "request.resolved":
        this.asks.value = this.asks.value.filter((ask) => ask.request_id !== p.request_id);
        break;
      case "queue.updated":
        // 通知可能合并或晚于快照，只认最大的 revision
        if ((p.revision ?? 0) >= this.queue.peek().revision) this.queue.value = { ...emptyQueue(), ...p };
        break;
      case "model.changed":
        // 任一连接切了模型：选择器跟着变，标记等下一轮真正发出时再画
        if (p.provider) this.provider.value = p.provider;
        if (p.model) this.model.value = p.model;
        this.effort.value = p.effort ?? null;
        break;
      case "mode.changed":
        if (p.mode) {
          this.mode.value = p.mode;
          // 服务端也可能改模式（斜杠命令等）：同样记到这个工作区。
          setWorkspaceMode(this.workspace.peek(), p.mode);
        }
        break;
      case "goal.changed": {
        const goal = p.goal ?? null;
        // 换了目标（或清掉了）：旧目标的校验和迭代待办不再算
        if (goal?.targetID !== this.goal.peek()?.targetID) {
          this.goalChecks.value = [];
          this.goalTodos.value = new Map();
        }
        this.goal.value = goal;
        break;
      }
      case "goal.verification": {
        const target = this.goal.peek()?.targetID;
        if (target && p.target_id !== target) break;
        const { session_id: _, ...check } = p;
        const checks = this.goalChecks.peek();
        const index = checks.findIndex((entry) => entry.verification_id === check.verification_id);
        this.goalChecks.value = index < 0 ? [...checks, check] : checks.map((entry, i) => (i === index ? check : entry));
        break;
      }
      case "command.output":
        this.pushMarker("notice", { message: p.text || "" });
        break;
      case "usage.updated":
        this.countCache(p.usage);
        this.context.value = {
          tokens: p.context_tokens || 0,
          window: p.context_window ?? this.context.peek().window,
          breakdown: p.breakdown || [],
          hitRate: this.hitRate(),
        };
        break;
      case "model.retry":
        this.retry.value = { kind: "retry", ...p };
        break;
      case "stream.recovery":
        this.dropStreams();
        this.retry.value = { kind: "recovery", ...p };
        break;
      case "compaction.started": {
        const info = {
          status: p.status === "retrying" ? "retrying" : "running",
          trigger: p.trigger,
          attempt: p.attempt,
          max_attempts: p.max_attempts,
          reason: p.reason,
        };
        // 自动压缩重试沿用同一个 id：就地更新那个标记，不再多插一行
        const existing = this.compactions.get(p.id);
        if (existing) {
          existing.info.value = info;
          break;
        }
        /** @type {MarkerItem} */
        const marker = { kind: "marker", key: nextKey(), tone: "compact", info: signal(info) };
        this.compactions.set(p.id, marker);
        this.push(marker);
        break;
      }
      case "compaction.finished": {
        const marker = this.compactions.get(p.id);
        if (marker) marker.info.value = p;
        else this.pushMarker("compact", p);
        // 压缩后要等下一次模型请求才有用量事件（手动压缩要等到下一轮）：占用先换成压缩后的估算；
        // 来源分解是压缩前那次请求的，对不上了，和重新订阅时一样不给
        if (p.status === "completed") {
          this.context.value = { ...this.context.peek(), tokens: p.tokens_after || 0, breakdown: [] };
        }
        break;
      }
      case "warning":
        this.pushMarker("warning", { message: p.message || "" });
        break;
      case "turn.completed":
        this.closeStreams();
        this.retry.value = null;
        this.settleTools(p.stop_reason === "interrupted");
        this.noteMessageIds(p);
        this.endTurn();
        if (p.stop_reason === "interrupted") {
          this.pushMarker("interrupted", {});
        }
        break;
      case "turn.failed":
        this.closeStreams();
        this.retry.value = null;
        this.settleTools(true);
        this.noteMessageIds(p);
        this.endTurn();
        this.push(errorItem(p));
        break;
      case "session.status":
        this.status.value = p.status;
        if (p.workspace) this.workspace.value = p.workspace;
        break;
      case "conversation.rewound":
        // 编辑或 /rewind 截断了对话：以服务端转录为准重建。截掉的行的展开状态不能留给同位置的新行
        this.ui.clear();
        subscribe(this);
        break;
      case "session.restarted":
        // 任务重启了（哪个窗口点的都一样）：历史没变，换成新运行时的快照
        subscribe(this);
        break;
      default:
        break;
    }
  }

  /** 目标在跑时写下的待办属于下一次校验要看的那次迭代。 */
  noteGoalTodos() {
    if (this.goal.peek()?.status !== "active") return;
    const todosByIteration = new Map(this.goalTodos.peek());
    todosByIteration.set(nextIteration(this.goalChecks.peek()), this.todos.peek());
    this.goalTodos.value = todosByIteration;
  }

  /** 流式条目没有消息 id：最后一条输入和最后一段回复用一轮结束时的补上。 @param {any} p */
  noteMessageIds(p) {
    const user = this.lastUser();
    const text = /** @type {TextItem|undefined} */ (this.items.peek().findLast((item) => item.kind === "text"));
    if (user && p.user_message_id && !user.messageId.peek()) user.messageId.value = p.user_message_id;
    if (text && p.assistant_message_id && !text.messageId.peek()) text.messageId.value = p.assistant_message_id;
  }

  lastUser() {
    return /** @type {UserItem|undefined} */ (this.items.peek().findLast((item) => item.kind === "user"));
  }

  /** 当前这一段的开头。 */
  lastHead() {
    return /** @type {UserItem|TurnItem|undefined} */ (
      this.items.peek().findLast((item) => item.kind === "user" || item.kind === "turn")
    );
  }

  /** 一段到此为止：记下结束时间。回放时不知道真实时刻，留空。 */
  endSegment() {
    const head = this.lastHead();
    if (head && !this.replaying) head.endedAt.value = Date.now();
  }

  endTurn() {
    this.turnRunning.value = false;
    this.turnStartedAt.value = 0;
    this.endSegment();
  }

  /** @param {string} tone @param {any} info */
  pushMarker(tone, info) {
    this.push({ kind: "marker", key: nextKey(), tone, info: signal(info) });
  }

  /** 服务端拒绝了提交，事件流里不会有 turn.failed。 @param {string} message */
  addError(message) {
    const last = this.items.peek()[this.items.peek().length - 1];
    if (last?.kind === "error" && last.message === message) return;
    this.push({ kind: "error", key: nextKey(), message, retryable: false });
  }
}

/** 当前打开的会话。null = 草稿。 */
export const activeView = signal(/** @type {SessionView|null} */ (null));

/**
 * 侧栏标签里开着的别的会话（辅助对话）。同一个会话共用一个视图，按引用计数：第一个标签打开时订阅，最后一个关掉才退订。
 * @type {Map<string,{view:SessionView,refs:number}>}
 */
const sideViews = new Map();

/** 侧栏标签要显示一个会话。 @param {string} id */
export function acquireView(id) {
  let entry = sideViews.get(id);
  if (!entry) {
    entry = { view: new SessionView(id), refs: 0 };
    sideViews.set(id, entry);
    subscribe(entry.view);
  }
  entry.refs++;
  return entry.view;
}

/** 标签不再显示这个会话。当前会话也是它时订阅留给当前会话。 @param {SessionView} view */
export function releaseView(view) {
  const entry = sideViews.get(view.id);
  if (!entry || entry.view !== view || --entry.refs > 0) return;
  sideViews.delete(view.id);
  if (activeView.peek()?.id !== view.id) rpc("session.unsubscribe", { session_id: view.id }).catch(() => {});
}

/** 侧栏里开着的这个会话的视图，没开是 null。 @param {string} id */
export function sideView(id) {
  return sideViews.get(id)?.view ?? null;
}

/** @param {SessionView} view */
async function subscribe(view) {
  view.subscribing = true;
  try {
    const result = await rpc("session.subscribe", { session_id: view.id });
    view.subscribing = false;
    view.hydrate(result);
  } catch (error) {
    view.subscribing = false;
    view.loadError.value = /** @type {Error} */ (error).message;
    view.gone.value = /** @type {any} */ (error).code === SESSION_NOT_FOUND;
    view.loaded.value = true;
  }
  // 浏览器操作状态不在订阅快照里：查一次 status，这个会话在开浏览器才显示面板
  getJson("/api/browser/status")
    .then((status) => {
      if (activeView.peek() !== view) return;
      if (status?.enabled && status?.active_session === view.id) {
        view.browser.value = {
          session_id: status.active_session,
          url: status.tab?.url ?? null,
          title: status.tab?.title ?? null,
          state: status.paused ? "paused" : "attached",
        };
      }
    })
    .catch(() => {});
}

const ROUTE_PREFIX = "#/task/";

/** 地址栏里的任务：刷新回到同一任务，前进后退在任务间切换。 */
function routedSession() {
  const hash = location.hash;
  return hash.startsWith(ROUTE_PREFIX) ? decodeURIComponent(hash.slice(ROUTE_PREFIX.length)) : null;
}

/** @param {string|null} id */
function syncRoute(id) {
  if (routedSession() === id) return;
  history.pushState(null, "", id ? ROUTE_PREFIX + encodeURIComponent(id) : location.pathname + location.search);
}

/** 打开会话；`null` 回到草稿。 @param {string|null} id */
export async function openSession(id) {
  syncRoute(id);
  const previous = activeView.peek();
  if ((previous?.id ?? null) === id) return;
  // 侧栏标签还在显示的会话不退订
  if (previous && !sideViews.has(previous.id)) rpc("session.unsubscribe", { session_id: previous.id }).catch(() => {});
  const view = id ? new SessionView(id) : null;
  batch(() => {
    activeView.value = view;
    activeSessionId.value = id;
  });
  if (!view || !id) return;
  const row = sessions.peek().find((entry) => entry.id === id);
  if (row?.workspace) activeWorkspace.value = row.workspace;
  await subscribe(view);
  if (activeView.peek() !== view) return;
  if (view.workspace.peek()) activeWorkspace.value = view.workspace.peek();
  if (row?.unread) {
    patchRow(id, { unread: false });
    fetch(`/api/sessions/${encodeURIComponent(id)}`, {
      method: "PATCH",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ unread: false }),
    }).catch(() => {});
  }
}

/**
 * 新建会话并设为当前（草稿发出第一条消息时）。
 * @param {{workspace:string,mode:string,provider?:string,model?:string,effort?:string|null}} options
 */
export async function createSession(options) {
  const params = {
    workspace: options.workspace,
    mode: options.mode,
    provider: options.provider || undefined,
    model: options.model || undefined,
    effort: options.effort || undefined,
  };
  const { session_id: id } = await rpc("session.new", params);
  await openSession(id);
  refreshSessions();
  // 这次用的模式就是这个工作区「上一次」的权限：记下来，新建任务时沿用。
  setWorkspaceMode(options.workspace, options.mode);
  return /** @type {SessionView} */ (activeView.peek());
}

/** 按会话 id 把通知路由到当前视图和侧栏里开着的视图；断线重连后全部重新订阅。 */
export function startSessionRouting() {
  onNotification((method, params) => {
    const main = activeView.peek();
    const side = sideViews.get(params.session_id)?.view;
    // 当前会话恰好也开在侧栏里时是两个视图，各收一份
    for (const view of [main, side]) {
      if (view && view.id === params.session_id && !view.subscribing) view.apply(method, params);
    }
  });
  let first = true;
  onOpen(() => {
    if (first) {
      first = false;
      return;
    }
    const view = activeView.peek();
    if (view) subscribe(view);
    for (const entry of sideViews.values()) {
      if (entry.view !== view) subscribe(entry.view);
    }
  });
  addEventListener("popstate", () => openSession(routedSession()));
  openSession(routedSession());
}

/**
 * 这些条目里改过的文件（供每轮摘要、状态面板、命令面板的最近变更）。
 * `writes` 是成功改了几次，`turn` 是最后一次改动在第几轮（数到的用户消息条数）。
 * @param {Item[]} items
 */
export function changedFiles(items) {
  /** @type {Map<string,{path:string,added:number,removed:number,created:boolean,writes:number,turn:number}>} */
  const files = new Map();
  let turn = 0;
  for (const item of items) {
    if (item.kind === "user") turn++;
    if (item.kind !== "tool" || toolKind(item.name) !== "edit" || item.status.peek() !== "ok") continue;
    const input = item.input.peek();
    const path = input?.file_path ?? input?.path;
    if (typeof path !== "string") continue;
    // 后端算过整文件 diff 就用它；没有时（旧会话）按入参估算
    const diff = item.fileDiff.peek();
    const created = isWriteTool(item.name) && (!diff || diff.patch.startsWith("@@ -0,0 "));
    const entry = files.get(path) || { path, added: 0, removed: 0, created, writes: 0, turn };
    entry.writes++;
    entry.turn = turn;
    if (diff) {
      entry.added += diff.additions;
      entry.removed += diff.deletions;
    } else {
      const edits = Array.isArray(input?.edits) ? input.edits : [input];
      for (const edit of edits) {
        entry.added += lines(edit?.new_string ?? edit?.content);
        entry.removed += lines(edit?.old_string);
      }
    }
    files.set(path, entry);
  }
  return [...files.values()];
}

/** @param {unknown} text */
function lines(text) {
  if (typeof text !== "string" || !text) return 0;
  return text.split("\n").length - (text.endsWith("\n") ? 1 : 0);
}
