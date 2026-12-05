# NoCode 浏览器扩展

让 NoCode Agent 操控你日常的 Chrome（登录态都在）：打开网页、点击、输入、滚动、截图。
Agent 操作期间你在页面上点击 / 按键 / 滚动，它会自动暂停，页面右上角出现胶囊，
点「继续」或回到 NoCode 点继续即可恢复。

## 安装（开发者模式加载）

1. 在 NoCode 设置 → 浏览器 页面点「下载扩展」，得到 `nocode-browser-extension.zip` 并解压。
2. Chrome 打开 `chrome://extensions`，右上角打开「开发者模式」。
3. 点「加载已解压的扩展程序」，选择解压出的文件夹。
4. 点工具栏里的扩展图标，把 NoCode 设置页显示的 **配对 Token** 粘贴进去，保存。
   地址和端口保持默认（127.0.0.1 / 26532）即可。

## 使用

- 在 NoCode 对话里让模型操作浏览器即可，例如「打开 github.com 搜索 xxx 并截图」。
- Agent 会开一个专属标签页（不影响你正在看的页面）。
- 操作期间 Chrome 顶部会出现「…正在调试此标签页」横幅，这是 Chrome 对
  `chrome.debugger` 的强制提示，无法关闭，属正常现象。
- 你随时可以动手接管：Agent 自动暂停，点页面右上角胶囊的「继续」，或回
  NoCode Web 界面点继续。

## 文件说明

- `manifest.json` — MV3 清单（debugger / tabs / scripting / storage / alarms）
- `background.js` — service worker：gateway WebSocket ↔ chrome.debugger 桥
- `content.js` / `content.css` — 用户输入上报 + 暂停胶囊
- `popup.html` / `popup.js` — 连接状态与配对设置
