// 设置页：从旧 app.js 原样迁来的 DOM 代码（模型、归档）。
// 新分区用 Preact 写在 general.js 等文件里，这里只保留还没迁移的部分。
import { effect } from "@preact/signals";
import { html, render } from "../core/html.js";
import { deleteJson } from "../core/api.js";
import { dropTaskTabs } from "../panes/links.js";
import { hydrateIcons, iconSvg } from "../core/icons.js";
import { loadServerInfo, patchSession, refreshSessions, sessionTitle } from "../core/store.js";
import { confirmDialog, isComposing, openMenu, toast } from "../core/ui.js";
import { applyFontSize, applyTheme, uiPrefs } from "../core/theme.js";
import { escapeHtml as esc } from "../chat/highlight.js";
import { locale, t } from "../core/i18n.js";
import { providerInitial, providerLabel } from "../core/providers.js";
import { loadModels } from "../composer/pickers.js";
import { GeneralSettings } from "./general.js";
import { AgentsMdSettings, CommandsSettings, SubagentsSettings } from "./agents.js";
import { AutomationsSettings } from "./automations.js";
import { McpSettings } from "./mcp.js";
import { MemorySettings } from "./memory.js";
import { BrowserSettings } from "./browser.js";
import { SkillsSettings } from "./skills.js";
import { visiblePane } from "./parts.js";

const $ = (id) => document.getElementById(id);

/** @param {string} title @param {string} text @param {{okLabel?:string,danger?:boolean}} [opts] */
function uiConfirm(title, text, opts = {}) {
  return confirmDialog(title, text, { ok: opts.okLabel, danger: opts.danger });
}

function syncSettingsUi() {
  document.querySelectorAll("#theme-seg button").forEach((b) => {
    b.classList.toggle("active", b.dataset.themeChoice === uiPrefs.theme);
  });
  document.querySelectorAll("#font-seg button").forEach((b) => {
    b.classList.toggle("active", b.dataset.font === String(uiPrefs.font));
  });
}

/* 归档管理：列出归档会话 → 恢复 / 彻底删除 */
async function loadArchiveList() {
  const box = $("st-archive-list");
  try {
    const metas = await fetch("/api/sessions?includeArchived=1").then((r) => r.json());
    const archived = metas.filter((m) => m.archived);
    box.innerHTML = "";
    if (!archived.length) {
      box.innerHTML = `<p class="st-hint">${t("archive.empty")}</p>`;
      return;
    }
    for (const m of archived) {
      const row = document.createElement("div");
      row.className = "arch-item";
      const title = document.createElement("span");
      title.className = "arch-title";
      title.textContent = sessionTitle(m);
      title.title = m.workspace || m.id;
      const actions = document.createElement("span");
      actions.className = "arch-actions";
      const restore = document.createElement("button");
      restore.type = "button";
      restore.textContent = t("archive.restore");
      restore.addEventListener("click", () => patchSession(m.id, { archived: false }).then(loadArchiveList));
      const hard = document.createElement("button");
      hard.type = "button";
      hard.textContent = t("archive.delete");
      hard.addEventListener("click", async () => {
        const ok = await uiConfirm(t("archive.delete"), t("archive.deleteText", { title: sessionTitle(m) }), {
          okLabel: t("common.delete"),
          danger: true,
        });
        if (!ok) return;
        await deleteJson(`/api/sessions/${encodeURIComponent(m.id)}`);
        dropTaskTabs(m.id);
        refreshSessions();
        loadArchiveList();
      });
      actions.appendChild(restore);
      actions.appendChild(hard);
      row.appendChild(title);
      row.appendChild(actions);
      box.appendChild(row);
    }
  } catch (e) {
    box.innerHTML = `<p class="st-hint">${esc(String(e.message || e))}</p>`;
  }
}

/* 设置页分区导航（对齐原版：基础设置 / Agent 能力 / 数据与统计） */
const SECTIONS = ["general", "appearance", "model", "personalization", "memory", "mcp", "skills", "commands", "subagents", "automations", "browser", "archives"];
const SECTION_KEY = "nocode.settings.section";

function sectionLabel(id) {
  return t(`settings.${id}`);
}

let settingsSection = "general";
try {
  const saved = localStorage.getItem(SECTION_KEY);
  if (saved && SECTIONS.includes(saved)) settingsSection = saved;
} catch {
  /* localStorage 不可用时用默认分区 */
}

function showSettingsSection(id) {
  if (!SECTIONS.includes(id)) id = "general";
  settingsSection = id;
  visiblePane.value = id;
  try {
    localStorage.setItem(SECTION_KEY, id);
  } catch {
    /* ignore */
  }
  document.querySelectorAll(".st-nav-item").forEach((el) => {
    const active = el.dataset.settingsSection === id;
    el.classList.toggle("active", active);
    if (active) el.setAttribute("aria-current", "page");
    else el.removeAttribute("aria-current");
  });
  document.querySelectorAll(".st-pane").forEach((el) => {
    el.classList.toggle("hidden", el.dataset.pane !== id);
  });
  const label = sectionLabel(id);
  $("settings-title").textContent = label;
  $("settings-crumb").textContent = `${t("settings.title")} / ${label}`;
  $("settings-scroll").scrollTop = 0;
}

function closeSettings() {
  $("settings-backdrop").classList.add("hidden");
  visiblePane.value = "";
  // 设置里可能刚加了 Key / 模型 / 默认供应商：聊天区的模型胶囊和菜单要跟着更新，
  // 否则空清单会一直停在「管理模型」，看着像配了也用不了。
  loadServerInfo().catch(() => {});
  loadModels();
}

/** 打开设置页。 @param {string} [section] */
export function showSettings(section) {
  $("settings-backdrop").classList.remove("hidden");
  localizeStatic();
  showSettingsSection(section || settingsSection);
  syncSettingsUi();
  mountPanes();
  loadArchiveList();
  loadModelSettings();
}

