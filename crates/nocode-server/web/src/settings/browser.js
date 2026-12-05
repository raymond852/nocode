// @ts-check
// 浏览器操作设置（config.toml 的 [browser]）：驱动方式、开关、自动暂停 +
// 原生路线的就绪检查 / 扩展路线的端口、token 与扩展安装。
import { useEffect, useState } from "preact/hooks";
import { getJson, sendJson } from "../core/api.js";
import { html } from "../core/html.js";
import { t } from "../core/i18n.js";
import { toast } from "../core/ui.js";

/** @param {{on:boolean,onClick:()=>void}} props */
function Switch({ on, onClick }) {
  return html`<button class=${"switch" + (on ? " on" : "")} role="switch" aria-checked=${on} onClick=${onClick}></button>`;
}

/** 系统设置深链（桌面壳放行该 scheme；纯浏览器模式下不可用则忽略）。 */
async function openPrivacyPane(/** @type {string} */ pane) {
  const url = `x-apple.systempreferences:com.apple.preference.security?${pane}`;
  const tauri = /** @type {any} */ (window).__TAURI__;
  if (tauri?.core?.invoke) {
    try {
      await tauri.core.invoke("desktop_open_external", { url });
    } catch {
      /* 非 macOS / 桌面壳拒绝时静默 */
    }
  }
}

/** 就绪检查行：ok=true 绿勾 / false 红叉 / undefined 未检测。 */
function CheckRow(/** @type {{label:string,ok:boolean|undefined,hint?:string,pane?:string}} */ props) {
  const state = props.ok === undefined ? t("settings.browser.checkUnknown") : props.ok ? t("settings.browser.checkOk") : t("settings.browser.checkMissing");
  const cls = props.ok === undefined ? "st-sub" : props.ok ? "st-sub ok-text" : "st-sub st-error";
  return html`<div class="st-row st-row-between">
    <span class="st-label st-label-wide">
      ${props.label}${props.hint ? html`<span class="st-sub">${props.hint}</span>` : null}
    </span>
    <span style="display:flex;align-items:center;gap:8px;">
      ${props.ok === false && props.pane
        ? html`<button class="ghost-btn small" onClick=${() => openPrivacyPane(props.pane)}>
            ${t("settings.browser.openSettings")}
          </button>`
        : null}
      <span class=${cls}>${state}</span>
    </span>
  </div>`;
}

