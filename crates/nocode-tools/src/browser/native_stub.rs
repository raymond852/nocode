//! 非 macOS 的占位：原生路线只在 macOS 提供，op 一律明确报错。

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;

use super::manager::{AgentTab, BrowserManager};

fn unsupported() -> String {
    "Native browser control is only supported on macOS. Switch the browser backend to the Chrome extension in NoCode settings.".into()
}

/// 原生路线的运行时状态（与 macOS 版同形，无 tap 线程）。
pub struct NativeDriver {
    pub(crate) tap_started: AtomicBool,
    pub(crate) tap_ok: Arc<AtomicBool>,
}

impl NativeDriver {
    pub fn new() -> Self {
        Self {
            tap_started: AtomicBool::new(false),
            tap_ok: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct NativeStatus {
    pub chrome_running: bool,
    pub accessibility: bool,
    pub screen_recording: bool,
    pub js_enabled: Option<bool>,
}

pub fn input_tap_available() -> bool {
    false
}

pub fn start_input_tap(_sender: UnboundedSender<&'static str>, _tap_ok: Arc<AtomicBool>) -> bool {
    false
}

pub async fn native_status_checks(_tab: Option<&AgentTab>) -> NativeStatus {
    NativeStatus {
        chrome_running: false,
        accessibility: false,
        screen_recording: false,
        js_enabled: None,
    }
}

pub async fn open_tab(_url: &str) -> Result<(i64, i64, String, String), String> {
    Err(unsupported())
}

pub async fn navigate(
    _window_id: i64,
    _tab_id: i64,
    _url: &str,
) -> Result<(String, String, bool), String> {
    Err(unsupported())
}

pub async fn click(
    _manager: &BrowserManager,
    _window_id: i64,
    _tab_id: i64,
    _reference: i64,
) -> Result<String, String> {
    Err(unsupported())
}

#[allow(clippy::too_many_arguments)]
pub async fn type_text(
    _manager: &BrowserManager,
    _window_id: i64,
    _tab_id: i64,
    _reference: i64,
    _text: &str,
    _clear: bool,
    _submit: bool,
) -> Result<(), String> {
    Err(unsupported())
}

pub async fn scroll(_window_id: i64, _tab_id: i64, _dx: i64, _dy: i64) -> Result<(), String> {
    Err(unsupported())
}

// ---------- 视觉模式（与 macOS 版同签名占位） ----------

/// 截图结果（与 macOS 版同形）。
pub struct ScreenshotData {
    pub png: Vec<u8>,
    pub meta: Option<String>,
}

/// 页面读取模式（与 macOS 版同形）。占位实现恒为 Dom。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    Dom,
    Vision,
}

pub async fn execute_js(_window_id: i64, _tab_id: i64, _js: &str) -> Result<serde_json::Value, String> {
    Err(unsupported())
}

pub async fn page_read_mode(_window_id: i64, _tab_id: i64) -> ReadMode {
    ReadMode::Dom
}

pub async fn click_at_screen(
    _manager: &BrowserManager,
    _window_id: i64,
    _x: f64,
    _y: f64,
) -> Result<(), String> {
    Err(unsupported())
}

#[allow(clippy::too_many_arguments)]
pub async fn type_at_screen(
    _manager: &BrowserManager,
    _window_id: i64,
    _x: Option<f64>,
    _y: Option<f64>,
    _text: &str,
    _clear: bool,
    _submit: bool,
) -> Result<(), String> {
    Err(unsupported())
}

pub async fn scroll_at_window(
    _manager: &BrowserManager,
    _window_id: i64,
    _dx: i64,
    _dy: i64,
) -> Result<(), String> {
    Err(unsupported())
}

pub async fn screenshot(
    _window_id: i64,
    _tab_id: i64,
    _viewport_capture: bool,
) -> Result<ScreenshotData, String> {
    Err(unsupported())
}
