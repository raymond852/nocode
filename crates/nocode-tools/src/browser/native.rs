//! 原生 macOS 驱动（豆包式）：AppleScript 驱动 Chrome + CGEvent 真实输入。
//!
//! 不装扩展、无「正在被调试」横幅，直接操控用户日常已登录的 Chrome：
//! - 页面读取/快照/文本注入：AppleScript `execute javascript`（Chrome 需开启
//!   View > Developer > Allow JavaScript from Apple Events；关闭时按错误文本
//!   识别并给出菜单路径）
//! - 点击/回车：CGEvent 真实注入，光标会移动（需辅助功能权限）
//! - 截图：`screencapture -R` 内容区截图（需屏幕录制权限）
//! - 用户输入监听：listen-only CGEventTap，agent 驱动期间用户动手 → 自动暂停
//!
//! agent 标签页寻址用 Chrome AppleScript 的 tab id（`first tab of window id W
//! whose id = T`，属性访问可用；取 index 需 repeat 循环——已在本机探针验证）。
//! CGEvent 全局坐标与页面 `window.screenX/screenY` 同处一个 top-left 坐标系，
//! 元素屏幕坐标 = 视口坐标 + 内容区原点。

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

use super::manager::{AgentTab, BrowserManager, TAB_GONE};
use crate::browser::scripts;

/// 单次 AppleScript 的超时（navigate/open 内部自带 ≤12~15s 的 load 轮询）。
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(45);
/// screencapture 的超时。
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(20);
/// JS 开关探测结果的缓存时长。
const JS_PROBE_TTL: Duration = Duration::from_secs(60);

/// 页面读取模式：Dom（JS 开关开着，用 DOM 文本快照，精确省 token）或
/// Vision（豆包式视觉操作：窗口截图 + 模型直接给坐标，CGEvent 真实点击）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    Dom,
    Vision,
}

static JS_PROBE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);

/// 当前标签页能否执行 AppleScript JavaScript（决定 Dom / Vision 模式）。
pub(crate) async fn page_read_mode(window_id: i64, tab_id: i64) -> ReadMode {
    let cached: Option<bool> = match JS_PROBE.lock() {
        Ok(guard) => guard
            .as_ref()
            .filter(|(at, _)| at.elapsed() < JS_PROBE_TTL)
            .map(|(_, ok)| *ok),
        Err(_) => None,
    };
    let js_ok = match cached {
        Some(ok) => ok,
        None => {
            let ok = match execute_js_raw(window_id, tab_id, "1").await {
                Ok(value) if value.trim() == "1" => true,
                Err(error) if error.contains("turned off") => false,
                _ => false,
            };
            store_js_probe(ok);
            ok
        }
    };
    if js_ok {
        ReadMode::Dom
    } else {
        ReadMode::Vision
    }
}

fn store_js_probe(ok: bool) {
    if let Ok(mut guard) = JS_PROBE.lock() {
        *guard = Some((Instant::now(), ok));
    }
}

// ---------- AppleScript 构建（纯函数，可单测） ----------

