// @ts-check
// 从外部 Agent 导入技能 / MCP 服务器（原版 ExternalAgentImportDialog）：按全局 / 项目两个范围列出
// 各家 Agent 的来源和可导入条目（目标里已有的不列），勾选后导入到全局或项目，技能可选软链或直接复制，
// 导入完显示逐项结果。扫描和导入规则见 nocode_core::agent_import。
import { useEffect, useMemo, useState } from "preact/hooks";
import { getJson, query, sendJson } from "../core/api.js";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { openMenu } from "../core/ui.js";
import { Modal } from "./parts.js";

/** @typedef {"skills"|"mcpServers"} Category */
/** @typedef {"global"|"project"} ImportScope */
/** @typedef {"symlink"|"copy"} ImportMode */
/** @typedef {{name:string,path:string,importable:boolean,skipReason?:string,version?:string}} Item */
/** @typedef {{scope:ImportScope,path:string,skills?:Item[],mcpServers?:Item[]}} SourceRoot */
/** @typedef {{agent:string,categories:{category:Category,importableCount:number,sourceRoots:SourceRoot[]}[]}} AgentSummary */
/** @typedef {{name:string,path:string,sourceScope:ImportScope,status:"imported"|"skipped"|"failed",skipReason?:string,version?:string}} ItemResult */
/** @typedef {{successCount:number,skippedCount:number,failedCount:number,taskResults:{skillResults?:ItemResult[],mcpServerResults?:ItemResult[]}[]}} ImportResult */
/** @typedef {{agent:string,root:SourceRoot,items:Item[]}} SourceRow */

const SCOPES = /** @type {ImportScope[]} */ (["global", "project"]);
const MODES = /** @type {ImportMode[]} */ (["symlink", "copy"]);
const AGENTS = new Set([
  "nocode",
  "claudeCode",
  "codexCli",
  "openCode",
  "openClaw",
  "augment",
  "continue",
  "goose",
  "qwenCode",
  "qode",
  "qodeCn",
  "windsurf",
  "trae",
  "traeCn",
  "kiroCli",
  "roo",
  "codeBuddy",
  "agents",
]);
/** 导入中的进度条停在这里，完成时跳到 100（原版也是这样）。 */
const IMPORTING_PROGRESS = 62;

/** 按类别取文案：技能是 `skills.import.*`，MCP 是 `mcp.import.*`。 @param {Category} category @param {string} key @param {Record<string,any>} [params] */
function tr(category, key, params) {
  return t(`${category === "skills" ? "skills" : "mcp"}.import.${key}`, params);
}

/** @param {string} agent */
function agentName(agent) {
  return AGENTS.has(agent) ? t(`import.agent.${agent}`) : agent;
}

/** @param {SourceRoot} root @param {Category} category */
function rootItems(root, category) {
  return (category === "skills" ? root.skills : root.mcpServers) || [];
}

/** @param {string} version */
function versionLabel(version) {
  return version.startsWith("v") ? version : `v${version}`;
}

/** 勾选项的键（原版 getResourceSelectionKey）。 @param {string} agent @param {Category} category @param {ImportScope} scope @param {string} path */
function itemKey(agent, category, scope, path) {
  return JSON.stringify({ agent, category, sourceScope: scope, resourcePath: path });
}

/**
 * 勾选项按 Agent + 来源范围合成导入请求（原版 buildExternalAgentImportSelections）。
 * @param {string[]} keys @param {ImportScope} targetScope @param {ImportMode} importMode
 */
function buildSelections(keys, targetScope, importMode) {
  /** @type {Map<string, Record<string, any>>} */
  const grouped = new Map();
  for (const key of keys) {
    const { agent, category, sourceScope, resourcePath } = JSON.parse(key);
    const field = category === "skills" ? "skillPaths" : "mcpServerPaths";
    const id = JSON.stringify([agent, category, sourceScope ?? null]);
    const selection = grouped.get(id) ?? { agent, category, sourceScope, targetScope, importMode, [field]: [] };
    selection[field].push(resourcePath);
    grouped.set(id, selection);
  }
  return [...grouped.values()];
}

/**
 * 在触发按钮下方弹出单选菜单。
 * @template T
 * @param {MouseEvent} event @param {{value:T,label:string,disabled?:boolean}[]} options @param {T} current @param {(value:T)=>void} onPick
 */
function pick(event, options, current, onPick) {
  const box = /** @type {HTMLElement} */ (event.currentTarget).getBoundingClientRect();
  openMenu(
    { x: box.left, y: box.bottom + 4 },
    options.map((option) => ({
      label: option.label,
      checked: option.value === current,
      disabled: option.disabled,
      run: () => onPick(option.value),
    })),
  );
}

