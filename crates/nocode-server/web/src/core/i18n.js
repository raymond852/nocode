// @ts-check
// t()：只有 zh-CN / en-US，默认跟随系统。
import { signal } from "@preact/signals";
import { EN_US, ZH_CN } from "./locales.js";

const STORE_KEY = "nocode.locale";

/** @returns {"zh-CN"|"en-US"} */
function detect() {
  let saved = null;
  try {
    saved = localStorage.getItem(STORE_KEY);
  } catch {
    saved = null;
  }
  if (saved === "zh-CN" || saved === "en-US") return saved;
  return navigator.language.toLowerCase().startsWith("zh") ? "zh-CN" : "en-US";
}

export const locale = signal(detect());

/** @param {"zh-CN"|"en-US"|"system"} value */
export function setLocale(value) {
  try {
    if (value === "system") localStorage.removeItem(STORE_KEY);
    else localStorage.setItem(STORE_KEY, value);
  } catch {
    // 存不了就只改当前页面
  }
  locale.value = value === "system" ? detect() : value;
  document.documentElement.lang = locale.value;
}

/**
 * @param {string} key
 * @param {Record<string,string|number>} [vars]
 */
export function t(key, vars) {
  const table = /** @type {any} */ (locale.value === "zh-CN" ? ZH_CN : EN_US);
  // count 为 1 时先找同一语言的 `<key>.one`（英文单数），中文不配就用原句。
  const singular = vars && Number(vars.count) === 1 ? table[`${key}.one`] : undefined;
  /** @type {string} */
  let text = singular ?? table[key] ?? /** @type {any} */ (EN_US)[key] ?? key;
  if (vars) {
    for (const [name, value] of Object.entries(vars)) text = text.replaceAll(`{${name}}`, String(value));
  }
  return text;
}