/// AppleScript 字符串字面量：转义反斜杠与双引号。
fn as_str_lit(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn tab_ref(window_id: i64, tab_id: i64) -> String {
    format!("first tab of window id {window_id} whose id = {tab_id}")
}

/// 开 agent 标签页（Chrome 未运行会自动启动），等到加载结束，
/// 返回 `winId|tabId|url|title`。
fn script_open_tab(url: &str) -> String {
    let url_lit = as_str_lit(url);
    format!(
        "tell application \"Google Chrome\"\n\
         set w to make new window\n\
         set t to make new tab at end of tabs of w with properties {{URL:{url_lit}}}\n\
         set winId to id of w\n\
         set tabId to id of t\n\
         delay 0.5\n\
         set t2 to first tab of window id winId whose id = tabId\n\
         repeat 40 times\n\
         if not loading of t2 then exit repeat\n\
         delay 0.3\n\
         end repeat\n\
         return (winId as text) & \"|\" & (tabId as text) & \"|\" & (URL of t2) & \"|\" & (title of t2)\n\
         end tell"
    )
}

/// 在已有标签页里导航并轮询 loading（≤15s）。返回 `url|title|loaded`。
fn script_navigate(window_id: i64, tab_id: i64, url: &str) -> String {
    let url_lit = as_str_lit(url);
    let tab = tab_ref(window_id, tab_id);
    format!(
        "tell application \"Google Chrome\"\n\
         set t to {tab}\n\
         set URL of t to {url_lit}\n\
         delay 0.3\n\
         set done to false\n\
         repeat 50 times\n\
         if not loading of t then\n\
         set done to true\n\
         exit repeat\n\
         end if\n\
         delay 0.3\n\
         end repeat\n\
         return (URL of t) & \"|\" & (title of t) & \"|\" & (done as text)\n\
         end tell"
    )
}

/// 大段 JS 经临时文件传入：`execute javascript` 收一个字符串变量，免转义。
fn script_execute_js(window_id: i64, tab_id: i64, js_path: &std::path::Path) -> String {
    let path_lit = as_str_lit(&js_path.to_string_lossy());
    let tab = tab_ref(window_id, tab_id);
    format!(
        "set js to read POSIX file {path_lit} as «class utf8»\n\
         tell application \"Google Chrome\"\n\
         set t to {tab}\n\
         tell t\n\
         execute javascript js\n\
         end tell\n\
         end tell"
    )
}

/// 抬窗 + 把 agent 标签页切成活动标签（截图前调用）。
fn script_activate(window_id: i64, tab_id: i64) -> String {
    format!(
        "tell application \"Google Chrome\"\n\
         activate\n\
         set index of window id {window_id} to 1\n\
         set ti to 0\n\
         repeat with i from 1 to (count of tabs of window id {window_id})\n\
         if id of tab i of window id {window_id} = {tab_id} then\n\
         set ti to i\n\
         exit repeat\n\
         end if\n\
         end repeat\n\
         if ti > 0 then\n\
         set active tab index of window id {window_id} to ti\n\
         end if\n\
         delay 0.2\n\
         return \"ok\"\n\
         end tell"
    )
}

/// 解析 `win|tab|url|title`（url 不应含 |；title 保留到行尾，可含 |）。
fn parse_open(raw: &str) -> Result<(i64, i64, String, String), String> {
    let raw = raw.trim();
    let bad = || format!("unexpected tab report: {}", truncate(raw, 200));
    let (win, rest) = raw.split_once('|').ok_or_else(bad)?;
    let (tab, rest) = rest.split_once('|').ok_or_else(bad)?;
    let (url, title) = rest.split_once('|').ok_or_else(bad)?;
    let window_id = win.trim().parse::<i64>().map_err(|_| bad())?;
    let tab_id = tab.trim().parse::<i64>().map_err(|_| bad())?;
    Ok((window_id, tab_id, url.to_string(), title.to_string()))
}

/// 解析 `url|title|done`（title 可含 |，done 是最后一个 | 之后的 true/false）。
fn parse_nav(raw: &str) -> Result<(String, String, bool), String> {
    let raw = raw.trim();
    let bad = || format!("unexpected navigate report: {}", truncate(raw, 200));
    let (url, rest) = raw.split_once('|').ok_or_else(bad)?;
    let (title, done) = rest.rsplit_once('|').ok_or_else(bad)?;
    let loaded = done.trim().eq_ignore_ascii_case("true");
    Ok((url.trim().to_string(), title.trim().to_string(), loaded))
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        text.to_string()
    } else {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &text[..end])
    }
}

// ---------- osascript 运行 ----------

/// 经 stdin 喂脚本给 osascript（免 -e 转义与命令行长度限制），超时即杀。
async fn run_applescript(script: &str) -> Result<String, String> {
    let mut child = Command::new("osascript")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("failed to launch osascript: {error}"))?;
    {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "osascript has no stdin".to_string())?;
        stdin
            .write_all(script.as_bytes())
            .await
            .map_err(|error| format!("failed to feed osascript: {error}"))?;
        let _ = stdin.flush().await;
    } // drop → EOF，osascript 开始执行
    let output = match tokio::time::timeout(SCRIPT_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(format!("osascript failed: {error}")),
        Err(_) => return Err("AppleScript timed out".into()),
    };
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() {
        Ok(stdout)
    } else {
        Err(friendly_applescript_error(&String::from_utf8_lossy(
            &output.stderr,
        )))
    }
}

/// 把 osascript 的报错翻成工具输出里可读的提示。
fn friendly_applescript_error(stderr: &str) -> String {
    let text = stderr.trim();
    if text.contains("turned off") {
        return "JavaScript from Apple Events is turned off. In Chrome, choose View > Developer > \"Allow JavaScript from Apple Events\", then retry.".into();
    }
    if text.contains("-1743")
        || text.contains("not allowed to send Apple events")
        || text.contains("ot authorized")
    {
        return "macOS blocked the automation request. Allow NoCode to control \"Google Chrome\" in System Settings > Privacy & Security > Automation (and Accessibility), then retry.".into();
    }
    if text.contains("Connection is invalid") || text.contains("Application isn't running") {
        return "Google Chrome is not running; open it and retry.".into();
    }
    if text.contains("Can't get") && (text.contains("whose id") || text.contains(" of window id ")) {
        return TAB_GONE.into();
    }
    format!("AppleScript failed: {text}")
}

// ---------- 页面 JS 执行 ----------

/// 执行一段返回 JSON 字符串的页面 JS，解析为 Value。
pub(crate) async fn execute_js(window_id: i64, tab_id: i64, js: &str) -> Result<Value, String> {
    let out = execute_js_raw(window_id, tab_id, js).await?;
    if out.is_empty() {
        return Err("Page script returned no value".into());
    }
    serde_json::from_str(&out).map_err(|error| {
        format!(
            "Page script returned invalid JSON ({error}): {}",
            truncate(&out, 200)
        )
    })
}

