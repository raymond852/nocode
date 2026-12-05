//! 浏览器会话管理：驱动后端分发、agent 标签页、暂停状态机与事件广播。
//!
//! 两条驱动路线（[`BrowserBackend`]）：
//! - `native`（默认，macOS）：[`super::native`] 经 AppleScript + CGEvent 直接
//!   操控日常 Chrome；用户输入靠 listen-only CGEventTap 监听，agent 驱动期间
//!   用户动手即暂停（桌面壳订阅事件弹浮窗）。
//! - `extension`：扩展 WS 连上来后（[`BrowserManager::attach_client`]），CDP
//!   指令经扩展的 `chrome.debugger` 执行。
//!
//! 工具调用方（会话）经 [`BrowserManager::prepare_call`] 登记，事件据此带回
//! `session_id`，宿主把事件转发给对应会话的前端。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot, Notify};
use tokio_util::sync::CancellationToken;

use base64::Engine as _;

use super::scripts;
use super::transport::BrowserTransport;

/// 一次 agent 输入后的抑制窗口：CDP 派发的输入在页面里同样是 isTrusted=true，
/// content script 分不出来，靠时间窗防止 agent 自己的点击触发暂停。
const ACTING_WINDOW: Duration = Duration::from_millis(900);
/// agent 停止操作后的 lingering 窗口：期间用户动手仍算「接管」（豆包同款语义），
/// 窗口外（会话闲置）的页面点击不触发暂停，避免下一轮工具莫名其妙阻塞。
const DRIVE_LINGER: Duration = Duration::from_secs(8);
/// 单条 CDP 指令的超时。
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// 等扩展开出标签页的超时。
const OPEN_TAB_TIMEOUT: Duration = Duration::from_secs(20);
/// 等页面 load 事件的超时（BrowserNavigate 把超时当「仍在加载」处理，不算失败）。
const LOAD_EVENT_TIMEOUT: Duration = Duration::from_secs(15);

/// 扩展未连接时的统一报错文案（工具输出，英文与其它工具一致）。
pub const EXTENSION_NOT_CONNECTED: &str = "Browser extension is not connected. Install the NoCode browser extension in Chrome and pair it from NoCode settings (browser section), then retry.";

/// 原生路线下 agent 标签页被用户关掉（或窗口没了）时的报错；manager 收到后
/// 清空标签页，下一次 BrowserNavigate 重新开一个。
pub const TAB_GONE: &str = "Agent tab was closed - call BrowserNavigate to open a new one.";

/// 浏览器状态变化事件；宿主转发给对应会话的前端（`browser.state` 通知）。
#[derive(Debug, Clone)]
pub struct BrowserEvent {
    /// `extension_connected` / `extension_disconnected` / `tab_opened` /
    /// `tab_navigated` / `tab_closed` / `paused` / `resumed`。
    pub state: &'static str,
    pub session_id: Option<String>,
    pub url: Option<String>,
    pub title: Option<String>,
}

/// agent 标签页快照。`window_id` 只在原生路线有值（AppleScript 的 window id），
/// 扩展路线恒为 0。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTab {
    pub tab_id: i64,
    pub window_id: i64,
    pub url: String,
    pub title: String,
}

/// 驱动后端：原生 macOS 自动化（默认）或 Chrome 扩展桥接。
/// 配置 `[browser] backend = "native" | "extension"`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserBackend {
    #[default]
    Native,
    Extension,
}

/// 行为开关（config `[browser]` 解析后传入）。
#[derive(Debug, Clone, Copy)]
pub struct BrowserOptions {
    /// 用户在页面上动手时自动暂停；关闭后只能手动暂停/继续。
    pub auto_pause: bool,
    /// 驱动后端。
    pub backend: BrowserBackend,
}

/// 供宿主查询的状态（`/api/browser/status`）。
#[derive(Debug, Clone)]
pub struct BrowserStatus {
    pub backend: BrowserBackend,
    /// 扩展路线的连接状态；原生路线无意义（原生 readiness 看 native 检测）。
    pub connected: bool,
    pub paused: bool,
    pub auto_pause: bool,
    pub tab: Option<AgentTab>,
    pub active_session: Option<String>,
}

#[derive(Debug, Clone)]
struct DebuggerEvent {
    method: String,
}

pub struct BrowserManager {
    options: BrowserOptions,
    inner: Mutex<Inner>,
    /// 暂停 → 恢复 的唤醒源。
    resume_notify: Notify,
    events: broadcast::Sender<BrowserEvent>,
    debugger_events: broadcast::Sender<DebuggerEvent>,
    next_id: AtomicU64,
    /// 原生路线的运行时状态；扩展路线恒为 None。
    native: Option<super::native::NativeDriver>,
}

/// 浏览器工具的执行标记：持有期间 agent 算「正在驱动」，drop 时开 lingering 窗口。
pub struct DriveGuard {
    manager: Arc<BrowserManager>,
}

impl Drop for DriveGuard {
    fn drop(&mut self) {
        let mut inner = self.manager.lock();
        inner.driving = inner.driving.saturating_sub(1);
        inner.linger_until = Some(Instant::now() + DRIVE_LINGER);
    }
}