/**
 * @param {{category:Category,workspace?:string,onClose:()=>void,onImported:()=>void|Promise<void>}} props
 * `workspace` 决定扫哪个工作区的项目级目录、「导入到项目」导到哪里；没有时只能导入到全局。
 */
export function AgentImportDialog({ category, workspace, onClose, onImported }) {
  const [step, setStep] = useState(/** @type {"selection"|"importing"|"complete"} */ ("selection"));
  const [loading, setLoading] = useState(true);
  const [discovery, setDiscovery] = useState(/** @type {{agents:AgentSummary[]}|null} */ (null));
  const [error, setError] = useState("");
  const [selected, setSelected] = useState(() => new Set(/** @type {string[]} */ ([])));
  const [expanded, setExpanded] = useState(() => new Set(/** @type {string[]} */ ([])));
  const [activeScope, setActiveScope] = useState(/** @type {ImportScope} */ ("global"));
  const [targetScope, setTargetScope] = useState(/** @type {ImportScope} */ ("global"));
  const [mode, setMode] = useState(/** @type {ImportMode} */ ("symlink"));
  const [result, setResult] = useState(/** @type {ImportResult|null} */ (null));

  const scan = async () => {
    setLoading(true);
    setError("");
    try {
      setDiscovery(await getJson(`/api/capabilities/import?${query({ category, workspace: workspace || undefined })}`));
    } catch (failure) {
      setError(/** @type {Error} */ (failure).message);
      setDiscovery({ agents: [] });
    }
    setSelected(new Set());
    setExpanded(new Set());
    setActiveScope("global");
    setTargetScope("global");
    setLoading(false);
  };
  useEffect(() => {
    scan();
  }, []);

  const total = useMemo(
    () =>
      (discovery?.agents || []).reduce(
        (sum, agent) => sum + agent.categories.reduce((count, entry) => count + entry.importableCount, 0),
        0,
      ),
    [discovery],
  );
  /** 当前范围下有可导入条目的来源；条目只留可导入的。 */
  const rows = useMemo(
    () =>
      (discovery?.agents || []).flatMap((agent) =>
        (agent.categories.find((entry) => entry.category === category)?.sourceRoots || [])
          .filter((root) => root.scope === activeScope)
          .map((root) => ({ agent: agent.agent, root, items: rootItems(root, category).filter((item) => item.importable) }))
          .filter((row) => row.items.length > 0),
      ),
    [discovery, activeScope],
  );

  /** @param {string[]} keys @param {boolean} checked */
  const setMany = (keys, checked) =>
    setSelected((current) => {
      const next = new Set(current);
      for (const key of keys) checked ? next.add(key) : next.delete(key);
      return next;
    });
  /** @param {string} key */
  const toggle = (key) => setMany([key], !selected.has(key));
  /** @param {string} key */
  const toggleExpanded = (key) =>
    setExpanded((current) => {
      const next = new Set(current);
      next.has(key) ? next.delete(key) : next.add(key);
      return next;
    });
  /** 换来源范围时导入目标跟着换（原版 setActiveSourceScope）。 @param {ImportScope} scope */
  const switchScope = (scope) => {
    setActiveScope(scope);
    setTargetScope(scope);
  };

  const start = async () => {
    if (!selected.size) return;
    setStep("importing");
    setError("");
    try {
      const data = await sendJson("/api/capabilities/import", {
        workspace: workspace || undefined,
        selections: buildSelections([...selected], targetScope, mode),
      });
      setResult(data);
      setStep("complete");
    } catch (failure) {
      setError(/** @type {Error} */ (failure).message);
      setStep("selection");
      return;
    }
    try {
      await onImported();
    } catch {
      // 刷新设置页清单失败不影响导入结果
    }
  };

  const results = (result?.taskResults || []).flatMap(
    (task) => (category === "skills" ? task.skillResults : task.mcpServerResults) || [],
  );
  const hasAgents = !!discovery?.agents.length;
  const actions =
    step === "selection" && !loading && hasAgents
      ? html`<button
            class="ai-select ghost"
            aria-label=${tr(category, "scopeLabel")}
            onClick=${(/** @type {MouseEvent} */ e) =>
              pick(e, SCOPES.map((scope) => ({ value: scope, label: tr(category, `scope.${scope}`) })), activeScope, switchScope)}
          >
            ${tr(category, `scope.${activeScope}`)}<${Icon} name="chevron-down" />
          </button>
          <button class="icon-btn st-refresh" title=${t("import.rescan")} aria-label=${t("import.rescan")} onClick=${scan}>
            <${Icon} name="refresh-cw" />
          </button>`
      : null;

  const footer = html`
    ${step !== "complete"
      ? html`<div class="ai-footer-start">
          <span class="ai-summary">${tr(category, "summary", { count: total })}</span>
          ${step === "selection" && category === "skills" ? html`<${ModeSelect} mode=${mode} onChange=${setMode} />` : null}
        </div>`
      : null}
    ${step === "complete" ? html`<button class="confirm-btn" onClick=${onClose}>${tr(category, "finish")}</button>` : null}
    ${step === "selection"
      ? html`<${TargetButton}
          category=${category}
          targetScope=${targetScope}
          disabled=${selected.size === 0 || loading}
          hasWorkspace=${!!workspace}
          onChange=${setTargetScope}
          onImport=${start}
        />`
      : null}
  `;

  return html`<${Modal} title=${tr(category, "title")} wide onClose=${onClose} actions=${actions} footer=${footer}>
    <div class="ai-panel">
      ${error ? html`<div class="st-alert warning">${error}</div>` : null}
      ${loading
        ? html`<div class="ai-loading"><${Icon} name="loader" />${tr(category, "scanning")}</div>`
        : step === "importing"
          ? html`<div class="ai-progress">
              <div class="ai-progress-head"><span>${tr(category, "importing")}</span><span>${IMPORTING_PROGRESS}%</span></div>
              <div class="ai-progress-bar"><span style=${`width:${IMPORTING_PROGRESS}%`}></span></div>
            </div>`
          : step === "complete"
            ? html`<${ImportStats} category=${category} result=${result} />
                <${ResultList} category=${category} results=${results} />`
            : hasAgents
              ? html`<${SelectionList}
                  category=${category}
                  rows=${rows}
                  selected=${selected}
                  expanded=${expanded}
                  onToggle=${toggle}
                  onSetMany=${setMany}
                  onToggleExpanded=${toggleExpanded}
                />`
              : html`<div class="ai-empty">${tr(category, "empty")}</div>`}
    </div>
  <//>`;
}