/// 同上但不解析（JS 开关探测等需要原始返回）。
pub(crate) async fn execute_js_raw(window_id: i64, tab_id: i64, js: &str) -> Result<String, String> {
    let path = write_temp_js(js)?;
    let script = script_execute_js(window_id, tab_id, &path);
    let result = run_applescript(&script).await;
    let _ = std::fs::remove_file(&path);
    result
}

fn write_temp_js(js: &str) -> Result<PathBuf, String> {
    let path = std::env::temp_dir().join(format!("nocode-js-{}.js", uuid::Uuid::new_v4()));
    std::fs::write(&path, js).map_err(|error| format!("failed to write temp js: {error}"))?;
    Ok(path)
}

// ---------- 原生 op（manager 按 backend 分发到这些函数） ----------

/// 开 agent 标签页。返回 (window_id, tab_id, url, title)。
pub async fn open_tab(url: &str) -> Result<(i64, i64, String, String), String> {
    parse_open(&run_applescript(&script_open_tab(url)).await?)
}

/// 在已有标签页里导航并等加载。返回 (url, title, loaded)。
pub async fn navigate(
    window_id: i64,
    tab_id: i64,
    url: &str,
) -> Result<(String, String, bool), String> {
    parse_nav(&run_applescript(&script_navigate(window_id, tab_id, url)).await?)
}

/// 真实鼠标点击元素：解析 ref 的屏幕坐标 → CGEvent 移动+按下+抬起。
/// 点击注入不了（无辅助功能权限）时报错，不静默空点。
pub async fn click(
    manager: &BrowserManager,
    window_id: i64,
    tab_id: i64,
    reference: i64,
) -> Result<String, String> {
    ensure_mouse_permission()?;
    let resolved = execute_js(window_id, tab_id, &scripts::resolve_js(reference)).await?;
    let (text, x, y) = resolve_point(&resolved)?;
    manager.arm_acting_window();
    let posted = (|| -> Result<(), String> {
        ffi::post_mouse(ffi::EV_MOUSE_MOVED, x, y)?;
        ffi::post_mouse(ffi::EV_LEFT_MOUSE_DOWN, x, y)?;
        ffi::post_mouse(ffi::EV_LEFT_MOUSE_UP, x, y)
    })();
    manager.arm_acting_window();
    posted?;
    Ok(text)
}

/// 输入文本：CGEvent 点击聚焦 → 可选清空 → JS 原生 setter 注入（React 兼容）
/// → submit 时 CGEvent 按回车。
pub async fn type_text(
    manager: &BrowserManager,
    window_id: i64,
    tab_id: i64,
    reference: i64,
    text: &str,
    clear: bool,
    submit: bool,
) -> Result<(), String> {
    ensure_mouse_permission()?;
    let resolved = execute_js(window_id, tab_id, &scripts::resolve_js(reference)).await?;
    let (_label, x, y) = resolve_point(&resolved)?;
    manager.arm_acting_window();
    let focused = (|| -> Result<(), String> {
        ffi::post_mouse(ffi::EV_MOUSE_MOVED, x, y)?;
        ffi::post_mouse(ffi::EV_LEFT_MOUSE_DOWN, x, y)?;
        ffi::post_mouse(ffi::EV_LEFT_MOUSE_UP, x, y)
    })();
    manager.arm_acting_window();
    focused?;
    if clear {
        execute_js(window_id, tab_id, &scripts::clear_js(reference))
            .await
            .map(|_| ())?;
    }
    execute_js(window_id, tab_id, &scripts::type_text_js(reference, text))
        .await
        .map(|_| ())?;
    if submit {
        manager.arm_acting_window();
        let pressed = ffi::post_return_key();
        manager.arm_acting_window();
        pressed?;
    }
    Ok(())
}

/// 页面滚动（Dom 模式）：JS scrollBy（内嵌滚动容器之外的常规滚动都覆盖）。
pub async fn scroll(window_id: i64, tab_id: i64, dx: i64, dy: i64) -> Result<(), String> {
    let js = SCROLL_JS
        .replace("__DX__", &dx.to_string())
        .replace("__DY__", &dy.to_string());
    execute_js(window_id, tab_id, &js).await.map(|_| ())
}

// ---------- 视觉模式（无需 Chrome 的 AppleScript JS 开关） ----------

/// 截图结果：PNG 字节 + 给模型看的坐标说明（视觉模式带，DOM 模式为 None）。
#[derive(Debug)]
pub struct ScreenshotData {
    pub png: Vec<u8>,
    pub meta: Option<String>,
}

/// 读 agent 窗口的屏幕 bounds（top-left 原点 point）。返回 `l|t|r|b`。
fn script_window_bounds(window_id: i64) -> String {
    format!(
        "tell application \"Google Chrome\"\n\
         set b to bounds of window id {window_id}\n\
         return (item 1 of b as text) & \"|\" & (item 2 of b as text) & \"|\" & (item 3 of b as text) & \"|\" & (item 4 of b as text)\n\
         end tell"
    )
}

