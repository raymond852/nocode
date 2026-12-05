//! 窗口尺寸/最大化/缩放持久化（D5）。
//!
//! - 持久化 `{width,height,x,y,maximized,zoom}` 到 `~/.nocode/desktop.json`
//!   （`window` 子键，schema 见
//!   `workspace.rs` 模块注释；`zoom` 以档位索引 `zoom_index` 落盘）。
//! - resize/move 防抖 500ms 落盘；创建窗口时恢复（无文件用默认 1280×820，
//!   最小 480×640）。
//! - 缩放档位 ×1.1、索引 clamp [-3,+5]，经 Tauri 2 webview zoom API
//!   （`Webview::set_zoom`）应用并随档位落盘；暴露 `apply_zoom(delta)` /
//!   `reset_window()`（重置 = 默认尺寸 + zoom 1.0）供 D1 菜单调用。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tauri::{AppHandle, Manager, Runtime, WebviewWindow, Window, WindowEvent};

use crate::workspace::{DesktopStore, WindowStateFile};

/// 默认窗口尺寸。
pub const DEFAULT_WIDTH: f64 = 1280.0;
pub const DEFAULT_HEIGHT: f64 = 820.0;
/// 最小窗口尺寸（spec：最小 480×640）。
pub const MIN_WIDTH: f64 = 480.0;
pub const MIN_HEIGHT: f64 = 640.0;

/// 缩放：每档 ×1.1，索引 clamp [-3, +5]（0 = 1.0 实际大小）。
pub const ZOOM_STEP: f64 = 1.1;
pub const ZOOM_INDEX_MIN: i32 = -3;
pub const ZOOM_INDEX_MAX: i32 = 5;

/// resize/move 防抖落盘间隔。
const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

static SAVE_GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn zoom_factor(index: i32) -> f64 {
    ZOOM_STEP.powi(index.clamp(ZOOM_INDEX_MIN, ZOOM_INDEX_MAX))
}

/// 全局窗口事件入口（main.rs `on_window_event` 调用）：
/// Moved/Resized 防抖 500ms 后落盘（maximized 状态随记）。
pub fn on_window_event(window: &Window, event: &WindowEvent) {
    if window.label() != "main" {
        return;
    }
    match event {
        WindowEvent::Resized(_) | WindowEvent::Moved(_) => schedule_save(window),
        _ => {}
    }
}

fn schedule_save(window: &Window) {
    let app = window.app_handle().clone();
    // 事件在主线程触发，此刻读几何最准（逻辑坐标，跨屏缩放一致）
    let scale = window.scale_factor().unwrap_or(1.0);
    let size = window
        .inner_size()
        .map(|s| s.to_logical::<f64>(scale))
        .unwrap_or(tauri::LogicalSize::new(DEFAULT_WIDTH, DEFAULT_HEIGHT));
    let position = window
        .outer_position()
        .ok()
        .map(|p| p.to_logical::<f64>(scale));
    let maximized = window.is_maximized().unwrap_or(false);

    let generation = SAVE_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(SAVE_DEBOUNCE).await;
        // 防抖：期间又发生 resize/move 则让位给最新一次
        if SAVE_GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        if let Some(store) = app.try_state::<std::sync::Arc<DesktopStore>>() {
            let zoom_index = store.window_state().map(|w| w.zoom_index).unwrap_or(0);
            store.set_window_state(WindowStateFile {
                width: size.width,
                height: size.height,
                x: position.map(|p| p.x),
                y: position.map(|p| p.y),
                maximized,
                zoom_index,
            });
        }
    });
}

/// 应用缩放档位变化（菜单/命令入口）：set_zoom + 落盘。
pub fn apply_zoom_steps<R: Runtime, M: Manager<R>>(manager: &M, delta: i32) {
    let Some(store) = manager.try_state::<std::sync::Arc<DesktopStore>>() else {
        return;
    };
    let current = store.window_state().map(|w| w.zoom_index).unwrap_or(0);
    let next = (current + delta).clamp(ZOOM_INDEX_MIN, ZOOM_INDEX_MAX);
    if next == current {
        return;
    }
    if let Some(window) = manager.get_webview_window("main") {
        set_zoom(&window, zoom_factor(next));
    }
    persist_zoom_index(&store, next);
}

/// 设缩放并告诉页面：原生窗口按钮不随页面缩放，页面里给它们的留白要折算。
fn set_zoom<R: Runtime>(window: &WebviewWindow<R>, factor: f64) {
    let _ = window.set_zoom(factor);
    let _ = window.eval(format!(
        "document.documentElement.style.setProperty('--desktop-zoom', '{factor}')"
    ));
}

/// 重置 = 默认尺寸 + zoom 1.0（档位 0）。
pub fn reset_window_inner<R: Runtime, M: Manager<R>>(manager: &M) {
    if let Some(window) = manager.get_webview_window("main") {
        let _ = window.set_size(tauri::LogicalSize::new(DEFAULT_WIDTH, DEFAULT_HEIGHT));
        set_zoom(&window, 1.0);
    }
    if let Some(store) = manager.try_state::<std::sync::Arc<DesktopStore>>() {
        persist_zoom_index(&store, 0);
    }
}

fn persist_zoom_index(store: &DesktopStore, index: i32) {
    let prev = store.window_state().unwrap_or(WindowStateFile {
        width: DEFAULT_WIDTH,
        height: DEFAULT_HEIGHT,
        x: None,
        y: None,
        maximized: false,
        zoom_index: 0,
    });
    store.set_window_state(WindowStateFile {
        zoom_index: index,
        ..prev
    });
}

// ---------- Tauri 命令（capability 已授权远程 URL 调用；D1 菜单直接调 Rust fn） ----------

#[tauri::command]
pub fn apply_zoom(app: AppHandle, delta: i32) {
    apply_zoom_steps(&app, delta);
}

#[tauri::command]
pub fn reset_window(app: AppHandle) {
    reset_window_inner(&app);
}
