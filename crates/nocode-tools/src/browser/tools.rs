//! 浏览器工具：经 [`BrowserManager`] 操控用户的日常 Chrome（原生 macOS 自动化
//! 或扩展桥接，由 `[browser] backend` 决定）。
//!
//! 权限分级：导航/点击/输入/滚动是 Execute（走权限闸门，可「总是允许」），
//! 读取页面与截图是 ReadOnly。所有工具执行前先等暂停解除（自动或手动暂停）。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use serde_json::{json, Value};

use crate::browser::manager::BrowserManager;
use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolImage, ToolOutcome};
use crate::traits::{PermissionKind, Tool};
use crate::{optional_u64, required_str};

/// 批量并发下的单条调用超时（CDP 自身另有更短超时）。
const TOOL_TIMEOUT: Duration = Duration::from_secs(90);

fn browser_of(ctx: &ToolContext) -> Result<Arc<BrowserManager>, ToolOutcome> {
    match &ctx.browser {
        Some(manager) => Ok(manager.clone()),
        None => Err(ToolOutcome::err(
            "Browser tools are not enabled. Turn them on in NoCode settings (browser section).",
        )),
    }
}

/// 统一入口：登记会话 + 等待暂停解除；出错转成工具失败。
async fn prepare(ctx: &ToolContext) -> Result<Arc<BrowserManager>, ToolOutcome> {
    let manager = browser_of(ctx)?;
    manager
        .prepare_call(ctx.session_id.as_deref(), &ctx.cancel)
        .await
        .map_err(ToolOutcome::err)?;
    Ok(manager)
}

/// 文本结果附带一张 PNG 截图（过 Read 图片的同一预算：过大先缩放/转 JPEG）。
async fn outcome_with_image(text: String, png: Vec<u8>) -> ToolOutcome {
    let fitted = tokio::task::spawn_blocking(move || {
        crate::read_image::prepare_read_image(png, "image/png")
    })
    .await;
    let (data, media_type) = match fitted {
        Ok(Ok(fitted)) => fitted,
        Ok(Err(message)) => return ToolOutcome::err(message),
        Err(e) => return ToolOutcome::err(format!("screenshot task failed: {e}")),
    };
    ToolOutcome::ok(text).with_images(vec![ToolImage {
        media_type,
        data: base64::engine::general_purpose::STANDARD.encode(data),
    }])
}

/// 把页面元素列表排成给模型看的紧凑文本。
fn format_snapshot(value: Value) -> Result<String, String> {
    let url = value
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let elements = value
        .get("elements")
        .and_then(Value::as_array)
        .ok_or_else(|| "Snapshot returned no element list".to_string())?;
    if elements.is_empty() {
        return Ok(format!(
            "Page: {url}\nTitle: {title}\n(no interactive elements found)"
        ));
    }
    let lines = elements
        .iter()
        .map(|el| {
            let reference = el.get("ref").and_then(Value::as_i64).unwrap_or_default();
            let tag = el.get("tag").and_then(Value::as_str).unwrap_or("");
            let role = el.get("role").and_then(Value::as_str).unwrap_or("");
            let text = el.get("text").and_then(Value::as_str).unwrap_or("");
            let role = if role.is_empty() {
                String::new()
            } else {
                format!(" {role}")
            };
            let text = if text.is_empty() {
                String::new()
            } else {
                format!(" {text:?}")
            };
            format!("[{reference}] {tag}{role}{text}")
        })
        .collect::<Vec<_>>();
    Ok(format!(
        "Page: {url}\nTitle: {title}\n{} element(s):\n{}",
        lines.len(),
        lines.join("\n")
    ))
}

pub struct BrowserNavigateTool;

#[async_trait]
impl Tool for BrowserNavigateTool {
    fn name(&self) -> &str {
        "BrowserNavigate"
    }

    fn timeout(&self) -> Option<Duration> {
        Some(TOOL_TIMEOUT)
    }

