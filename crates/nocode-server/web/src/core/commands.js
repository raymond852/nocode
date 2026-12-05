// @ts-check
// 全局命令表：快捷键与命令面板共用同一批动作。绑定取自原版 shortcutCommands。
import { signal } from "@preact/signals";
import { t } from "./i18n.js";

/**
 * @typedef {{id:string,keys:string[],run:()=>void,title?:()=>string,hidden?:boolean}} Command
 */

export const commandCenter = signal(/** @type {{scope:string}|null} */ (null));
export const taskSearchOpen = signal(false);
export const findOpen = signal(false);

/** @type {Command[]} */
const commands = [];

/** @param {Command[]} entries */
export function registerCommands(entries) {
  commands.push(...entries);
}

export function listCommands() {
  return commands.filter((command) => !command.hidden);
}

const IS_APPLE = /Mac|iPhone|iPad/.test(navigator.platform);

/** @param {string} binding @param {KeyboardEvent} e */
function matches(binding, e) {
  const tokens = binding.split("+");
  const key = tokens[tokens.length - 1];
  const mods = new Set(tokens.slice(0, -1));
  const wantMeta = mods.has("CmdOrCtrl") && IS_APPLE;
  const wantCtrl = mods.has("Ctrl") || (mods.has("CmdOrCtrl") && !IS_APPLE);
  if (e.metaKey !== wantMeta || e.ctrlKey !== wantCtrl) return false;
  if (e.altKey !== mods.has("Alt") || e.shiftKey !== mods.has("Shift")) return false;
  const pressed = e.key.length === 1 ? e.key.toLowerCase() : e.key;
  if (pressed === key) return true;
  // Shift 或 Alt 会改变 e.key（`[` → `{`、`b` → `∫`），退回物理键位
  const code = /^Key([A-Z])$/.exec(e.code)?.[1]?.toLowerCase();
  if (code === key) return true;
  return (e.code === "BracketLeft" && key === "[") || (e.code === "BracketRight" && key === "]");
}

/** @param {string} binding */
export function formatBinding(binding) {
  return binding
    .split("+")
    .map((token) => {
      if (token === "CmdOrCtrl") return IS_APPLE ? "⌘" : "Ctrl+";
      if (token === "Ctrl") return IS_APPLE ? "⌃" : "Ctrl+";
      if (token === "Shift") return IS_APPLE ? "⇧" : "Shift+";
      if (token === "Alt") return IS_APPLE ? "⌥" : "Alt+";
      return token.length === 1 ? token.toUpperCase() : token;
    })
    .join("");
}

/** 命令的第一个快捷键（按平台写法），没有绑定时为空串。 @param {string} id */
export function commandShortcut(id) {
  const binding = commands.find((command) => command.id === id)?.keys[0];
  return binding ? formatBinding(binding) : "";
}

/** @param {string} id */
export function commandTitle(id) {
  return t(`command.${id}`);
}

export function startShortcuts() {
  // capture：xterm 和输入框不吞掉全局快捷键
  window.addEventListener(
    "keydown",
    (e) => {
      if (e.isComposing || e.keyCode === 229) return;
      for (const command of commands) {
        if (command.keys.some((binding) => matches(binding, e))) {
          e.preventDefault();
          e.stopPropagation();
          command.run();
          return;
        }
      }
    },
    true,
  );
}
