// @ts-check
// 供应商显示名：设置页的供应商导航和输入框的模型菜单共用，两处说法一致。

/** @type {Record<string,string>} */
const PRESET_LABELS = {
  zai: "Z.ai (GLM)",
  bigmodel: "BigModel (GLM)",
  anthropic: "Anthropic",
  openai: "OpenAI",
  deepseek: "DeepSeek",
  ollama: "Ollama",
};

/** 内置供应商用产品名，自定义供应商用配置里的名字。 @param {string} name */
export function providerLabel(name) {
  return PRESET_LABELS[name] || name;
}

/** 没有图标素材，用显示名首字母当标识。 @param {string} name */
export function providerInitial(name) {
  return (providerLabel(name).trim()[0] || "?").toUpperCase();
}
