// NoCode 浏览器扩展后台：NoCode 服务（gateway WS）↔ chrome.debugger 的桥。
//
// JSON 文本帧协议：
//   发给服务：hello / attached / detached / tab_updated / cdp_result /
//            debugger_event / user_input / resume
//   来自服务：open_tab / command(CDP) / ui(show_pill|hide_pill) / close_tab
//
// MV3 service worker 会休眠：活跃 WebSocket 会续命（Chrome 116+），
// 断线后指数退避重连，休眠醒来靠 alarms + 顶层 init 再连。

const RECONNECT_BASE_MS = 1000;
const RECONNECT_MAX_MS = 15000;

let ws = null;
let settings = { host: '127.0.0.1', port: 26532, token: '' };
let agentTabId = null;
let attached = false;
let paused = false;
let reconnectAttempts = 0;
let reconnectTimer = null;

init();

async function init() {
  const stored = await chrome.storage.local.get(['host', 'port', 'token', 'agentTabId']);
  settings = { ...settings, host: stored.host ?? settings.host, port: stored.port ?? settings.port, token: stored.token ?? settings.token };
  agentTabId = typeof stored.agentTabId === 'number' ? stored.agentTabId : null;
  connect();

  chrome.alarms.create('keepalive', { periodInMinutes: 1 });
  chrome.alarms.onAlarm.addListener((alarm) => {
    if (alarm.name === 'keepalive' && (!ws || ws.readyState > 1)) connect();
  });

  chrome.runtime.onMessage.addListener((message, sender, reply) => {
    if (message?.type === 'mzc_user_input' && sender.tab?.id === agentTabId) {
      send({ type: 'user_input', kind: message.kind });
    } else if (message?.type === 'mzc_resume') {
      paused = false;
      send({ type: 'resume' });
    } else if (message?.type === 'mzc_pill_state') {
      reply({ paused, agentTab: sender.tab?.id === agentTabId });
    } else if (message?.type === 'mzc_status') {
      reply({ connected: !!(ws && ws.readyState === 1), configured: !!settings.token, agentTabId });
    }
  });

  // agent 标签页的导航与标题变化
  chrome.tabs.onUpdated.addListener((tabId, info, tab) => {
    if (tabId !== agentTabId) return;
    if (info.status === 'complete') {
      markAgentTab(tabId);
      if (paused) showPill(true); // 新文档里胶囊丢了，还在暂停就重挂
    }
    if (info.url || info.title) {
      send({ type: 'tab_updated', tab_id: tabId, url: info.url ?? tab.url ?? '', title: info.title ?? tab.title ?? '' });
    }
  });

  chrome.tabs.onRemoved.addListener((tabId) => {
    if (tabId !== agentTabId) return;
    agentTabId = null;
    attached = false;
    chrome.storage.local.remove('agentTabId');
    send({ type: 'detached', tab_id: tabId });
  });

  // CDP 域事件透传（Page.loadEventFired 等，attach 时已 Page.enable）
  chrome.debugger.onEvent.addListener((source, method, params) => {
    if (source.tabId !== agentTabId) return;
    send({ type: 'debugger_event', method, params });
  });

  chrome.debugger.onDetach.addListener((source) => {
    if (source.tabId !== agentTabId) return;
    attached = false;
    agentTabId = null;
    chrome.storage.local.remove('agentTabId');
    send({ type: 'detached', tab_id: source.tabId });
  });
}

function connect() {
  if (!settings.token) return; // 未配对不连
  if (ws && ws.readyState <= 1) return;
  clearTimeout(reconnectTimer);
  const url = `ws://${settings.host}:${settings.port}/browser?token=${encodeURIComponent(settings.token)}`;
  try {
    ws = new WebSocket(url);
  } catch {
    scheduleReconnect();
    return;
  }
  ws.onopen = () => {
    reconnectAttempts = 0;
    send({ type: 'hello', version: 1 });
    // worker 重启后恢复 attach 并上报标签页
    if (agentTabId != null) {
      chrome.tabs
        .get(agentTabId)
        .then(async (tab) => {
          await attach(tab.id);
          send({ type: 'attached', tab_id: tab.id, url: tab.url ?? '', title: tab.title ?? '' });
        })
        .catch(() => {
          agentTabId = null;
          chrome.storage.local.remove('agentTabId');
        });
    }
  };
  ws.onclose = scheduleReconnect;
  ws.onerror = () => {};
  ws.onmessage = (event) => {
    let message;
    try {
      message = JSON.parse(event.data);
    } catch {
      return;
    }
    onGatewayMessage(message);
  };
}

