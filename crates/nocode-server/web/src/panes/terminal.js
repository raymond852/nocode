// @ts-check
// 底部终端：多标签 PTY，xterm 按需加载。PTY 在服务端存活，切工作区或刷新后重新附着。
import { signal } from "@preact/signals";
import { useEffect, useRef } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { onBinary, onNotification, onOpen, rpc, sendBinary } from "../core/rpc.js";
import { activeWorkspace, prefs, setPrefs } from "../core/store.js";
import { toast } from "../core/ui.js";

/** @typedef {{id:number,cwd:string,shell:string,exit_code:number|null,windows_pty?:{backend:string,buildNumber?:number}|null,font_family?:string|null,theme?:Record<string,string>|null}} TerminalInfo */

const terminals = signal(/** @type {TerminalInfo[]} */ ([]));
const activeTerminal = signal(/** @type {number|null} */ (null));

/** @type {Map<number,{term:any,fit:any,host:HTMLDivElement}>} */
const hosts = new Map();
/** @type {Map<number,Uint8Array[]>} */
const earlyFrames = new Map();

let loaded = /** @type {Promise<void>|null} */ (null);

/** @param {string} src */
function loadScript(src) {
  return new Promise((resolve, reject) => {
    const script = document.createElement("script");
    script.src = src;
    script.onload = resolve;
    script.onerror = () => reject(new Error(`failed to load ${src}`));
    document.head.appendChild(script);
  });
}

function loadXterm() {
  if (!loaded) {
    const link = document.createElement("link");
    link.rel = "stylesheet";
    link.href = "vendor/xterm/xterm.css";
    document.head.appendChild(link);
    loaded = loadScript("vendor/xterm/xterm.js").then(() => /** @type {Promise<any>} */ (loadScript("vendor/xterm/addon-fit.js")));
  }
  return loaded;
}

function cssVar(/** @type {string} */ name) {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
}

/** @param {number} id */
async function ensureHost(id) {
  const existing = hosts.get(id);
  if (existing) return existing;
  await loadXterm();
  const g = /** @type {any} */ (globalThis);
  const Terminal = g.Terminal?.Terminal ?? g.Terminal;
  const FitAddon = g.FitAddon?.FitAddon ?? g.FitAddon;
  const info = terminals.peek().find((entry) => entry.id === id);
  const term = new Terminal({
    cursorBlink: true,
    // 字体和 ANSI 配色开终端时由服务端定（设置里的终端字体 → 系统终端 Profile）；背景、前景、光标跟着应用主题
    fontFamily: info?.font_family || cssVar("--font-mono"),
    fontSize: prefs.peek().terminalFontSize || 12,
    theme: {
      ...info?.theme,
      background: cssVar("--color-panel"),
      foreground: cssVar("--color-foreground"),
      cursor: cssVar("--color-foreground"),
    },
    windowsPty: info?.windows_pty ?? undefined,
  });
  const fit = new FitAddon();
  term.loadAddon(fit);
  const host = document.createElement("div");
  host.className = "term-host";
  const encoder = new TextEncoder();
  term.onData((/** @type {string} */ data) => sendBinary(id, encoder.encode(data)));
  term.onBinary((/** @type {string} */ data) => sendBinary(id, Uint8Array.from(data, (c) => c.charCodeAt(0))));
  term.onResize((/** @type {{cols:number,rows:number}} */ size) => {
    rpc("terminal.resize", { id, cols: size.cols, rows: size.rows }).catch(() => {});
  });
  const entry = { term, fit, host };
  hosts.set(id, entry);
  for (const frame of earlyFrames.get(id) || []) term.write(frame);
  earlyFrames.delete(id);
  return entry;
}

async function newTerminal() {
  try {
    const info = await rpc("terminal.create", { cwd: activeWorkspace.peek(), cols: 80, rows: 24 });
    terminals.value = [...terminals.peek(), info];
    activeTerminal.value = info.id;
  } catch (error) {
    toast(t("terminal.failed", { error: /** @type {Error} */ (error).message }), "error");
  }
}

