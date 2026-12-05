//! 系统通知（D2）：直接订阅进程内的会话总线。
//!
//! 服务端把每个会话的运行状态放在 `SessionHub`，不依赖 WS 连接，所以窗口隐藏、
//! 页面重载甚至没连上时也能发通知，不再需要往 webview 注入 WebSocket 探针。
//! 总线的 `Ask` / `TurnFinished` 按原版 taskNotificationOrchestrator 的规则翻成文案：
//! 被打断算完成、失败单独一类，权限 / 提问 / 计划各有标题。
//!
//! 通知是否显示按原版 desktopNotifications：任意窗口有焦点时不弹，3 秒去重，
//! 询问按 request_id 去重（同一任务连续询问都要通知到），其余按任务。
//! 通知本身静音，提示音由页面播放（`notification-sound` 事件），偏好判断收口在页面。
//!
//! 点击：`register_click` 在 setup 时注册 `on_action`（注册后插件才回报点击），
//! 恢复主窗口后发 `open-session` 让页面打开来源任务。会话 id 放在通知的 extra 里，
//! 平台读不回来时退回最后一条通知的任务。
//!
//! 平台注意：`cargo run` 开发态下插件把 macOS 通知归属 Terminal，点击会激活
//! Terminal；打包后的应用通知归属自身，点击才回到应用窗口。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nocode_core::proto::{HubEvent, SessionHub};
use serde::Deserialize;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_notification::NotificationExt;
use tokio::sync::broadcast::error::RecvError;

use crate::i18n::Locale;
use crate::keep_awake::KeepAwake;

/// 同一去重键的窗口（原版 TASK_NOTIFICATION_DEDUPE_WINDOW_MS）。
const DEDUP_WINDOW: Duration = Duration::from_secs(3);
/// 去重记录存活上限。
const DEDUP_CAP: usize = 100;
/// 通知 extra 里的会话 id。
const SESSION_EXTRA: &str = "session_id";
/// 页面事件：打开来源任务，负载是会话 id。
const OPEN_SESSION_EVENT: &str = "open-session";
/// 页面事件：播放提示音。
const SOUND_EVENT: &str = "notification-sound";

/// 主进程状态：页面同步来的偏好、通知去重、退出确认。
pub struct ActivityState {
    /// 退出确认后置位：ExitRequested 再次到来时直接放行。
    pub force_exit: AtomicBool,
    notifications: AtomicBool,
    close_to_tray: AtomicBool,
    prefs_synced: AtomicBool,
    locale: Mutex<Locale>,
    /// 去重键 → 上次弹通知时刻。
    recent: Mutex<HashMap<String, Instant>>,
    /// 最后一条通知的任务：点击时平台读不回 extra 的退路。
    last_session: Mutex<Option<String>>,
}

impl ActivityState {
    pub fn new() -> Self {
        Self {
            force_exit: AtomicBool::new(false),
            notifications: AtomicBool::new(true),
            close_to_tray: AtomicBool::new(false),
            prefs_synced: AtomicBool::new(false),
            locale: Mutex::new(Locale::system()),
            recent: Mutex::new(HashMap::new()),
            last_session: Mutex::new(None),
        }
    }

    pub fn locale(&self) -> Locale {
        *self.locale.lock().expect("locale poisoned")
    }

    /// 返回语言是否变了（变了才需要重建菜单）。
    fn set_locale(&self, locale: Locale) -> bool {
        let mut current = self.locale.lock().expect("locale poisoned");
        let changed = *current != locale;
        *current = locale;
        changed
    }

    pub fn close_to_tray(&self) -> bool {
        self.close_to_tray.load(Ordering::SeqCst)
    }

    /// 窗口内重复返回 false；记录存活上限 100 条，超限淘汰最旧。
    fn should_notify(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut recent = self.recent.lock().expect("recent poisoned");
        recent.retain(|_, t| now.duration_since(*t) < DEDUP_WINDOW);
        if recent.contains_key(key) {
            return false;
        }
        if recent.len() >= DEDUP_CAP {
            if let Some(oldest) = recent
                .iter()
                .min_by_key(|(_, t)| **t)
                .map(|(k, _)| k.clone())
            {
                recent.remove(&oldest);
            }
        }
        recent.insert(key.to_string(), now);
        true
    }
}

