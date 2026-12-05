//! 浏览器操作：Agent 操控用户日常浏览器（豆包式），支持两条驱动路线。
//!
//! - **原生路线（默认）**：macOS 上经 AppleScript + `execute javascript` +
//!   CGEvent 直接操控日常 Chrome，无扩展、无调试横幅（见 [`native`]）。
//! - **扩展路线（备选）**：扩展通过本机 WebSocket 连到 server 的 gateway，
//!   把 `chrome.debugger` 的 CDP 通道转交给 [`BrowserManager`]。
//!
//! 两条路线共享同一套工具与暂停状态机：用户在 agent 标签页动手时自动暂停
//! （原生 = CGEventTap 检测 + 桌面壳浮窗；扩展 = content script + 页内胶囊）。
//!
//! manager 只依赖 [`BrowserTransport`] 抽象，不感知 axum；server 负责接线。

pub mod manager;
pub mod scripts;
pub mod tools;
pub mod transport;

#[cfg(target_os = "macos")]
pub mod native;
#[cfg(not(target_os = "macos"))]
#[path = "native_stub.rs"]
pub mod native;

pub use manager::{
    AgentTab, BrowserBackend, BrowserEvent, BrowserManager, BrowserOptions, BrowserStatus,
    DriveGuard,
};
pub use native::{NativeStatus, native_status_checks};
pub use transport::BrowserTransport;

/// 六个浏览器工具的注册名（工具目录与前端渲染按它识别）。
pub const BROWSER_TOOLS: [&str; 6] = [
    "BrowserNavigate",
    "BrowserSnapshot",
    "BrowserClick",
    "BrowserType",
    "BrowserScroll",
    "BrowserScreenshot",
];

/// 工具目录里是否是浏览器工具（配置禁用时整组剔除）。
pub fn is_browser_tool(name: &str) -> bool {
    BROWSER_TOOLS.contains(&name)
}
