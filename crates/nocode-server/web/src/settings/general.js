// @ts-check
// 通用设置：语言、跟进方式、时间线显示、通知、内置终端、数据存储路径、工具搜索、提问自动继续、网络出口。
import { useEffect, useState } from "preact/hooks";
import { html } from "../core/html.js";
import { locale, setLocale, t } from "../core/i18n.js";
import { getJson, sendJson } from "../core/api.js";
import { prefs, setPrefs } from "../core/store.js";
import { canCloseToTray, inDesktop, pickFolder, syncDesktopPrefs } from "../core/desktop.js";

/** @param {{label:string,hint?:string,children:any}} props */
function Row({ label, hint, children }) {
  return html`<div class="st-row">
    <span class="st-label">${label}${hint ? html`<span class="st-sub">${hint}</span>` : null}</span>
    ${children}
  </div>`;
}

/** @param {{prefKey:string,disabled?:boolean}} props */
function Toggle({ prefKey, disabled }) {
  const value = !!(/** @type {any} */ (prefs.value)[prefKey]);
  return html`<button
    class=${"switch" + (value ? " on" : "")}
    role="switch"
    aria-checked=${value}
    disabled=${disabled}
    onClick=${() => {
      setPrefs(/** @type {any} */ ({ [prefKey]: !value }));
      syncDesktopPrefs();
    }}
  ></button>`;
}

/** @param {{value:string,options:[string,string][],onChange:(value:string)=>void}} props */
function Seg({ value, options, onChange }) {
  return html`<div class="seg">
    ${options.map(([key, label]) => html`<button class=${key === value ? "active" : ""} onClick=${() => onChange(key)}>${label}</button>`)}
  </div>`;
}

let storedLocale = /** @type {string} */ ("system");
try {
  storedLocale = localStorage.getItem("nocode.locale") || "system";
} catch {
  storedLocale = "system";
}

