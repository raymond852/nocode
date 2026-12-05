// @ts-check
// 技能设置页（原版 SkillsSection）：作用域、搜索、已安装列表（开关、删除）、扫描诊断、详情弹窗。
// 「新建」开一个新任务，输入框里放好 $skill-creator 引用（内置技能，见 nocode_core::skills）；
// 「⋯ → 导入」从外部 Agent 导入（agentImport.js）。
import { useEffect, useMemo, useRef, useState } from "preact/hooks";
import { getJson, query, sendJson } from "../core/api.js";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { locale, t } from "../core/i18n.js";
import { activeWorkspace, conversationWorkspace, projects } from "../core/store.js";
import { confirmDialog, toast } from "../core/ui.js";
import { activeView } from "../chat/model.js";
import { composerApi } from "../composer/composer.js";
import { setDraft } from "../composer/drafts.js";
import { revealInFileManager } from "../panes/editors.js";
import { newDraft } from "../sidebar/sidebar.js";
import { AgentImportDialog } from "./agentImport.js";
import { EmptyCard, Modal, MoreActions, Placeholder, RefreshButton, ScopeMenu, SearchInput, Switch, USER_SCOPE, visiblePane, workspaceOptions } from "./parts.js";

/** @typedef {{slug?:string,version?:string,ownerId?:string,publishedAt?:number}} SkillMeta */
/** @typedef {{id:string,name:string,description:string,path:string,sourcePath:string,scope:"user"|"workspace",enabled:boolean,builtin:boolean,metadata?:SkillMeta}} Skill */
/** @typedef {{code:string,severity:"error"|"warning",message:string,path?:string,skillName?:string}} Diagnostic */

const PANE = "skills";
const SKILL_CREATOR = "skill-creator";
const DIAGNOSTIC_CODES = new Set([
  "skill_root_not_found",
  "skill_scan_failed",
  "skill_read_failed",
  "skill_missing_frontmatter",
  "skill_invalid_frontmatter",
  "skill_missing_name",
  "skill_invalid_name",
  "skill_missing_description",
  "skill_description_too_long",
  "skill_unknown_frontmatter",
  "skill_duplicate_name",
  "skill_too_large",
  "skill_not_found",
]);

/** 默认选当前项目，没有项目时选用户级（原版 resolveDefaultSettingsScopeKey）。 */
function defaultScope() {
  const current = activeWorkspace.peek();
  return projects.peek().some((project) => project.path === current) ? current : USER_SCOPE;
}

/** 扫描用的工作区：用户级也带上当前工作区，和原版一样一次发现两级再按作用域筛。 @param {string} scope */
function scanWorkspace(scope) {
  if (scope !== USER_SCOPE) return scope;
  return activeWorkspace.peek() || projects.peek()[0]?.path || conversationWorkspace.peek() || "";
}

/** @param {string} path */
function basename(path) {
  return path.split(/[\\/]/).filter(Boolean).pop() || path;
}

/** @param {number|undefined} timestamp */
function formatPublishedAt(timestamp) {
  if (timestamp === undefined) return "";
  const date = new Date(timestamp);
  return Number.isNaN(date.getTime()) ? "" : date.toISOString();
}

/** @param {Skill} skill @param {string} q */
function matches(skill, q) {
  return !q || [skill.name, skill.description].some((value) => value?.toLowerCase().includes(q));
}

