// @ts-check
// 命令面板（Cmd+K）、任务搜索、任务内查找。
import { useEffect, useMemo, useRef, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { getJson, query } from "../core/api.js";
import { commandCenter, commandTitle, formatBinding, listCommands, taskSearchOpen } from "../core/commands.js";
import { activeSessionId, activeWorkspace, sessionTitle, sessions } from "../core/store.js";
import { isComposing, relativeTime } from "../core/ui.js";
import { activeView, changedFiles, openSession } from "../chat/model.js";
import { relativeTo } from "./git.js";
import { openFile } from "./links.js";

const SCOPES = ["all", "commands", "conversations", "files"];
/** 查询以这些字符开头时直接切到对应范围（原版 `resolveQueryScope`）。 @type {Record<string,string>} */
const PREFIX_SCOPES = { ">": "commands", "#": "conversations", "@": "files" };
/** @type {Record<string,string>} */
const SCOPE_PREFIXES = { commands: ">", conversations: "#", files: "@" };
/** 选中哪类结果就按哪个范围记进历史。 @type {Record<string,string>} */
const RESULT_SCOPES = { command: "commands", session: "conversations", file: "files" };
/** 「全部」里任务、文件、最近变更、最近任务各露几条（原版 `COMMAND_CENTER_SECTION_LIMIT`）。 */
const SECTION_LIMIT = 3;
const FILE_LIMIT = 80;
const HISTORY_KEY_PREFIX = "nocode-command-center-search-history:";
const HISTORY_LIMIT = 20;
/** 历史多于这些条才给展开按钮；收起时只露一行。 */
const HISTORY_COLLAPSED = 6;

/** @typedef {{query:string,scope:string,updatedAt:number}} HistoryEntry */

/** 搜索历史按工作区分开存（原版 `commandCenterSearchHistory.ts`）。 @param {string} workspace @returns {HistoryEntry[]} */
function readHistory(workspace) {
  try {
    const parsed = JSON.parse(localStorage.getItem(HISTORY_KEY_PREFIX + workspace) || "[]");
    if (!Array.isArray(parsed)) return [];
    return parsed
      .filter((entry) => typeof entry?.query === "string" && typeof entry.updatedAt === "number" && SCOPES.includes(entry.scope))
      .slice(0, HISTORY_LIMIT);
  } catch {
    return [];
  }
}

/** @param {string} workspace @param {HistoryEntry[]} entries */
function writeHistory(workspace, entries) {
  try {
    localStorage.setItem(HISTORY_KEY_PREFIX + workspace, JSON.stringify(entries.slice(0, HISTORY_LIMIT)));
  } catch {
    // 历史只是快捷入口，存不了不影响面板
  }
}

/** 选中结果时记一笔；同一查询（不分大小写）只留最新的一条。 @param {string} workspace @param {string} text @param {string} scope */
function pushHistory(workspace, text, scope) {
  const entry = text.trim();
  if (!entry || entry in PREFIX_SCOPES) return;
  const lower = entry.toLocaleLowerCase();
  const rest = readHistory(workspace).filter((item) => item.query.toLocaleLowerCase() !== lower);
  writeHistory(workspace, [{ query: entry, scope, updatedAt: Date.now() }, ...rest]);
}

/** 每个空格分开的词都要出现（原版 `matchesCommand`）。 @param {string} text @param {string} needle */
function matches(text, needle) {
  const haystack = text.toLocaleLowerCase();
  return needle
    .toLocaleLowerCase()
    .split(/\s+/)
    .every((part) => haystack.includes(part));
}

/** 当前任务改过的文件：最近一轮的在前，再按改动次数、路径（原版 `compareRecentChangedFiles`）。 */
function recentChanges() {
  const view = activeView.peek();
  if (!view) return [];
  const root = view.workspace.peek();
  return changedFiles(view.items.peek())
    .sort((a, b) => b.turn - a.turn || b.writes - a.writes || a.path.localeCompare(b.path))
    .map((file) => ({
      key: `d:${file.path}`,
      type: "change",
      path: file.path,
      title: root ? relativeTo(root, file.path) : file.path,
      icon: "file-diff",
      added: file.added,
      removed: file.removed,
    }));
}

/** @param {import("../core/store.js").SessionRow} row */
function sessionItem(row) {
  return { key: `s:${row.id}`, type: "session", id: row.id, title: sessionTitle(row), icon: "messages-square", hint: relativeTime(row.updated_at_ms) };
}

/** 当前工作区最近更新的任务，不含正开着的这个（原版 `recentTaskRows`）。 @param {string} workspace */
function recentTasks(workspace) {
  const current = activeSessionId.peek();
  return sessions
    .peek()
    .filter((row) => !row.archived && row.id !== current && (!workspace || row.workspace === workspace))
    .sort((a, b) => (b.updated_at_ms || 0) - (a.updated_at_ms || 0))
    .map(sessionItem);
}

/** @param {any} item */
function run(item) {
  if (item.type === "command") listCommands().find((command) => command.id === item.id)?.run();
  else if (item.type === "session") openSession(item.id);
  else if (item.type === "file" || item.type === "change") openFile(item.path);
}

export function CommandCenter() {
  const state = commandCenter.value;
  if (!state) return null;
  return html`<${CommandCenterDialog} initialScope=${state.scope} />`;
}

/** @param {{initialScope:string}} props */
function CommandCenterDialog({ initialScope }) {
  const workspace = activeWorkspace.peek() || "";
  const [manualScope, setManualScope] = useState(initialScope);
  const [raw, setRaw] = useState("");
  const [files, setFiles] = useState(/** @type {any[]} */ ([]));
  const [selected, setSelected] = useState(0);
  const [expanded, setExpanded] = useState(/** @type {Set<string>} */ (new Set()));
  const [history, setHistory] = useState(() => readHistory(workspace));
  const [historyOpen, setHistoryOpen] = useState(false);
  const input = useRef(/** @type {HTMLInputElement|null} */ (null));
  const close = () => {
    commandCenter.value = null;
  };
  useEffect(() => {
    input.current?.focus();
  }, []);
  // 开头的 `>` `#` `@` 优先于手选的范围
  const trimmed = raw.trimStart();
  const prefixScope = PREFIX_SCOPES[trimmed[0]];
  const scope = prefixScope || manualScope;
  const text = (prefixScope ? trimmed.slice(1) : raw).trim();
  useEffect(() => setExpanded(new Set()), [scope, text]);
  useEffect(() => {
    if (!text || (scope !== "all" && scope !== "files")) {
      setFiles([]);
      return;
    }
    let live = true;
    const timer = setTimeout(() => {
      getJson(`/api/workspace/files?${query({ workspace, q: text, limit: FILE_LIMIT })}`).then(
        (data) => live && setFiles((data.entries || []).filter((/** @type {any} */ entry) => !entry.is_dir)),
        () => live && setFiles([]),
      );
    }, 120);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [text, scope]);
  const items = useMemo(() => {
    /** @type {any[]} */
    const list = [];
    /** 一段结果；`more` 时「全部」里只露几条，下面跟一行「查看更多结果」。 @param {string} group @param {any[]} rows @param {string} [more] */
    const section = (group, rows, more) => {
      const shown = more && !expanded.has(more) ? rows.slice(0, SECTION_LIMIT) : rows;
      for (const row of shown) list.push({ ...row, group });
      if (more && shown.length < rows.length) {
        list.push({ key: `more:${more}`, type: "more", section: more, title: t("palette.moreResults"), icon: "chevron-down", group });
      }
    };
    const commands = () =>
      listCommands().flatMap((command) => {
        const title = commandTitle(command.id);
        if (text && !matches(title, text)) return [];
        const hint = command.keys[0] ? formatBinding(command.keys[0]) : "";
        return [{ key: `c:${command.id}`, type: "command", id: command.id, title, icon: "zap", hint }];
      });
    if (!text) {
      if (scope === "all") {
        section(t("palette.recentChanges"), recentChanges().slice(0, SECTION_LIMIT));
        section(t("palette.recentTasks"), recentTasks(workspace).slice(0, SECTION_LIMIT));
      }
      if (scope === "conversations") section(t("palette.recentTasks"), recentTasks(workspace));
      if (scope === "files") section(t("palette.recentChanges"), recentChanges());
      if (scope === "all" || scope === "commands") section(t("palette.quickActions"), commands());
      return list;
    }
    const limited = scope === "all";
    if (scope === "all" || scope === "commands") section(t("palette.quickActions"), commands());
    if (scope === "all" || scope === "conversations") {
      const rows = sessions.peek().filter((row) => !row.archived && matches(sessionTitle(row), text));
      section(t("palette.conversations"), rows.map(sessionItem), limited ? "conversations" : undefined);
    }
    const fileRows = files.map((entry) => ({ key: `f:${entry.path}`, type: "file", path: entry.path, title: entry.path, icon: "file" }));
    section(t("palette.files"), fileRows, limited ? "files" : undefined);
    return list;
  }, [scope, text, files, expanded]);
  const empty = text || scope === "all" || scope === "commands" ? "palette.none" : scope === "files" ? "palette.noRecentChanges" : "palette.noRecentTasks";
  const changeScope = (/** @type {string} */ next) => {
    setManualScope(next);
    // 手动换范围时去掉前缀，不然前缀会把范围又改回去
    if (prefixScope) setRaw(text);
    setSelected(0);
  };
  const choose = (/** @type {any} */ item) => {
    if (item.type === "more") {
      setExpanded((current) => new Set(current).add(item.section));
      return;
    }
    // 只记搜过之后选中的结果（原版 `rememberSearch`）；最近变更、最近任务不算搜索
    if (text && RESULT_SCOPES[item.type]) pushHistory(workspace, text, RESULT_SCOPES[item.type]);
    close();
    run(item);
  };
  const pickHistory = (/** @type {HistoryEntry} */ entry) => {
    setManualScope(entry.scope);
    setRaw(`${SCOPE_PREFIXES[entry.scope] || ""}${entry.query}`);
    setSelected(0);
    input.current?.focus();
  };
  const clearHistory = () => {
    writeHistory(workspace, []);
    setHistory([]);
    input.current?.focus();
  };
  const list = useRef(/** @type {HTMLDivElement|null} */ (null));
  useEffect(() => {
    list.current?.querySelector(".selected")?.scrollIntoView({ block: "nearest" });
  }, [selected]);
  /** @type {string|null} */
  let group = null;
  return html`<div class="backdrop top" onMouseDown=${(/** @type {MouseEvent} */ e) => e.target === e.currentTarget && close()}>
    <div class="palette" role="dialog" aria-modal="true" aria-label=${t("command.openCommandCenter")}>
      <input
        ref=${input}
        type="text"
        role="combobox"
        aria-expanded="true"
        placeholder=${t("palette.placeholder")}
        value=${raw}
        onInput=${(/** @type {any} */ e) => {
          setRaw(e.currentTarget.value);
          setSelected(0);
        }}
        onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
          if (isComposing(e)) return;
          if (e.key === "Escape") close();
          else if (e.key === "ArrowDown") {
            e.preventDefault();
            setSelected(Math.min(selected + 1, items.length - 1));
          } else if (e.key === "ArrowUp") {
            e.preventDefault();
            setSelected(Math.max(selected - 1, 0));
          } else if (e.key === "Enter" && items[selected]) choose(items[selected]);
          else if (e.key === "Tab") {
            e.preventDefault();
            changeScope(SCOPES[(SCOPES.indexOf(scope) + (e.shiftKey ? SCOPES.length - 1 : 1)) % SCOPES.length]);
          }
        }}
      />
      <div class="palette-scopes" role="tablist" aria-label=${t("palette.scopeTabs")}>
        ${SCOPES.map(
          (name) => html`<button role="tab" aria-selected=${scope === name} class=${scope === name ? "active" : ""} onClick=${() => changeScope(name)}>
            ${t(`palette.${name}`)}
          </button>`,
        )}
      </div>
      <div class="palette-list" ref=${list} role="listbox">
        ${items.length
          ? items.map((item, index) => {
              const header = item.group !== group ? item.group : null;
              group = item.group;
              return html`${header ? html`<div class="cm-group-title">${header}</div>` : null}
                <button
                  key=${item.key}
                  role="option"
                  aria-selected=${index === selected}
                  class=${"palette-item" + (item.type === "more" ? " more" : "") + (index === selected ? " selected" : "")}
                  onClick=${() => choose(item)}
                  onMouseMove=${() => index !== selected && setSelected(index)}
                >
                  <${Icon} name=${item.icon} />
                  <span class="palette-title">${item.title}</span>
                  ${item.type === "change"
                    ? html`<span class="palette-hint stats"><span class="add">+${item.added}</span> <span class="del">-${item.removed}</span></span>`
                    : item.hint
                      ? html`<span class="palette-hint">${item.hint}</span>`
                      : null}
                </button>`;
            })
          : html`<div class="cm-empty">${t(empty)}</div>`}
      </div>
      ${!text && history.length
        ? html`<div class="palette-history">
            <div class="palette-history-head">
              <span>${t("palette.history")}</span>
              <button class="icon-btn" title=${t("palette.clearHistory")} aria-label=${t("palette.clearHistory")} onClick=${clearHistory}>
                <${Icon} name="trash" />
              </button>
            </div>
            <div class=${"palette-chips" + (historyOpen ? " open" : "")}>
              ${history.map(
                (entry) => html`<button key=${`${entry.scope}:${entry.query}`} class="palette-chip" title=${entry.query} onClick=${() => pickHistory(entry)}>
                  ${SCOPE_PREFIXES[entry.scope] ? html`<span class="palette-chip-scope">${SCOPE_PREFIXES[entry.scope]}</span>` : null}
                  <span class="palette-chip-text">${entry.query}</span>
                </button>`,
              )}
              ${history.length > HISTORY_COLLAPSED
                ? html`<button
                    class=${"icon-btn palette-chips-toggle" + (historyOpen ? " open" : "")}
                    aria-label=${t(historyOpen ? "palette.collapseHistory" : "palette.expandHistory")}
                    aria-expanded=${historyOpen}
                    onClick=${() => setHistoryOpen(!historyOpen)}
                  >
                    <${Icon} name="chevron-down" />
                  </button>`
                : null}
            </div>
          </div>`
        : null}
    </div>
  </div>`;
}

export function TaskSearch() {
  if (!taskSearchOpen.value) return null;
  return html`<${TaskSearchDialog} />`;
}

function TaskSearchDialog() {
  const [q, setQ] = useState("");
  const [rows, setRows] = useState(/** @type {any[]|null} */ ([]));
  const [selected, setSelected] = useState(0);
  const input = useRef(/** @type {HTMLInputElement|null} */ (null));
  const close = () => {
    taskSearchOpen.value = false;
  };
  useEffect(() => {
    input.current?.focus();
  }, []);
  useEffect(() => {
    const needle = q.trim();
    if (!needle) {
      setRows([]);
      return;
    }
    let live = true;
    setRows(null);
    const timer = setTimeout(() => {
      getJson(`/api/sessions/search?${query({ q: needle })}`).then(
        (data) => {
          if (!live) return;
          setRows(data.results || []);
          setSelected(0);
        },
        () => live && setRows([]),
      );
    }, 200);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [q]);
  const choose = (/** @type {any} */ row) => {
    close();
    openSession(row.id);
  };
  const list = rows || [];
  return html`<div class="backdrop top" onMouseDown=${(/** @type {MouseEvent} */ e) => e.target === e.currentTarget && close()}>
    <div class="palette" role="dialog" aria-modal="true" aria-label=${t("search.title")}>
      <input
        ref=${input}
        type="text"
        placeholder=${t("search.placeholder")}
        value=${q}
        onInput=${(/** @type {any} */ e) => setQ(e.currentTarget.value)}
        onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
          if (isComposing(e)) return;
          if (e.key === "Escape") close();
          else if (e.key === "ArrowDown") {
            e.preventDefault();
            setSelected(Math.min(selected + 1, list.length - 1));
          } else if (e.key === "ArrowUp") {
            e.preventDefault();
            setSelected(Math.max(selected - 1, 0));
          } else if (e.key === "Enter" && list[selected]) choose(list[selected]);
        }}
      />
      <div class="palette-list">
        ${rows === null ? html`<div class="cm-empty">${t("search.searching")}</div>` : null}
        ${rows?.length === 0 && q.trim() ? html`<div class="cm-empty">${t("search.none")}</div>` : null}
        ${list.map(
          (row, index) => html`<button key=${row.id} class=${"palette-item stacked" + (index === selected ? " selected" : "")} onClick=${() => choose(row)}>
            <span class="palette-title">${row.title || row.id}</span>
            ${row.snippet ? html`<span class="palette-snippet">${row.snippet}</span>` : null}
          </button>`,
        )}
      </div>
    </div>
  </div>`;
}
