//! 注入页面的 JS 片段（经 `Runtime.evaluate` 执行，返回 JSON 字符串）。
//!
//! 页面脚本无法区分 agent 经 CDP 派发的输入与真实用户输入（都是 isTrusted），
//! 所以 agent 的输入前不在这里设标记，防误判由 manager 的时间窗负责。

/// 枚举可见的可交互元素：给每个打上唯一的 `data-mzc-ref` 标记，返回 JSON。
/// 标记留在 DOM 上，BrowserClick / BrowserType 按 ref 定位。
pub const SNAPSHOT_JS: &str = r#"(() => {
  const selector = [
    'a[href]', 'button', 'input', 'textarea', 'select', 'summary',
    '[role=button]', '[role=link]', '[role=tab]', '[role=checkbox]',
    '[role=menuitem]', '[role=switch]', '[role=combobox]', '[role=textbox]',
    '[onclick]', '[contenteditable="true"]', '[contenteditable=""]'
  ].join(',');
  const nodes = Array.from(document.querySelectorAll(selector));
  const visible = (el) => {
    const rect = el.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return false;
    const style = getComputedStyle(el);
    return style.visibility !== 'hidden' && style.display !== 'none';
  };
  const label = (el) => {
    const parts = [
      el.innerText, el.value, el.getAttribute('aria-label'),
      el.getAttribute('placeholder'), el.getAttribute('title'),
      el.getAttribute('alt'), el.getAttribute('name')
    ];
    const text = parts.filter(Boolean).join(' ').replace(/\s+/g, ' ').trim();
    return text.slice(0, 80);
  };
  const elements = [];
  let next = 0;
  for (const el of nodes) {
    if (elements.length >= 200) break;
    if (el.closest('[data-mzc-pill]')) continue;
    if (!visible(el)) continue;
    const ref = next++;
    el.setAttribute('data-mzc-ref', String(ref));
    elements.push({ ref, tag: el.tagName.toLowerCase(), role: el.getAttribute('role') || '', text: label(el) });
  }
  return JSON.stringify({ url: location.href, title: document.title, elements });
})()"#;

/// 按 ref 解析元素，返回中心坐标与文本（页面可能已变化，解析不到就明确报错）。
/// `wx`/`wy` 是内容区在屏幕上的原点（window.screenX/Y）：原生路线用它把
/// 视口坐标换算成屏幕全局坐标做 CGEvent 点击；扩展路线忽略这两个字段。
pub const RESOLVE_JS_TEMPLATE: &str = r#"(() => {
  const el = document.querySelector('[data-mzc-ref="__REF__"]');
  if (!el) {
    return JSON.stringify({ ok: false, error: 'element not found - the page changed, take a new BrowserSnapshot' });
  }
  const rect = el.getBoundingClientRect();
  return JSON.stringify({
    ok: true,
    x: rect.left + rect.width / 2,
    y: rect.top + rect.height / 2,
    wx: window.screenX,
    wy: window.screenY,
    text: (el.innerText || el.value || el.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim().slice(0, 80)
  });
})()"#;

/// 解析 ref，找不到时报错。
pub fn resolve_js(ref_id: i64) -> String {
    RESOLVE_JS_TEMPLATE.replace("__REF__", &ref_id.to_string())
}

/// 点击元素本身（CDP 鼠标失败时的回退）。
pub const JS_CLICK_TEMPLATE: &str = r#"(() => {
  const el = document.querySelector('[data-mzc-ref="__REF__"]');
  if (!el) return JSON.stringify({ ok: false, error: 'element not found' });
  el.click();
  return JSON.stringify({ ok: true });
})()"#;

pub fn js_click(ref_id: i64) -> String {
    JS_CLICK_TEMPLATE.replace("__REF__", &ref_id.to_string())
}

/// 清空输入框内容并触发 input 事件（配合 BrowserType 的 clear）。
pub const CLEAR_JS_TEMPLATE: &str = r#"(() => {
  const el = document.querySelector('[data-mzc-ref="__REF__"]');
  if (!el) return JSON.stringify({ ok: false, error: 'element not found' });
  if ('value' in el) {
    el.value = '';
    el.dispatchEvent(new Event('input', { bubbles: true }));
  }
  return JSON.stringify({ ok: true });
})()"#;

pub fn clear_js(ref_id: i64) -> String {
    CLEAR_JS_TEMPLATE.replace("__REF__", &ref_id.to_string())
}

/// 文本注入：走原型链上的原生 value setter（React 等受控输入认账），再补
/// input/change 事件。`__TEXT__` 处嵌入 JSON 字符串字面量（合法 JS 字面量）。
pub const TYPE_TEXT_JS_TEMPLATE: &str = r#"(() => {
  const el = document.querySelector('[data-mzc-ref="__REF__"]');
  if (!el) return JSON.stringify({ ok: false, error: 'element not found' });
  const text = __TEXT__;
  if (el instanceof HTMLTextAreaElement || el instanceof HTMLInputElement) {
    const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
    Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, text);
  } else if (el.isContentEditable) {
    el.textContent = text;
  } else {
    el.value = text;
  }
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
  return JSON.stringify({ ok: true });
})()"#;

/// 文本注入脚本：ref + 文本（文本以 JSON 字面量嵌入，天然转义）。
pub fn type_text_js(ref_id: i64, text: &str) -> String {
    let literal = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
    TYPE_TEXT_JS_TEMPLATE
        .replace("__REF__", &ref_id.to_string())
        .replace("__TEXT__", &literal)
}