/** @param {{onClose:()=>void}} props */
export function SkillsSettings({ onClose }) {
  void locale.value;
  const visible = visiblePane.value === PANE;
  const options = workspaceOptions(projects.value);
  const [scope, setScope] = useState(defaultScope);
  const scopeRef = useRef(scope);
  scopeRef.current = scope;
  const [skills, setSkills] = useState(/** @type {Skill[]|null} */ (null));
  const [diagnostics, setDiagnostics] = useState(/** @type {Diagnostic[]} */ ([]));
  const [error, setError] = useState("");
  const [search, setSearch] = useState("");
  const [refreshing, setRefreshing] = useState(false);
  const [detailId, setDetailId] = useState(/** @type {string|null} */ (null));
  const [importing, setImporting] = useState(false);
  const seq = useRef(0);

  const load = async () => {
    const id = ++seq.current;
    setError("");
    try {
      const data = await getJson(`/api/capabilities/skills?${query({ workspace: scanWorkspace(scopeRef.current) || undefined })}`);
      if (id !== seq.current) return;
      setSkills(data.skills || []);
      setDiagnostics(data.diagnostics || []);
    } catch (failure) {
      if (id !== seq.current) return;
      setSkills((current) => current ?? []);
      setError(/** @type {Error} */ (failure).message);
    }
  };

  // 选中的项目被移除了：回到用户级
  useEffect(() => {
    if (scope !== USER_SCOPE && !projects.value.some((project) => project.path === scope)) setScope(USER_SCOPE);
  }, [projects.value, scope]);

  // 分区显示出来（每次打开设置、切到本分区）和切作用域时重新扫
  useEffect(() => {
    if (!visible) return;
    setSkills(null);
    setDiagnostics([]);
    setDetailId(null);
    setImporting(false);
    load();
  }, [visible, scope]);

  const wanted = scope === USER_SCOPE ? "user" : "workspace";
  const scoped = useMemo(() => (skills || []).filter((skill) => skill.scope === wanted), [skills, wanted]);
  const q = search.trim().toLowerCase();
  const rows = useMemo(() => scoped.filter((skill) => matches(skill, q)), [scoped, q]);
  const detail = detailId ? (skills || []).find((skill) => skill.id === detailId) ?? null : null;

  /** @param {Record<string, any>} body */
  const change = async (body) => {
    try {
      await sendJson("/api/capabilities/skills", { workspace: scanWorkspace(scope) || undefined, ...body });
      return true;
    } catch (failure) {
      setError(/** @type {Error} */ (failure).message);
      return false;
    }
  };

  /** @param {Skill} skill @param {boolean} enabled */
  const toggle = async (skill, enabled) => {
    if (await change({ action: "set-enabled", id: skill.id, enabled })) load();
  };

  /** @param {Skill} skill */
  const remove = async (skill) => {
    const ok = await confirmDialog(t("skills.delete.title"), t("skills.delete.description", { name: skill.name }), {
      ok: t("common.delete"),
      danger: true,
    });
    if (!ok) return;
    if (!(await change({ action: "delete", id: skill.id }))) return;
    if (detailId === skill.id) setDetailId(null);
    load();
  };

  const refresh = async () => {
    if (refreshing) return;
    setRefreshing(true);
    try {
      await load();
    } finally {
      setRefreshing(false);
    }
  };

  // 原版 handleCreateSkill：新任务的输入框里放好 skill-creator 引用
  const create = () => {
    const creator = (skills || []).find((skill) => skill.name === SKILL_CREATOR);
    const text = `${creator ? `[$${SKILL_CREATOR}](${creator.path})` : `$${SKILL_CREATOR}`} `;
    const workspace = scope !== USER_SCOPE ? scope : activeWorkspace.peek() || projects.peek()[0]?.path || "";
    const target = workspace || activeWorkspace.peek();
    // 已经停在这个工作区的新任务上时输入框不会重建，直接改；否则新输入框从草稿读
    const sameComposer = !activeView.peek() && activeWorkspace.peek() === target;
    setDraft(`w:${target}`, { text, attachments: [] });
    onClose();
    newDraft(workspace || undefined);
    if (sameComposer) composerApi.setText(text);
  };

  const workspaceLabel = scope === USER_SCOPE ? "" : (options.find((option) => option.key === scope)?.label ?? basename(scope));
  /** @param {Skill} skill */
  const scopeLabel = (skill) => {
    if (skill.builtin) return t("skills.scope.builtin");
    if (skill.scope === "workspace") return workspaceLabel || t("skills.scope.workspaceFallback");
    return t("skills.scope.personal");
  };

  return html`<div class="st-resource">
    <div class="st-toolbar">
      <div class="st-toolbar-start">
        <${ScopeMenu} value=${scope} options=${options} onChange=${setScope} />
        <span class="st-divider" aria-hidden="true"></span>
        <span class="st-tab-count">${t("skills.title")}<span class="st-count">${rows.length}</span></span>
      </div>
      <${SearchInput} value=${search} placeholder=${t("skills.searchPlaceholder")} onInput=${setSearch} />
    </div>
    ${diagnostics.length ? html`<${Diagnostics} items=${diagnostics} />` : null}
    ${error ? html`<div class="st-alert">${error}</div>` : null}
    ${skills === null
      ? html`<${Placeholder}>${t("common.loading")}<//>`
      : q && rows.length === 0
        ? html`<div class="st-search-empty">${t("skills.searchEmpty")}</div>`
        : html`<section class="st-group">
            <div class="st-list-head">
              <div class="st-group-title">
                <h3>${t("skills.installed")}</h3>
                <span class="st-count">${t("mcp.itemCount", { count: rows.length })}</span>
              </div>
              <div class="st-list-head-actions">
                <${MoreActions} items=${[{ label: t("settings.import"), icon: "import", run: () => setImporting(true) }]} />
                <${RefreshButton} label=${t("skills.refresh")} busy=${refreshing} onClick=${refresh} />
                <button class="confirm-btn small st-btn-icon" title=${t("skills.create")} onClick=${create}>
                  <${Icon} name="plus" />${t("skills.new")}
                </button>
              </div>
            </div>
            ${rows.length
              ? html`<div class="st-list">
                  ${rows.map(
                    (skill) => html`<${SkillRow}
                      key=${skill.id}
                      skill=${skill}
                      onOpen=${() => setDetailId(skill.id)}
                      onToggle=${(/** @type {boolean} */ next) => toggle(skill, next)}
                      onDelete=${() => remove(skill)}
                    />`,
                  )}
                </div>`
              : html`<${EmptyCard} title=${t("skills.emptyInstalledTitle")} description=${t("skills.emptyInstalledDescription")}>
                  <button class="confirm-btn st-btn-icon" onClick=${create}><${Icon} name="plus" />${t("skills.newSkill")}</button>
                  <button class="ghost-btn st-btn-icon" onClick=${() => setImporting(true)}><${Icon} name="import" />${t("skills.import.action")}</button>
                <//>`}
          </section>`}
    ${detail ? html`<${SkillDetail} skill=${detail} scopeLabel=${scopeLabel(detail)} onClose=${() => setDetailId(null)} />` : null}
    ${importing
      ? html`<${AgentImportDialog} category="skills" workspace=${scanWorkspace(scope)} onClose=${() => setImporting(false)} onImported=${load} />`
      : null}
  </div>`;
}

