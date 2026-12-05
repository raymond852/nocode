// @ts-check
// MCP / 技能 / 记忆设置页共用的小部件（原版 SettingsPageParts、PluginScopeMenu、SettingsSearchInput）。
import { signal } from "@preact/signals";
import { useEffect } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { openMenu } from "../core/ui.js";

/** 作用域菜单里「本机 · 用户」的键；其余键是工作区路径或记忆目录 id。 */
export const USER_SCOPE = "user";

/** 设置页当前显示的分区（关着时为空串）。分区挂载后一直留在页面里，靠它决定何时加载、何时停止轮询。 */
export const visiblePane = signal("");

/** @param {{checked:boolean,label:string,disabled?:boolean,onChange:(checked:boolean)=>void}} props */
export function Switch({ checked, label, disabled, onChange }) {
  return html`<button
    class=${"switch" + (checked ? " on" : "")}
    role="switch"
    aria-checked=${checked}
    aria-label=${label}
    disabled=${disabled}
    onClick=${(/** @type {MouseEvent} */ e) => {
      e.stopPropagation();
      onChange(!checked);
    }}
  ></button>`;
}

/**
 * 作用域下拉：本机用户 + 各工作区，单选。
 * @param {{value:string,options:{key:string,label:string}[],includeUser?:boolean,disabled?:boolean,onChange:(key:string)=>void}} props
 */
export function ScopeMenu({ value, options, includeUser = true, disabled, onChange }) {
  const all = [
    ...(includeUser ? [{ key: USER_SCOPE, label: t("scope.user"), icon: "user" }] : []),
    ...options.map((option) => ({ ...option, icon: "folder" })),
  ];
  const current = all.find((option) => option.key === value) ?? all[0];
  const pick = (/** @type {MouseEvent} */ e) => {
    const box = /** @type {HTMLElement} */ (e.currentTarget).getBoundingClientRect();
    const workspaces = all.filter((option) => option.key !== USER_SCOPE);
    openMenu({ x: box.left, y: box.bottom + 4 }, [
      ...all
        .filter((option) => option.key === USER_SCOPE)
        .map((option) => ({ label: option.label, icon: option.icon, checked: option.key === current?.key, run: () => onChange(option.key) })),
      ...(includeUser && workspaces.length ? [null] : []),
      ...workspaces.map((option) => ({
        label: option.label,
        icon: option.icon,
        checked: option.key === current?.key,
        run: () => onChange(option.key),
      })),
    ]);
  };
  if (!current) return null;
  return html`<button class="scope-trigger" aria-haspopup="menu" disabled=${disabled} onClick=${pick}>
    <${Icon} name=${current.key === USER_SCOPE ? "user" : "folder"} />
    <span class="scope-label">
      <span>${t("scope.device")}</span>
      <span class="scope-sep" aria-hidden="true">·</span>
      <span class="scope-target">${current.label}</span>
    </span>
    <${Icon} name="chevron-down" class="scope-chevron" />
  </button>`;
}

/** @param {{value:string,placeholder:string,onInput:(value:string)=>void,class?:string}} props */
export function SearchInput({ value, placeholder, onInput, class: extra }) {
  return html`<label class=${"st-search " + (extra || "")}>
    <${Icon} name="search" />
    <input
      type="search"
      value=${value}
      placeholder=${placeholder}
      aria-label=${placeholder}
      onInput=${(/** @type {InputEvent} */ e) => onInput(/** @type {HTMLInputElement} */ (e.currentTarget).value)}
    />
    ${value
      ? html`<button class="st-search-clear" aria-label=${t("settings.searchClear")} title=${t("settings.searchClear")} onClick=${() => onInput("")}>
          <${Icon} name="x" />
        </button>`
      : null}
  </label>`;
}

/** @param {{label:string,busy?:boolean,onClick:()=>void}} props */
export function RefreshButton({ label, busy, onClick }) {
  return html`<button class=${"icon-btn st-refresh" + (busy ? " busy" : "")} title=${label} aria-label=${label} disabled=${busy} onClick=${onClick}>
    <${Icon} name="refresh-cw" />
  </button>`;
}

/** 虚线框里的一行提示（加载中、暂无数据）。 @param {{children:any}} props */
export function Placeholder({ children }) {
  return html`<div class="st-placeholder">${children}</div>`;
}

/** 空列表卡片：标题、说明和操作按钮。 @param {{title:string,description?:string,children?:any}} props */
export function EmptyCard({ title, description, children }) {
  return html`<div class="st-empty-card">
    <div class="st-empty-title">${title}</div>
    ${description ? html`<div class="st-empty-desc">${description}</div>` : null}
    ${children ? html`<div class="st-empty-actions">${children}</div>` : null}
  </div>`;
}

/** 「更多操作」菜单按钮（原版 SettingsResourceHeaderActions 的溢出菜单）。 @param {{items:import("../core/ui.js").MenuItem[]}} props */
export function MoreActions({ items }) {
  const label = t("settings.moreActions");
  const open = (/** @type {MouseEvent} */ e) => {
    const box = /** @type {HTMLElement} */ (e.currentTarget).getBoundingClientRect();
    openMenu({ x: box.left, y: box.bottom + 4 }, items);
  };
  return html`<button class="icon-btn st-refresh" title=${label} aria-label=${label} aria-haspopup="menu" onClick=${open}>
    <${Icon} name="ellipsis" />
  </button>`;
}

/**
 * 设置页里的自定义对话框（详情、信任确认、导入）。Esc 或点遮罩关闭；`actions` 放在标题栏关闭按钮左边。
 * @param {{title:string,onClose:()=>void,wide?:boolean,children:any,footer?:any,actions?:any}} props
 */
export function Modal({ title, onClose, wide, children, footer, actions }) {
  useEffect(() => {
    const onKey = (/** @type {KeyboardEvent} */ e) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        onClose();
      }
    };
    document.addEventListener("keydown", onKey, true);
    return () => document.removeEventListener("keydown", onKey, true);
  }, [onClose]);
  return html`<div class="backdrop st-modal-backdrop" onMouseDown=${(/** @type {MouseEvent} */ e) => e.target === e.currentTarget && onClose()}>
    <div class=${"dialog st-modal" + (wide ? " wide" : "")} role="dialog" aria-modal="true" aria-label=${title}>
      <div class="dialog-head">
        <div class="dialog-title">${title}</div>
        <div class="st-modal-head-actions">
          ${actions}
          <button class="icon-btn" aria-label=${t("common.close")} title=${t("common.close")} onClick=${onClose}><${Icon} name="x" /></button>
        </div>
      </div>
      <div class="st-modal-body">${children}</div>
      ${footer ? html`<div class="confirm-actions">${footer}</div>` : null}
    </div>
  </div>`;
}

/** 项目展示名（原版 workspaceDisplayNames）：侧栏里的名字。 @param {{path:string,label:string}[]} list */
export function workspaceOptions(list) {
  return list.map((project) => ({ key: project.path, label: project.label || project.path.split(/[\\/]/).filter(Boolean).pop() || project.path }));
}