    fn description(&self) -> &str {
        "Open or navigate the agent-controlled browser tab (the user's real Chrome, with their logins) to a URL. \
Opens a dedicated tab on first use; later calls navigate the same tab. Waits for the page to load. \
Use BrowserSnapshot afterwards to find elements."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "Absolute URL to open, including the scheme (https://...)"}
            },
            "required": ["url"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::Execute
    }

    /// 批量里浏览器动作必须串行（共享同一个标签页）。
    fn concurrency_safe(&self, _input: &Value) -> bool {
        false
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let url = match required_str(input, "url") {
            Ok(url) => url,
            Err(e) => return ToolOutcome::err(e),
        };
        let manager = match prepare(ctx).await {
            Ok(manager) => manager,
            Err(outcome) => return outcome,
        };
        // 持有期间算「正在驱动」：用户输入才会自动暂停
        let _drive = manager.drive_guard();
        let opened = manager.current_tab().is_none();
        let navigated = if opened {
            manager
                .open_tab(&url)
                .await
                .map(|_| None)
                .map_err(|e| format!("Failed to open {url}: {e}"))
        } else {
            manager
                .navigate(&url)
                .await
                .map_err(|e| format!("Failed to navigate to {url}: {e}"))
        };
        match navigated {
            Ok(note) => {
                let verb = if opened { "Opened" } else { "Navigated to" };
                let title = manager.current_tab().map(|t| t.title).unwrap_or_default();
                let mut text = format!("{verb} {url}");
                if !title.is_empty() {
                    text.push_str(&format!(" (title: {title})"));
                }
                if let Some(note) = note {
                    text.push_str(&format!("\n{note}"));
                }
                ToolOutcome::ok(text)
            }
            Err(message) => ToolOutcome::err(message),
        }
    }
}

pub struct BrowserSnapshotTool;

#[async_trait]
impl Tool for BrowserSnapshotTool {
    fn name(&self) -> &str {
        "BrowserSnapshot"
    }

    fn timeout(&self) -> Option<Duration> {
        Some(TOOL_TIMEOUT)
    }

    fn description(&self) -> &str {
        "List the interactive elements (buttons, links, inputs, ...) of the agent-controlled browser page. \
Each element gets a stable ref like [12]; pass that number to BrowserClick / BrowserType. \
Take a fresh snapshot after the page changes."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn concurrency_safe(&self, _input: &Value) -> bool {
        false
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::truncate(60_000, 60_000)
    }

    async fn execute(&self, _input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let manager = match prepare(ctx).await {
            Ok(manager) => manager,
            Err(outcome) => return outcome,
        };
        // 持有期间算「正在驱动」：用户输入才会自动暂停
        let _drive = manager.drive_guard();
        // 视觉模式（未开 Chrome 的 AppleScript JS 开关）：快照 = 窗口截图，
        // 模型直接在图上找元素并用坐标操作
        if manager.page_read_mode().await == crate::browser::native::ReadMode::Vision {
            return match manager.screenshot().await {
                Ok(shot) => {
                    let tab = manager.current_tab();
                    let url = tab.as_ref().map(|t| t.url.clone()).unwrap_or_default();
                    let title = tab.as_ref().map(|t| t.title.clone()).unwrap_or_default();
                    let hint = shot.meta.clone().unwrap_or_default();
                    let text = format!(
                        "Page: {url}\nTitle: {title}\nVisual mode: {hint}.\nFind the element on the screenshot, then call BrowserClick / BrowserType with x/y coordinates."
                    );
                    outcome_with_image(text, shot.png).await
                }
                Err(message) => ToolOutcome::err(format!("BrowserSnapshot failed: {message}")),
            };
        }
        match manager.snapshot().await {
            Ok(value) if value.is_null() => {
                ToolOutcome::err("Snapshot returned no data - the page may be a restricted chrome:// page")
            }
            Ok(value) => match format_snapshot(value) {
                Ok(text) => ToolOutcome::ok(text),
                Err(message) => ToolOutcome::err(message),
            },
            Err(message) => ToolOutcome::err(message),
        }
    }
}

pub struct BrowserClickTool;

#[async_trait]
impl Tool for BrowserClickTool {
    fn name(&self) -> &str {
        "BrowserClick"
    }

