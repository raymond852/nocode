// 弹窗：显示连接状态，编辑 host / port / token 并保存。

const statusEl = document.getElementById('status');
const hostEl = document.getElementById('host');
const portEl = document.getElementById('port');
const tokenEl = document.getElementById('token');
const savedEl = document.getElementById('saved');

chrome.runtime.sendMessage({ type: 'mzc_status' }, (res) => {
  if (chrome.runtime.lastError || !res) {
    statusEl.innerHTML = '<span class="bad">扩展初始化失败，请重新加载扩展</span>';
    return;
  }
  if (res.connected) {
    statusEl.innerHTML = '<span class="ok">● 已连接到 NoCode</span>';
  } else if (res.configured) {
    statusEl.innerHTML = '<span class="bad">● 未连接（检查 NoCode 是否在运行）</span>';
  } else {
    statusEl.innerHTML = '<span class="bad">● 未配对（填写下方 Token）</span>';
  }
});

chrome.storage.local.get(['host', 'port', 'token'], (res) => {
  hostEl.value = res.host ?? '127.0.0.1';
  portEl.value = res.port ?? 26532;
  tokenEl.value = res.token ?? '';
});

document.getElementById('save').addEventListener('click', () => {
  const host = hostEl.value.trim() || '127.0.0.1';
  const port = Number.parseInt(portEl.value.trim(), 10) || 26532;
  const token = tokenEl.value.trim();
  chrome.storage.local.set({ host, port, token }, () => {
    savedEl.style.visibility = 'visible';
    setTimeout(() => window.close(), 600);
  });
});
