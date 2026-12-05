// NoCode 内容脚本：agent 标签页上的用户输入上报 + 暂停胶囊 UI。
//
// agent 的 CDP 输入与真实用户输入在页面里都是 isTrusted=true，这里不区分，
// 防误判由服务端 manager 的抑制窗负责（agent 每次输入前后会拉长抑制窗）。

(() => {
  let isAgentTab = false;
  let pillShown = false;
  let pillElement = null;

  chrome.runtime.onMessage.addListener((message, _sender, reply) => {
    if (message?.type === 'mzc_agent_tab') {
      isAgentTab = true;
    } else if (message?.type === 'mzc_pill') {
      pillShown = !!message.on;
      renderPill();
    } else if (message?.type === 'mzc_pill_state') {
      reply({ shown: pillShown });
    }
  });

  // 页面刷新后问一遍状态（background 在 tabs.onUpdated complete 时也会主动重发）
  try {
    chrome.runtime.sendMessage({ type: 'mzc_pill_state' }, (res) => {
      if (chrome.runtime.lastError) return;
      if (res?.agentTab) isAgentTab = true;
      if (res?.paused) {
        pillShown = true;
        renderPill();
      }
    });
  } catch {}

  const report = (kind) => (event) => {
    if (!isAgentTab || event.isTrusted !== true) return;
    try {
      chrome.runtime.sendMessage({ type: 'mzc_user_input', kind }).catch(() => {});
    } catch {}
  };
  document.addEventListener('pointerdown', report('pointerdown'), true);
  document.addEventListener('keydown', report('keydown'), true);
  document.addEventListener('wheel', report('wheel'), { capture: true, passive: true });

  function texts() {
    const zh = (navigator.language ?? '').toLowerCase().startsWith('zh');
    return zh
      ? {
          message: '你正在操作，NoCode 已暂停，完成后请点击',
          resume: '继续',
        }
      : {
          message: 'You are in control - NoCode is paused. Click',
          resume: 'Resume',
        };
  }

  function renderPill() {
    if (!pillShown) {
      pillElement?.remove();
      pillElement = null;
      return;
    }
    if (pillElement) return;
    const copy = texts();
    pillElement = document.createElement('div');
    pillElement.id = 'mzc-pill';
    pillElement.setAttribute('data-mzc-pill', '1');

    const text = document.createElement('span');
    text.className = 'mzc-pill-text';
    text.textContent = copy.message;

    const button = document.createElement('button');
    button.className = 'mzc-pill-continue';
    button.type = 'button';
    button.textContent = copy.resume;
    button.addEventListener('click', () => {
      // 点击「继续」本身也是一次 pointerdown；先摘掉胶囊再上报恢复
      pillShown = false;
      renderPill();
      try {
        chrome.runtime.sendMessage({ type: 'mzc_resume' }).catch(() => {});
      } catch {}
    });

    pillElement.append(text, button);
    (document.body ?? document.documentElement).appendChild(pillElement);
  }
})();
