//! 浏览器暂停浮窗（原生路线，豆包式）：agent 暂停时屏幕右上角浮现胶囊
//! 「你正在操作，NoCode 已暂停」，点「继续」直接恢复操作。
//!
//! 窗口加载 Tauri 内嵌的 `web/pill.html`；事件来自
//! [`BrowserManager::subscribe_events`]（`paused` → 显示，`resumed`/断开 → 隐藏）。
//! 扩展路线不用它：页面里有自己的胶囊（content script 注入）。

use std::sync::Arc;

use nocode_tools::browser::{BrowserBackend, BrowserManager};
use tauri::{Manager, State, WebviewUrl, WebviewWindowBuilder};
use tokio::sync::broadcast::error::RecvError;

/// 胶囊尺寸（逻辑像素）与右上角边距。
const PILL_WIDTH: f64 = 340.0;
const PILL_HEIGHT: f64 = 58.0;
const MARGIN: f64 = 24.0;

/// 托管状态：浮窗「继续」按钮 invoke `desktop_browser_resume` 用。
pub struct PillControl {
    manager: Option<Arc<BrowserManager>>,
}

/// 浮窗「继续」→ 恢复 agent 操作。
#[tauri::command]
pub fn desktop_browser_resume(control: State<'_, PillControl>) -> Result<(), String> {
    let manager = control.manager.as_ref().ok_or("browser is not enabled")?;
    manager.resume();
    Ok(())
}

/// 原生路线才装浮窗：建隐藏窗口 + 订阅 manager 事件。非原生路线只注册
/// resume 命令（Web UI 的「继续」仍可用）。
pub fn launch(handle: &tauri::AppHandle, manager: Option<Arc<BrowserManager>>) {
    let native = manager
        .as_ref()
        .is_some_and(|manager| manager.options().backend == BrowserBackend::Native);
    let _ = handle.manage(PillControl { manager: manager.clone() });
    if !native {
        return;
    }
    let manager = manager.expect("checked above");
    let events = manager.subscribe_events();
    let handle_for_window = handle.clone();
    // macOS 要求窗口创建在主线程
    if handle
        .run_on_main_thread(move || {
            let Ok(window) = create_window(&handle_for_window) else {
                tracing::warn!("browser pill window failed to create");
                return;
            };
            place_top_right(&window);
            let window_for_events = window;
            tauri::async_runtime::spawn(async move {
                let mut events = events;
                loop {
                    match events.recv().await {
                        Ok(event) => match event.state {
                            "paused" => {
                                place_top_right(&window_for_events);
                                let _ = window_for_events.show();
                            }
                            "resumed" | "extension_disconnected" => {
                                let _ = window_for_events.hide();
                            }
                            _ => {}
                        },
                        Err(RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            });
        })
        .is_err()
    {
        tracing::warn!("browser pill: run_on_main_thread failed");
    }
}

fn create_window(handle: &tauri::AppHandle) -> Result<tauri::WebviewWindow, tauri::Error> {
    WebviewWindowBuilder::new(handle, "browser-pill", WebviewUrl::App("pill.html".into()))
        .title("NoCode")
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .shadow(false)
        .resizable(false)
        .focused(false)
        .visible(false)
        .inner_size(PILL_WIDTH, PILL_HEIGHT)
        .build()
}

/// 贴主屏右上角（分辨率/缩放变化时每次显示都重新算）。
fn place_top_right(window: &tauri::WebviewWindow) {
    let position = window
        .app_handle()
        .primary_monitor()
        .ok()
        .flatten()
        .map_or(tauri::LogicalPosition::new(800.0, MARGIN), |monitor| {
            let width = monitor.size().width as f64 / monitor.scale_factor();
            tauri::LogicalPosition::new((width - PILL_WIDTH - MARGIN).max(MARGIN), MARGIN)
        });
    let _ = window.set_position(position);
}