export function BrowserSettings() {
  const [form, setForm] = useState(/** @type {any|null} */ (null));
  const [saved, setSaved] = useState(/** @type {any|null} */ (null));
  const [status, setStatus] = useState(/** @type {{ok:boolean,text:string}|null} */ (null));
  const [live, setLive] = useState(/** @type {any} */ (null));

  useEffect(() => {
    let mounted = true;
    getJson("/api/settings/browser")
      .then((value) => {
        if (!mounted) return;
        setForm(value);
        setSaved(value);
      })
      .catch((error) => setStatus({ ok: false, text: /** @type {Error} */ (error).message }));
    return () => {
      mounted = false;
    };
  }, []);

  // 状态轮询：扩展连接 / 原生就绪检查
  useEffect(() => {
    let mounted = true;
    const load = () =>
      getJson("/api/browser/status")
        .then((value) => mounted && setLive(value))
        .catch(() => {});
    load();
    const timer = setInterval(load, 3000);
    return () => {
      mounted = false;
      clearInterval(timer);
    };
  }, []);

  if (!form) return status ? html`<section class="st-section"><span class="st-error">${status.text}</span></section>` : null;
  const backend = form.backend ?? "native";
  const dirty =
    form.enabled !== saved?.enabled ||
    form.backend !== saved?.backend ||
    form.port !== saved?.port ||
    form.auto_pause !== saved?.auto_pause;

  const save = async () => {
    try {
      await sendJson("/api/settings/browser", form);
      setSaved(form);
      setStatus({ ok: true, text: t("settings.browser.saved") });
    } catch (error) {
      setStatus({ ok: false, text: /** @type {Error} */ (error).message });
    }
  };

  /** 下载扩展 zip（fetch 经桥，两种运行模式都可用）。 */
  const download = async () => {
    try {
      const response = await fetch("/api/browser/extension.zip");
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const blob = await response.blob();
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement("a");
      anchor.href = url;
      anchor.download = "nocode-browser-extension.zip";
      anchor.click();
      URL.revokeObjectURL(url);
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    }
  };

  const rotate = async () => {
    try {
      await sendJson("/api/browser/token", {});
      setStatus({ ok: true, text: t("settings.browser.rotated") });
      const value = await getJson("/api/browser/status");
      setLive(value);
    } catch (error) {
      toast(/** @type {Error} */ (error).message, "error");
    }
  };

  const copyToken = async () => {
    const token = live?.token ?? "";
    try {
      await navigator.clipboard.writeText(token);
      toast(t("settings.browser.tokenCopied"), "ok");
    } catch {
      toast(t("settings.browser.tokenCopyFailed"), "error");
    }
  };

  const native = live?.native;

  return html`<section class="st-section st-form">
    <div class="st-row">
      <span class="st-label st-label-wide">
        ${t("settings.browser.backend")}<span class="st-sub">${t("settings.browser.backendHint")}</span>
      </span>
      <select
        value=${backend}
        onChange=${(/** @type {any} */ e) => {
          setForm({ ...form, backend: e.currentTarget.value });
          setStatus(null);
        }}
      >
        <option value="native">${t("settings.browser.backendNative")}</option>
        <option value="extension">${t("settings.browser.backendExtension")}</option>
      </select>
    </div>
    <div class="st-row st-row-between">
      <span class="st-label st-label-wide">
        ${t("settings.browser.enabled")}<span class="st-sub">${t("settings.browser.enabledHint")}</span>
      </span>
      <${Switch}
        on=${form.enabled}
        onClick=${() => {
          setForm({ ...form, enabled: !form.enabled });
          setStatus(null);
        }}
      />
    </div>
    <div class="st-row st-row-between">
      <span class="st-label st-label-wide">
        ${t("settings.browser.autoPause")}<span class="st-sub">${t("settings.browser.autoPauseHint")}</span>
      </span>
      <${Switch}
        on=${form.auto_pause}
        onClick=${() => {
          setForm({ ...form, auto_pause: !form.auto_pause });
          setStatus(null);
        }}
      />
    </div>
    ${
      backend === "native"
        ? html`<div class="st-stack">
            <span class="st-label st-label-wide">${t("settings.browser.checks")}</span>
            <${CheckRow} label=${t("settings.browser.checkChrome")} ok=${native?.chromeRunning} />
            <${CheckRow}
              label=${t("settings.browser.checkAccessibility")}
              ok=${native?.accessibility}
              pane="Privacy_Accessibility"
            />
            <${CheckRow}
              label=${t("settings.browser.checkScreenRecording")}
              ok=${native?.screenRecording}
              hint=${t("settings.browser.restartHint")}
              pane="Privacy_ScreenCapture"
            />
            <${CheckRow}
              label=${t("settings.browser.checkJs")}
              ok=${native?.jsEnabled}
              hint=${t("settings.browser.jsHint")}
            />
          </div>`
        : null
    }
    ${
      backend === "extension"
        ? html`<div>
            <div class="st-row">
              <span class="st-label st-label-wide">
                ${t("settings.browser.port")}<span class="st-sub">${t("settings.browser.portHint")}</span>
              </span>
              <input
                type="text"
                inputmode="numeric"
                spellcheck="false"
                value=${String(form.port ?? "")}
                onInput=${(/** @type {any} */ e) => {
                  const port = Number.parseInt(e.currentTarget.value, 10);
                  setForm({ ...form, port: Number.isFinite(port) ? port : 0 });
                  setStatus(null);
                }}
              />
            </div>
            <div class="st-row">
              <span class="st-label st-label-wide">${t("settings.browser.status")}</span>
              <span class=${live?.connected ? "st-sub ok-text" : "st-sub st-error"}>
                ${live?.connected ? t("settings.browser.connected") : t("settings.browser.disconnected")}
              </span>
            </div>
            <div class="st-stack">
              <span class="st-label st-label-wide">
                ${t("settings.browser.token")}<span class="st-sub">${t("settings.browser.tokenHint")}</span>
              </span>
              <div class="st-token-row">
                <code class="st-token" title=${live?.token ?? ""}>${live?.token ?? "…"}</code>
                <button class="ghost-btn small" onClick=${copyToken}>${t("settings.browser.copyToken")}</button>
                <button class="ghost-btn small" onClick=${rotate}>${t("settings.browser.rotate")}</button>
              </div>
            </div>
            <div class="st-stack">
              <span class="st-label st-label-wide">${t("settings.browser.install")}</span>
              <p class="st-hint">
                ${t("settings.browser.step1")}<br />
                ${t("settings.browser.step2")}<br />
                ${t("settings.browser.step3")}<br />
                ${t("settings.browser.step4")}
              </p>
              <div>
                <button class="confirm-btn small" onClick=${download}>${t("settings.browser.download")}</button>
              </div>
            </div>
          </div>`
        : null
    }
    <div class="st-actions">
      ${status ? html`<span class=${status.ok ? "st-sub" : "st-error"}>${status.text}</span>` : null}
      <button class="confirm-btn" disabled=${!dirty} onClick=${save}>${t("common.save")}</button>
    </div>
    <p class="st-hint">${backend === "native" ? t("settings.browser.nativeNote") : t("settings.browser.debuggerNote")}</p>
  </section>`;
}
