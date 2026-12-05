// @ts-check
// highlight.js core + 按需加载语法。
import hljs from "../../vendor/highlight/core.min.js";

const ALIASES = /** @type {Record<string,string>} */ ({
  js: "javascript",
  mjs: "javascript",
  cjs: "javascript",
  jsx: "javascript",
  node: "javascript",
  ts: "typescript",
  tsx: "typescript",
  mts: "typescript",
  py: "python",
  python3: "python",
  rs: "rust",
  sh: "bash",
  zsh: "bash",
  fish: "bash",
  yml: "yaml",
  md: "markdown",
  html: "xml",
  htm: "xml",
  svg: "xml",
  vue: "xml",
  svelte: "xml",
  "c++": "cpp",
  cc: "cpp",
  cxx: "cpp",
  hpp: "cpp",
  h: "c",
  cs: "csharp",
  golang: "go",
  objc: "objectivec",
  m: "objectivec",
  kt: "kotlin",
  kts: "kotlin",
  rb: "ruby",
  ps1: "powershell",
  toml: "ini",
  conf: "ini",
  docker: "dockerfile",
  make: "makefile",
  mk: "makefile",
  jsonc: "json",
  gql: "graphql",
  text: "plaintext",
  txt: "plaintext",
  pl: "perl",
  patch: "diff",
});

const GRAMMARS = new Set(
  "bash c cpp csharp css diff dockerfile go graphql ini java javascript json kotlin lua makefile markdown nginx objectivec perl php plaintext powershell python ruby rust scss shell sql swift typescript xml yaml".split(
    " ",
  ),
);

/** @type {Map<string,Promise<boolean>>} */
const loading = new Map();

/** @param {string} lang */
export function normalizeLang(lang) {
  const key = lang.toLowerCase().split(/[\s{]/)[0];
  const name = ALIASES[key] || key;
  return GRAMMARS.has(name) ? name : "";
}

/** 按文件名推断语法。 @param {string} path */
export function langOf(path) {
  const name = (path.split("/").pop() || "").toLowerCase();
  if (name === "dockerfile") return "dockerfile";
  if (name === "makefile") return "makefile";
  const dot = name.lastIndexOf(".");
  return dot < 0 ? "" : normalizeLang(name.slice(dot + 1));
}

/** @param {string} text */
export function escapeHtml(text) {
  return text.replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);
}

/** @param {string} lang */
function loadLanguage(lang) {
  let task = loading.get(lang);
  if (!task) {
    task = import(`../../vendor/highlight/languages/${lang}.min.js`).then(
      (module) => {
        hljs.registerLanguage(lang, module.default);
        return true;
      },
      () => false,
    );
    loading.set(lang, task);
  }
  return task;
}

/** 语法已就绪时直接出高亮结果，避免闪烁；否则先出转义文本。 @param {string} code @param {string} lang */
export function highlightSync(code, lang) {
  if (!lang || !hljs.getLanguage(lang)) return escapeHtml(code);
  return hljs.highlight(code, { language: lang, ignoreIllegals: true }).value;
}

/** 语法加载完补一次高亮。 @param {HTMLElement} root */
export function highlightAll(root) {
  root.querySelectorAll("code[data-lang]").forEach((node) => {
    const element = /** @type {HTMLElement} */ (node);
    const lang = element.dataset.lang || "";
    if (!lang || element.dataset.highlighted || hljs.getLanguage(lang)) return;
    loadLanguage(lang).then((ok) => {
      if (ok && element.isConnected) element.innerHTML = highlightSync(element.textContent || "", lang);
    });
  });
}

/** 确保语法已加载，供整文件视图使用。 @param {string} lang */
export async function ensureLanguage(lang) {
  if (lang && !hljs.getLanguage(lang)) await loadLanguage(lang);
}