    fn timeout(&self) -> Option<Duration> {
        Some(TOOL_TIMEOUT)
    }

    fn description(&self) -> &str {
        "Click in the agent-controlled browser page. Two ways: by snapshot ref (DOM mode, from BrowserSnapshot) \
or by x/y coordinates in the window screenshot's CSS pixels (visual mode - see the scale note in the screenshot). \
Note: the user can take over the mouse at any time, which pauses these operations."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "ref": {"type": "integer", "description": "The ref number from the last DOM-mode BrowserSnapshot"},
                "x": {"type": "number", "description": "Element x in the window screenshot's css pixels (visual mode)"},
                "y": {"type": "number", "description": "Element y in the window screenshot's css pixels (visual mode)"}
            },
            "additionalProperties": false
        })
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::Execute
    }

    fn concurrency_safe(&self, _input: &Value) -> bool {
        false
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let reference = input.get("ref").and_then(Value::as_i64);
        let x = input.get("x").and_then(Value::as_f64);
        let y = input.get("y").and_then(Value::as_f64);
        if reference.is_none() && (x.is_none() || y.is_none()) {
            return ToolOutcome::err("provide `ref` (DOM mode) or both `x` and `y` (visual mode)");
        }
        let manager = match prepare(ctx).await {
            Ok(manager) => manager,
            Err(outcome) => return outcome,
        };
        // 持有期间算「正在驱动」：用户输入才会自动暂停
        let _drive = manager.drive_guard();
        if let Some(reference) = reference {
            return match manager.click_element(reference).await {
                Ok(text) => {
                    let label = if text.is_empty() {
                        format!("#{reference}")
                    } else {
                        format!("#{reference} {text:?}")
                    };
                    ToolOutcome::ok(format!("Clicked {label}"))
                }
                Err(message) => ToolOutcome::err(format!("BrowserClick failed: {message}")),
            };
        }
        let (x, y) = (x.unwrap_or_default(), y.unwrap_or_default());
        match manager.click_at_page(x, y).await {
            Ok(()) => ToolOutcome::ok(format!("Clicked at ({x:.0}, {y:.0})")),
            Err(message) => ToolOutcome::err(format!("BrowserClick failed: {message}")),
        }
    }
}

pub struct BrowserTypeTool;

#[async_trait]
impl Tool for BrowserTypeTool {
    fn name(&self) -> &str {
        "BrowserType"
    }

    fn timeout(&self) -> Option<Duration> {
        Some(TOOL_TIMEOUT)
    }

    fn description(&self) -> &str {
        "Type text in the agent-controlled browser page. DOM mode: pass the snapshot ref (clicks it first to focus). \
Visual mode: click the field first with BrowserClick, or pass x/y directly; without coordinates the text goes to the currently focused element (real keyboard events). \
Set submit=true to press Enter afterwards (e.g. to run a search)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "ref": {"type": "integer", "description": "The ref number from the last DOM-mode BrowserSnapshot"},
                "x": {"type": "number", "description": "Field x in the window screenshot's css pixels (visual mode)"},
                "y": {"type": "number", "description": "Field y in the window screenshot's css pixels (visual mode)"},
                "text": {"type": "string", "description": "Text to type"},
                "clear": {"type": "boolean", "description": "Clear the field before typing (default false)"},
                "submit": {"type": "boolean", "description": "Press Enter after typing (default false)"}
            },
            "required": ["text"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::Execute
    }