fn parse_bounds(raw: &str) -> Result<(f64, f64, f64, f64), String> {
    let raw = raw.trim();
    let bad = || format!("unexpected window bounds: {}", truncate(raw, 120));
    let (l, rest) = raw.split_once('|').ok_or_else(bad)?;
    let (t, rest) = rest.split_once('|').ok_or_else(bad)?;
    let (r, b) = rest.split_once('|').ok_or_else(bad)?;
    Ok((
        l.trim().parse::<f64>().map_err(|_| bad())?,
        t.trim().parse::<f64>().map_err(|_| bad())?,
        r.trim().parse::<f64>().map_err(|_| bad())?,
        b.trim().parse::<f64>().map_err(|_| bad())?,
    ))
}

async fn window_bounds(window_id: i64) -> Result<(f64, f64, f64, f64), String> {
    parse_bounds(&run_applescript(&script_window_bounds(window_id)).await?)
}

/// 从 PNG 的 IHDR 里取像素尺寸（宽、高各 4 字节大端，偏移 16）。
fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((width, height))
}

async fn capture_region(left: f64, top: f64, width: f64, height: f64) -> Result<Vec<u8>, String> {
    if !ffi::screen_recording_granted() {
        ffi::request_screen_recording_once();
    }
    let path = std::env::temp_dir().join(format!("nocode-shot-{}.png", uuid::Uuid::new_v4()));
    let region = format!(
        "{},{},{},{}",
        left.round() as i64,
        top.round() as i64,
        width.round() as i64,
        height.round() as i64
    );
    let output = match tokio::time::timeout(
        CAPTURE_TIMEOUT,
        Command::new("screencapture")
            .arg("-x")
            .arg("-R")
            .arg(&region)
            .arg(&path)
            .output(),
    )
    .await
    {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(format!("screencapture failed: {error}")),
        Err(_) => return Err("screencapture timed out".into()),
    };
    let bytes = std::fs::read(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    if !output.status.success() || bytes.is_empty() {
        return Err("Screen capture failed - allow NoCode under System Settings > Privacy & Security > Screen Recording, then retry.".into());
    }
    Ok(bytes)
}

/// 截图 agent 标签页。
/// Dom 模式抓内容区（页面本体，无浏览器 UI）；Vision 模式抓整个窗口
/// （模型的坐标以窗口截图为基准，浏览器 UI 高度不需要知道）。
pub async fn screenshot(
    window_id: i64,
    tab_id: i64,
    viewport_capture: bool,
) -> Result<ScreenshotData, String> {
    activate(window_id, tab_id).await?;
    let (left, top, width, height, meta) = if viewport_capture {
        let viewport = execute_js(window_id, tab_id, VIEWPORT_JS).await?;
        let sx = viewport.get("sx").and_then(Value::as_f64).unwrap_or(0.0);
        let sy = viewport.get("sy").and_then(Value::as_f64).unwrap_or(0.0);
        let iw = viewport.get("iw").and_then(Value::as_f64).unwrap_or(0.0);
        let ih = viewport.get("ih").and_then(Value::as_f64).unwrap_or(0.0);
        if iw < 10.0 || ih < 10.0 {
            return Err("Could not determine the page viewport for capture".into());
        }
        (sx, sy, iw, ih, None)
    } else {
        let (l, t, r, b) = window_bounds(window_id).await?;
        let w = (r - l).max(10.0);
        let h = (b - t).max(10.0);
        let meta = Some((w, h));
        (l, t, w, h, meta)
    };
    let bytes = capture_region(left, top, width, height).await?;
    let meta = meta.and_then(|(w, h)| {
        let (pw, _ph) = png_size(&bytes)?;
        let scale = if w > 0.0 { pw as f64 / w } else { 0.0 };
        Some(format!(
            "viewport {}x{} css px, image scale ~{scale:.2}x - BrowserClick/BrowserType x/y take coordinates in these css px (image pixel ÷ {scale:.2})",
            w.round() as i64,
            h.round() as i64
        ))
    });
    Ok(ScreenshotData { png: bytes, meta })
}

/// 视觉模式点击：模型给的是窗口截图里的 CSS 坐标（含浏览器 UI 区域），
/// 全局坐标 = 窗口原点 + 坐标。真实鼠标移动 + 按下 + 抬起。
pub async fn click_at_screen(manager: &BrowserManager, window_id: i64, x: f64, y: f64) -> Result<(), String> {
    ensure_mouse_permission()?;
    let (left, top, _right, _bottom) = window_bounds(window_id).await?;
    manager.arm_acting_window();
    let posted = (|| -> Result<(), String> {
        ffi::post_mouse(ffi::EV_MOUSE_MOVED, left + x, top + y)?;
        ffi::post_mouse(ffi::EV_LEFT_MOUSE_DOWN, left + x, top + y)?;
        ffi::post_mouse(ffi::EV_LEFT_MOUSE_UP, left + x, top + y)
    })();
    manager.arm_acting_window();
    posted
}

/// CGEvent 打字：逐字符 keyDown（带 UTF-16 字符串载荷）+ keyUp。
/// 真实键盘事件，React 等受控输入和密码框都认。
pub async fn type_at_screen(
    manager: &BrowserManager,
    window_id: i64,
    x: Option<f64>,
    y: Option<f64>,
    text: &str,
    clear: bool,
    submit: bool,
) -> Result<(), String> {
    ensure_mouse_permission()?;
    if let (Some(x), Some(y)) = (x, y) {
        click_at_screen(manager, window_id, x, y).await?;
    }
    if clear {
        manager.arm_acting_window();
        let cleared = ffi::select_all_delete();
        manager.arm_acting_window();
        cleared?;
    }
    manager.arm_acting_window();
    let typed = ffi::type_unicode(text);
    manager.arm_acting_window();
    typed?;
    if submit {
        manager.arm_acting_window();
        let pressed = ffi::post_return_key();
        manager.arm_acting_window();
        pressed?;
    }
    Ok(())
}

/// 视觉模式滚动：光标移到窗口中心后发滚轮事件（滚轮作用于光标下的窗口）。
pub async fn scroll_at_window(manager: &BrowserManager, window_id: i64, dx: i64, dy: i64) -> Result<(), String> {
    ensure_mouse_permission()?;
    let (left, top, right, bottom) = window_bounds(window_id).await?;
    let cx = left + (right - left) / 2.0;
    let cy = top + (bottom - top) / 2.0;
    manager.arm_acting_window();
    let posted = (|| -> Result<(), String> {
        ffi::post_mouse(ffi::EV_MOUSE_MOVED, cx, cy)?;
        ffi::post_scroll_wheel(-(dx as i32), -(dy as i32))
    })();
    manager.arm_acting_window();
    posted
}

/// 把 resolve JS 的返回翻译成 (text, 屏幕全局坐标 x, y)。
fn resolve_point(resolved: &Value) -> Result<(String, f64, f64), String> {
    if resolved.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = resolved
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("element could not be resolved");
        return Err(error.to_string());
    }
    let x = resolved.get("x").and_then(Value::as_f64).unwrap_or_default();
    let y = resolved.get("y").and_then(Value::as_f64).unwrap_or_default();
    let wx = resolved.get("wx").and_then(Value::as_f64).unwrap_or_default();
    let wy = resolved.get("wy").and_then(Value::as_f64).unwrap_or_default();
    let text = resolved
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok((text, wx + x, wy + y))
}

