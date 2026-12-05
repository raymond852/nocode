// @ts-check
// 用户指令（AGENTS.md）、自定义命令、子代理配置。
import { useEffect, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { Icon } from "../core/icons.js";
import { t } from "../core/i18n.js";
import { deleteJson, getJson, query, sendJson } from "../core/api.js";
import { activeWorkspace } from "../core/store.js";
import { confirmDialog, toast } from "../core/ui.js";
import { SUBAGENT_COLORS, agentColor, colorValue, rememberAgentColors } from "../core/agentColors.js";
import { effortLabel, loadModels, modelList, modelsLoaded } from "../composer/pickers.js";
import { Switch } from "./parts.js";

export function AgentsMdSettings() {
  const [state, setState] = useState(/** @type {any} */ (null));
  const [content, setContent] = useState("");
  useEffect(() => {
    getJson("/api/settings/agents-md").then(
      (data) => {
        setState(data);
        setContent(data.content);
      },
      (error) => toast(error.message, "error"),
    );
  }, []);
  if (!state) return html`<p class="st-hint">${t("common.loading")}</p>`;
  const bytes = new TextEncoder().encode(content).length;
  const over = bytes > state.max_bytes;
  const save = async () => {
    try {
      await sendJson("/api/settings/agents-md", { content }, "PUT");
      setState({ ...state, content });
      toast(t("common.saved"));
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    }
  };
  return html`<section class="st-section">
    <p class="st-hint">${t("personalization.hint")}<code class="st-code">${state.path}</code></p>
    <div class="st-cap-textarea">
      <textarea rows="16" aria-label="AGENTS.md" value=${content} onInput=${(/** @type {any} */ e) => setContent(e.currentTarget.value)}></textarea>
    </div>
    <div class="st-actions">
      <span class=${over ? "st-error" : "st-hint"}>${t("personalization.size", { used: Math.ceil(bytes / 1024), limit: Math.ceil(state.max_bytes / 1024) })}</span>
      <button class="confirm-btn" disabled=${over || content === state.content} onClick=${save}>${t("common.save")}</button>
    </div>
  </section>`;
}

/**
 * 列表 + 表单的管理页（自定义命令）。
 * @param {{endpoint:string,listKey:string,fields:{key:string,label:string,placeholder?:string,multiline?:boolean}[],empty:string,hint:string}} props
 */
function FileEntries({ endpoint, listKey, fields, empty, hint }) {
  const workspace = activeWorkspace.value;
  const [rows, setRows] = useState(/** @type {any[]|null} */ (null));
  const [form, setForm] = useState(/** @type {any} */ (null));
  const load = () =>
    getJson(`${endpoint}?${query({ workspace })}`).then(
      (data) => setRows(data[listKey] || []),
      (error) => toast(error.message, "error"),
    );
  useEffect(() => {
    load();
  }, [workspace, endpoint]);
  const save = async () => {
    try {
      await sendJson(endpoint, { ...form, workspace }, "PUT");
      setForm(null);
      load();
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    }
  };
  const remove = async (/** @type {any} */ row) => {
    const ok = await confirmDialog(t("common.delete"), row.name, { ok: t("common.delete"), danger: true });
    if (!ok) return;
    await deleteJson(`${endpoint}/${encodeURIComponent(row.name)}?${query({ workspace, scope: row.scope })}`).catch((error) =>
      toast(error.message, "error"),
    );
    load();
  };
  const startNew = () => setForm(Object.fromEntries([...fields.map((f) => [f.key, ""]), ["scope", "user"]]));
  return html`<section class="st-section">
    <p class="st-hint">${hint}</p>
    <div class="st-models">
      ${rows === null ? html`<p class="st-hint">${t("common.loading")}</p>` : null}
      ${rows?.length === 0 ? html`<p class="st-hint">${empty}</p>` : null}
      ${(rows || []).map(
        (row) => html`<div class="st-entry" key=${row.scope + row.name}>
          <span class="st-entry-text">
            <span class="st-entry-name">${row.name}</span>
            <span class="st-entry-desc">${row.description}</span>
          </span>
          <span class="st-chip">${t(`scope.${row.scope}`)}</span>
          ${row.scope === "builtin"
            ? null
            : html`<button class="icon-btn" aria-label=${t("common.edit")} onClick=${() => setForm({ ...row })}><${Icon} name="pencil" /></button>
                <button class="icon-btn" aria-label=${t("common.delete")} onClick=${() => remove(row)}><${Icon} name="trash" /></button>`}
        </div>`,
      )}
    </div>
    ${form
      ? html`<div class="st-form">
          ${fields.map((field) =>
            field.multiline
              ? html`<div class="st-cap-textarea">
                  <textarea
                    rows="8"
                    aria-label=${field.label}
                    placeholder=${field.placeholder || field.label}
                    value=${form[field.key]}
                    onInput=${(/** @type {any} */ e) => setForm({ ...form, [field.key]: e.currentTarget.value })}
                  ></textarea>
                </div>`
              : html`<div class="st-row">
                  <span class="st-label">${field.label}</span>
                  <input
                    type="text"
                    placeholder=${field.placeholder || ""}
                    value=${form[field.key]}
                    onInput=${(/** @type {any} */ e) => setForm({ ...form, [field.key]: e.currentTarget.value })}
                  />
                </div>`,
          )}
          <div class="st-row">
            <span class="st-label">${t("scope.label")}</span>
            <select value=${form.scope} onChange=${(/** @type {any} */ e) => setForm({ ...form, scope: e.currentTarget.value })}>
              <option value="user">${t("scope.user")}</option>
              <option value="project">${t("scope.project")}</option>
            </select>
          </div>
          <div class="st-actions">
            <button class="ghost-btn" onClick=${() => setForm(null)}>${t("common.cancel")}</button>
            <button class="confirm-btn" disabled=${!form.name?.trim()} onClick=${save}>${t("common.save")}</button>
          </div>
        </div>`
      : html`<div class="st-actions"><button class="confirm-btn" onClick=${startNew}>${t("common.add")}</button></div>`}
  </section>`;
}

export function CommandsSettings() {
  return html`<${FileEntries}
    endpoint="/api/settings/commands"
    listKey="commands"
    hint=${t("commands.hint")}
    empty=${t("commands.empty")}
    fields=${[
      { key: "name", label: t("commands.name"), placeholder: "review-pr" },
      { key: "description", label: t("commands.description") },
      { key: "argument_hint", label: t("commands.argumentHint"), placeholder: "[pr-number]" },
      { key: "body", label: t("commands.body"), multiline: true, placeholder: t("commands.bodyPlaceholder") },
    ]}
  />`;
}

/** 子代理名字（原版 `SubagentsSection.tsx`）：3–50 个字母、数字或 `-`。 */
const SUBAGENT_NAME = /^[a-zA-Z0-9-]+$/;

/** @typedef {{provider:string,model:string,reasoning_level?:string|null}} ModelValue */

/** @param {ModelValue|null} value */
function findModel(value) {
  return value ? modelList.value.find((m) => m.provider === value.provider && m.model === value.model) : undefined;
}

/** @param {ModelValue|null} value */
function modelText(value) {
  if (!value) return t("subagents.model.inherit");
  const level = value.reasoning_level ? ` · ${effortLabel(value.reasoning_level)}` : "";
  return `${value.provider}/${value.model}${level}`;
}

/**
 * 模型和推理档位，第一项「继承默认」。不在列表里的旧值照样显示，保存前由表单校验拦下。
 * @param {{value:ModelValue|null,disabled?:boolean,onChange:(value:ModelValue|null)=>void}} props
 */
function ModelPicker({ value, disabled, onChange }) {
  const models = modelList.value;
  const key = value ? `${value.provider}/${value.model}` : "";
  const listed = findModel(value);
  const levels = listed?.reasoning_levels || [];
  const level = value?.reasoning_level || "";
  return html`<span class="st-model-picker">
    <select
      aria-label=${t("subagents.model")}
      value=${key}
      disabled=${disabled}
      onChange=${(/** @type {any} */ e) => {
        const index = e.currentTarget.selectedOptions[0]?.dataset.index;
        const target = index === undefined ? null : models[Number(index)];
        if (target) onChange({ provider: target.provider, model: target.model, reasoning_level: null });
        else if (!e.currentTarget.value) onChange(null);
      }}
    >
      <option value="">${t("subagents.model.inherit")}</option>
      ${value && !listed ? html`<option value=${key}>${key}</option>` : null}
      ${models.map((m, index) => html`<option data-index=${index} value=${`${m.provider}/${m.model}`}>${m.provider}/${m.model}</option>`)}
    </select>
    ${value && (levels.length || level)
      ? html`<select
          aria-label=${t("effort.title")}
          value=${level}
          disabled=${disabled}
          onChange=${(/** @type {any} */ e) => onChange({ ...value, reasoning_level: e.currentTarget.value || null })}
        >
          <option value="">${t("effort.default")}</option>
          ${level && !levels.includes(level) ? html`<option value=${level}>${level}</option>` : null}
          ${levels.map((/** @type {string} */ option) => html`<option value=${option}>${effortLabel(option)}</option>`)}
        </select>`
      : value && listed
        ? html`<span class="st-sub">${t("subagents.reasoningUnavailable")}</span>`
        : null}
  </span>`;
}

/** @param {{label:string,error?:string,children:any}} props */
function Field({ label, error, children }) {
  return html`<div class=${"auto-field" + (error ? " invalid" : "")}>
    <span class="auto-field-label">${label}</span>
    ${children}
    ${error ? html`<span class="st-form-error">${error}</span>` : null}
  </div>`;
}

/**
 * 新建 / 编辑（原版 `SubagentForm`）：作用域只在新建时可改；权限模式、最大轮数等表单不管的字段由服务端原样保留。
 * @param {{initial:any,workspace:string,onSaved:()=>void,onCancel:()=>void,onDelete:(row:any)=>void}} props
 */
function SubagentForm({ initial, workspace, onSaved, onCancel, onDelete }) {
  const [form, setForm] = useState(() => ({
    name: initial?.name ?? "",
    description: initial?.description ?? "",
    color: initial?.color || "yellow",
    model: /** @type {ModelValue|null} */ (initial?.model ?? null),
    tools: initial?.tools ?? "",
    prompt: initial?.prompt ?? "",
    scope: initial?.scope ?? "user",
  }));
  const [errors, setErrors] = useState(/** @type {Record<string,string>} */ ({}));
  const [saving, setSaving] = useState(false);
  const update = (/** @type {any} */ patch) => setForm({ ...form, ...patch });
  const input = (/** @type {string} */ key) => (/** @type {any} */ e) => update({ [key]: e.currentTarget.value });

  const validate = () => {
    /** @type {Record<string,string>} */
    const next = {};
    const name = form.name.trim();
    if (name.length < 3 || name.length > 50) next.name = t("subagents.validation.nameLength", { min: "3", max: "50" });
    else if (!SUBAGENT_NAME.test(name)) next.name = t("subagents.validation.nameCharacters");
    if (!form.description.trim()) next.description = t("subagents.validation.descriptionRequired");
    if (!form.prompt.trim()) next.prompt = t("subagents.validation.promptRequired");
    // 没拉到模型列表时判断不了，保留原来的选择
    const listed = findModel(form.model);
    if (form.model && modelsLoaded.value && !listed) next.model = t("subagents.validation.modelUnavailable");
    const level = form.model?.reasoning_level;
    if (level && listed && !(listed.reasoning_levels || []).includes(level)) {
      next.model = t("subagents.validation.thoughtLevelUnavailable");
    }
    setErrors(next);
    return Object.keys(next).length === 0;
  };

  const save = async () => {
    if (!validate()) return;
    setSaving(true);
    try {
      await sendJson(
        "/api/settings/subagents",
        {
          ...form,
          name: form.name.trim(),
          description: form.description.trim(),
          prompt: form.prompt.trim(),
          workspace,
          ...(initial ? { original_name: initial.name } : {}),
        },
        "PUT",
      );
      onSaved();
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    } finally {
      setSaving(false);
    }
  };

  return html`<div class="st-form-card">
    <div class="st-form-split">
      <div class="st-form-narrow">
        <${Field} label=${t("subagents.name")} error=${errors.name}>
          <input aria-label=${t("subagents.name")} placeholder="code-reviewer" value=${form.name} onInput=${input("name")} />
        <//>
      </div>
      <${Field} label=${t("subagents.color")}>
        <div class="color-swatches" role="radiogroup" aria-label=${t("subagents.color")}>
          ${SUBAGENT_COLORS.map(
            (color) => html`<button
              type="button"
              role="radio"
              aria-checked=${form.color === color}
              aria-label=${t(`subagents.color.${color}`)}
              title=${t(`subagents.color.${color}`)}
              class=${"color-swatch" + (form.color === color ? " on" : "")}
              style=${`--swatch:${colorValue(color)}`}
              onClick=${() => update({ color })}
            ></button>`,
          )}
        </div>
      <//>
      <${Field} label=${t("subagents.model")} error=${errors.model}>
        <${ModelPicker} value=${form.model} onChange=${(/** @type {ModelValue|null} */ model) => update({ model })} />
      <//>
    </div>
    <${Field} label=${t("subagents.description")} error=${errors.description}>
      <input
        aria-label=${t("subagents.description")}
        placeholder=${t("subagents.descriptionPlaceholder")}
        value=${form.description}
        onInput=${input("description")}
      />
    <//>
    <${Field} label=${t("subagents.tools")}>
      <input aria-label=${t("subagents.tools")} placeholder="Read, Grep, Glob" value=${form.tools} onInput=${input("tools")} />
    <//>
    <${Field} label=${t("subagents.prompt")} error=${errors.prompt}>
      <textarea
        rows="8"
        aria-label=${t("subagents.prompt")}
        placeholder=${t("subagents.promptPlaceholder")}
        value=${form.prompt}
        onInput=${input("prompt")}
      ></textarea>
    <//>
    <div class="st-form-split">
      <label class="st-form-scope">
        ${t("scope.label")}
        <select value=${form.scope} disabled=${!!initial} onChange=${input("scope")}>
          <option value="user">${t("scope.user")}</option>
          <option value="project">${t("scope.project")}</option>
        </select>
      </label>
      <div class="st-form-actions">
        ${initial
          ? html`<button class="st-danger-link" disabled=${saving} onClick=${() => onDelete(initial)}>
              <${Icon} name="trash" />${t("common.delete")}
            </button>`
          : null}
        <button class="ghost-btn" disabled=${saving} onClick=${onCancel}>${t("common.cancel")}</button>
        <button class="confirm-btn" disabled=${saving} onClick=${save}>${t(saving ? "common.saving" : "common.save")}</button>
      </div>
    </div>
  </div>`;
}

/** 设置-子代理（原版 `SubagentsSection.tsx`）：内置的只能改模型；用户级的能停用。 */
export function SubagentsSettings() {
  const workspace = activeWorkspace.value;
  const [rows, setRows] = useState(/** @type {any[]|null} */ (null));
  // 编辑中的行；新建时是 {}
  const [editing, setEditing] = useState(/** @type {any} */ (null));
  const load = () =>
    getJson(`/api/settings/subagents?${query({ workspace })}`).then(
      (data) => {
        const list = data.subagents || [];
        setRows(list);
        rememberAgentColors(workspace, list);
      },
      (error) => toast(error.message, "error"),
    );
  useEffect(() => {
    load();
    if (!modelsLoaded.peek()) loadModels();
  }, [workspace]);

  const saveBuiltin = async (/** @type {any} */ row, /** @type {ModelValue|null} */ model) => {
    try {
      await sendJson("/api/settings/subagents", { scope: "builtin", name: row.name, model }, "PUT");
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    }
    load();
  };
  const setEnabled = async (/** @type {any} */ row, /** @type {boolean} */ enabled) => {
    try {
      await sendJson("/api/settings/subagents/enabled", { name: row.name, enabled }, "PUT");
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    }
    load();
  };
  const remove = async (/** @type {any} */ row) => {
    const ok = await confirmDialog(t("subagents.delete.title"), t("subagents.delete.description", { name: row.name }), {
      ok: t("common.delete"),
      danger: true,
    });
    if (!ok) return;
    try {
      await deleteJson(`/api/settings/subagents/${encodeURIComponent(row.name)}?${query({ workspace, scope: row.scope })}`);
      setEditing(null);
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    }
    load();
  };

  return html`<section class="st-section">
    <p class="st-hint">${t("subagents.hint")}</p>
    <div class="st-models">
      ${rows === null ? html`<p class="st-hint">${t("common.loading")}</p>` : null}
      ${rows?.length === 0 ? html`<p class="st-hint">${t("subagents.empty")}</p>` : null}
      ${(rows || []).map(
        (row) => html`<div class=${"st-entry" + (row.enabled ? "" : " disabled")} key=${row.scope + row.name}>
          <span class="agent-dot" style=${`background:${agentColor(row.name)}`}></span>
          <span class="st-entry-text">
            <span class="st-entry-name">${row.name}</span>
            <span class="st-entry-desc">${row.description}</span>
          </span>
          ${row.scope === "builtin"
            ? html`<${ModelPicker} value=${row.model} onChange=${(/** @type {ModelValue|null} */ model) => saveBuiltin(row, model)} />`
            : html`<span class="st-entry-model" title=${modelText(row.model)}>${modelText(row.model)}</span>`}
          <span class="st-chip">${t(`scope.${row.scope}`)}</span>
          ${row.scope === "user"
            ? html`<${Switch}
                checked=${row.enabled}
                label=${t("subagents.toggleAria", { name: row.name })}
                onChange=${(/** @type {boolean} */ on) => setEnabled(row, on)}
              />`
            : null}
          ${row.scope === "builtin"
            ? null
            : html`<button class="icon-btn" aria-label=${t("common.edit")} onClick=${() => setEditing(row)}><${Icon} name="pencil" /></button>
                <button class="icon-btn" aria-label=${t("common.delete")} onClick=${() => remove(row)}><${Icon} name="trash" /></button>`}
        </div>`,
      )}
    </div>
    ${editing
      ? html`<${SubagentForm}
          key=${editing.scope + (editing.name || "")}
          initial=${editing.name ? editing : null}
          workspace=${workspace}
          onSaved=${() => {
            setEditing(null);
            load();
          }}
          onCancel=${() => setEditing(null)}
          onDelete=${remove}
        />`
      : html`<div class="st-actions"><button class="confirm-btn" onClick=${() => setEditing({})}>${t("common.add")}</button></div>`}
  </section>`;
}
