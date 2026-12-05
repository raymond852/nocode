// @ts-check
// 设置页入口：legacy 模块按需加载，聊天区不必依赖它。

/** @param {string} [section] */
export async function openSettings(section) {
  const { showSettings } = await import("./legacy.js");
  showSettings(section);
}