fn ensure_mouse_permission() -> Result<(), String> {
    if ffi::accessibility_granted() {
        Ok(())
    } else {
        Err("Mouse control needs the Accessibility permission: allow NoCode in System Settings > Privacy & Security > Accessibility, then retry.".into())
    }
}

async fn activate(window_id: i64, tab_id: i64) -> Result<(), String> {
    run_applescript(&script_activate(window_id, tab_id))
        .await
        .map(|_| ())
}

/// 视口与内容区屏幕原点（截图的 -R 矩形来源）。
const VIEWPORT_JS: &str =
    "JSON.stringify({ sx: window.screenX, sy: window.screenY, iw: window.innerWidth, ih: window.innerHeight })";

const SCROLL_JS: &str =
    "(() => { window.scrollBy({ left: __DX__, top: __DY__, behavior: 'instant' }); return JSON.stringify({ ok: true }); })()";

// ---------- manager 持有的原生运行时 ----------

/// 原生路线的运行时状态（tap 线程启动标记）。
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

impl Default for NativeDriver {
    fn default() -> Self {
        Self::new()
    }
}

/// 起 listen-only 输入监听（辅助功能授权后才有效）。
pub fn start_input_tap(sender: UnboundedSender<&'static str>, tap_ok: Arc<AtomicBool>) -> bool {
    tap::start(sender, tap_ok)
}

/// 输入监听是否可用（辅助功能权限）。
pub fn input_tap_available() -> bool {
    ffi::accessibility_granted()
}

// ---------- 状态检测（设置页 /api/browser/status 用） ----------

/// 原生路线的一次性环境体检结果。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeStatus {
    pub chrome_running: bool,
    pub accessibility: bool,
    pub screen_recording: bool,
    pub js_enabled: Option<bool>,
}

pub async fn native_status_checks(tab: Option<&AgentTab>) -> NativeStatus {
    let chrome_running = chrome_running().await;
    let accessibility = ffi::accessibility_granted();
    let screen_recording = ffi::screen_recording_granted();
    if !screen_recording {
        ffi::request_screen_recording_once();
    }
    let mut js_enabled: Option<bool> = None;
    if let Ok(guard) = JS_PROBE.lock() {
        if let Some((at, ok)) = guard.as_ref() {
            if at.elapsed() < JS_PROBE_TTL {
                js_enabled = Some(*ok);
            }
        }
    }
    if js_enabled.is_none() {
        if let Some(tab) = tab {
            match execute_js_raw(tab.window_id, tab.tab_id, "1").await {
                Ok(value) if value.trim() == "1" => {
                    js_enabled = Some(true);
                    store_js_probe(true);
                }
                Err(error) if error.contains("turned off") => {
                    js_enabled = Some(false);
                    store_js_probe(false);
                }
                _ => {}
            }
        }
    }
    NativeStatus {
        chrome_running,
        accessibility,
        screen_recording,
        js_enabled,
    }
}