impl std::fmt::Debug for BrowserManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let status = self.status();
        f.debug_struct("BrowserManager")
            .field("backend", &status.backend)
            .field("connected", &status.connected)
            .field("paused", &status.paused)
            .field("auto_pause", &status.auto_pause)
            .field("agent_tab", &status.tab)
            .finish()
    }
}

#[derive(Default)]
struct Inner {
    outbound: Option<mpsc::UnboundedSender<String>>,
    reader: Option<tokio::task::JoinHandle<()>>,
    connected: bool,
    pending: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
    agent_tab: Option<AgentTab>,
    paused: bool,
    acting_until: Option<Instant>,
    /// 在飞的浏览器工具调用数（`drive_guard` 计数）。
    driving: usize,
    /// 最后一次工具调用结束后的 lingering 截止时刻。
    linger_until: Option<Instant>,
    active_session: Option<String>,
}

impl BrowserManager {
    pub fn new(options: BrowserOptions) -> Arc<Self> {
        let (events, _) = broadcast::channel(64);
        let (debugger_events, _) = broadcast::channel(64);
        let native = (options.backend == BrowserBackend::Native)
            .then(super::native::NativeDriver::new);
        Arc::new(Self {
            options,
            inner: Mutex::new(Inner::default()),
            resume_notify: Notify::new(),
            events,
            debugger_events,
            next_id: AtomicU64::new(1),
            native,
        })
    }