impl Default for ActivityState {
    fn default() -> Self {
        Self::new()
    }
}

/// 页面同步来的偏好。主进程启动时读不到 localStorage，页面启动和改设置时各同步一次。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopPrefs {
    pub notifications: bool,
    #[serde(default)]
    pub close_to_tray: bool,
    #[serde(default)]
    pub keep_awake: bool,
    pub locale: String,
}

#[tauri::command]
pub fn desktop_sync_prefs(
    app: AppHandle,
    state: tauri::State<'_, ActivityState>,
    keep_awake: tauri::State<'_, KeepAwake>,
    prefs: DesktopPrefs,
) {
    state
        .notifications
        .store(prefs.notifications, Ordering::SeqCst);
    state
        .close_to_tray
        .store(prefs.close_to_tray, Ordering::SeqCst);
    keep_awake.set(prefs.keep_awake);
    let locale_changed = state.set_locale(Locale::parse(&prefs.locale));
    if locale_changed {
        crate::menu::rebuild(&app);
        crate::tray::refresh_menu(&app);
    }
    let first_sync = !state.prefs_synced.swap(true, Ordering::SeqCst);
    if first_sync || locale_changed {
        install_open_folder_menu(state.locale());
    }
}

/// 系统右键「在NoCode中打开」。要等页面同步：启动时读不到用户选的语言，先写一遍系统
/// 语言会让菜单名每次启动都改两次。要碰磁盘和注册表，不占主线程。
#[cfg(any(target_os = "macos", windows))]
fn install_open_folder_menu(locale: Locale) {
    std::thread::spawn(move || {
        #[cfg(target_os = "macos")]
        crate::finder_workflow::install(locale);
        #[cfg(windows)]
        crate::explorer_menu::install(locale);
    });
}

#[cfg(not(any(target_os = "macos", windows)))]
fn install_open_folder_menu(_locale: Locale) {}

/// 一条待发通知。
#[derive(Debug, PartialEq, Eq)]
struct Notice {
    session_id: String,
    dedupe_key: String,
    title: String,
    body: String,
}

/// 「任务：标题」；没有标题时用兜底文案（原版 taskTitleBody）。
fn task_title_body(task_title: Option<&str>, fallback: &str, locale: Locale) -> String {
    match task_title.map(str::trim).filter(|title| !title.is_empty()) {
        Some(title) => match locale {
            Locale::ZhCn => format!("任务：{title}"),
            Locale::EnUs => format!("Task: {title}"),
        },
        None => fallback.to_string(),
    }
}

/// 总线事件 → 通知。`task_title` 只在需要时才读（要碰磁盘）。
fn notice_for(
    event: &HubEvent,
    locale: Locale,
    task_title: impl Fn(&str) -> Option<String>,
) -> Option<Notice> {
    match event {
        HubEvent::Status { .. } | HubEvent::TitleChanged { .. } => None,
        HubEvent::TurnFinished {
            session_id,
            outcome,
            ..
        } => {
            let failed = *outcome == "failed";
            let (status, title, fallback) = if failed {
                let text = locale.pick("任务出错", "Task error occurred");
                ("failed", text, text)
            } else {
                let text = locale.pick("任务已完成", "Task completed");
                ("completed", text, text)
            };
            let name = task_title(session_id);
            Some(Notice {
                session_id: session_id.clone(),
                dedupe_key: format!("{status}:{session_id}"),
                title: title.to_string(),
                body: task_title_body(name.as_deref(), fallback, locale),
            })
        }
        HubEvent::Ask {
            session_id,
            request_id,
            kind,
            title,
        } => {
            let summary = title.trim();
            let (status, heading, body) = match *kind {
                "plan" => (
                    "elicitation_request",
                    locale.pick("计划等待确认", "Plan awaiting approval"),
                    locale
                        .pick("请确认计划后继续执行", "Review the plan to continue.")
                        .to_string(),
                ),
                "question" => {
                    let heading = locale.pick("需要你的回复", "Your response is needed");
                    (
                        "elicitation_request",
                        heading,
                        ask_body(summary, session_id, heading, locale, &task_title),
                    )
                }
                _ => {
                    let heading = locale.pick("需要你的确认", "Your confirmation is needed");
                    (
                        "permission_request",
                        heading,
                        ask_body(summary, session_id, heading, locale, &task_title),
                    )
                }
            };
            Some(Notice {
                session_id: session_id.clone(),
                dedupe_key: format!("{status}:{request_id}"),
                title: heading.to_string(),
                body,
            })
        }
    }
}