/** 静态标记里的文案按当前语言替换。 */
function localizeStatic() {
  document.querySelectorAll("#settings-backdrop [data-i18n]").forEach((el) => {
    el.textContent = t(el.dataset.i18n);
  });
  document.querySelectorAll("#settings-backdrop [data-i18n-placeholder]").forEach((el) => {
    el.placeholder = t(el.dataset.i18nPlaceholder);
  });
  document.querySelectorAll("#settings-backdrop [data-i18n-title]").forEach((el) => {
    el.title = t(el.dataset.i18nTitle);
  });
  document.querySelectorAll(".st-nav-item").forEach((el) => {
    // 窄屏收成图标栏后文字隐藏，title/aria-label 仍能说明用途
    const label = sectionLabel(el.dataset.settingsSection);
    el.title = label;
    el.setAttribute("aria-label", label);
  });
}

// 设置页开着时切换语言：静态文案和列表都要重出
let renderedLocale = locale.peek();
effect(() => {
  const current = locale.value;
  if (current === renderedLocale) return;
  renderedLocale = current;
  if ($("settings-backdrop").classList.contains("hidden")) return;
  localizeStatic();
  showSettingsSection(settingsSection);
  loadArchiveList();
  loadModelSettings();
});

function mountPanes() {
  render(html`<${GeneralSettings} />`, $("settings-general"));
  render(html`<${AgentsMdSettings} />`, $("settings-personalization"));
  render(html`<${CommandsSettings} />`, $("settings-commands"));
  render(html`<${SubagentsSettings} />`, $("settings-subagents"));
  render(html`<${AutomationsSettings} onClose=${closeSettings} />`, $("settings-automations"));
  render(html`<${MemorySettings} />`, $("settings-memory"));
  render(html`<${McpSettings} />`, $("settings-mcp"));
  render(html`<${SkillsSettings} onClose=${closeSettings} />`, $("settings-skills"));
  render(html`<${BrowserSettings} />`, $("settings-browser"));
}

hydrateIcons($("settings-backdrop"));

/* ---- 已配置的模型列表（多模型管理） ---- */
/* ============ 模型设置（对齐原版 ModelProviderSection：供应商导航 + 详情） ============ */
const mpState = {
  presets: [],
  providers: [],
  defaultProvider: "",
  defaultModel: "",
  selected: "",
  models: [],
  modelMeta: {},
  modelConfigs: {},
  testing: new Set(),
  testResults: {},
  apiKeyUrl: "",
  providerEnabled: true,
  templateOpen: false,
  status: "",
  statusKind: "",
};
const mpPreset = (name) => mpState.presets.find((p) => p.name === name);
const mpRow = (name) => mpState.providers.find((r) => r.name === name);
const mpDisplayName = (name) => {
  const row = mpState.providers.find((provider) => provider.name === name);
  return (row && row.label) || providerLabel(name);
};
const mpInitial = providerInitial;
const MP_FORMATS = [
  ["openai", "mp.format.chat"],
  ["openai-responses", "mp.format.responses"],
  ["anthropic", "mp.format.anthropic"],
];
function mpModelsFor(name) {
  const row = mpRow(name);
  if (row && Array.isArray(row.models) && row.models.length) return [...row.models];
  const preset = mpPreset(name);
  return preset && Array.isArray(preset.models) ? [...preset.models] : [];
}
function mpMetaFor(model) {
  return mpState.modelMeta[model] || {};
}
function mpStatus(text, kind = "") {
  mpState.status = text;
  mpState.statusKind = kind;
  const el = $("mp-status");
  if (el) {
    el.textContent = text;
    el.className = "mp-status" + (kind ? ` ${kind}` : "");
  }
}
function mpSetModelsForSelected() {
  const row = mpRow(mpState.selected);
  const preset = mpPreset(mpState.selected);
  mpState.models = mpModelsFor(mpState.selected);
  mpState.modelMeta = (row && row.model_meta) || (preset && preset.model_meta) || {};
  mpState.modelConfigs = (row && row.model_configs) || {};
  mpState.apiKeyUrl = (row && row.api_key_url) || (preset && preset.api_key_url) || "";
  mpState.providerEnabled = row ? row.enabled !== false : true;
}
function mpSelect(name) {
  mpState.selected = name;
  mpState.templateOpen = false;
  mpState.status = "";
  mpState.statusKind = "";
  mpSetModelsForSelected();
  renderMpNav();
  renderMpDetail();
}
/** 内联重命名自定义供应商：只改 label，provider id 不变。 @param {string} name */
function mpStartRename(name) {
  const title = document.querySelector(".mp-provider-title");
  const label = title && title.querySelector(".mp-provider-name");
  if (!title || !label) return;
  const input = document.createElement("input");
  input.type = "text";
  input.className = "mp-input mp-provider-name-input";
  input.value = label.textContent || "";
  input.setAttribute("aria-label", t("mp.renameProvider"));
  label.replaceWith(input);
  input.focus();
  input.select();
  let done = false;
  const restore = () => {
    if (done) return;
    done = true;
    renderMpDetail();
  };
  const save = async () => {
    if (done) return;
    const next = input.value.trim();
    if (!next || next === mpDisplayName(name)) {
      restore();
      return;
    }
    done = true;
    try {
      await mpSave({ label: next });
    } catch {
      /* mpSave 已经把失败写进状态栏 */
    } finally {
      renderMpDetail();
    }
  };
  input.addEventListener("blur", () => void save());
  input.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      input.blur();
    } else if (event.key === "Escape") {
      event.preventDefault();
      done = true;
      renderMpDetail();
    }
  });
}