/** @param {{skill:Skill,onOpen:()=>void,onToggle:(enabled:boolean)=>void,onDelete:()=>void}} props */
function SkillRow({ skill, onOpen, onToggle, onDelete }) {
  const remove = t("common.delete");
  return html`<div class="st-list-row">
    <span class="st-list-icon"><${Icon} name="wand-sparkles" /></span>
    <span
      class="st-list-text clickable"
      role="button"
      tabindex="0"
      onClick=${onOpen}
      onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
        if (e.key !== "Enter" && e.key !== " ") return;
        e.preventDefault();
        onOpen();
      }}
    >
      <span class="st-list-name">${skill.name}</span>
      <span class="st-list-sub">${skill.description || t("skills.noDescription")}</span>
    </span>
    <span class="st-list-actions">
      <${Switch} checked=${skill.enabled} label=${skill.name} onChange=${onToggle} />
      ${skill.builtin
        ? null
        : html`<button class="icon-btn st-delete-btn" aria-label=${remove} title=${remove} onClick=${onDelete}>
            <${Icon} name="trash" />
          </button>`}
    </span>
  </div>`;
}

/** 扫描诊断（原版琥珀色可折叠条）：错误、警告分别计数，展开看每一条。 @param {{items:Diagnostic[]}} props */
function Diagnostics({ items }) {
  const [open, setOpen] = useState(false);
  const errors = items.filter((item) => item.severity === "error").length;
  const summary = t("skills.diagnostics.summary", { errorCount: String(errors), warningCount: String(items.length - errors) });
  return html`<div class="skills-diagnostics">
    <button
      class="skills-diagnostics-head"
      aria-expanded=${open}
      aria-label=${t(open ? "skills.diagnostics.collapse" : "skills.diagnostics.expand")}
      onClick=${() => setOpen(!open)}
    >
      <${Icon} name=${open ? "chevron-down" : "chevron-right"} />
      <${Icon} name="alert-triangle" class="skills-diagnostics-warn" />
      <span class="skills-diagnostics-summary">${summary}</span>
    </button>
    ${open
      ? html`<ul class="skills-diagnostics-list">
          ${items.map(
            (item, index) => html`<li key=${`${item.code}-${item.path ?? ""}-${index}`}>
              <div class="skills-diagnostic-line">
                <span class=${"skills-diagnostic-severity " + item.severity}>${item.severity}</span>
                <span class="skills-diagnostic-code">${DIAGNOSTIC_CODES.has(item.code) ? t(`skills.diagnostics.code.${item.code}`) : item.code}</span>
                ${item.skillName ? html`<span class="skills-diagnostic-skill">· ${item.skillName}</span>` : null}
              </div>
              <div class="skills-diagnostic-message">${item.message}</div>
              ${item.path ? html`<div class="skills-diagnostic-path">${item.path}</div>` : null}
            </li>`,
          )}
        </ul>`
      : null}
  </div>`;
}