/** @param {{state:"on"|"off"|"mixed"}} props */
function CheckBox({ state }) {
  return html`<span class=${"ai-box" + (state === "off" ? "" : " on")} aria-hidden="true">
    ${state === "on" ? html`<${Icon} name="check" />` : state === "mixed" ? html`<${Icon} name="minus" />` : null}
  </span>`;
}

/** @param {{mode:ImportMode,onChange:(mode:ImportMode)=>void}} props */
function ModeSelect({ mode, onChange }) {
  const label = t("skills.import.modeLabel");
  return html`<span class="ai-mode">
    <button
      class="ai-select"
      aria-label=${label}
      onClick=${(/** @type {MouseEvent} */ e) => pick(e, MODES.map((value) => ({ value, label: t(`skills.import.mode.${value}`) })), mode, onChange)}
    >
      ${t(`skills.import.mode.${mode}`)}<${Icon} name="chevron-down" />
    </button>
    <span class="ai-help" role="img" aria-label=${t("skills.import.modeHelp")} title=${`${label}: ${t(`skills.import.mode.${mode}.description`)}`}>
      <${Icon} name="info" />
    </span>
  </span>`;
}

/**
 * 「导入到全局 / 项目」分裂按钮：左边导入，右边换目标（没有工作区时项目不可选）。
 * @param {{category:Category,targetScope:ImportScope,disabled:boolean,hasWorkspace:boolean,onChange:(scope:ImportScope)=>void,onImport:()=>void}} props
 */
function TargetButton({ category, targetScope, disabled, hasWorkspace, onChange, onImport }) {
  const usable = targetScope === "global" || hasWorkspace;
  const label = tr(category, `target.${targetScope}`);
  return html`<div class="ai-split">
    <button class="confirm-btn ai-split-main" aria-label=${label} disabled=${disabled || !usable} onClick=${onImport}>${label}</button>
    <button
      class="confirm-btn ai-split-menu"
      aria-label=${tr(category, "targetLabel")}
      aria-haspopup="menu"
      disabled=${disabled}
      onClick=${(/** @type {MouseEvent} */ e) =>
        pick(
          e,
          [
            { value: /** @type {ImportScope} */ ("global"), label: tr(category, "target.global") },
            { value: /** @type {ImportScope} */ ("project"), label: tr(category, "target.project"), disabled: !hasWorkspace },
          ],
          targetScope,
          onChange,
        )}
    >
      <${Icon} name="chevron-down" />
    </button>
  </div>`;
}

/**
 * @param {{category:Category,rows:SourceRow[],selected:Set<string>,expanded:Set<string>,onToggle:(key:string)=>void,onSetMany:(keys:string[],checked:boolean)=>void,onToggleExpanded:(key:string)=>void}} props
 */