function mpNavItemHtml(name) {
  const row = mpRow(name);
  const enabled = row ? row.enabled !== false : true;
  const hasKey = Boolean(row && row.has_api_key) || name === "ollama";
  const dot = !enabled ? "off" : hasKey ? "ok" : "warn";
  const dotTitle = !enabled ? t("mp.disabledState") : hasKey ? t("mp.keySet") : t("mp.needKey");
  return (
    `<button type="button" class="mp-nav-item${mpState.selected === name ? " active" : ""}" data-provider="${esc(name)}">` +
    `<span class="mp-logo">${esc(mpInitial(name))}</span>` +
    `<span class="mp-nav-label">${esc(mpDisplayName(name))}</span>` +
    `<span class="mp-nav-dot ${dot}" title="${esc(dotTitle)}"></span>` +
    `</button>`
  );
}
function renderMpNav() {
  if (!$("mp-nav")) return;
  // 只列已配置（或已有环境变量 Key）的供应商；未配置的第三方模板留在
  // 「添加供应商」里，避免一打开设置就被几十个模板塞满。
  const configured = mpState.providers;
  const presets = configured.filter((r) => mpPreset(r.name));
  const custom = configured.filter((r) => !mpPreset(r.name));
  const presetHtml = presets.map((r) => mpNavItemHtml(r.name)).join("");
  const customHtml = custom.map((r) => mpNavItemHtml(r.name)).join("");
  $("mp-nav").innerHTML = !configured.length
    ? `<div class="mp-nav-empty">${t("mp.navEmpty")}</div>`
    : (presetHtml
        ? `<div class="mp-nav-group"><div class="mp-nav-title">${t("mp.presets")}</div>${presetHtml}</div>`
        : "") +
      (customHtml
        ? `<div class="mp-nav-group"><div class="mp-nav-title">${t("mp.custom")}</div>${customHtml}</div>`
        : "");
  $("mp-nav").querySelectorAll(".mp-nav-item").forEach((btn) => {
    btn.addEventListener("click", () => mpSelect(btn.dataset.provider));
  });
}
function formatContextWindow(value) {
  const n = Number(value) || 0;
  if (n >= 1_000_000) return `${Number((n / 1_000_000).toFixed(1))}M`;
  if (n >= 1000) return `${Number((n / 1000).toFixed(1))}K`;
  return String(n);
}
function mpTestKey(model) {
  return `${mpState.selected}\u0000${model}`;
}
function mpTestErrorReason(code, message) {
  const known = new Set([
    "auth",
    "model_not_found",
    "model_unavailable",
    "rate_limit",
    "network",
    "server",
    "provider_unavailable",
    "no_endpoint",
  ]);
  return known.has(code) ? t(`mp.testError.${code}`) : message || t("mp.testError.unknown");
}
function mpModelRowHtml(model) {
  const meta = mpMetaFor(model);
  const enabled = meta.enabled !== false;
  const testKey = mpTestKey(model);
  const testing = mpState.testing.has(testKey);
  const testResult = mpState.testResults[testKey];
  const testState = testing ? "testing" : testResult ? testResult.state : "";
  const testDisabled = testing || !mpState.providerEnabled;
  const testTitle = testing
    ? t("mp.testConnecting", { provider: mpDisplayName(mpState.selected), model })
    : testDisabled
      ? t("mp.testEnableProvider")
      : testResult
        ? testResult.message
        : t("mp.testModel");
  const testIcon = testing
    ? "loader"
    : testState === "ok"
      ? "check"
      : testState === "err"
        ? "alert-triangle"
        : "unplug";
  const badges = [];
  if (meta.context_window) {
    badges.push(`<span class="mp-model-badge">${esc(formatContextWindow(meta.context_window))}</span>`);
  }
  if (meta.vision) badges.push(`<span class="mp-model-badge">${t("mp.vision")}</span>`);
  return (
    `<div class="mp-model-row${enabled ? "" : " off"}" data-model="${esc(model)}">` +
    `<span class="mp-model-name">${esc(model)}</span>` +
    badges.join("") +
    `<span class="mp-model-controls">` +
    `<button type="button" class="mp-icon-btn mp-test${testState ? ` ${testState}` : ""}" data-mp-action="test" data-model="${esc(model)}" title="${esc(testTitle)}" aria-label="${esc(testTitle)}"${testDisabled ? " disabled" : ""}><span class="icon${testing ? " spin" : ""}" data-icon="${testIcon}"></span></button>` +
    `<button type="button" class="mp-icon-btn" data-mp-action="edit" data-model="${esc(model)}" title="${t("mp.modelDialogTitle")}"><span class="icon" data-icon="pencil"></span></button>` +
    `<button type="button" class="mp-toggle${enabled ? " on" : ""}" data-mp-action="toggle" data-model="${esc(model)}" role="switch" aria-checked="${enabled}" title="${t(enabled ? "mp.modelShown" : "mp.modelHidden")}"></button>` +
    `</span></div>`
  );
}
function mpTemplatePickerHtml() {
  const cards = mpState.presets
    .map(
      (p) =>
        `<button type="button" class="mp-template" data-template="${esc(p.name)}">` +
        `<span class="mp-logo lg">${esc(mpInitial(p.name))}</span>` +
        `<span class="mp-template-main"><span class="mp-template-name">${esc(mpDisplayName(p.name))}</span>` +
        `<span class="mp-template-sub">${esc(p.base_url)}</span></span></button>`,
    )
    .join("");
  return (
    `<div class="mp-template-head"><button type="button" id="mp-template-back" class="mp-ghost">${t("mp.backToDetail")}</button></div>` +
    `<div class="mp-template-title">${t("mp.addTitle")}</div>` +
    `<p class="mp-desc">${t("mp.addDesc")}</p>` +
    `<div class="mp-template-grid">${cards}` +
    `<button type="button" class="mp-template" data-template="custom">` +
    `<span class="mp-logo lg">＋</span>` +
    `<span class="mp-template-main"><span class="mp-template-name">${t("mp.customEndpoint")}</span>` +
    `<span class="mp-template-sub">${t("mp.customEndpointSub")}</span></span></button></div>`
  );
}
function mpBindDetailEvents() {
  const baseInput = $("mp-baseurl");
  if (baseInput) {
    baseInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !isComposing(e)) {
        e.preventDefault();
        baseInput.blur();
      }
    });
    baseInput.addEventListener("blur", () => {
      void mpSave({}).catch(() => undefined);
    });
  }
  const formatSelect = $("mp-apiformat");
  if (formatSelect) {
    formatSelect.addEventListener("change", () => {
      void mpSave({}).catch(() => undefined);
    });
  }
  const keyInput = $("mp-apikey");
  if (keyInput) {
    keyInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !isComposing(e)) {
        e.preventDefault();
        keyInput.blur();
      }
    });
    keyInput.addEventListener("blur", () => {
      if (!keyInput.value.trim()) return;
      void mpSave({}).catch(() => undefined);
    });
  }
  const eye = $("mp-eye");
  if (eye) {
    eye.addEventListener("click", () => {
      const input = $("mp-apikey");
      if (!input) return;
      const visible = input.type === "text";
      input.type = visible ? "password" : "text";
      eye.querySelector(".icon").innerHTML = iconSvg(visible ? "eye" : "eye-off");
    });
  }
  const getKey = $("mp-get-key");
  if (getKey) {
    getKey.addEventListener("click", (e) => {
      e.preventDefault();
      const url = getKey.getAttribute("href");
      if (url) window.open(url, "_blank", "noopener,noreferrer");
    });
  }
  const headers = $("mp-headers");
  if (headers) {
    headers.addEventListener("blur", () => {
      void mpSave({}).catch(() => undefined);
    });
  }
  const addModel = $("mp-add-model");
  if (addModel) addModel.addEventListener("click", () => mpOpenModelDialog("", true));
  const list = document.querySelector(".mp-model-list");
  if (list) {
    list.addEventListener("click", (e) => {
      const btn = e.target.closest("[data-mp-action]");
      if (!btn) return;
      const model = btn.dataset.model;
      if (btn.dataset.mpAction === "edit") {
        mpOpenModelDialog(model);
      } else if (btn.dataset.mpAction === "test") {
        void mpTestModel(model);
      } else if (btn.dataset.mpAction === "toggle") {
        const meta = mpMetaFor(model);
        const next = meta.enabled === false;
        meta.enabled = next;
        const row = btn.closest(".mp-model-row");
        btn.classList.toggle("on", next);
        btn.setAttribute("aria-checked", String(next));
        btn.title = t(next ? "mp.modelShown" : "mp.modelHidden");
        if (row) row.classList.toggle("off", !next);
        const disabled = mpState.models.filter((m) => mpMetaFor(m).enabled === false);
        void mpSave({ disabled_models: disabled }).catch(() => renderMpDetail());
      }
    });
  }
  const toggle = $("mp-provider-toggle");
  if (toggle) {
    toggle.addEventListener("click", () => {
      const next = !mpState.providerEnabled;
      mpState.providerEnabled = next;
      const row = mpRow(mpState.selected);
      if (row) row.enabled = next;
      else {
        mpState.providers.push({
          name: mpState.selected,
          model: mpState.models[0] || "",
          models: [...mpState.models],
          base_url: "",
          has_api_key: false,
          is_default: false,
          enabled: next,
          api_format: $("mp-apiformat") ? $("mp-apiformat").value : "openai",
          headers: {},
          model_meta: mpState.modelMeta,
          model_configs: mpState.modelConfigs,
          api_key_url: mpState.apiKeyUrl,
        });
      }
      renderMpNav();
      toggle.classList.toggle("on", next);
      toggle.setAttribute("aria-checked", String(next));
      // 供应商停用时测试按钮要一起禁用（测试接口也会拒绝）
      document.querySelectorAll(".mp-model-row").forEach((rowEl) => {
        const btn = rowEl.querySelector(".mp-test");
        if (!btn) return;
        const result = mpState.testResults[mpTestKey(rowEl.dataset.model)];
        const title = next ? (result ? result.message : t("mp.testModel")) : t("mp.testEnableProvider");
        btn.disabled = !next || mpState.testing.has(mpTestKey(rowEl.dataset.model));
        btn.title = title;
        btn.setAttribute("aria-label", title);
      });
      void mpSave({ enabled: next }).catch(() => renderMpDetail());
    });
  }
  const more = $("mp-provider-more");
  if (more) {
    more.addEventListener("click", () => {
      const box = more.getBoundingClientRect();
      const row = mpRow(mpState.selected);
      const defaultModel =
        mpState.models.find((m) => mpMetaFor(m).enabled !== false) || (row && row.model) || mpState.models[0] || "";
      openMenu({ x: box.left, y: box.bottom + 4 }, [
        {
          label: t("mp.setDefault"),
          icon: "check",
          disabled: !row || !defaultModel || (!row.has_api_key && mpState.selected !== "ollama"),
          run: () => void mpSetDefault(mpState.selected, defaultModel),
        },
        // 预设用内置名称；自定义供应商可以改显示名，provider id 保持不变
        ...(mpPreset(mpState.selected)
          ? []
          : [
              {
                label: t("mp.renameProvider"),
                icon: "pencil",
                disabled: !row,
                run: () => mpStartRename(mpState.selected),
              },
            ]),
        null,
        {
          label: t("mp.deleteProvider"),
          icon: "trash",
          danger: true,
          disabled: !row,
          run: () => void mpDeleteProvider(),
        },
      ]);
    });
  }
}
function mpTestButton(model) {
  const rowEl = [...document.querySelectorAll(".mp-model-row")].find((row) => row.dataset.model === model);
  return rowEl ? rowEl.querySelector('[data-mp-action="test"]') : null;
}
/**
 * 更新单行测试按钮；state = "" | "testing" | "ok" | "err"。
 * @param {HTMLButtonElement|null} btn
 * @param {string} state
 * @param {string} title
 */