    pub fn options(&self) -> BrowserOptions {
        self.options
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn emit(&self, event: BrowserEvent) {
        let _ = self.events.send(event);
    }

    /// 扩展连上来：接管这条连接。旧连接直接作废（挂起的调用报错）。
    pub async fn attach_client(self: &Arc<Self>, transport: Box<dyn BrowserTransport>) {
        let transport: Arc<dyn BrowserTransport> = Arc::from(transport);
        let (outbound, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        {
            let mut inner = self.lock();
            if let Some(old) = inner.reader.take() {
                old.abort();
            }
            for (_, sender) in inner.pending.drain() {
                let _ = sender.send(Err("Browser extension reconnected, retry the operation".into()));
            }
            let was_paused = inner.paused;
            inner.outbound = Some(outbound);
            inner.connected = true;
            inner.paused = false;
            if was_paused {
                // 换了连接，别让阻塞中的工具等一个已经不存在的暂停
                self.resume_notify.notify_waiters();
            }
        }
        // 出站由独立任务泵到传输层：send 有 await，不能在锁内做。
        let pump_transport = transport.clone();
        tokio::spawn(async move {
            while let Some(message) = outbound_rx.recv().await {
                if pump_transport.send(message).await.is_err() {
                    break;
                }
            }
        });
        let reader = {
            let manager = Arc::downgrade(self);
            tokio::spawn(async move {
                while let Some(message) = transport.recv().await {
                    let Some(manager) = manager.upgrade() else { break };
                    manager.handle_message(&message).await;
                }
                if let Some(manager) = manager.upgrade() {
                    manager.on_disconnected();
                }
            })
        };
        self.lock().reader = Some(reader);
        self.emit(BrowserEvent {
            state: "extension_connected",
            session_id: None,
            url: None,
            title: None,
        });
    }

    /// 连接断开：挂起的调用报错、暂停状态复位（别让阻塞的工具永远等下去）。
    fn on_disconnected(&self) {
        let was_paused = {
            let mut inner = self.lock();
            inner.outbound = None;
            inner.connected = false;
            for (_, sender) in inner.pending.drain() {
                let _ = sender.send(Err(EXTENSION_NOT_CONNECTED.to_string()));
            }
            inner.paused
        };
        if was_paused {
            self.lock().paused = false;
            self.resume_notify.notify_waiters();
        }
        let session = self.lock().active_session.clone();
        self.emit(BrowserEvent {
            state: "extension_disconnected",
            session_id: session,
            url: None,
            title: None,
        });
    }

    /// 扩展送来一条消息。
    async fn handle_message(&self, message: &str) {
        let Ok(value) = serde_json::from_str::<Value>(message) else {
            return;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("hello") => {
                // hello 在 attach_client 里已经按「连接即已连接」处理；这里只补事件
            }
            Some("attached") => {
                let tab = AgentTab {
                    tab_id: value.get("tab_id").and_then(Value::as_i64).unwrap_or_default(),
                    window_id: 0,
                    url: value.get("url").and_then(Value::as_str).unwrap_or_default().to_string(),
                    title: value.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
                };
                let session = self.lock().active_session.clone();
                self.lock().agent_tab = Some(tab.clone());
                self.emit(BrowserEvent {
                    state: "tab_opened",
                    session_id: session,
                    url: Some(tab.url),
                    title: Some(tab.title),
                });
            }
            Some("detached") => {
                let cleared = {
                    let mut inner = self.lock();
                    let matches = inner
                        .agent_tab
                        .as_ref()
                        .is_some_and(|tab| Some(tab.tab_id) == value.get("tab_id").and_then(Value::as_i64));
                    if matches {
                        inner.agent_tab = None;
                    }
                    matches
                };
                if cleared {
                    let session = self.lock().active_session.clone();
                    self.emit(BrowserEvent {
                        state: "tab_closed",
                        session_id: session,
                        url: None,
                        title: None,
                    });
                }
            }
            Some("tab_updated") => {
                let updated = {
                    let mut inner = self.lock();
                    let Some(tab) = inner
                        .agent_tab
                        .as_mut()
                        .filter(|tab| Some(tab.tab_id) == value.get("tab_id").and_then(Value::as_i64))
                    else {
                        return;
                    };
                    if let Some(url) = value.get("url").and_then(Value::as_str) {
                        tab.url = url.to_string();
                    }
                    if let Some(title) = value.get("title").and_then(Value::as_str) {
                        tab.title = title.to_string();
                    }
                    tab.clone()
                };
                let session = self.lock().active_session.clone();
                self.emit(BrowserEvent {
                    state: "tab_navigated",
                    session_id: session,
                    url: Some(updated.url),
                    title: Some(updated.title),
                });
            }
            Some("cdp_result") => {
                let id = value.get("id").and_then(Value::as_u64).unwrap_or(0);
                let sender = self.lock().pending.remove(&id);
                if let Some(sender) = sender {
                    let outcome = if value.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                        Ok(value.get("result").cloned().unwrap_or(Value::Null))
                    } else {
                        Err(value
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("CDP command failed")
                            .to_string())
                    };
                    let _ = sender.send(outcome);
                }
            }
            Some("debugger_event") => {
                if let Some(method) = value.get("method").and_then(Value::as_str) {
                    let _ = self.debugger_events.send(DebuggerEvent {
                        method: method.to_string(),
                    });
                }
            }
            Some("user_input") => {
                let kind = value.get("kind").and_then(Value::as_str).unwrap_or("unknown");
                self.on_user_input(kind);
            }
            Some("resume") => self.resume(),
            _ => {}
        }
    }

    /// 页面上的真实用户输入：agent 正在驱动（或刚收尾的 lingering 窗口内）才暂停。
    fn on_user_input(&self, _kind: &str) {
        if !self.options.auto_pause {
            return;
        }
        let should_pause = {
            let inner = self.lock();
            let suppressed = inner
                .acting_until
                .is_some_and(|until| Instant::now() < until);
            let driving = inner.driving > 0
                || inner
                    .linger_until
                    .is_some_and(|until| Instant::now() < until);
            !suppressed && driving && !inner.paused
        };
        if should_pause {
            self.pause();
        }
    }

    /// 浏览器工具执行期间的持有标记：计数在飞调用，drop 时开 lingering 窗口。
    pub fn drive_guard(self: &Arc<Self>) -> DriveGuard {
        self.lock().driving += 1;
        DriveGuard {
            manager: self.clone(),
        }
    }

    /// 手动 / 自动暂停：扩展路线给页面注入「继续」胶囊；原生路线由桌面壳
    /// 订阅 `paused` 事件弹浮窗。Web UI 两种路线都同步显示。
    pub fn pause(&self) {
        let already = self.lock().paused;
        if already {
            return;
        }
        self.lock().paused = true;
        if self.options.backend == BrowserBackend::Extension {
            let _ = self.send_raw(json!({"type": "ui", "action": "show_pill"}));
        }
        let (session, tab) = {
            let inner = self.lock();
            (inner.active_session.clone(), inner.agent_tab.clone())
        };
        self.emit(BrowserEvent {
            state: "paused",
            session_id: session,
            url: tab.as_ref().map(|t| t.url.clone()),
            title: tab.as_ref().map(|t| t.title.clone()),
        });
    }

    /// 恢复（浮窗 / 页面胶囊 / Web UI 的「继续」都走到这）。
    pub fn resume(&self) {
        let was_paused = {
            let mut inner = self.lock();
            let was = inner.paused;
            inner.paused = false;
            was
        };
        if !was_paused {
            return;
        }
        if self.options.backend == BrowserBackend::Extension {
            let _ = self.send_raw(json!({"type": "ui", "action": "hide_pill"}));
        }
        self.resume_notify.notify_waiters();
        let (session, tab) = {
            let inner = self.lock();
            (inner.active_session.clone(), inner.agent_tab.clone())
        };
        self.emit(BrowserEvent {
            state: "resumed",
            session_id: session,
            url: tab.as_ref().map(|t| t.url.clone()),
            title: tab.as_ref().map(|t| t.title.clone()),
        });
    }

    /// 浏览器工具执行前调用：登记会话 + 等待暂停解除（Esc 可取消）。
    /// 扩展路线要求扩展已连接；原生路线无连接概念（readiness 由各 op 报告）。
    pub async fn prepare_call(
        self: &Arc<Self>,
        session_id: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        {
            let mut inner = self.lock();
            if self.options.backend == BrowserBackend::Extension && !inner.connected {
                return Err(EXTENSION_NOT_CONNECTED.to_string());
            }
            if let Some(session) = session_id {
                inner.active_session = Some(session.to_string());
            }
        }
        if self.options.backend == BrowserBackend::Native {
            self.ensure_native_started().await;
        }
        loop {
            if !self.lock().paused {
                return Ok(());
            }
            let notified = self.resume_notify.notified();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err("Browser operation was cancelled by the user".into());
                }
                _ = notified => {}
            }
        }
    }

    /// 首次原生调用时起输入监听（辅助功能授权后才有 tap；未授权先不起，
    /// 状态页可见，授权后的后续调用会重试）。
    async fn ensure_native_started(self: &Arc<Self>) {
        let Some(driver) = self.native.as_ref() else {
            return;
        };
        if !super::native::input_tap_available() {
            return;
        }
        if driver.tap_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let (sender, mut receiver) = mpsc::unbounded_channel::<&'static str>();
        if !super::native::start_input_tap(sender, driver.tap_ok.clone()) {
            driver.tap_started.store(false, Ordering::SeqCst);
            return;
        }
        let manager = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(kind) = receiver.recv().await {
                if let Some(manager) = manager.upgrade() {
                    manager.on_user_input(kind);
                }
            }
        });
    }

    /// 当前 agent 标签页（没有表示尚未开过）。
    pub fn current_tab(&self) -> Option<AgentTab> {
        self.lock().agent_tab.clone()
    }

    /// 供宿主查询的状态。
    pub fn status(&self) -> BrowserStatus {
        let inner = self.lock();
        BrowserStatus {
            backend: self.options.backend,
            connected: inner.connected,
            paused: inner.paused,
            auto_pause: self.options.auto_pause,
            tab: inner.agent_tab.clone(),
            active_session: inner.active_session.clone(),
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<BrowserEvent> {
        self.events.subscribe()
    }

    fn send_raw(&self, value: Value) -> Result<(), String> {
        let sender = self.lock().outbound.clone();
        match sender {
            Some(sender) => sender
                .send(value.to_string())
                .map_err(|_| EXTENSION_NOT_CONNECTED.to_string()),
            None => Err(EXTENSION_NOT_CONNECTED.to_string()),
        }
    }

    /// 开出 agent 标签页：扩展路线让扩展开并挂调试器（等 `attached` 事件）；
    /// 原生路线用 AppleScript 开新窗口里的新标签页。
    pub async fn open_tab(&self, url: &str) -> Result<AgentTab, String> {
        match self.options.backend {
            BrowserBackend::Extension => self.open_tab_extension(url).await,
            BrowserBackend::Native => self.open_tab_native(url).await,
        }
    }

    async fn open_tab_extension(&self, url: &str) -> Result<AgentTab, String> {
        if !self.lock().connected {
            return Err(EXTENSION_NOT_CONNECTED.to_string());
        }
        let mut events = self.events.subscribe();
        self.send_raw(json!({"type": "open_tab", "url": url}))?;
        let deadline = tokio::time::Instant::now() + OPEN_TAB_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!("Timed out waiting for the extension to open {url}"));
            }
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Ok(event)) if event.state == "tab_opened" => {
                    return self
                        .current_tab()
                        .ok_or_else(|| "Extension opened the tab but did not report it".to_string());
                }
                Ok(Ok(_)) => continue,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => {}
            }
        }
    }

    async fn open_tab_native(&self, url: &str) -> Result<AgentTab, String> {
        let (window_id, tab_id, url, title) = super::native::open_tab(url).await?;
        let tab = AgentTab {
            tab_id,
            window_id,
            url,
            title,
        };
        let session = self.lock().active_session.clone();
        self.lock().agent_tab = Some(tab.clone());
        self.emit(BrowserEvent {
            state: "tab_opened",
            session_id: session,
            url: Some(tab.url.clone()),
            title: Some(tab.title.clone()),
        });
        Ok(tab)
    }

    // ---------- 后端无关的统一 op（工具只走这些） ----------

    /// 在 agent 标签页里导航并等加载；超时返回「仍在加载」note（不算失败）。
    pub async fn navigate(&self, url: &str) -> Result<Option<String>, String> {
        match self.options.backend {
            BrowserBackend::Extension => {
                self.call("Page.navigate", json!({"url": url}))
                    .await
                    .map_err(|error| format!("Failed to navigate to {url}: {error}"))?;
                match self.wait_page_load().await {
                    Ok(()) => Ok(None),
                    Err(_) => Ok(Some(
                        "The page is still loading; take a BrowserScreenshot or BrowserSnapshot to check its state.".into(),
                    )),
                }
            }
            BrowserBackend::Native => {
                let (window_id, tab_id) = self.native_tab_ids()?;
                match super::native::navigate(window_id, tab_id, url).await {
                    Ok((url, title, loaded)) => {
                        {
                            let mut inner = self.lock();
                            if let Some(tab) = inner.agent_tab.as_mut() {
                                tab.url = url.clone();
                                tab.title = title.clone();
                            }
                        }
                        let session = self.lock().active_session.clone();
                        self.emit(BrowserEvent {
                            state: "tab_navigated",
                            session_id: session,
                            url: Some(url),
                            title: Some(title),
                        });
                        if loaded {
                            Ok(None)
                        } else {
                            Ok(Some(
                                "The page is still loading; take a BrowserScreenshot or BrowserSnapshot to check its state.".into(),
                            ))
                        }
                    }
                    Err(error) if error == TAB_GONE => {
                        self.lock().agent_tab = None;
                        Err(error)
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// 读取页面快照（枚举可交互元素 + 打 ref 标记）。
    pub async fn snapshot(&self) -> Result<Value, String> {
        match self.options.backend {
            BrowserBackend::Extension => self.evaluate(scripts::SNAPSHOT_JS).await,
            BrowserBackend::Native => {
                let (window_id, tab_id) = self.native_tab_ids()?;
                match super::native::execute_js(window_id, tab_id, scripts::SNAPSHOT_JS).await {
                    Ok(value) => Ok(value),
                    Err(error) if error == TAB_GONE => {
                        self.lock().agent_tab = None;
                        Err(error)
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// 点击元素：真实鼠标（原生）或 CDP 鼠标（扩展），失败回退页面内 click()。
    /// 返回元素文本（供工具输出展示）。
    pub async fn click_element(&self, reference: i64) -> Result<String, String> {
        match self.options.backend {
            BrowserBackend::Extension => {
                let resolved = self.evaluate(&scripts::resolve_js(reference)).await?;
                let (text, x, y) = Self::resolved_element(&resolved)?;
                match self.click_at(x, y).await {
                    Ok(()) => Ok(text),
                    Err(message) => {
                        // CDP 鼠标失败（遮挡、iframe 等）回退到页面内 click()
                        match self.evaluate(&scripts::js_click(reference)).await {
                            Ok(value) if value.get("ok").and_then(Value::as_bool) == Some(true) => {
                                Ok(text)
                            }
                            _ => Err(message),
                        }
                    }
                }
            }
            BrowserBackend::Native => {
                let (window_id, tab_id) = self.native_tab_ids()?;
                match super::native::click(self, window_id, tab_id, reference).await {
                    Ok(text) => Ok(text),
                    Err(error) if error == TAB_GONE => {
                        self.lock().agent_tab = None;
                        Err(error)
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// 输入文本（可选先清空、可选回车提交）。
    pub async fn type_text(
        &self,
        reference: i64,
        text: &str,
        clear: bool,
        submit: bool,
    ) -> Result<(), String> {
        match self.options.backend {
            BrowserBackend::Extension => {
                let resolved = self.evaluate(&scripts::resolve_js(reference)).await?;
                let (_label, x, y) = Self::resolved_element(&resolved)?;
                if clear {
                    self.evaluate(&scripts::clear_js(reference)).await?;
                }
                self.click_at(x, y).await?;
                self.insert_text(text).await?;
                if submit {
                    self.press_enter().await?;
                }
                Ok(())
            }
            BrowserBackend::Native => {
                let (window_id, tab_id) = self.native_tab_ids()?;
                match super::native::type_text(self, window_id, tab_id, reference, text, clear, submit)
                    .await
                {
                    Ok(()) => Ok(()),
                    Err(error) if error == TAB_GONE => {
                        self.lock().agent_tab = None;
                        Err(error)
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// 滚动页面（amount 为「格」，一格约 120px）。
    pub async fn scroll_page(&self, direction: &str, amount: i64) -> Result<(), String> {
        match self.options.backend {
            BrowserBackend::Extension => self.scroll(direction, amount).await,
            BrowserBackend::Native => {
                let (dx, dy) = match direction {
                    "up" => (0, -120 * amount),
                    "down" => (0, 120 * amount),
                    "left" => (-120 * amount, 0),
                    "right" => (120 * amount, 0),
                    _ => (0, 120 * amount),
                };
                let (window_id, tab_id) = self.native_tab_ids()?;
                if super::native::page_read_mode(window_id, tab_id).await
                    == super::native::ReadMode::Dom
                {
                    super::native::scroll(window_id, tab_id, dx, dy).await
                } else {
                    match super::native::scroll_at_window(self, window_id, dx, dy).await {
                        Ok(()) => Ok(()),
                        Err(error) if error == TAB_GONE => {
                            self.lock().agent_tab = None;
                            Err(error)
                        }
                        Err(error) => Err(error),
                    }
                }
            }
        }
    }

    /// 截图 agent 标签页，返回 PNG 字节 + 坐标说明（视觉模式带 meta）。
    pub async fn screenshot(&self) -> Result<super::native::ScreenshotData, String> {
        match self.options.backend {
            BrowserBackend::Extension => {
                let result = self
                    .call("Page.captureScreenshot", json!({"format": "png"}))
                    .await?;
                let raw = result
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Screenshot returned no image data".to_string())?;
                let png = base64::engine::general_purpose::STANDARD
                    .decode(raw)
                    .map_err(|_| "Screenshot data is not valid base64".to_string())?;
                Ok(super::native::ScreenshotData { png, meta: None })
            }
            BrowserBackend::Native => {
                let (window_id, tab_id) = self.native_tab_ids()?;
                let viewport_capture = super::native::page_read_mode(window_id, tab_id).await
                    == super::native::ReadMode::Dom;
                match super::native::screenshot(window_id, tab_id, viewport_capture).await {
                    Ok(data) => Ok(data),
                    Err(error) if error == TAB_GONE => {
                        self.lock().agent_tab = None;
                        Err(error)
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// 原生路线的页面读取模式（扩展恒为 Dom）。决定快照/点击/输入的形态。
    pub async fn page_read_mode(&self) -> super::native::ReadMode {
        if self.options.backend != BrowserBackend::Native {
            return super::native::ReadMode::Dom;
        }
        let Ok((window_id, tab_id)) = self.native_tab_ids() else {
            return super::native::ReadMode::Vision;
        };
        super::native::page_read_mode(window_id, tab_id).await
    }

    /// 视觉模式点击：模型给的窗口截图 CSS 坐标（扩展路线走 CDP 视口坐标）。
    pub async fn click_at_page(&self, x: f64, y: f64) -> Result<(), String> {
        match self.options.backend {
            BrowserBackend::Extension => self.click_at(x, y).await,
            BrowserBackend::Native => {
                let (window_id, _tab_id) = self.native_tab_ids()?;
                match super::native::click_at_screen(self, window_id, x, y).await {
                    Ok(()) => Ok(()),
                    Err(error) if error == TAB_GONE => {
                        self.lock().agent_tab = None;
                        Err(error)
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// 输入文本（视觉/坐标模式）：原生走 CGEvent 真实键盘；扩展走
    /// 聚焦 + select-all + insertText。reference 与坐标都缺时原生打给焦点元素。
    #[allow(clippy::too_many_arguments)]
    pub async fn type_text_at(
        &self,
        reference: Option<i64>,
        x: Option<f64>,
        y: Option<f64>,
        text: &str,
        clear: bool,
        submit: bool,
    ) -> Result<(), String> {
        match self.options.backend {
            BrowserBackend::Extension => {
                if let Some(reference) = reference {
                    return self.type_text(reference, text, clear, submit).await;
                }
                let Some((x, y)) = x.zip(y) else {
                    return Err("The extension backend needs a snapshot ref or x/y coordinates".into());
                };
                if clear {
                    self.evaluate(
                        "(() => { const el = document.activeElement; if (el && (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement || el.isContentEditable)) { el.focus(); document.execCommand('selectAll'); } return true; })()",
                    )
                    .await?;
                }
                self.click_at(x, y).await?;
                self.insert_text(text).await?;
                if submit {
                    self.press_enter().await?;
                }
                Ok(())
            }
            BrowserBackend::Native => {
                if let Some(reference) = reference {
                    return self.type_text(reference, text, clear, submit).await;
                }
                let (window_id, _tab_id) = self.native_tab_ids()?;
                match super::native::type_at_screen(self, window_id, x, y, text, clear, submit).await
                {
                    Ok(()) => Ok(()),
                    Err(error) if error == TAB_GONE => {
                        self.lock().agent_tab = None;
                        Err(error)
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// 原生路线的当前 agent 标签页 (window_id, tab_id)；没有则报错。
    fn native_tab_ids(&self) -> Result<(i64, i64), String> {
        let tab = self
            .lock()
            .agent_tab
            .clone()
            .ok_or_else(|| TAB_GONE.to_string())?;
        Ok((tab.window_id, tab.tab_id))
    }

    /// 解析 resolve JS 的返回：ok 校验 + (元素文本, 视口中心坐标)。
    fn resolved_element(resolved: &Value) -> Result<(String, f64, f64), String> {
        if resolved.get("ok").and_then(Value::as_bool) != Some(true) {
            let error = resolved
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("element could not be resolved");
            return Err(error.to_string());
        }
        let text = resolved
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let x = resolved.get("x").and_then(Value::as_f64).unwrap_or_default();
        let y = resolved.get("y").and_then(Value::as_f64).unwrap_or_default();
        Ok((text, x, y))
    }

    /// 给 agent 标签页发一条 CDP 指令并等结果。
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.call_with_timeout(method, params, COMMAND_TIMEOUT).await
    }

    pub async fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        {
            let mut inner = self.lock();
            if !inner.connected {
                return Err(EXTENSION_NOT_CONNECTED.to_string());
            }
            if inner.agent_tab.is_none() {
                return Err("No agent tab yet - call BrowserNavigate first".into());
            }
            inner.pending.insert(id, sender);
        }
        let sent = self.send_raw(json!({
            "type": "command",
            "id": id,
            "method": method,
            "params": params,
        }));
        if let Err(error) = sent {
            self.lock().pending.remove(&id);
            return Err(error);
        }
        match tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("Browser extension disconnected".into()),
            Err(_) => {
                self.lock().pending.remove(&id);
                Err(format!("CDP command {method} timed out after {timeout:?}"))
            }
        }
    }

    /// 在 agent 标签页里执行一段 JS，取 `Runtime.evaluate` 的返回值。
    pub async fn evaluate(&self, expression: &str) -> Result<Value, String> {
        let result = self
            .call(
                "Runtime.evaluate",
                json!({"expression": expression, "returnByValue": true, "awaitPromise": false}),
            )
            .await?;
        if let Some(exception) = result.get("exceptionDetails") {
            return Err(format!("Page script failed: {exception}"));
        }
        Ok(result
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// 等下一页 `Page.loadEventFired`（扩展在 attach 时已 Page.enable）。
    pub async fn wait_page_load(&self) -> Result<(), String> {
        let mut events = self.debugger_events.subscribe();
        let deadline = tokio::time::Instant::now() + LOAD_EVENT_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err("Timed out waiting for the page to load".into());
            }
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Ok(event)) if event.method == "Page.loadEventFired" => return Ok(()),
                Ok(Ok(_)) => continue,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err("Browser extension disconnected".into())
                }
                Err(_) => return Err("Timed out waiting for the page to load".into()),
            }
        }
    }

    /// 拉长 agent 输入抑制窗：每次 CDP 输入前后各调一次。
    pub fn arm_acting_window(&self) {
        self.lock().acting_until = Some(Instant::now() + ACTING_WINDOW);
    }

    // ---------- 常用 CDP 动作的便捷封装 ----------

    /// 真实鼠标点击（move → down → up），前后拉抑制窗。
    pub async fn click_at(&self, x: f64, y: f64) -> Result<(), String> {
        self.arm_acting_window();
        let result = async {
            self.call(
                "Input.dispatchMouseEvent",
                json!({"type": "mouseMoved", "x": x, "y": y}),
            )
            .await?;
            self.call(
                "Input.dispatchMouseEvent",
                json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1}),
            )
            .await?;
            self.call(
                "Input.dispatchMouseEvent",
                json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1}),
            )
            .await
        }
        .await;
        self.arm_acting_window();
        result.map(|_| ())
    }

    /// 向焦点元素插入文本（`Input.insertText`，等价 IME 提交，React 受控输入也认）。
    pub async fn insert_text(&self, text: &str) -> Result<(), String> {
        self.arm_acting_window();
        let result = self
            .call("Input.insertText", json!({"text": text}))
            .await
            .map(|_| ());
        self.arm_acting_window();
        result
    }

    /// 按下回车（提交搜索框等）。
    pub async fn press_enter(&self) -> Result<(), String> {
        self.arm_acting_window();
        let result = async {
            self.call(
                "Input.dispatchKeyEvent",
                json!({"type": "keyDown", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "text": "\r"}),
            )
            .await?;
            self.call(
                "Input.dispatchKeyEvent",
                json!({"type": "keyUp", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13}),
            )
            .await
        }
        .await;
        self.arm_acting_window();
        result.map(|_| ())
    }

    /// 滚动一屏（amount 为「格」，一格约 120px）；滚轮坐标按视口夹取。
    pub async fn scroll(&self, direction: &str, amount: i64) -> Result<(), String> {
        let (dx, dy) = match direction {
            "up" => (0, -120 * amount),
            "down" => (0, 120 * amount),
            "left" => (-120 * amount, 0),
            "right" => (120 * amount, 0),
            _ => (0, 120 * amount),
        };
        let (x, y) = self.viewport_point(400, 300).await;
        self.arm_acting_window();
        let result = self
            .call(
                "Input.dispatchMouseEvent",
                json!({"type": "mouseWheel", "x": x, "y": y, "deltaX": dx, "deltaY": dy}),
            )
            .await
            .map(|_| ());
        self.arm_acting_window();
        result
    }

    /// 取一个落在视口内的点（拿不到视口尺寸就用调用方给的默认值）。
    async fn viewport_point(&self, x: i64, y: i64) -> (i64, i64) {
        let Ok(value) = self
            .evaluate("JSON.stringify({w: innerWidth, h: innerHeight})")
            .await
        else {
            return (x, y);
        };
        let width = value.get("w").and_then(Value::as_i64).unwrap_or(x);
        let height = value.get("h").and_then(Value::as_i64).unwrap_or(y);
        (x.min(width.saturating_sub(10)).max(10), y.min(height.saturating_sub(10)).max(10))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::transport::BrowserTransport;
    use async_trait::async_trait;
    use tokio::sync::mpsc;

    /// 内存传输：manager 写进 `from_manager`，`to_manager` 里的消息模拟扩展回包。
    struct Loopback {
        to_manager: tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>,
        from_manager: mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl BrowserTransport for Loopback {
        async fn send(&self, message: String) -> Result<(), String> {
            self.from_manager.send(message).map_err(|_| "closed".to_string())
        }
        async fn recv(&self) -> Option<String> {
            self.to_manager.lock().await.recv().await
        }
    }

    /// 返回（测试侧模拟扩展发消息的发送端、manager 发出消息的读端、传输）。
    fn loopback() -> (
        mpsc::UnboundedSender<String>,
        mpsc::UnboundedReceiver<String>,
        Box<dyn BrowserTransport>,
    ) {
        let (to_manager_tx, to_manager_rx) = mpsc::unbounded_channel::<String>();
        let (from_manager_tx, from_manager_rx) = mpsc::unbounded_channel::<String>();
        (
            to_manager_tx,
            from_manager_rx,
            Box::new(Loopback {
                to_manager: tokio::sync::Mutex::new(to_manager_rx),
                from_manager: from_manager_tx,
            }),
        )
    }

    #[tokio::test]
    async fn pause_blocks_until_resume() {
        let manager = BrowserManager::new(BrowserOptions {
            auto_pause: true,
            backend: BrowserBackend::Extension,
        });
        let (_feed, _out, transport) = loopback();
        manager.attach_client(transport).await;

        // agent 没在驱动时，页面点击不触发暂停（闲置会话不受打扰）
        manager.handle_message(r#"{"type":"user_input","kind":"pointerdown"}"#).await;
        assert!(!manager.status().paused, "闲置会话的页面点击不应暂停");

        // 工具执行中（driving）的用户输入 → 暂停
        let guard = manager.drive_guard();
        manager.handle_message(r#"{"type":"user_input","kind":"pointerdown"}"#).await;
        assert!(manager.status().paused);

        // 暂停期间 prepare_call 挂起
        let cancel = CancellationToken::new();
        let waiter = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.prepare_call(Some("s1"), &cancel).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());

        // 页面胶囊的「继续」→ 解除
        manager.handle_message(r#"{"type":"resume"}"#).await;
        let result = waiter.await.unwrap();
        assert!(result.is_ok());
        assert!(!manager.status().paused);
        drop(guard);
    }

    #[tokio::test]
    async fn agent_acting_window_suppresses_self_triggered_pause() {
        let manager = BrowserManager::new(BrowserOptions {
            auto_pause: true,
            backend: BrowserBackend::Extension,
        });
        let _guard = manager.drive_guard();
        manager.arm_acting_window();
        manager.handle_message(r#"{"type":"user_input","kind":"pointerdown"}"#).await;
        assert!(!manager.status().paused, "agent 自己的输入不应触发暂停");
    }

    #[tokio::test]
    async fn disconnect_fails_pending_calls_and_unblocks_pause() {
        let manager = BrowserManager::new(BrowserOptions {
            auto_pause: true,
            backend: BrowserBackend::Extension,
        });
        let (feed, _out, transport) = loopback();
        manager.attach_client(transport).await;
        let _guard = manager.drive_guard();
        manager.handle_message(r#"{"type":"user_input","kind":"keydown"}"#).await;
        assert!(manager.status().paused);

        // 关掉扩展侧的消息源：读任务会感知 recv=None 并走 on_disconnected
        drop(feed);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!manager.status().paused, "断开应解除暂停");
        assert!(!manager.status().connected);
        assert!(!manager.status().paused, "断开应解除暂停");
        let cancel = CancellationToken::new();
        let result = manager.prepare_call(Some("s1"), &cancel).await;
        assert_eq!(result.unwrap_err(), EXTENSION_NOT_CONNECTED);
    }

    #[tokio::test]
    async fn cdp_result_resolves_pending_call() {
        let manager = BrowserManager::new(BrowserOptions {
            auto_pause: false,
            backend: BrowserBackend::Extension,
        });
        let (_feed, mut out, transport) = loopback();
        manager.attach_client(transport).await;
        manager.handle_message(r#"{"type":"attached","tab_id":7,"url":"https://x.com","title":"X"}"#).await;
        assert_eq!(
            manager.current_tab(),
            Some(AgentTab { tab_id: 7, window_id: 0, url: "https://x.com".into(), title: "X".into() })
        );

        let call = {
            let manager = manager.clone();
            tokio::spawn(async move {
                manager.call("Page.captureScreenshot", json!({"format": "png"})).await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        // 取发给扩展的 command id，回一个成功结果
        let sent = out.try_recv().unwrap();
        let sent: Value = serde_json::from_str(&sent).unwrap();
        assert_eq!(sent["type"], "command");
        assert_eq!(sent["method"], "Page.captureScreenshot");
        let id = sent["id"].as_u64().unwrap();
        manager
            .handle_message(&format!(r#"{{"type":"cdp_result","id":{id},"ok":true,"result":{{"data":"abc"}}}}"#))
            .await;
        let result = call.await.unwrap().unwrap();
        assert_eq!(result["data"], "abc");
    }

    #[tokio::test]
    async fn call_without_tab_is_a_clear_error() {
        let manager = BrowserManager::new(BrowserOptions {
            auto_pause: false,
            backend: BrowserBackend::Extension,
        });
        let (_feed, _out, transport) = loopback();
        manager.attach_client(transport).await;
        let error = manager.call("Page.captureScreenshot", json!({})).await.unwrap_err();
        assert!(error.contains("BrowserNavigate"), "{error}");
    }

    #[tokio::test]
    async fn native_prepare_call_does_not_need_extension() {
        // 原生路线没有「扩展已连接」概念：readiness 由各 op 自己报告
        let manager = BrowserManager::new(BrowserOptions {
            auto_pause: false,
            backend: BrowserBackend::Native,
        });
        let cancel = CancellationToken::new();
        assert!(manager.prepare_call(Some("s1"), &cancel).await.is_ok());
        assert_eq!(manager.status().backend, BrowserBackend::Native);
    }

    #[tokio::test]
    async fn native_ops_without_tab_report_a_clear_error() {
        let manager = BrowserManager::new(BrowserOptions {
            auto_pause: false,
            backend: BrowserBackend::Native,
        });
        // osascript 不会被走到：没开过标签页时统一先报 TAB_GONE
        let error = manager.click_element(3).await.unwrap_err();
        assert_eq!(error, TAB_GONE);
        let error = manager.screenshot().await.unwrap_err();
        assert_eq!(error, TAB_GONE);
        let error = manager.navigate("https://x.com").await.unwrap_err();
        assert_eq!(error, TAB_GONE);
    }
}