async fn chrome_running() -> bool {
    tokio::task::spawn_blocking(|| {
        std::process::Command::new("pgrep")
            .arg("-x")
            .arg("Google Chrome")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

// ---------- CoreGraphics / CoreFoundation / ApplicationServices FFI ----------

pub(crate) mod ffi {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub type CfRef = *mut c_void;
    pub type TapCallback = unsafe extern "C" fn(CfRef, u32, CfRef, *mut c_void) -> CfRef;

    // CGEventType（tap 掩码与注入同值）
    pub const EV_LEFT_MOUSE_DOWN: u32 = 1;
    pub const EV_LEFT_MOUSE_UP: u32 = 2;
    pub const EV_RIGHT_MOUSE_DOWN: u32 = 3;
    pub const EV_MOUSE_MOVED: u32 = 5;
    pub const EV_KEY_DOWN: u32 = 10;
    pub const EV_SCROLL_WHEEL: u32 = 22;
    pub const EV_OTHER_MOUSE_DOWN: u32 = 25;

    const TAP_HID: u32 = 0; // kCGHIDEventTap
    pub const TAP_SESSION: u32 = 1; // kCGSessionEventTap
    pub const PLACE_HEAD: u32 = 0; // kCGHeadInsertEventTap
    pub const OPT_LISTEN_ONLY: u32 = 1; // kCGEventTapOptionListenOnly
    const MOUSE_LEFT: u32 = 0; // kCGMouseButtonLeft
    const KEY_RETURN: u16 = 36; // kVK_Return
    const KEY_A: u16 = 0; // kVK_ANSI_A
    const KEY_DELETE: u16 = 51; // kVK_Delete
    const FLAG_COMMAND: u64 = 1 << 20; // kCGEventFlagMaskCommand
    const SCROLL_UNIT_LINE: u32 = 1; // kCGScrollEventUnitLine

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CGPoint {
        pub x: f64,
        pub y: f64,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        pub fn CGEventCreateMouseEvent(
            source: *const c_void,
            mouse_type: u32,
            cursor: CGPoint,
            mouse_button: u32,
        ) -> CfRef;
        pub fn CGEventCreateKeyboardEvent(source: *const c_void, key_code: u16, key_down: bool) -> CfRef;
        pub fn CGEventKeyboardSetUnicodeString(event: CfRef, string_length: u32, unicode_string: *const u16);
        pub fn CGEventSetFlags(event: CfRef, flags: u64);
        pub fn CGEventCreateScrollWheelEvent(
            source: *const c_void,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            ...
        ) -> CfRef;
        pub fn CGEventPost(tap: u32, event: CfRef);
        pub fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: u64,
            callback: TapCallback,
            user_info: *mut c_void,
        ) -> CfRef;
        pub fn CGEventTapEnable(tap: CfRef, enable: bool);
        pub fn CGPreflightScreenCaptureAccess() -> bool;
        pub fn CGRequestScreenCaptureAccess() -> bool;
        pub fn CFRelease(reference: CfRef);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFMachPortCreateRunLoopSource(allocator: *const c_void, port: CfRef, order: isize) -> CfRef;
        pub fn CFRunLoopAddSource(run_loop: CfRef, source: CfRef, mode: CfRef);
        pub fn CFRunLoopGetCurrent() -> CfRef;
        pub fn CFRunLoopRun();
        pub static kCFRunLoopCommonModes: CfRef;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        pub fn AXIsProcessTrusted() -> bool;
    }

    static SCREEN_PROMPTED: AtomicBool = AtomicBool::new(false);

    /// 注入鼠标事件（坐标为 top-left 原点的屏幕全局坐标，单位 point）。
    pub fn post_mouse(mouse_type: u32, x: f64, y: f64) -> Result<(), String> {
        let event = unsafe {
            CGEventCreateMouseEvent(
                std::ptr::null(),
                mouse_type,
                CGPoint { x, y },
                MOUSE_LEFT,
            )
        };
        post_event(event, "mouse")
    }

    /// 注入一次回车键（down + up）。
    pub fn post_return_key() -> Result<(), String> {
        let down = unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), KEY_RETURN, true) };
        post_event(down, "keyDown")?;
        let up = unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), KEY_RETURN, false) };
        post_event(up, "keyUp")
    }

    /// 注入一个带修饰键的按键（如 Cmd+A 全选）。
    fn post_key_flags(key_code: u16, flags: u64) -> Result<(), String> {
        let down = unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), key_code, true) };
        if down.is_null() {
            return Err("CGEventCreateKeyboardEvent failed".into());
        }
        unsafe { CGEventSetFlags(down, flags) };
        post_event(down, "keyDown")?;
        let up = unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), key_code, false) };
        if up.is_null() {
            return Err("CGEventCreateKeyboardEvent failed".into());
        }
        unsafe { CGEventSetFlags(up, flags) };
        post_event(up, "keyUp")
    }

    /// 全选 + 删除（清空当前焦点输入框；视觉模式的 clear）。
    pub fn select_all_delete() -> Result<(), String> {
        post_key_flags(KEY_A, FLAG_COMMAND)?;
        let down = unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), KEY_DELETE, true) };
        post_event(down, "keyDown")?;
        let up = unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), KEY_DELETE, false) };
        post_event(up, "keyUp")
    }

    /// 逐字符注入 UTF-16 文本（keyDown 带字符串载荷 + keyUp）。真实键盘事件。
    pub fn type_unicode(text: &str) -> Result<(), String> {
        for ch in text.chars() {
            let mut utf16 = [0u16; 2];
            let unit = ch.encode_utf16(&mut utf16);
            let down = unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), 0, true) };
            if down.is_null() {
                return Err("CGEventCreateKeyboardEvent failed".into());
            }
            unsafe { CGEventKeyboardSetUnicodeString(down, unit.len() as u32, unit.as_ptr()) };
            post_event(down, "keyDown")?;
            let up = unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), 0, false) };
            if up.is_null() {
                return Err("CGEventCreateKeyboardEvent failed".into());
            }
            unsafe { CGEventKeyboardSetUnicodeString(up, unit.len() as u32, unit.as_ptr()) };
            post_event(up, "keyUp")?;
        }
        Ok(())
    }

    /// 注入滚轮（line 单位；正数 = 向上/向左，调用方已取反过方向）。
    pub fn post_scroll_wheel(dx_lines: i32, dy_lines: i32) -> Result<(), String> {
        if dx_lines == 0 {
            let event = unsafe {
                CGEventCreateScrollWheelEvent(std::ptr::null(), SCROLL_UNIT_LINE, 1, dy_lines)
            };
            return post_event(event, "scroll");
        }
        let event = unsafe {
            CGEventCreateScrollWheelEvent(
                std::ptr::null(),
                SCROLL_UNIT_LINE,
                2,
                dy_lines,
                dx_lines,
            )
        };
        post_event(event, "scroll")
    }

    fn post_event(event: CfRef, what: &str) -> Result<(), String> {
        if event.is_null() {
            return Err(format!("CGEventCreate{what} failed"));
        }
        unsafe {
            CGEventPost(TAP_HID, event);
            CFRelease(event);
        }
        Ok(())
    }

    pub fn accessibility_granted() -> bool {
        unsafe { AXIsProcessTrusted() }
    }

    pub fn screen_recording_granted() -> bool {
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    /// 首次缺失时主动弹系统的屏幕录制授权框（之后只提示不重复弹）。
    pub fn request_screen_recording_once() {
        if !SCREEN_PROMPTED.swap(true, Ordering::SeqCst) {
            unsafe { CGRequestScreenCaptureAccess() };
        }
    }
}