function scheduleReconnect() {
  if (ws && ws.readyState === 1) return;
  const delay = Math.min(RECONNECT_BASE_MS * 2 ** reconnectAttempts, RECONNECT_MAX_MS);
  reconnectAttempts = Math.min(reconnectAttempts + 1, 10);
  clearTimeout(reconnectTimer);
  reconnectTimer = setTimeout(connect, delay + Math.random() * 250);
}

function send(message) {
  if (ws && ws.readyState === 1) {
    try {
      ws.send(JSON.stringify(message));
    } catch {
      // 连接正在断开；重连后状态会重新上报
    }
  }
}

// 服务端消息
async function onGatewayMessage(message) {
  if (message.type === 'open_tab') {
    await openAgentTab(message.url);
  } else if (message.type === 'command') {
    runCommand(message);
  } else if (message.type === 'ui') {
    if (message.action === 'show_pill') {
      paused = true;
      showPill(true);
    } else if (message.action === 'hide_pill') {
      paused = false;
      showPill(false);
    }
  } else if (message.type === 'close_tab') {
    if (agentTabId != null) chrome.tabs.remove(agentTabId).catch(() => {});
  }
}

async function openAgentTab(url) {
  // 已有 agent 标签页就在原地导航；没有（或被关了）就新建
  let tab = null;
  if (agentTabId != null) {
    try {
      tab = await chrome.tabs.update(agentTabId, { url, active: true });
    } catch {
      agentTabId = null;
      attached = false;
    }
  }
  if (!tab) {
    try {
      tab = await chrome.tabs.create({ url, active: true });
    } catch (error) {
      send({ type: 'log', error: String(error) });
      return;
    }
    agentTabId = tab.id;
    await chrome.storage.local.set({ agentTabId: tab.id });
  }
  try {
    await attach(tab.id);
  } catch (error) {
    send({ type: 'log', error: String(error) });
    return;
  }
  send({ type: 'attached', tab_id: tab.id, url, title: tab.title ?? '' });
}

function attach(tabId) {
  return new Promise((resolve, reject) => {
    chrome.debugger.attach({ tabId }, '1.3', () => {
      const error = chrome.runtime.lastError;
      if (error && !/already attached/i.test(error.message ?? '')) {
        reject(new Error(error.message));
        return;
      }
      attached = true;
      // Page 域事件（loadEventFired）要等服务端导航前就绪：enable 完成再上报 attached
      chrome.debugger.sendCommand({ tabId }, 'Page.enable', {}, () => {
        void chrome.runtime.lastError;
        markAgentTab(tabId);
        resolve();
      });
    });
  });
}

function markAgentTab(tabId) {
  try {
    chrome.scripting.executeScript({
      target: { tabId },
      func: (flag) => {
        try {
          window.__mzcAgentTab = flag;
        } catch {}
      },
      args: [true],
    });
  } catch {}
  try {
    chrome.tabs.sendMessage(tabId, { type: 'mzc_agent_tab' }).catch(() => {});
  } catch {}
}

function showPill(on) {
  if (agentTabId == null) return;
  try {
    chrome.tabs.sendMessage(agentTabId, { type: 'mzc_pill', on }).catch(() => {});
  } catch {}
}

function runCommand(message) {
  if (agentTabId == null) {
    send({ type: 'cdp_result', id: message.id, ok: false, error: 'no agent tab' });
    return;
  }
  chrome.debugger.sendCommand({ tabId: agentTabId }, message.method, message.params ?? {}, (result) => {
    const error = chrome.runtime.lastError;
    if (error) {
      send({ type: 'cdp_result', id: message.id, ok: false, error: error.message ?? 'command failed' });
    } else {
      send({ type: 'cdp_result', id: message.id, ok: true, result: result ?? {} });
    }
  });
}