export function GeneralSettings() {
  void locale.value;
  const p = prefs.value;
  return html`<section class="st-section">
      <${Row} label=${t("general.locale")}>
        <${Seg}
          value=${storedLocale}
          options=${[
            ["system", t("general.localeSystem")],
            ["zh-CN", "简体中文"],
            ["en-US", "English"],
          ]}
          onChange=${(/** @type {any} */ value) => {
            storedLocale = value;
            setLocale(value);
            syncDesktopPrefs();
          }}
        />
      <//>
      <${Row} label=${t("general.followup")} hint=${t("general.followupHint")}>
        <${Seg}
          value=${p.followup}
          options=${[
            ["guide", t("followup.guide")],
            ["queue", t("followup.queue")],
          ]}
          onChange=${(/** @type {any} */ value) => setPrefs({ followup: value })}
        />
      <//>
    </section>
    <section class="st-section">
      <${Row} label=${t("general.showReasoning")}><${Toggle} prefKey="showReasoning" /><//>
      <${Row} label=${t("general.showTodos")} hint=${t("general.showTodosHint")}><${Toggle} prefKey="showTodoCards" /><//>
      <${Row} label=${t("general.groupExplore")}><${Toggle} prefKey="groupExplore" /><//>
      <${Row} label=${t("general.groupTerminal")}><${Toggle} prefKey="groupTerminal" /><//>
      <${Row} label=${t("general.groupChanges")}><${Toggle} prefKey="groupChanges" /><//>
    </section>
    <section class="st-section">
      <${Row} label=${t("general.notifications")} hint=${t("general.notificationsHint")}><${Toggle} prefKey="notifications" /><//>
      <${Row} label=${t("general.notificationSound")} hint=${t("general.notificationSoundHint")}>
        <${Toggle} prefKey="notificationSound" disabled=${!p.notifications} />
      <//>
      ${canCloseToTray()
        ? html`<${Row} label=${t("general.closeToTray")} hint=${t("general.closeToTrayHint")}><${Toggle} prefKey="closeToTray" /><//>`
        : null}
      ${inDesktop()
        ? html`<${Row} label=${t("general.keepAwake")} hint=${t("general.keepAwakeHint")}><${Toggle} prefKey="keepAwake" /><//>`
        : null}
    </section>
    <${TerminalSettings} />
    <${DataDirSettings} />
    <${ToolSearchSettings} />
    <${QuestionAutoContinueSettings} />
    <${NetworkSettings} />`;
}

/** @typedef {{font_family:string|null,inherit_system_profile:boolean}} TerminalSettingsValue */

/** 内置终端：继承系统终端 Profile、终端字体写 `v2/setting.json`，之后新开的终端生效；字号是这台机器的偏好。 */
function TerminalSettings() {
  const p = prefs.value;
  const [saved, setSaved] = useState(/** @type {TerminalSettingsValue|null} */ (null));
  const [font, setFont] = useState("");
  const [error, setError] = useState("");
  useEffect(() => {
    getJson("/api/settings/terminal")
      .then((/** @type {TerminalSettingsValue} */ value) => {
        setSaved(value);
        setFont(value.font_family || "");
      })
      .catch((failure) => setError(/** @type {Error} */ (failure).message));
  }, []);
  /** @param {Partial<TerminalSettingsValue>} patch @returns {Promise<TerminalSettingsValue|null>} */
  const save = async (patch) => {
    setError("");
    try {
      const value = await sendJson("/api/settings/terminal", patch);
      setSaved(value);
      return value;
    } catch (failure) {
      setError(/** @type {Error} */ (failure).message);
      return null;
    }
  };
  const inherit = saved?.inherit_system_profile !== false;
  const toggle = async () => {
    if (!saved) return;
    setSaved({ ...saved, inherit_system_profile: !inherit });
    if (!(await save({ inherit_system_profile: !inherit }))) setSaved(saved);
  };
  const fontDirty = !!saved && font.trim() !== (saved.font_family || "");
  const saveFont = async () => {
    const value = await save({ font_family: font.trim() });
    if (value) setFont(value.font_family || "");
  };
  return html`<section class="st-section">
    ${saved
      ? html`<${Row} label=${t("general.terminalProfile")} hint=${t("general.terminalProfileHint")}>
            <button class=${"switch" + (inherit ? " on" : "")} role="switch" aria-checked=${inherit} onClick=${toggle}></button>
          <//>
          <div class="st-row st-stack">
            <span class="st-label">${t("general.terminalFontFamily")}<span class="st-sub">${t("general.terminalFontFamilyHint")}</span></span>
            <div class="st-inline">
              <input
                type="text"
                class="st-mono"
                spellcheck="false"
                placeholder=${t("general.terminalFontFamilyPlaceholder")}
                value=${font}
                onInput=${(/** @type {any} */ e) => setFont(e.currentTarget.value)}
                onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
                  if (e.key === "Enter" && !e.isComposing && fontDirty) void saveFont();
                }}
              />
              <button class="confirm-btn" disabled=${!fontDirty} onClick=${saveFont}>${t("common.save")}</button>
            </div>
          </div>`
      : null}
    <${Row} label=${t("general.terminalFont")}>
      <${Seg}
        value=${String(p.terminalFontSize)}
        options=${["11", "12", "13", "14"].map((size) => [size, size])}
        onChange=${(/** @type {any} */ value) => setPrefs({ terminalFontSize: Number(value) })}
      />
    <//>
    ${error ? html`<span class="st-error">${error}</span>` : null}
  </section>`;
}

/** @typedef {{base_dir:string,default_base_dir:string,data_dir:string,env_override:boolean,restart_required:boolean}} DataDirValue */

/** 服务端拒绝的原因 → 文案；复制失败和别的情况都是「数据复制失败，路径未更改。」 @param {string} message */
function dataDirError(message) {
  if (message.includes("inside the current one")) return t("general.dataDirInside");
  if (message.includes("NOCODE_DATA_DIR")) return t("general.dataDirEnvLocked");
  if (message.startsWith("copy data:")) return t("general.dataDirCopyFailed");
  if (/base_dir|absolute path|not a directory|os error/.test(message)) return t("general.dataDirInvalid");
  return t("general.dataDirCopyFailed");
}

/**
 * 数据存储路径（原版 `DataBaseDirControl`）：选文件夹只改草稿，保存时才把数据复制过去，重启应用后生效。
 * 普通浏览器里没有原生目录框，路径直接填。
 */
function DataDirSettings() {
  const [info, setInfo] = useState(/** @type {DataDirValue|null} */ (null));
  const [draft, setDraft] = useState("");
  const [picking, setPicking] = useState(false);
  const [state, setState] = useState(/** @type {"idle"|"saving"|"saved"|"error"} */ ("idle"));
  const [error, setError] = useState("");
  useEffect(() => {
    getJson("/api/settings/data-dir")
      .then((/** @type {DataDirValue} */ value) => {
        setInfo(value);
        setDraft(value.base_dir);
      })
      .catch((failure) => {
        setError(/** @type {Error} */ (failure).message);
        setState("error");
      });
  }, []);
  if (!info) return error ? html`<section class="st-section"><span class="st-error">${error}</span></section>` : null;
  const desktop = inDesktop();
  const saving = state === "saving";
  const busy = saving || picking;
  const dirty = draft.trim() !== "" && draft.trim() !== info.base_dir;
  const browse = async () => {
    setPicking(true);
    try {
      const picked = await pickFolder(draft.trim() || info.base_dir);
      if (!picked) return;
      setDraft(picked);
      if (state !== "idle") setState("idle");
    } finally {
      setPicking(false);
    }
  };
  const save = async () => {
    setState("saving");
    try {
      const value = await sendJson("/api/settings/data-dir", { base_dir: draft.trim() });
      setInfo({ ...info, base_dir: value.base_dir, restart_required: value.restart_required });
      setDraft(value.base_dir);
      setState(value.restart_required ? "saved" : "idle");
    } catch (failure) {
      setError(dataDirError(/** @type {Error} */ (failure).message));
      setState("error");
    }
  };
  const status =
    state === "saving"
      ? html`<span class="st-sub" data-state="saving">${t("general.dataDirCopying")}</span>`
      : state === "error"
        ? html`<span class="st-error" data-state="error">${error}</span>`
        : state === "saved" || info.restart_required
          ? html`<span class="st-warn" data-state="saved">${t("general.dataDirRestart")}</span>`
          : null;
  return html`<section class="st-section">
    <div class="st-row st-stack">
      <span class="st-label">${t("general.dataDir")}<span class="st-sub">${t("general.dataDirHint")}</span></span>
      ${info.env_override
        ? html`<code class="st-code">${info.data_dir}</code><span class="st-sub">${t("general.dataDirEnvLocked")}</span>`
        : html`<div class="st-inline">
              <input
                type="text"
                class="st-mono"
                spellcheck="false"
                readOnly=${desktop}
                disabled=${busy}
                placeholder=${t("general.dataDirPlaceholder")}
                value=${draft}
                onInput=${(/** @type {any} */ e) => {
                  setDraft(e.currentTarget.value);
                  if (state === "error") setState("idle");
                }}
                onKeyDown=${(/** @type {KeyboardEvent} */ e) => {
                  if (e.key === "Enter" && !e.isComposing && dirty && !busy) void save();
                }}
              />
              ${desktop ? html`<button class="ghost-btn" disabled=${busy} onClick=${browse}>${t("general.dataDirBrowse")}</button>` : null}
              <button class="confirm-btn" disabled=${!dirty || busy} onClick=${save}>${t("common.save")}</button>
            </div>
            ${status}`}
    </div>
  </section>`;
}

/** 提问自动继续：写 `v2/setting.json` 的 `askUserQuestionAutoResolutionEnabled`，关掉时正在倒计时的提问立刻停表。 */
function QuestionAutoContinueSettings() {
  const [enabled, setEnabled] = useState(/** @type {boolean|null} */ (null));
  const [error, setError] = useState("");
  useEffect(() => {
    getJson("/api/settings/question-auto-continue")
      .then((value) => setEnabled(value.enabled !== false))
      .catch((failure) => setError(/** @type {Error} */ (failure).message));
  }, []);
  if (enabled === null) return error ? html`<section class="st-section"><span class="st-error">${error}</span></section>` : null;
  const toggle = async () => {
    const next = !enabled;
    setEnabled(next);
    setError("");
    try {
      await sendJson("/api/settings/question-auto-continue", { enabled: next });
    } catch (failure) {
      setEnabled(!next);
      setError(/** @type {Error} */ (failure).message);
    }
  };
  return html`<section class="st-section">
    <${Row} label=${t("general.questionAutoContinue")} hint=${t("general.questionAutoContinueHint")}>
      <button class=${"switch" + (enabled ? " on" : "")} role="switch" aria-checked=${enabled} onClick=${toggle}></button>
    <//>
    ${error ? html`<span class="st-error">${error}</span>` : null}
  </section>`;
}

/** 工具搜索：写 `v2/setting.json` 的 `toolSearchMode`，新会话生效。 */
function ToolSearchSettings() {
  const [mode, setMode] = useState(/** @type {string|null} */ (null));
  const [status, setStatus] = useState("");
  useEffect(() => {
    getJson("/api/settings/tool-search")
      .then((value) => setMode(value.mode || "off"))
      .catch((error) => setStatus(/** @type {Error} */ (error).message));
  }, []);
  if (mode === null) return status ? html`<section class="st-section"><span class="st-error">${status}</span></section>` : null;
  const change = async (/** @type {string} */ value) => {
    const previous = mode;
    setMode(value);
    setStatus("");
    try {
      await sendJson("/api/settings/tool-search", { mode: value });
      setStatus(t("general.toolSearchSaved"));
    } catch (error) {
      setMode(previous);
      setStatus(/** @type {Error} */ (error).message);
    }
  };
  return html`<section class="st-section">
    <${Row} label=${t("general.toolSearch")} hint=${t("general.toolSearchHint")}>
      <${Seg}
        value=${mode}
        options=${[
          ["off", t("general.toolSearchOff")],
          ["auto", t("general.toolSearchAuto")],
          ["local", t("general.toolSearchLocal")],
        ]}
        onChange=${change}
      />
    <//>
    ${status ? html`<span class="st-sub">${status}</span>` : null}
  </section>`;
}

const NETWORK_FIELDS = /** @type {const} */ ([
  ["http_proxy", "network.proxy", "network.proxyHint", "network.proxyPlaceholder"],
  ["no_proxy", "network.noProxy", "network.noProxyHint", "network.noProxyPlaceholder"],
  ["ca_cert_file", "network.caCert", "network.caCertHint", "network.caCertPlaceholder"],
]);

/** 服务端的校验错误 → 文案。 @type {Record<string,string>} */
const SAVE_ERRORS = {
  "invalid proxy address": "network.invalidProxy",
  "certificate file not found": "network.caMissing",
};

/** 写 config.toml 的 `[network]`；已建好的连接不变，重启应用后全部生效。 */
function NetworkSettings() {
  const [form, setForm] = useState(/** @type {Record<string,string>|null} */ (null));
  const [saved, setSaved] = useState(/** @type {Record<string,string>|null} */ (null));
  const [status, setStatus] = useState(/** @type {{ok:boolean,text:string}|null} */ (null));
  useEffect(() => {
    getJson("/api/settings/network")
      .then((value) => {
        setForm(value);
        setSaved(value);
      })
      .catch((error) => setStatus({ ok: false, text: /** @type {Error} */ (error).message }));
  }, []);
  if (!form) return status ? html`<section class="st-section"><span class="st-error">${status.text}</span></section>` : null;
  const dirty = NETWORK_FIELDS.some(([key]) => (form[key] || "") !== (saved?.[key] || ""));
  const save = async () => {
    try {
      await sendJson("/api/settings/network", form);
      setSaved(form);
      setStatus({ ok: true, text: t("network.saved") });
    } catch (error) {
      const message = /** @type {Error} */ (error).message;
      const known = SAVE_ERRORS[message];
      setStatus({ ok: false, text: known ? t(known) : message });
    }
  };
  return html`<section class="st-section st-form">
    ${NETWORK_FIELDS.map(
      ([key, label, hint, placeholder]) => html`<div class="st-row st-stack" key=${key}>
        <span class="st-label">${t(label)}<span class="st-sub">${t(hint)}</span></span>
        <input
          type="text"
          spellcheck="false"
          placeholder=${t(placeholder)}
          value=${form[key] || ""}
          onInput=${(/** @type {any} */ e) => {
            setForm({ ...form, [key]: e.currentTarget.value });
            setStatus(null);
          }}
        />
      </div>`,
    )}
    <div class="st-actions">
      ${status ? html`<span class=${status.ok ? "st-sub" : "st-error"}>${status.text}</span>` : null}
      <button class="confirm-btn" disabled=${!dirty} onClick=${save}>${t("common.save")}</button>
    </div>
  </section>`;
}