/** @param {{label:string,value?:string,mono?:boolean,wide?:boolean}} props */
function DetailField({ label, value, mono, wide }) {
  if (!value) return null;
  return html`<div class=${"skill-detail-field" + (wide ? " wide" : "")}>
    <div class="skill-detail-label">${label}</div>
    <div class=${"skill-detail-value" + (mono ? " mono" : "")}>${value}</div>
  </div>`;
}

/** 详情（原版技能详情弹窗）：描述、范围、状态、`_meta.json` 里的版本信息、文件路径。 @param {{skill:Skill,scopeLabel:string,onClose:()=>void}} props */
function SkillDetail({ skill, scopeLabel, onClose }) {
  const open = t("skills.detail.openPath");
  const reveal = async () => {
    if (!(await revealInFileManager(skill.path))) toast(t("skills.detail.openFailed"), "error");
  };
  return html`<${Modal} title=${skill.name} wide onClose=${onClose}>
    <div class="skill-detail">
      <div class="skill-detail-field wide">
        <div class="skill-detail-label">${t("skills.detail.description")}</div>
        <div class="skill-detail-description">${skill.description || t("skills.noDescription")}</div>
      </div>
      <div class="skill-detail-grid">
        <${DetailField} label=${t("skills.detail.scope")} value=${scopeLabel} />
        <${DetailField} label=${t("skills.detail.status")} value=${t(skill.enabled ? "skills.detail.enabled" : "skills.detail.disabled")} />
        <${DetailField} label=${t("skills.detail.version")} value=${skill.metadata?.version} mono />
        <${DetailField} label=${t("skills.detail.slug")} value=${skill.metadata?.slug} mono />
        <${DetailField} label=${t("skills.detail.publishedAt")} value=${formatPublishedAt(skill.metadata?.publishedAt)} mono />
        <${DetailField} label=${t("skills.detail.ownerId")} value=${skill.metadata?.ownerId} mono wide />
        <div class="skill-detail-field wide">
          <div class="skill-detail-label">${t("skills.detail.path")}</div>
          <button class="skill-detail-path" aria-label=${open} title=${open} onClick=${reveal}>
            <span>${skill.path}</span><${Icon} name="external-link" />
          </button>
        </div>
      </div>
    </div>
  <//>`;
}