// ---------- CGEventTap 输入监听线程 ----------

pub(crate) mod tap {
    use super::ffi::{
        self, CfRef, EV_KEY_DOWN, EV_LEFT_MOUSE_DOWN, EV_OTHER_MOUSE_DOWN, EV_RIGHT_MOUSE_DOWN,
        EV_SCROLL_WHEEL,
    };
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tokio::sync::mpsc::UnboundedSender;

    /// 起 listen-only 事件 tap 线程；tap 真正建上后置 `tap_ok`。
    pub fn start(sender: UnboundedSender<&'static str>, tap_ok: Arc<AtomicBool>) -> bool {
        std::thread::Builder::new()
            .name("mzc-browser-input".into())
            .spawn(move || run(sender, tap_ok))
            .is_ok()
    }

    fn run(sender: UnboundedSender<&'static str>, tap_ok: Arc<AtomicBool>) {
        // sender 泄漏给回调，进程生命周期内常驻（tap 线程永不退出）
        let user_info = Box::into_raw(Box::new(sender)) as *mut c_void;
        let mask: u64 = (1u64 << EV_LEFT_MOUSE_DOWN)
            | (1u64 << EV_RIGHT_MOUSE_DOWN)
            | (1u64 << EV_OTHER_MOUSE_DOWN)
            | (1u64 << ffi::EV_KEY_DOWN)
            | (1u64 << EV_SCROLL_WHEEL);
        let tap = unsafe {
            ffi::CGEventTapCreate(
                ffi::TAP_SESSION,
                ffi::PLACE_HEAD,
                ffi::OPT_LISTEN_ONLY,
                mask,
                tap_callback,
                user_info,
            )
        };
        if tap.is_null() {
            tap_ok.store(false, Ordering::SeqCst);
            tracing::warn!("CGEventTap unavailable: grant the Accessibility permission to NoCode for auto-pause");
            return;
        }
        tap_ok.store(true, Ordering::SeqCst);
        unsafe {
            ffi::CGEventTapEnable(tap, true);
            let source = ffi::CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
            if source.is_null() {
                return;
            }
            ffi::CFRunLoopAddSource(ffi::CFRunLoopGetCurrent(), source, ffi::kCFRunLoopCommonModes);
            ffi::CFRunLoopRun();
        }
    }