    fn concurrency_safe(&self, _input: &Value) -> bool {
        false
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let reference = input.get("ref").and_then(Value::as_i64);
        let x = input.get("x").and_then(Value::as_f64);
        let y = input.get("y").and_then(Value::as_f64);
        let text = match required_str(input, "text") {
            Ok(text) => text,
            Err(e) => return ToolOutcome::err(e),
        };
        let clear = input.get("clear").and_then(Value::as_bool).unwrap_or(false);
        let submit = input.get("submit").and_then(Value::as_bool).unwrap_or(false);
        let manager = match prepare(ctx).await {
            Ok(manager) => manager,
            Err(outcome) => return outcome,
        };
        // 持有期间算「正在驱动」：用户输入才会自动暂停
        let _drive = manager.drive_guard();
        let target = match (reference, x, y) {
            (Some(reference), _, _) => format!("#{reference}"),
            (None, Some(x), Some(y)) => format!("({x:.0}, {y:.0})"),
            (None, None, None) => "focused element".to_string(),
            (None, _, _) => {
                return ToolOutcome::err("x and y must be provided together");
            }
        };
        match manager
            .type_text_at(reference, x, y, &text, clear, submit)
            .await
        {
            Ok(()) => {
                let action = if submit { "Typed and submitted into" } else { "Typed into" };
                ToolOutcome::ok(format!("{action} {target}"))
            }
            Err(message) => ToolOutcome::err(format!("BrowserType failed: {message}")),
        }
    }
}

pub struct BrowserScrollTool;

#[async_trait]
impl Tool for BrowserScrollTool {
    fn name(&self) -> &str {
        "BrowserScroll"
    }

    fn timeout(&self) -> Option<Duration> {
        Some(TOOL_TIMEOUT)
    }

    fn description(&self) -> &str {
        "Scroll the agent-controlled browser page. One unit scrolls about a wheel notch (120px)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "direction": {
                    "type": "string",
                    "enum": ["up", "down", "left", "right"],
                    "description": "Scroll direction (default down)"
                },
                "amount": {"type": "integer", "description": "How many wheel notches (default 3)"}
            },
            "additionalProperties": false
        })
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::Execute
    }

    fn concurrency_safe(&self, _input: &Value) -> bool {
        false
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let direction = optional_str_value(input, "direction").unwrap_or("down").to_string();
        let amount = optional_u64(input, "amount").unwrap_or(3).min(30) as i64;
        let manager = match prepare(ctx).await {
            Ok(manager) => manager,
            Err(outcome) => return outcome,
        };
        // 持有期间算「正在驱动」：用户输入才会自动暂停
        let _drive = manager.drive_guard();
        match manager.scroll_page(&direction, amount).await {
            Ok(()) => ToolOutcome::ok(format!("Scrolled {direction} by {amount}")),
            Err(message) => ToolOutcome::err(format!("BrowserScroll failed: {message}")),
        }
    }
}

fn optional_str_value<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

pub struct BrowserScreenshotTool;

#[async_trait]
impl Tool for BrowserScreenshotTool {
    fn name(&self) -> &str {
        "BrowserScreenshot"
    }

    fn timeout(&self) -> Option<Duration> {
        Some(TOOL_TIMEOUT)
    }

    fn description(&self) -> &str {
        "Take a screenshot of the agent-controlled browser tab and attach it to the result so you can see the page. \
Use it to check visual state before/after actions."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn concurrency_safe(&self, _input: &Value) -> bool {
        false
    }

    async fn execute(&self, _input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let manager = match prepare(ctx).await {
            Ok(manager) => manager,
            Err(outcome) => return outcome,
        };
        // 持有期间算「正在驱动」：用户输入才会自动暂停
        let _drive = manager.drive_guard();
        let shot = match manager.screenshot().await {
            Ok(shot) => shot,
            Err(message) => return ToolOutcome::err(format!("BrowserScreenshot failed: {message}")),
        };

        // 压到 Read 图片同一预算内（过大先缩放/转 JPEG），并带上视觉模式的坐标说明
        let url = manager
            .current_tab()
            .map(|tab| tab.url)
            .unwrap_or_default();
        let mut text = format!("Screenshot of {url} attached.");
        if let Some(meta) = shot.meta {
            text.push_str(&format!("\n{meta}."));
        }
        outcome_with_image(text, shot.png).await
    }
}
