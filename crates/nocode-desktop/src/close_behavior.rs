//! 退出确认与关窗策略（D3）。
//!
//! 是否有任务在跑直接问会话总线（`SessionHub::session_statuses`）：状态在服务端，
//! 不会因页面重载或漏事件而失真。总线就绪前按没有任务处理。
//!
//! - macOS：红点关窗 → 隐藏，任务继续；全屏时改为退出全屏，直接隐藏会留下黑屏的
//!   全屏 Space。Dock 点图标（`RunEvent::Reopen`）→ 恢复窗口。
//!   Cmd+Q → 自定义菜单项触发 `AppHandle::exit(0)` → `RunEvent::ExitRequested`，
//!   有进行中的任务时弹确认框，确认才退出。
//! - Windows：开了「关闭窗口时隐藏到托盘」且托盘可用 → 隐藏；否则同下。
//! - Windows/Linux：最后一窗 `CloseRequested` → 有进行中的任务弹确认，
//!   否则放行关闭（最后一窗销毁自然触发退出）。
//!
//! 确认框文案按原版 confirmAppQuit。

use nocode_core::proto::SessionHub;
use tauri::{AppHandle, Manager, Runtime, Window, WindowEvent};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};

use crate::i18n::Locale;
use crate::menu::menu_locale;
use crate::notify::ActivityState;
use crate::tray;

/// 全局窗口事件入口（main.rs `on_window_event` 调用）。
pub fn on_window_event(window: &Window, event: &WindowEvent) {
    if let WindowEvent::CloseRequested { api, .. } = event {
        on_close_requested(window, api);
    }
}

/// 关窗请求。平台差异走运行时判断，三个平台的分支都能在任意一台机器上编译检查。
fn on_close_requested<R: Runtime>(window: &Window<R>, api: &tauri::CloseRequestApi) {
    if cfg!(target_os = "macos") {
        api.prevent_close();
        if window.is_fullscreen().unwrap_or(false) {
            let _ = window.set_fullscreen(false);
        } else {
            let _ = window.hide();
        }
        return;
    }
    let app = window.app_handle();
    if tray::supported() && close_to_tray_enabled(app) {
        api.prevent_close();
        let _ = window.hide();
        return;
    }
    if running_sessions(app) > 0 {
        api.prevent_close();
        confirm_quit(app, |app| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.destroy();
            }
        });
    }
    // 空闲：放行默认关闭；最后一窗销毁 → ExitRequested(code=None) → 退出
}

fn close_to_tray_enabled<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.try_state::<ActivityState>()
        .map(|state| state.close_to_tray())
        .unwrap_or(false)
}

/// `RunEvent::ExitRequested` 入口（Cmd+Q / 托盘退出 / 最后一窗销毁）：
/// 有进行中的任务且非强退 → 拦截并弹确认；确认后置 force_exit 再 exit(0)。
pub fn on_exit_requested(app: &AppHandle, api: tauri::ExitRequestApi) {
    let Some(state) = app.try_state::<ActivityState>() else {
        return;
    };
    if state.force_exit.load(std::sync::atomic::Ordering::SeqCst) || running_sessions(app) == 0 {
        return;
    }
    api.prevent_exit();
    confirm_quit(app, |app| app.exit(0)); // 再次 ExitRequested，force_exit 放行
}

/// macOS Dock 图标点击（`RunEvent::Reopen`）：恢复并聚焦主窗口。
#[cfg(target_os = "macos")]
pub fn on_reopen(app: &AppHandle) {
    show_main_window(app);
}

/// 显示并聚焦主窗口（Dock、托盘、通知点击、外部链接共用）。
/// macOS 上窗口曾被隐藏时，要先恢复窗口再激活应用，最后聚焦，否则聚焦会被系统忽略。
pub fn show_main_window<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        #[cfg(target_os = "macos")]
        let _ = app.show();
        let _ = window.set_focus();
    }
}

/// 页面的 Cmd+W 没有可关的面板标签时回落到关窗，走上面的关窗策略。
#[tauri::command]
pub fn desktop_close_window(window: Window) {
    let _ = window.close();
}

fn confirm_quit<R: Runtime, F>(app: &AppHandle<R>, then: F)
where
    F: FnOnce(&AppHandle<R>) + Send + 'static,
{
    let locale = menu_locale(app);
    let running = running_sessions(app);
    let target = app.clone();
    app.dialog()
        .message(quit_message(locale, running))
        .title(locale.pick("退出确认", "Confirm Quit"))
        .buttons(MessageDialogButtons::OkCancelCustom(
            locale.pick("退出", "Quit").into(),
            locale.pick("取消", "Cancel").into(),
        ))
        .show(move |confirmed| {
            if confirmed {
                if let Some(state) = target.try_state::<ActivityState>() {
                    state
                        .force_exit
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                then(&target);
            }
        });
}

fn running_sessions<R: Runtime>(app: &AppHandle<R>) -> usize {
    app.try_state::<SessionHub>()
        .map(|hub| count_running(&hub.session_statuses()))
        .unwrap_or(0)
}

/// 运行中和等用户确认的都算：退出都会打断它们。
fn count_running(statuses: &[(String, String)]) -> usize {
    statuses
        .iter()
        .filter(|(_, status)| status != "idle")
        .count()
}

fn quit_message(locale: Locale, running: usize) -> String {
    match locale {
        Locale::ZhCn => {
            format!("确认退出 Z Code?\n\n正在进行的会话：{running} 个，退出后会被中断。")
        }
        Locale::EnUs => {
            format!("Quit Z Code?\n\nIn-progress sessions: {running}. They will be interrupted after quitting.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quit_message_lists_running_sessions() {
        assert_eq!(
            quit_message(Locale::ZhCn, 2),
            "确认退出 Z Code?\n\n正在进行的会话：2 个，退出后会被中断。"
        );
        assert_eq!(
            quit_message(Locale::EnUs, 1),
            "Quit Z Code?\n\nIn-progress sessions: 1. They will be interrupted after quitting."
        );
    }

    #[test]
    fn idle_sessions_do_not_block_quit() {
        let statuses = vec![
            ("a".to_string(), "idle".to_string()),
            ("b".to_string(), "running".to_string()),
            ("c".to_string(), "waiting".to_string()),
        ];
        assert_eq!(count_running(&statuses), 2);
        assert_eq!(count_running(&[]), 0);
    }
}