function SelectionList({ category, rows, selected, expanded, onToggle, onSetMany, onToggleExpanded }) {
  const keys = rows.flatMap((row) => row.items.map((item) => itemKey(row.agent, category, row.root.scope, item.path)));
  const count = keys.filter((key) => selected.has(key)).length;
  const all = keys.length > 0 && count === keys.length;
  const partial = count > 0 && !all;
  return html`<div class="ai-list">
    ${keys.length
      ? html`<div class="ai-list-head">
          <button class="ai-check-all" role="checkbox" aria-checked=${partial ? "mixed" : all} onClick=${() => onSetMany(keys, !all)}>
            <${CheckBox} state=${all ? "on" : partial ? "mixed" : "off"} />
            <span>${tr(category, all ? "clearAll" : "selectAll")}</span>
          </button>
          <span class="ai-count">${tr(category, "selectionCount", { selected: count, total: keys.length })}</span>
        </div>`
      : null}
    ${rows.length === 0 ? html`<div class="ai-empty small">${tr(category, "scopeEmpty")}</div>` : null}
    ${rows.map((row) => {
      const sourceKey = `${row.agent}:${category}:${row.root.scope}:${row.root.path}`;
      const rowKeys = row.items.map((item) => itemKey(row.agent, category, row.root.scope, item.path));
      const chosen = rowKeys.filter((key) => selected.has(key)).length;
      const checked = chosen === rowKeys.length;
      const open = expanded.has(sourceKey);
      return html`<div class="ai-source" key=${sourceKey}>
        <div class="ai-source-row">
          <button
            class="ai-check"
            role="checkbox"
            aria-checked=${chosen > 0 && !checked ? "mixed" : checked}
            aria-label=${tr(category, checked ? "deselectSource" : "selectSource")}
            onClick=${() => onSetMany(rowKeys, !checked)}
          >
            <${CheckBox} state=${checked ? "on" : chosen > 0 ? "mixed" : "off"} />
          </button>
          <button class="ai-source-text" onClick=${() => onToggleExpanded(sourceKey)}>
            <span class="ai-agent">${agentName(row.agent)}</span>
            <span class="ai-path">${row.root.path}</span>
            <span class="ai-item-count">${tr(category, "itemCount", { count: row.items.length })}</span>
          </button>
          <button
            class="icon-btn ai-expand"
            aria-expanded=${open}
            aria-label=${tr(category, open ? "collapseSource" : "expandSource")}
            onClick=${() => onToggleExpanded(sourceKey)}
          >
            <${Icon} name=${open ? "chevron-down" : "chevron-right"} />
          </button>
        </div>
        ${open
          ? html`<div class="ai-items">
              ${row.items.map((item) => {
                const key = itemKey(row.agent, category, row.root.scope, item.path);
                const on = selected.has(key);
                return html`<button class="ai-item" key=${key} role="checkbox" aria-checked=${on} title=${item.path} onClick=${() => onToggle(key)}>
                  <${CheckBox} state=${on ? "on" : "off"} />
                  <span class="ai-item-name">${item.name}</span>
                  ${item.version ? html`<span class="ai-version">${versionLabel(item.version)}</span>` : null}
                </button>`;
              })}
            </div>`
          : null}
      </div>`;
    })}
  </div>`;
}

/** @param {{category:Category,result:ImportResult|null}} props */
function ImportStats({ category, result }) {
  const stats = [
    ["imported", result?.successCount ?? 0],
    ["skipped", result?.skippedCount ?? 0],
    ["failed", result?.failedCount ?? 0],
  ];
  return html`<div class="ai-stats">
    ${stats.map(([key, value]) => html`<span class="ai-stat"><b>${value}</b>${tr(category, String(key))}</span>`)}
  </div>`;
}

/** @param {{category:Category,results:ItemResult[]}} props */
function ResultList({ category, results }) {
  return html`<div class="ai-results">
    <div class="ai-results-title">${tr(category, "resultList")}</div>
    <div class="ai-results-box">
      ${results.length === 0
        ? html`<div class="ai-results-empty">${tr(category, "resultEmpty")}</div>`
        : results.map((item) => {
            const label = tr(category, item.status);
            const reason = item.skipReason ? tr(category, `skipReason.${item.skipReason}`) : "";
            const text = reason ? `${label}: ${reason}` : label;
            const icon = { imported: "check", skipped: "exclamation", failed: "x" }[item.status];
            return html`<div class="ai-result" key=${`${item.status}:${item.sourceScope}:${item.path}`}>
              <span class=${"ai-status " + item.status} role="img" aria-label=${text} title=${text}><${Icon} name=${icon} /></span>
              <span class="ai-item-name" title=${item.path}>${item.name}</span>
              ${item.version ? html`<span class="ai-version">${versionLabel(item.version)}</span>` : null}
              ${reason ? html`<span class="ai-reason">${reason}</span>` : null}
            </div>`;
          })}
    </div>
  </div>`;
}
