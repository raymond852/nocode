// @ts-check
// 斜杠命令：命令表和路由都在服务端（core `slash`），这里只执行路由结果。
import { t } from "../core/i18n.js";
import { setLocale } from "../core/i18n.js";
import { rpc } from "../core/rpc.js";
import { refreshSessions } from "../core/store.js";
import { toast } from "../core/ui.js";
import { openSession } from "../chat/model.js";
import { selectModel, setEffort, setMode } from "./pickers.js";

/** session.compact 在已有压缩在跑或在排时的错误码。 */
const AGENT_BUSY = -32003;

/** 服务端只给英文说明，常用的内置命令用界面语言。 */
const BUILTIN_TEXT = /** @type {Record<string,{description:string,hint:string}>} */ ({
  compact: { description: "slash.compact", hint: "slash.compactHint" },
  goal: { description: "slash.goal", hint: "slash.goalHint" },
  init: { description: "slash.init", hint: "slash.initHint" },
});

/**
 * `/` 面板的命令：内置命令和自定义命令。`/goal` 随普通提交由服务端识别，不在路由表里；辅助对话不能设目标，不列。
 * @param {string} workspace @param {string|null} sessionId @param {boolean} [sideChat]
 * @returns {Promise<{name:string,description:string,hint?:string,source:string}[]>}
 */
export async function loadCommands(workspace, sessionId, sideChat = false) {
  /** @type {any[]} */
  let commands = [];
  try {
    const result = await rpc("slash.list", sessionId ? { session_id: sessionId } : { workspace });
    commands = result.commands || [];
  } catch {
    commands = [];
  }
  if (sideChat) commands = commands.filter((command) => command.name !== "goal");
  else if (!commands.some((command) => command.name === "goal")) {
    commands = [{ name: "goal", description: "", inputHint: "", source: "builtin" }, ...commands];
  }
  return commands.map((command) => {
    const local = command.source === "builtin" ? BUILTIN_TEXT[command.name] : undefined;
    return {
      name: command.name,
      description: local ? t(local.description) : command.description,
      hint: local ? t(local.hint) : command.inputHint || undefined,
      source: command.source,
    };
  });
}

/** 命令的文字结果：有会话时进时间线，新任务里弹出。 @param {any} view @param {string} text */
function show(view, text) {
  if (view) view.pushMarker("notice", { message: text });
  else toast(text);
}

/** @param {any} view @param {string|null|undefined} instructions */
function compact(view, instructions) {
  if (!view) {
    toast(t("slash.compactNoSession"), "error");
    return;
  }
  rpc("session.compact", { session_id: view.id, instructions: instructions || undefined })
    .then((result) => {
      if (result?.status === "queued") toast(t("slash.compactQueued"));
    })
    .catch((error) => toast(error.code === AGENT_BUSY ? t("slash.compactDuplicate") : error.message, "error"));
}

/**
 * 处理以 `/` 开头的输入。返回 true 表示已消费；false 时按普通消息发送。命令失败时抛错，输入框恢复原文。
 * @param {string} text
 * @param {{view:any,hasAttachments:boolean,workspace:string,send:(text:string)=>Promise<void>,pick:(picker:any)=>void}} ctx
 */
export async function dispatchSlash(text, ctx) {
  const { action } = await rpc("slash.route", {
    session_id: ctx.view?.id,
    workspace: ctx.view ? undefined : ctx.workspace,
    text,
    has_attachments: ctx.hasAttachments,
  });
  if (!action) return false;
  switch (action.kind) {
    case "submit":
      await ctx.send(action.prompt);
      return true;
    case "reply":
    case "mcpChanged":
      show(ctx.view, action.text);
      return true;
    case "rewound":
      toast(action.text);
      return true;
    case "failed":
      throw new Error(action.message);
    case "compact":
      compact(ctx.view, action.instructions);
      return true;
    case "newSession":
      await openSession(null);
      return true;
    case "resumeSession":
      await openSession(action.sessionId);
      return true;
    case "forked":
      refreshSessions();
      await openSession(action.sessionId);
      toast(action.text);
      return true;
    case "pickSession":
      ctx.pick(action.picker);
      return true;
    case "setMode":
      await setMode(action.mode, ctx.view);
      return true;
    case "setModel":
      await selectModel({ provider: action.provider, model: action.model }, ctx.view);
      if (action.effort) await setEffort(action.effort, ctx.view);
      return true;
    case "setEffort":
      await setEffort(action.level, ctx.view);
      return true;
    case "setLocale":
      setLocale(action.locale === "auto" ? "system" : action.locale);
      return true;
    default:
      return false;
  }
}