/** @param {number} id */
async function closeTerminal(id) {
  await rpc("terminal.close", { id }).catch(() => {});
  hosts.get(id)?.term.dispose();
  hosts.get(id)?.host.remove();
  hosts.delete(id);
  terminals.value = terminals.peek().filter((entry) => entry.id !== id);
  if (activeTerminal.peek() === id) activeTerminal.value = terminals.peek()[0]?.id ?? null;
}

async function syncTerminals() {
  try {
    const { terminals: list } = await rpc("terminal.list");
    terminals.value = list;
    for (const info of list) {
      if (info.exit_code === null || info.exit_code === undefined) await rpc("terminal.attach", { id: info.id });
    }
    if (!list.some((/** @type {TerminalInfo} */ entry) => entry.id === activeTerminal.peek())) {
      activeTerminal.value = list[0]?.id ?? null;
    }
  } catch {
    // 下次连上再试
  }
}

export function startTerminals() {
  onBinary((id, bytes) => {
    const entry = hosts.get(id);
    if (entry) entry.term.write(bytes.slice());
    else earlyFrames.set(id, [...(earlyFrames.get(id) || []), bytes.slice()]);
  });
  onNotification((method, params) => {
    if (method !== "terminal.exit") return;
    terminals.value = terminals.peek().map((entry) => (entry.id === params.id ? { ...entry, exit_code: params.code ?? 0 } : entry));
    hosts.get(params.id)?.term.write(`\r\n\x1b[2m${t("terminal.exited", { code: params.code ?? 0 })}\x1b[0m\r\n`);
  });
  onOpen(syncTerminals);
}

export function toggleTerminal() {
  const open = !prefs.peek().terminalOpen;
  setPrefs({ terminalOpen: open });
  if (open && !terminals.peek().length) newTerminal();
}

/** @param {{id:number}} props */
function TerminalView({ id }) {
  const mount = useRef(/** @type {HTMLDivElement|null} */ (null));
  useEffect(() => {
    let live = true;
    /** @type {ResizeObserver|null} */
    let observer = null;
    ensureHost(id).then(
      ({ term, fit, host }) => {
        if (!live || !mount.current) return;
        mount.current.appendChild(host);
        if (!term.element) term.open(host);
        const refit = () => {
          if (mount.current?.offsetWidth) fit.fit();
        };
        refit();
        term.focus();
        observer = new ResizeObserver(refit);
        observer.observe(mount.current);
      },
      (error) => toast(t("terminal.failed", { error: error.message }), "error"),
    );
    return () => {
      live = false;
      observer?.disconnect();
    };
  }, [id]);
  return html`<div class="term-mount" ref=${mount}></div>`;
}

export function TerminalPanel() {
  if (!prefs.value.terminalOpen) return null;
  const active = activeTerminal.value;
  return html`<div class="terminal-panel" style=${{ height: `${prefs.value.terminalHeight}px` }}>
    <div class="term-tabs" role="tablist">
      ${terminals.value.map(
        (entry, index) => html`<div key=${entry.id} class=${"term-tab" + (entry.id === active ? " active" : "")} role="tab" aria-selected=${entry.id === active}>
          <button onClick=${() => (activeTerminal.value = entry.id)}>
            <${Icon} name="terminal" />${(entry.shell || "").split("/").pop() || t("terminal.title")} ${index + 1}
          </button>
          <button class="term-close" aria-label=${t("terminal.close")} onClick=${() => closeTerminal(entry.id)}><${Icon} name="x" /></button>
        </div>`,
      )}
      <button class="icon-btn" aria-label=${t("terminal.new")} title=${t("terminal.new")} onClick=${newTerminal}><${Icon} name="plus" /></button>
      <span class="spacer"></span>
      <button class="icon-btn" aria-label=${t("common.close")} onClick=${toggleTerminal}><${Icon} name="x" /></button>
    </div>
    ${active !== null ? html`<${TerminalView} key=${active} id=${active} />` : html`<div class="pane-hint">${t("terminal.none")}</div>`}
  </div>`;
}