function mpSetTestButton(btn, state, title) {
  if (!btn) return;
  const icon = btn.querySelector(".icon");
  if (icon) {
    const name = state === "testing" ? "loader" : state === "ok" ? "check" : state === "err" ? "alert-triangle" : "unplug";
    icon.innerHTML = iconSvg(name);
    icon.setAttribute("data-icon", name);
    icon.classList.toggle("spin", state === "testing");
  }
  btn.classList.toggle("testing", state === "testing");
  btn.classList.toggle("ok", state === "ok");
  btn.classList.toggle("err", state === "err");
  btn.disabled = state === "testing" || !mpState.providerEnabled;
  btn.title = title;
  btn.setAttribute("aria-label", title);
}
/** 每个模型行上的「测试连接」：与原版一样发一条最小探测请求。 */
async function mpTestModel(model) {
  const provider = mpState.selected;
  if (!provider || !model || !mpState.providerEnabled) return;
  const key = mpTestKey(model);
  if (mpState.testing.has(key)) return;
  mpState.testing.add(key);
  delete mpState.testResults[key];
  const providerName = mpDisplayName(provider);
  const connecting = t("mp.testConnecting", { provider: providerName, model });
  mpSetTestButton(mpTestButton(model), "testing", connecting);
  mpStatus(connecting);
  try {
    const resp = await fetch("/api/settings/provider/test", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ provider, model }),
    });
    const text = await resp.text();
    let result = {};
    try {
      result = text ? JSON.parse(text) : {};
    } catch {
      result = { ok: false, message: text };
    }
    if (!resp.ok) throw new Error(result.message || text || String(resp.status));
    if (result.ok) {
      const message = t("mp.testSuccess", { provider: providerName, model });
      mpState.testResults[key] = { state: "ok", message };
      if (mpState.selected === provider) {
        mpSetTestButton(mpTestButton(model), "ok", message);
        mpStatus(message, "ok");
      }
    } else {
      const reason = mpTestErrorReason(result.code, result.message);
      const message = t("mp.testFailed", { reason });
      mpState.testResults[key] = { state: "err", message };
      if (mpState.selected === provider) {
        mpSetTestButton(mpTestButton(model), "err", message);
        mpStatus(message, "err");
      }
    }
  } catch (e) {
    const message = t("mp.testFailed", { reason: e.message || String(e) });
    mpState.testResults[key] = { state: "err", message };
    if (mpState.selected === provider) {
      mpSetTestButton(mpTestButton(model), "err", message);
      mpStatus(message, "err");
    }
  } finally {
    mpState.testing.delete(key);
    if (mpState.selected === provider) {
      const button = mpTestButton(model);
      if (button) button.disabled = !mpState.providerEnabled;
    }
  }
}
function renderMpDetail() {
  const detail = $("mp-detail");
  if (!detail) return;
  if (mpState.templateOpen) {
    detail.innerHTML = mpTemplatePickerHtml();
    $("mp-template-back").addEventListener("click", () => {
      mpState.templateOpen = false;
      renderMpDetail();
    });
    detail.querySelectorAll(".mp-template").forEach((card) => {
      card.addEventListener("click", () => void mpCreateProvider(card.dataset.template));
    });
    return;
  }
  const name = mpState.selected;
  const preset = mpPreset(name);
  const row = mpRow(name);
  if (!name || (!preset && !row)) {
    detail.innerHTML = `<div class="mp-empty">${t("mp.pickHint")}</div>`;
    return;
  }
  const baseUrl = row ? row.base_url || "" : "";
  const apiFormat = (row && row.api_format) || (preset && preset.kind) || "openai";
  const hasKey = Boolean(row && row.has_api_key);
  const enabled = mpState.providerEnabled;
  const headersText = headerLines(row && row.headers);
  const models = mpState.models;
  const modelRows = models.length
    ? `<div class="mp-model-list">${models.map(mpModelRowHtml).join("")}</div>`
    : `<div class="mp-model-empty">${t("mp.modelsEmpty")}</div>`;
  const getKeyLink = mpState.apiKeyUrl
    ? `<a id="mp-get-key" class="mp-link" href="${esc(mpState.apiKeyUrl)}" target="_blank" rel="noopener noreferrer">${t("mp.getKey")}</a>`
    : "";
  detail.innerHTML =
    `<div class="mp-detail-head">` +
    `<div class="mp-provider-title"><span class="mp-logo lg">${esc(mpInitial(name))}</span>` +
    `<span class="mp-provider-name">${esc(mpDisplayName(name))}</span></div>` +
    `<div class="mp-detail-actions">` +
    `<button type="button" id="mp-provider-toggle" class="mp-toggle${enabled ? " on" : ""}" role="switch" aria-checked="${enabled}" aria-label="${t("mp.enabled")}" title="${t("mp.enabled")}"></button>` +
    `<button type="button" id="mp-provider-more" class="mp-icon-btn" aria-label="${t("mp.more")}" title="${t("mp.more")}"><span class="icon" data-icon="ellipsis"></span></button>` +
    `</div></div>` +
    `<div class="mp-field"><label class="mp-label">Base URL</label>` +
    `<input id="mp-baseurl" class="mp-input" type="text" value="${esc(baseUrl)}" placeholder="${esc((preset && preset.base_url) || "https://api.example.com/v1")}" /></div>` +
    `<div class="mp-field"><label class="mp-label">${t("mp.format")}</label>` +
    `<div class="mp-select-wrap"><select id="mp-apiformat" class="mp-input">` +
    MP_FORMATS.map(
      ([value, key]) => `<option value="${value}"${apiFormat === value ? " selected" : ""}>${t(key)}</option>`,
    ).join("") +
    `</select><span class="icon mp-select-chevron" data-icon="chevron-down"></span></div></div>` +
    `<div class="mp-field"><div class="mp-label-row"><label class="mp-label" for="mp-apikey">API Key</label>${getKeyLink}</div>` +
    `<div class="mp-key-wrap"><input id="mp-apikey" class="mp-input" type="password" autocomplete="off" placeholder="${t(hasKey ? "mp.keyKeep" : "mp.keyEnter")}" />` +
    `<button type="button" id="mp-eye" class="mp-eye" title="${t("mp.keyToggle")}"><span class="icon" data-icon="eye"></span></button></div></div>` +
    `<div class="mp-models-head"><span class="mp-models-title">${t("mp.models")}</span>` +
    `<button type="button" id="mp-add-model" class="mp-btn">${t("mp.addModel")}</button></div>` +
    modelRows +
    `<details class="mp-advanced"${headersText ? " open" : ""}><summary>${t("mp.advanced")}</summary>` +
    `<div class="mp-field"><label class="mp-label">${t("mp.headersHint")}</label>` +
    `<textarea id="mp-headers" class="mp-input" rows="2" placeholder="x-opencode-session: my-session">${esc(headersText)}</textarea></div></details>` +
    `<div id="mp-status" class="mp-status${mpState.statusKind ? ` ${mpState.statusKind}` : ""}">${esc(mpState.status)}</div>`;
  hydrateIcons(detail);
  mpBindDetailEvents();
}
async function mpSave(extra = {}) {
  const name = mpState.selected;
  if (!name) return;
  const row = mpRow(name);
  const preset = mpPreset(name);
  const base = $("mp-baseurl") ? $("mp-baseurl").value.trim() : (row && row.base_url) || "";
  const format = $("mp-apiformat") ? $("mp-apiformat").value : (row && row.api_format) || (preset && preset.kind) || "openai";
  const key = $("mp-apikey") ? $("mp-apikey").value.trim() : "";
  const headers = $("mp-headers") ? parseHeaderLines($("mp-headers").value) : (row && row.headers) || {};
  const models = Array.isArray(extra.models) ? extra.models : mpState.models;
  const model = extra.model !== undefined ? extra.model : (row && row.model) || models[0] || "";
  const disabled_models = Array.isArray(extra.disabled_models)
    ? extra.disabled_models
    : models.filter((m) => mpMetaFor(m).enabled === false);
  const model_configs = extra.model_configs || mpState.modelConfigs || {};
  const enabled = extra.enabled !== undefined ? Boolean(extra.enabled) : mpState.providerEnabled;
  const body = {
    provider: name,
    api_key: key,
    base_url: base,
    api_format: format,
    headers,
    models,
    model,
    enabled,
    disabled_models,
    model_configs,
    set_default: false,
    ...extra,
  };
  mpStatus(t("mp.saving"));
  try {
    const resp = await fetch("/api/settings/provider", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    const text = await resp.text();
    if (!resp.ok) throw new Error(text || String(resp.status));
    const result = text ? JSON.parse(text) : {};
    const existing = mpRow(name);
    const updated = {
      name,
      model: result.model || model,
      models: [...models],
      base_url: base,
      has_api_key: Boolean((existing && existing.has_api_key) || key || result.resolved),
      is_default: Boolean(existing && existing.is_default),
      enabled,
      label: extra.label !== undefined ? String(extra.label) : (existing && existing.label) || null,
      api_format: format,
      headers,
      disabled_models,
      model_configs,
      model_meta: mpState.modelMeta,
      api_key_url: mpState.apiKeyUrl,
    };
    if (existing) Object.assign(existing, updated);
    else mpState.providers.push(updated);
    if (key) {
      const keyInput = $("mp-apikey");
      if (keyInput) {
        keyInput.value = "";
        keyInput.placeholder = t("mp.keyKeep");
      }
    }
    renderMpNav();
    if (result.resolved === false && extra.enabled === undefined) {
      mpStatus(t("mp.savedWarn", { reason: result.warning || t("mp.checkConfig") }), "warn");
    } else {
      mpStatus(t("mp.saved"), "ok");
    }
    return result;
  } catch (e) {
    mpStatus(t("mp.saveFailed", { error: e.message || e }), "err");
    throw e;
  }
}
/**
 * 模型编辑弹窗：模型 ID / 上下文窗口 / 视觉 / 启用。
 * @param {string} model 空字符串 = 新增
 * @param {boolean} [isNew]
 */
function mpOpenModelDialog(model, isNew = false) {
  const meta = isNew ? {} : mpMetaFor(model);
  const defaultContext = meta.default_context_window || null;
  const defaultVision = Boolean(meta.default_vision);
  const enabled = meta.enabled !== false;
  const isDefaultModel =
    !isNew && mpState.selected === mpState.defaultProvider && model === mpState.defaultModel;
  const backdrop = document.createElement("div");
  backdrop.className = "backdrop";
  backdrop.innerHTML =
    `<div class="dialog mp-model-dialog" role="dialog" aria-modal="true">` +
    `<div class="dialog-title">${t(isNew ? "mp.addModelTitle" : "mp.modelDialogTitle")}</div>` +
    `<label class="mp-dialog-field"><span class="mp-label">${t("mp.modelId")}</span>` +
    `<input id="mp-model-id" class="mp-input" type="text" value="${esc(model)}" placeholder="${t("mp.modelHint")}" /></label>` +
    `<label class="mp-dialog-field"><span class="mp-label">${t("mp.contextWindow")}</span>` +
    `<input id="mp-model-context" class="mp-input" type="number" min="1" step="1" value="${meta.context_window ? esc(String(meta.context_window)) : ""}" placeholder="${esc(t("mp.contextWindowPlaceholder", { value: formatContextWindow(defaultContext || 200000) }))}" />` +
    `<span class="mp-dialog-hint">${t("mp.contextWindowHint")}</span></label>` +
    `<label class="mp-dialog-check"><input id="mp-model-vision" type="checkbox"${meta.vision ? " checked" : ""} />` +
    `<span>${t("mp.vision")}</span><span class="mp-dialog-hint">${t("mp.visionHint")}</span></label>` +
    `<label class="mp-dialog-check"><input id="mp-model-enabled" type="checkbox"${enabled ? " checked" : ""} />` +
    `<span>${t("mp.modelEnabled")}</span><span class="mp-dialog-hint">${t("mp.modelEnabledHint")}</span></label>` +
    `<div id="mp-model-error" class="mp-status err"></div>` +
    `<div class="confirm-actions">` +
    (isNew ? "" : `<button type="button" id="mp-model-delete" class="ghost-btn mp-dialog-danger">${t("mp.deleteModel")}</button>`) +
    (isNew
      ? ""
      : isDefaultModel
        ? `<span class="mp-dialog-hint">${t("mp.defaultModel")}</span>`
        : `<button type="button" id="mp-model-default" class="ghost-btn">${t("mp.setDefault")}</button>`) +
    `<span class="mp-dialog-spacer"></span>` +
    `<button type="button" id="mp-model-cancel" class="ghost-btn">${t("common.cancel")}</button>` +
    `<button type="button" id="mp-model-save" class="confirm-btn">${t("common.save")}</button>` +
    `</div></div>`;
  document.body.appendChild(backdrop);
  const idInput = /** @type {HTMLInputElement} */ (backdrop.querySelector("#mp-model-id"));
  const contextInput = /** @type {HTMLInputElement} */ (backdrop.querySelector("#mp-model-context"));
  const visionInput = /** @type {HTMLInputElement} */ (backdrop.querySelector("#mp-model-vision"));
  const enabledInput = /** @type {HTMLInputElement} */ (backdrop.querySelector("#mp-model-enabled"));
  const errorEl = /** @type {HTMLElement} */ (backdrop.querySelector("#mp-model-error"));
  const saveBtn = /** @type {HTMLButtonElement} */ (backdrop.querySelector("#mp-model-save"));
  const close = () => backdrop.remove();
  const showError = (text) => {
    errorEl.textContent = text;
  };
  idInput.focus();
  idInput.select();
  backdrop.addEventListener("mousedown", (e) => {
    if (e.target === backdrop) close();
  });
  backdrop.addEventListener("keydown", (e) => {
    if (e.key === "Escape") close();
    if (e.key === "Enter" && !isComposing(e) && e.target instanceof HTMLInputElement) {
      e.preventDefault();
      void save();
    }
  });
  backdrop.querySelector("#mp-model-cancel").addEventListener("click", close);
  let makeDefault = false;
  const defaultBtn = backdrop.querySelector("#mp-model-default");
  if (defaultBtn) {
    defaultBtn.addEventListener("click", () => {
      makeDefault = true;
      void save();
    });
  }
  const deleteBtn = backdrop.querySelector("#mp-model-delete");
  if (deleteBtn) {
    deleteBtn.addEventListener("click", () => {
      close();
      void mpDeleteModel(model);
    });
  }
  async function save() {
    const newId = idInput.value.trim();
    if (!newId) {
      showError(t("mp.modelNameRequired"));
      idInput.focus();
      return;
    }
    if (newId !== model && mpState.models.includes(newId)) {
      showError(t("mp.modelExists"));
      return;
    }
    const rawContext = contextInput.value.trim();
    const contextValue = rawContext ? Math.floor(Number(rawContext)) : null;
    if (rawContext && (!Number.isFinite(contextValue) || contextValue <= 0)) {
      showError(t("mp.contextWindowHint"));
      return;
    }
    const vision = visionInput.checked;
    const enabledNext = enabledInput.checked;
    const models = isNew
      ? [...mpState.models, newId]
      : mpState.models.map((m) => (m === model ? newId : m));
    const configs = {};
    for (const [key, value] of Object.entries(mpState.modelConfigs || {})) {
      const target = !isNew && key === model ? newId : key;
      if (models.includes(target)) configs[target] = { ...value };
    }
    const config = { ...(configs[newId] || {}) };
    if (contextValue && contextValue !== defaultContext) config.context_window = contextValue;
    else delete config.context_window;
    if (vision !== defaultVision) config.supports_image = vision;
    else delete config.supports_image;
    if (Object.keys(config).length) configs[newId] = config;
    else delete configs[newId];
    const disabled = models.filter((m) => (m === newId ? !enabledNext : mpMetaFor(m).enabled === false));
    const currentDefault = (mpRow(mpState.selected) || {}).model || mpState.models[0] || "";
    const nextDefault = isNew
      ? currentDefault || newId
      : currentDefault === model
        ? newId
        : currentDefault;
    saveBtn.disabled = true;
    try {
      await mpSave({
        models,
        model: nextDefault,
        disabled_models: disabled,
        model_configs: configs,
      });
      const nextMeta = {};
      for (const m of models) {
        const source = m === newId ? meta : mpMetaFor(m);
        nextMeta[m] = {
          ...source,
          enabled: !disabled.includes(m),
          context_window: m === newId ? contextValue || defaultContext || null : source.context_window,
          vision: m === newId ? vision : Boolean(source.vision),
        };
      }
      mpState.models = models;
      mpState.modelMeta = nextMeta;
      mpState.modelConfigs = configs;
      const row = mpRow(mpState.selected);
      if (row) {
        row.models = models;
        row.model_meta = nextMeta;
        row.model_configs = configs;
      }
      close();
      renderMpNav();
      renderMpDetail();
      if (makeDefault || (isDefaultModel && newId !== model)) {
        await mpSetDefault(mpState.selected, newId);
      }
      // 新模型的上下文/视觉来自目录规则，本地没有目录：拉一次服务端元数据
      await loadModelSettings();
      mpStatus(t("mp.modelUpdated"), "ok");
    } catch (e) {
      showError(t("mp.modelSaveFailed", { error: e.message || e }));
      saveBtn.disabled = false;
    }
  }
  saveBtn.addEventListener("click", () => void save());
}
async function mpDeleteModel(model) {
  if (mpState.models.length <= 1) {
    mpStatus(t("mp.keepOneModel"), "warn");
    return;
  }
  const isDefault = mpState.selected === mpState.defaultProvider && model === mpState.defaultModel;
  const ok = await uiConfirm(t("mp.modelDeleteTitle", { model }), t("mp.modelDeleteText"), {
    okLabel: t("common.delete"),
    danger: true,
  });
  if (!ok) return;
  const next = mpState.models.filter((m) => m !== model);
  const configs = { ...mpState.modelConfigs };
  delete configs[model];
  const disabled = next.filter((m) => mpMetaFor(m).enabled === false);
  const row = mpRow(mpState.selected);
  const currentDefault = (row && row.model) || mpState.models[0] || "";
  try {
    await mpSave({
      models: next,
      model: currentDefault === model ? next[0] : currentDefault,
      disabled_models: disabled,
      model_configs: configs,
    });
    mpState.models = next;
    delete mpState.modelMeta[model];
    mpState.modelConfigs = configs;
    if (row) {
      row.models = next;
      row.model_meta = mpState.modelMeta;
      row.model_configs = configs;
    }
    if (isDefault) await mpSetDefault(mpState.selected, next[0]);
    else {
      renderMpNav();
      renderMpDetail();
      mpStatus(t("mp.modelDeleted"), "ok");
    }
  } catch (e) {
    /* mpSave 已写状态 */
  }
}
async function mpSetDefault(provider, model) {
  const row = mpRow(provider);
  if (!row || (!row.has_api_key && provider !== "ollama")) {
    mpStatus(t("mp.keyFirst"), "warn");
    return;
  }
  mpStatus(t("mp.switching"));
  try {
    const resp = await fetch("/api/settings/default", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ provider, model }),
    });
    const text = await resp.text();
    if (!resp.ok) throw new Error(text || String(resp.status));
    const result = text ? JSON.parse(text) : {};
    if (result.resolved === false) {
      mpStatus(t("mp.defaultWarn", { reason: result.warning || t("mp.unknownReason") }), "warn");
    } else {
      mpState.defaultProvider = result.provider || provider;
      mpState.defaultModel = result.model || model;
      await loadServerInfo();
      mpStatus(t("mp.defaultSwitched", { model: `${mpState.defaultProvider}/${mpState.defaultModel}` }), "ok");
    }
    renderMpDetail();
  } catch (e) {
    mpStatus(t("mp.switchFailed", { error: e.message || e }), "err");
  }
}
async function mpDeleteProvider() {
  const name = mpState.selected;
  if (!name) return;
  const row = mpRow(name);
  const ok = await uiConfirm(
    t("mp.providerDeleteTitle", { name: mpDisplayName(name) }),
    t(row && row.is_default ? "mp.providerDeleteDefaultText" : "mp.providerDeleteText"),
    { okLabel: t("common.delete"), danger: true },
  );
  if (!ok) return;
  try {
    const resp = await fetch(`/api/settings/providers/${encodeURIComponent(name)}`, {
      method: "DELETE",
    });
    const text = await resp.text();
    if (!resp.ok) throw new Error(text || String(resp.status));
    // 删的是默认供应商时服务端会自动切到别的条目（或清空 [default]），
    // 聊天区模型胶囊要跟着刷新。
    const result = text ? JSON.parse(text) : {};
    mpState.selected = "";
    await loadModelSettings();
    if (row && row.is_default) await loadServerInfo().catch(() => {});
    const message = result.default_provider
      ? t("mp.providerDeletedSwitched", { provider: mpDisplayName(result.default_provider) })
      : t("mp.providerDeleted");
    mpStatus(message, "ok");
  } catch (e) {
    const message = t("mp.deleteFailed", { error: e.message || e });
    mpStatus(message, "err");
    // 详情很长时底部状态会被滚出视野，失败原因必须浮出来
    toast(message, "error");
  }
}
async function mpCreateProvider(template) {
  mpState.templateOpen = false;
  if (template === "custom") {
    let name = "custom";
    let n = 2;
    while (mpRow(name) || mpPreset(name)) name = `custom-${n++}`;
    mpStatus(t("mp.creating"));
    try {
      const resp = await fetch("/api/settings/provider", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          provider: name,
          api_format: "openai",
          models: [],
          set_default: false,
        }),
      });
      const text = await resp.text();
      if (!resp.ok) throw new Error(text || String(resp.status));
      await loadModelSettings();
      mpSelect(name);
      mpStatus(t("mp.customAdded"), "ok");
    } catch (e) {
      mpStatus(t("mp.createFailed", { error: e.message || e }), "err");
    }
    return;
  }
  if (mpRow(template)) {
    mpSelect(template);
    return;
  }
  const preset = mpPreset(template);
  if (!preset) return;
  mpStatus(t("mp.creating"));
  try {
    const resp = await fetch("/api/settings/provider", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        provider: preset.name,
        api_format: preset.kind,
        models: preset.models || [],
        model: (preset.models && preset.models[0]) || "",
        set_default: false,
      }),
    });
    const text = await resp.text();
    if (!resp.ok) throw new Error(text || String(resp.status));
    await loadModelSettings();
    mpSelect(preset.name);
    mpStatus(t("mp.presetAdded"), "ok");
  } catch (e) {
    mpStatus(t("mp.createFailed", { error: e.message || e }), "err");
  }
}
async function loadModelSettings() {
  const nav = $("mp-nav");
  const detail = $("mp-detail");
  if (nav) nav.innerHTML = `<div class="mp-nav-loading">${t("common.loading")}</div>`;
  if (detail) detail.innerHTML = `<div class="mp-empty">${t("common.loading")}</div>`;
  try {
    const [presets, providers, current] = await Promise.all([
      fetch("/api/settings/presets").then((r) => (r.ok ? r.json() : [])),
      fetch("/api/settings/providers").then((r) => (r.ok ? r.json() : [])),
      fetch("/api/settings/provider").then((r) => (r.ok ? r.json() : {})).catch(() => ({})),
    ]);
    mpState.presets = Array.isArray(presets) ? presets : [];
    mpState.providers = Array.isArray(providers) ? providers : [];
    const defaultRow = mpState.providers.find((r) => r.is_default) || {};
    // 默认标记以 [default] 为准；CLI -p 可能临时使用其它 provider
    mpState.defaultProvider = defaultRow.name || current.provider || "";
    mpState.defaultModel = defaultRow.name
      ? defaultRow.model || current.model || ""
      : current.model || "";
    // 左侧只列已配置的供应商；未配置的模板只在「添加供应商」里出现
    const configured = (name) => Boolean(mpRow(name));
    if (!mpState.selected || !configured(mpState.selected)) {
      mpState.selected = configured(mpState.defaultProvider)
        ? mpState.defaultProvider
        : (mpState.providers[0] && mpState.providers[0].name) || "";
    }
    if (!mpState.templateOpen) mpSetModelsForSelected();
    renderMpNav();
    renderMpDetail();
  } catch (e) {
    if (detail) detail.innerHTML = `<div class="mp-empty">${t("mp.loadFailed", { error: esc(e.message || e) })}</div>`;
    if (nav) nav.innerHTML = "";
  }
}
// "Name: Value\n..." → 对象（忽略空行与无冒号行）
function parseHeaderLines(text) {
  const out = {};
  for (const line of String(text || "").split("\n")) {
    const t = line.trim();
    if (!t) continue;
    const i = t.indexOf(":");
    if (i <= 0) continue;
    out[t.slice(0, i).trim()] = t.slice(i + 1).trim();
  }
  return out;
}
// 对象 → "Name: Value\n..."
function headerLines(obj) {
  return Object.entries(obj || {}).map(([k, v]) => `${k}: ${v}`).join("\n");
}
$("mp-refresh").addEventListener("click", () => void loadModelSettings());
$("mp-add").addEventListener("click", () => {
  mpState.templateOpen = true;
  renderMpDetail();
});
$("settings-close").addEventListener("click", closeSettings);
$("settings-back").addEventListener("click", closeSettings);
$("settings-backdrop").addEventListener("click", (e) => {
  if (e.target.id === "settings-backdrop") closeSettings();
});
document.querySelectorAll(".st-nav-item").forEach((el) => {
  el.addEventListener("click", () => showSettingsSection(el.dataset.settingsSection));
});
document.addEventListener("keydown", (e) => {
  if (
    e.key === "Escape" &&
    !$("settings-backdrop").classList.contains("hidden") &&
    !document.querySelector(".backdrop:not(.hidden)") // 确认框打开时不关闭设置页
  ) {
    closeSettings();
  }
});
document.querySelectorAll("#theme-seg button").forEach((b) => {
  b.addEventListener("click", () => applyTheme(b.dataset.themeChoice));
});
document.querySelectorAll("#font-seg button").forEach((b) => {
  b.addEventListener("click", () => applyFontSize(b.dataset.font));
});