    unsafe extern "C" fn tap_callback(
        _proxy: CfRef,
        event_type: u32,
        _event: CfRef,
        user_info: *mut c_void,
    ) -> CfRef {
        if !user_info.is_null() {
            let sender = &*(user_info as *const UnboundedSender<&'static str>);
            let kind: Option<&'static str> = match event_type {
                EV_LEFT_MOUSE_DOWN | EV_RIGHT_MOUSE_DOWN | EV_OTHER_MOUSE_DOWN => Some("click"),
                EV_KEY_DOWN => Some("key"),
                EV_SCROLL_WHEEL => Some("scroll"),
                _ => None,
            };
            if let Some(kind) = kind {
                let _ = sender.send(kind);
            }
        }
        std::ptr::null_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_literal_escapes_quotes_and_backslashes() {
        assert_eq!(as_str_lit("plain"), "\"plain\"");
        assert_eq!(as_str_lit("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(as_str_lit("中文"), "\"中文\"");
    }

    #[test]
    fn open_tab_script_addresses_tab_by_id() {
        let script = script_open_tab("https://example.com/?a=1&b=\"x\"");
        assert!(script.contains("make new window"));
        assert!(script.contains("make new tab at end of tabs of w with properties {URL:\"https://example.com/?a=1&b=\\\"x\\\"\"}"));
        assert!(script.contains("first tab of window id winId whose id = tabId"));
        assert!(script.contains("loading of t2"));
    }

    #[test]
    fn navigate_script_polls_loading_and_returns_done_flag() {
        let script = script_navigate(12, 34, "https://x.com");
        assert!(script.contains("first tab of window id 12 whose id = 34"));
        assert!(script.contains("set URL of t to \"https://x.com\""));
        assert!(script.contains("(done as text)"));
    }

    #[test]
    fn execute_js_script_reads_temp_file_and_targets_tab() {
        let script = script_execute_js(5, 6, &PathBuf::from("/tmp/mzc.js"));
        assert!(script.contains("read POSIX file \"/tmp/mzc.js\" as «class utf8»"));
        assert!(script.contains("first tab of window id 5 whose id = 6"));
        assert!(script.contains("execute javascript js"));
    }

    #[test]
    fn activate_script_switches_active_tab_by_repeat_lookup() {
        let script = script_activate(7, 8);
        assert!(script.contains("set index of window id 7 to 1"));
        assert!(script.contains("if id of tab i of window id 7 = 8 then"));
        assert!(script.contains("set active tab index of window id 7 to ti"));
    }

    #[test]
    fn parse_open_and_nav_outputs() {
        let (win, tab, url, title) = parse_open("123|456|https://x.com|X | Home").unwrap();
        assert_eq!((win, tab), (123, 456));
        assert_eq!(url, "https://x.com");
        assert_eq!(title, "X | Home");

        let (url, title, loaded) = parse_nav("https://a.b|A | B | true").unwrap();
        assert_eq!(url, "https://a.b");
        assert_eq!(title, "A | B");
        assert!(loaded);

        assert!(parse_open("garbage").is_err());
        assert!(parse_nav("https://a.b|true").is_err());
    }

    #[test]
    fn resolve_point_translates_viewport_to_screen_coords() {
        let value = serde_json::json!({"ok": true, "x": 15.0, "y": 25.0, "wx": 100.0, "wy": 50.0, "text": "登录"});
        let (text, x, y) = resolve_point(&value).unwrap();
        assert_eq!(text, "登录");
        assert_eq!((x, y), (115.0, 75.0));

        let missing = serde_json::json!({"ok": false, "error": "element not found"});
        assert!(resolve_point(&missing).is_err());
    }

    #[test]
    fn osascript_errors_map_to_friendly_messages() {
        assert!(friendly_applescript_error(
            "execution error: Google Chrome got an error: Executing JavaScript through AppleScript is turned off."
        )
        .contains("Allow JavaScript from Apple Events"));
        assert_eq!(
            friendly_applescript_error("execution error: Google Chrome got an error: Can't get tab 2 of window id 3 whose id = 4."),
            TAB_GONE
        );
        assert!(friendly_applescript_error("execution error: Not authorized to send Apple events to Google Chrome. (-1743)")
            .contains("Automation"));
    }

    #[test]
    fn window_bounds_script_and_parse() {
        let script = script_window_bounds(9);
        assert!(script.contains("bounds of window id 9"));
        assert!(script.contains("(item 1 of b as text)"));
        let (l, t, r, b) = parse_bounds("10|20|500|400").unwrap();
        assert_eq!((l, t, r, b), (10.0, 20.0, 500.0, 400.0));
        assert!(parse_bounds("garbage").is_err());
    }

    #[test]
    fn png_size_reads_ihdr() {
        // 合成 PNG 头：8 字节签名 + IHDR chunk（长宽在偏移 16/20，大端）
        let mut bytes = vec![0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(&[0, 0, 0, 13]); // IHDR 数据长度
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&2880u32.to_be_bytes());
        bytes.extend_from_slice(&1800u32.to_be_bytes());
        assert_eq!(png_size(&bytes), Some((2880, 1800)));
        assert_eq!(png_size(&bytes[..20]), None);
        assert_eq!(png_size(&[]), None);
    }
}
