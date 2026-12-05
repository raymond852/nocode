// @ts-check
// 每会话草稿：文本与附件跨切换、跨刷新保留。

const KEY = "nocode.drafts";
const SAVE_DELAY_MS = 300;

/** @typedef {{text:string,attachments:any[]}} Draft */

/** @returns {Record<string,Draft>} */
function load() {
  try {
    return JSON.parse(localStorage.getItem(KEY) || "{}");
  } catch {
    return {};
  }
}

const drafts = load();
let timer = 0;

function persist() {
  clearTimeout(timer);
  timer = window.setTimeout(() => {
    try {
      localStorage.setItem(KEY, JSON.stringify(drafts));
    } catch {
      // 图片太大超配额时退回只存文本，内存里的草稿不受影响
      const slim = Object.fromEntries(
        Object.entries(drafts).map(([key, draft]) => [
          key,
          { text: draft.text, attachments: draft.attachments.filter((a) => a.kind !== "image") },
        ]),
      );
      try {
        localStorage.setItem(KEY, JSON.stringify(slim));
      } catch {
        // 存储不可用：只在本页有效
      }
    }
  }, SAVE_DELAY_MS);
}

/** @param {string} key @returns {Draft} */
export function getDraft(key) {
  return drafts[key] || { text: "", attachments: [] };
}

/** @param {string} key @param {Draft} draft */
export function setDraft(key, draft) {
  if (!draft.text && !draft.attachments.length) delete drafts[key];
  else drafts[key] = draft;
  persist();
}