/// 询问的正文：有摘要用摘要，否则退回任务标题。
fn ask_body(
    summary: &str,
    session_id: &str,
    fallback: &str,
    locale: Locale,
    task_title: &impl Fn(&str) -> Option<String>,
) -> String {
    if !summary.is_empty() {
        return summary.to_string();
    }
    task_title_body(task_title(session_id).as_deref(), fallback, locale)
}

/// 订阅总线；总线落后时丢几条通知无妨，继续收后面的。
pub fn watch_hub(app: AppHandle, hub: &SessionHub) {
    let mut events = hub.subscribe_events();
    tauri::async_runtime::spawn(async move {
        loop {
            match events.recv().await {
                Ok(event) => on_hub_event(&app, &event),
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    });
}

fn on_hub_event(app: &AppHandle, event: &HubEvent) {
    let Some(state) = app.try_state::<ActivityState>() else {
        return;
    };
    if !state.notifications.load(Ordering::SeqCst) || any_window_focused(app) {
        return;
    }
    let Some(notice) = notice_for(event, state.locale(), nocode_server::session_title) else {
        return;
    };
    if !state.should_notify(&notice.dedupe_key) {
        return;
    }
    *state.last_session.lock().expect("last_session poisoned") = Some(notice.session_id.clone());
    let shown = app
        .notification()
        .builder()
        .title(notice.title)
        .body(notice.body)
        .extra(SESSION_EXTRA, notice.session_id)
        .show();
    if shown.is_ok() {
        let _ = app.emit(SOUND_EVENT, ());
    }
}

fn any_window_focused<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.webview_windows()
        .values()
        .any(|window| window.is_focused().unwrap_or(false))
}

/// 注册通知点击回调：恢复主窗口，再让页面打开来源任务。
pub fn register_click(app: &AppHandle) {
    let handler_app = app.clone();
    let _ = app.notification().on_action(move |performed| {
        crate::close_behavior::show_main_window(&handler_app);
        let from_extra = performed
            .notification()
            .and_then(|notification| notification.extra().get(SESSION_EXTRA))
            .and_then(|value| value.as_str())
            .map(str::to_string);
        let session = from_extra.or_else(|| {
            let state = handler_app.try_state::<ActivityState>()?;
            let last = state.last_session.lock().expect("last_session poisoned");
            last.clone()
        });
        if let Some(session) = session {
            let _ = handler_app.emit(OPEN_SESSION_EVENT, session);
        }
    });
}

/// 页面脚本运行前的注入：告诉页面壳的能力和状态。
pub fn init_script(close_to_tray: bool, zoom: f64) -> String {
    let platform = std::env::consts::OS;
    format!(
        "(() => {{
  window.__NOCODE_DESKTOP__ = {{ closeToTray: {close_to_tray}, platform: '{platform}', zoom: {zoom} }};
}})();"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finished(outcome: &'static str) -> HubEvent {
        HubEvent::TurnFinished {
            session_id: "s1".into(),
            outcome,
            error: None,
            viewers: 0,
        }
    }

    fn ask(kind: &'static str, request_id: &str, title: &str) -> HubEvent {
        HubEvent::Ask {
            session_id: "s1".into(),
            request_id: request_id.into(),
            kind,
            title: title.into(),
        }
    }

    fn named(_: &str) -> Option<String> {
        Some("重构登录".into())
    }

    fn unnamed(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn dedup_same_key_within_window() {
        let s = ActivityState::new();
        assert!(s.should_notify("completed:1"));
        assert!(!s.should_notify("completed:1"));
        // 不同任务、不同类型互不影响
        assert!(s.should_notify("completed:2"));
        assert!(s.should_notify("failed:1"));
    }

    #[test]
    fn dedup_cap_evicts_oldest() {
        let s = ActivityState::new();
        for i in 0..(DEDUP_CAP * 2) {
            assert!(s.should_notify(&format!("completed:{i}")));
        }
        assert!(s.recent.lock().unwrap().len() <= DEDUP_CAP);
    }

    #[test]
    fn finished_uses_task_title_and_treats_interrupted_as_completed() {
        let notice = notice_for(&finished("completed"), Locale::ZhCn, named).unwrap();
        assert_eq!(notice.title, "任务已完成");
        assert_eq!(notice.body, "任务：重构登录");
        assert_eq!(notice.dedupe_key, "completed:s1");

        let interrupted = notice_for(&finished("interrupted"), Locale::EnUs, unnamed).unwrap();
        assert_eq!(interrupted.title, "Task completed");
        assert_eq!(interrupted.body, "Task completed");
        assert_eq!(interrupted.dedupe_key, "completed:s1");
    }

    #[test]
    fn failed_has_its_own_copy() {
        let notice = notice_for(&finished("failed"), Locale::EnUs, unnamed).unwrap();
        assert_eq!(notice.title, "Task error occurred");
        assert_eq!(notice.body, "Task error occurred");
        assert_eq!(notice.dedupe_key, "failed:s1");
        let named = notice_for(&finished("failed"), Locale::EnUs, named).unwrap();
        assert_eq!(named.body, "Task: 重构登录");
    }

    #[test]
    fn asks_dedupe_by_request_so_consecutive_ones_both_notify() {
        let first = notice_for(&ask("question", "r1", "选哪个？"), Locale::ZhCn, unnamed).unwrap();
        let second = notice_for(&ask("question", "r2", "再选一个"), Locale::ZhCn, unnamed).unwrap();
        assert_eq!(first.title, "需要你的回复");
        assert_eq!(first.body, "选哪个？");
        assert_ne!(first.dedupe_key, second.dedupe_key);
        let s = ActivityState::new();
        assert!(s.should_notify(&first.dedupe_key));
        assert!(s.should_notify(&second.dedupe_key));
    }

    #[test]
    fn permission_falls_back_to_task_title_without_summary() {
        let with_summary =
            notice_for(&ask("permission", "r1", "Bash（ls）"), Locale::ZhCn, named).unwrap();
        assert_eq!(with_summary.title, "需要你的确认");
        assert_eq!(with_summary.body, "Bash（ls）");
        let empty = notice_for(&ask("permission", "r2", "  "), Locale::ZhCn, named).unwrap();
        assert_eq!(empty.body, "任务：重构登录");
        let bare = notice_for(&ask("permission", "r3", ""), Locale::EnUs, unnamed).unwrap();
        assert_eq!(bare.body, "Your confirmation is needed");
    }

    #[test]
    fn plan_uses_fixed_copy() {
        let notice = notice_for(&ask("plan", "r1", ""), Locale::EnUs, named).unwrap();
        assert_eq!(notice.title, "Plan awaiting approval");
        assert_eq!(notice.body, "Review the plan to continue.");
        assert_eq!(notice.dedupe_key, "elicitation_request:r1");
    }

    #[test]
    fn status_events_never_notify() {
        let event = HubEvent::Status {
            session_id: "s1".into(),
            status: "running",
            workspace: None,
            outcome: None,
        };
        assert_eq!(notice_for(&event, Locale::ZhCn, named), None);
    }

    #[test]
    fn prefs_deserialize_from_page_shape() {
        let prefs: DesktopPrefs =
            serde_json::from_str(r#"{"notifications":false,"closeToTray":true,"locale":"en-US"}"#)
                .unwrap();
        assert!(!prefs.notifications);
        assert!(prefs.close_to_tray);
        assert_eq!(prefs.locale, "en-US");
        let minimal: DesktopPrefs =
            serde_json::from_str(r#"{"notifications":true,"locale":"zh-CN"}"#).unwrap();
        assert!(!minimal.close_to_tray);
    }

    #[test]
    fn init_script_sets_capabilities() {
        let script = init_script(true, 1.21);
        assert!(script.contains("closeToTray: true"));
        assert!(script.contains("zoom: 1.21"));
        assert!(script.contains(&format!("platform: '{}'", std::env::consts::OS)));
        assert!(init_script(false, 1.0).contains("closeToTray: false"));
    }
}
