// @ts-check
// 主题与字号：启动时就要生效，不能等设置页加载。

/** @param {string} key */
function read(key) {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

/** @param {string} key @param {string} value */
function write(key, value) {
  try {
    localStorage.setItem(key, value);
  } catch {
    // 只在本页生效
  }
}

export const uiPrefs = { theme: read("nocode-theme-choice") || "system", font: read("nocode-font") || "14" };

const lightQuery = matchMedia("(prefers-color-scheme: light)");

/** @param {string} theme @param {boolean} [persist] */
export function applyTheme(theme, persist = true) {
  const effective = theme === "system" ? (lightQuery.matches ? "light" : "dark") : theme;
  document.documentElement.dataset.theme = effective;
  if (persist) {
    uiPrefs.theme = theme;
    write("nocode-theme-choice", theme);
  }
}

/** @param {string} px @param {boolean} [persist] */
export function applyFontSize(px, persist = true) {
  document.documentElement.style.setProperty("--ui-font-size", `${px}px`);
  if (persist) {
    uiPrefs.font = px;
    write("nocode-font", px);
  }
}

export function switchTheme() {
  applyTheme(document.documentElement.dataset.theme === "dark" ? "light" : "dark");
}

export function startTheme() {
  applyTheme(uiPrefs.theme, false);
  applyFontSize(uiPrefs.font, false);
  lightQuery.addEventListener("change", () => {
    if (uiPrefs.theme === "system") applyTheme("system", false);
  });
}
