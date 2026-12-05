// @ts-check
// 工作区文件变化：服务端监听当前工作区（`workspace.watch`），外部改了文件、在终端里跑了 git，
// 文件树、Git 面板和预览都跟着刷新。监听不到子目录时（Linux、监听失败）靠工具结束后的刷新兜底。
import { effect, signal } from "@preact/signals";
import { onNotification, onOpen, rpc } from "../core/rpc.js";
import { activeWorkspace } from "../core/store.js";

/** 每次可能改动文件时加一。 */
export const fsRevision = signal(0);

let timer = 0;

function bump() {
  clearTimeout(timer);
  timer = window.setTimeout(() => {
    fsRevision.value += 1;
  }, 300);
}

/** 要监听的工作区，切换时同步记下。 */
let target = "";
/** 服务端递归监听着它：子目录里的改动也会通知。 */
let recursive = false;

let chain = Promise.resolve();

/** 订阅一个一个按顺序发：IPC 不保证先发的先到，后切的工作区不能被先切的盖掉。 @param {()=>Promise<void>} step */
function serial(step) {
  chain = chain.then(step).catch(() => {});
}

/** 让服务端看 `target`（会换掉这条连接原来看的）；没有工作区时退订 `previous`。 @param {string} [previous] */
function sync(previous = "") {
  const workspace = target;
  recursive = false;
  serial(async () => {
    if (!workspace) {
      if (previous) await rpc("workspace.unwatch", { workspace: previous });
      return;
    }
    const result = await rpc("workspace.watch", { workspace });
    if (target === workspace) recursive = result?.recursive === true;
  });
}

export function startWatch() {
  onNotification((method, params) => {
    if (method === "workspace.changed") {
      // 服务端已经防抖过；切走之前发出的不算
      if (params.workspace !== activeWorkspace.peek()) return;
      clearTimeout(timer);
      fsRevision.value += 1;
      return;
    }
    if ((method === "tool.finished" || method === "turn.completed") && !recursive) bump();
  });
  // 重连后服务端那边是一条新连接
  onOpen(() => sync());
  effect(() => {
    const workspace = activeWorkspace.value;
    if (workspace === target) return;
    const previous = target;
    target = workspace;
    sync(previous);
  });
}
