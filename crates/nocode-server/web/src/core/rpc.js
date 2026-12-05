// @ts-check
// JSON-RPC：桌面端走 Tauri IPC（进程内），浏览器调试走 WebSocket。
// 两条传输导出同一组 API：rpc / onNotification / onOpen / onBinary / sendBinary / startRpc。
import { signal } from "@preact/signals";
import { fromBase64, toBase64 } from "./base64.js";

/** @type {import("@preact/signals").Signal<"connecting"|"open"|"closed">} */
export const connection = signal("connecting");

const RECONNECT_MS = 1500;

/** @returns {any} */
function tauri() {
  return /** @type {any} */ (window).__TAURI__ ?? null;
}

const ipc = !!tauri()?.core?.invoke;

/** @type {WebSocket|null} */
let ws = null;
let nextId = 1;
/** @type {Map<number,{resolve:(v:any)=>void,reject:(e:Error)=>void}>} */
const pending = new Map();
/** @type {Set<(method:string,params:any)=>void>} */
const listeners = new Set();
/** @type {Set<()=>void>} */
const openListeners = new Set();
/** @type {Set<(id:number,bytes:Uint8Array)=>void>} */
const binaryListeners = new Set();
/** @type {Array<()=>void>} */
let waitingForOpen = [];

class RpcError extends Error {
  /** @param {{code?:number,message?:string}} e */
  constructor(e) {
    super(e.message || "request failed");
    this.code = e.code;
  }
}

/** 一条出站信封：响应按 id 兑现，通知按方法分发。 @param {any} env */
function dispatch(env) {
  if (env.method === undefined) {
    const entry = pending.get(env.id);
    if (!entry) return;
    pending.delete(env.id);
    if (env.error) entry.reject(new RpcError(env.error));
    else entry.resolve(env.result);
    return;
  }
  listeners.forEach((fn) => fn(env.method, env.params || {}));
}

function markOpen() {
  connection.value = "open";
  const waiting = waitingForOpen;
  waitingForOpen = [];
  waiting.forEach((run) => run());
  openListeners.forEach((fn) => fn());
}

/** @returns {Promise<void>} */
function opened() {
  if (connection.value === "open") return Promise.resolve();
  return new Promise((resolve) => waitingForOpen.push(resolve));
}

// ---------- Tauri IPC 传输（桌面） ----------

function startIpc() {
  const shell = tauri();
  const ready = [
    shell.event.listen("nocode:rpc", (/** @type {{payload:any}} */ event) =>
      dispatch(event.payload)
    ),
    shell.event.listen(
      "nocode:terminal",
      (/** @type {{payload:{id:number,data:string}}} */ event) => {
        const bytes = fromBase64(event.payload.data);
        binaryListeners.forEach((fn) => fn(event.payload.id, bytes));
      }
    ),
  ];
  Promise.all(ready).then(markOpen).catch((error) => {
    connection.value = "closed";
    console.error("[rpc] ipc listener failed", error);
  });
}

/** @param {string} method @param {any} params @returns {Promise<any>} */
async function rpcIpc(method, params) {
  await opened();
  const id = nextId++;
  const result = new Promise((resolve, reject) => pending.set(id, { resolve, reject }));
  tauri()
    .core.invoke("desktop_rpc_send", {
      envelope: { jsonrpc: "2.0", id, method, params },
    })
    .catch((error) => {
      const entry = pending.get(id);
      if (!entry) return;
      pending.delete(id);
      entry.reject(new RpcError({ message: String(error) }));
    });
  return result;
}

// ---------- WebSocket 传输（浏览器调试） ----------

function connect() {
  const scheme = location.protocol === "https:" ? "wss" : "ws";
  const socket = new WebSocket(`${scheme}://${location.host}/ws`);
  socket.binaryType = "arraybuffer";
  ws = socket;
  connection.value = "connecting";
  socket.onopen = markOpen;
  socket.onmessage = (event) => {
    if (event.data instanceof ArrayBuffer) {
      const view = new DataView(event.data);
      if (event.data.byteLength < 4) return;
      const id = view.getUint32(0);
      const bytes = new Uint8Array(event.data, 4);
      binaryListeners.forEach((fn) => fn(id, bytes));
      return;
    }
    dispatch(JSON.parse(event.data));
  };
  socket.onclose = () => {
    connection.value = "closed";
    for (const entry of pending.values()) entry.reject(new RpcError({ message: "connection closed" }));
    pending.clear();
    setTimeout(connect, RECONNECT_MS);
  };
}

/** @returns {Promise<WebSocket>} */
function openedSocket() {
  if (ws && ws.readyState === WebSocket.OPEN) return Promise.resolve(ws);
  return new Promise((resolve) => waitingForOpen.push(() => resolve(/** @type {WebSocket} */ (ws))));
}

/** @param {string} method @param {any} params @returns {Promise<any>} */
async function rpcWs(method, params) {
  const socket = await openedSocket();
  const id = nextId++;
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject });
    socket.send(JSON.stringify({ jsonrpc: "2.0", id, method, params }));
  });
}

// ---------- 导出 ----------

/**
 * @param {string} method
 * @param {any} [params]
 * @returns {Promise<any>}
 */
export async function rpc(method, params = {}) {
  return ipc ? rpcIpc(method, params) : rpcWs(method, params);
}

/**
 * @param {(method:string,params:any)=>void} fn
 * @returns {()=>void}
 */
export function onNotification(fn) {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

/** 每次（重新）连上时调用：重新订阅、刷新状态。 @param {()=>void} fn */
export function onOpen(fn) {
  openListeners.add(fn);
  return () => openListeners.delete(fn);
}

/** @param {(id:number,bytes:Uint8Array)=>void} fn */
export function onBinary(fn) {
  binaryListeners.add(fn);
  return () => binaryListeners.delete(fn);
}

/** 发给终端：4 字节大端 id + 负载。 @param {number} id @param {Uint8Array} bytes */
export function sendBinary(id, bytes) {
  const frame = new Uint8Array(4 + bytes.length);
  new DataView(frame.buffer).setUint32(0, id);
  frame.set(bytes, 4);
  if (ipc) {
    tauri().core.invoke("desktop_terminal_input", { frame: toBase64(frame) }).catch(() => {});
    return;
  }
  if (!ws || ws.readyState !== WebSocket.OPEN) return;
  ws.send(frame);
}

export function startRpc() {
  if (ipc) startIpc();
  else connect();
}
