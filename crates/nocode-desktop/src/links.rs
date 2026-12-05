//! 窗口导航策略与系统打开。
//!
//! 主窗口只显示 Tauri 内嵌页面（`tauri://localhost`，Windows 上是
//! `http://tauri.localhost`）。模型输出里的链接不能把应用页面换掉，也不能开出
//! 不受管控的子窗口（原版 setWindowOpenHandler 的同一约束）。原版把合法外链交给
//! 内置浏览器，这里没有内置浏览器，http(s) 交给系统默认浏览器，其余协议一律拦下。

use std::ffi::OsStr;
use std::process::{Command, Stdio};

use tauri::webview::{NewWindowFeatures, NewWindowResponse};
use tauri::{Runtime, Url};

/// 主框架和子框架的每次导航都走这里，返回 false 即拦下。
///
/// 拦下就够了，不顺手用系统浏览器打开：交互视图的沙箱 iframe 在 macOS/Linux 上也走这里，
/// 页面写一句 `location.href = …` 就能不经点击打开任意网址。应用自己的外链都带
/// `target=_blank`（走 [`on_new_window`]），交互视图的链接经 [`desktop_open_external`]。
pub fn on_navigation(url: &Url) -> bool {
    is_app_url(url)
}

/// 页面请求用系统浏览器打开外部网址（交互视图里用户点了链接；页面那边已核对过用户手势）。
/// 只认 http(s)。
#[tauri::command]
pub fn desktop_open_external(url: String) -> Result<(), String> {
    let parsed = external_url(&url)?;
    open_with_system(parsed.as_str());
    Ok(())
}

fn external_url(text: &str) -> Result<Url, String> {
    let url = Url::parse(text)
        .map_err(|_| "External links require an absolute URL".to_string())?;
    // 网页链接之外只放行 macOS 系统设置的深链（设置页「打开系统设置」按钮用）
    if is_external_url(&url) || url.scheme() == "x-apple.systempreferences" {
        Ok(url)
    } else {
        Err("External links require an absolute URL".to_string())
    }
}

/// `target=_blank` 和 `window.open`：从不开原生子窗口。
pub fn on_new_window<R: Runtime>(url: Url, _features: NewWindowFeatures) -> NewWindowResponse<R> {
    open_external(&url);
    NewWindowResponse::Deny
}

fn open_external(url: &Url) {
    if is_external_url(url) {
        open_with_system(url.as_str());
    }
}

/// 内嵌页面（macOS/Linux `tauri://localhost`，Windows `http://tauri.localhost`），
/// 以及 WebView 自己用的空白页。
fn is_app_url(url: &Url) -> bool {
    match url.scheme() {
        "about" => true,
        "tauri" => url.host_str() == Some("localhost"),
        "http" => url.host_str() == Some("tauri.localhost") && url.port().is_none(),
        _ => false,
    }
}

/// 原版 ALLOWED_EMBEDDED_BROWSER_NEW_WINDOW_PROTOCOLS。
fn is_external_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// 用系统默认程序打开网址或目录。子进程由后台线程回收，不留僵尸进程。
pub fn open_with_system(target: impl AsRef<OsStr>) {
    let mut command = system_open_command();
    command
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match command.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(error) => tracing::warn!("[desktop-links] failed to open: {error}"),
    }
}

#[cfg(target_os = "macos")]
fn system_open_command() -> Command {
    Command::new("open")
}

#[cfg(windows)]
fn system_open_command() -> Command {
    let mut command = Command::new("rundll32");
    command.arg("url.dll,FileProtocolHandler");
    command
}

#[cfg(all(unix, not(target_os = "macos")))]
fn system_open_command() -> Command {
    Command::new("xdg-open")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        text.parse().unwrap()
    }

    #[test]
    fn only_the_embedded_page_stays_in_the_window() {
        assert!(is_app_url(&url("tauri://localhost/#/task/1")));
        assert!(is_app_url(&url("tauri://localhost/index.html")));
        assert!(is_app_url(&url("http://tauri.localhost/#/task/1")));
        assert!(is_app_url(&url("about:blank")));
        assert!(!is_app_url(&url("tauri://example.com/")));
        assert!(!is_app_url(&url("http://tauri.localhost:8080/")));
        assert!(!is_app_url(&url("http://127.0.0.1:18000/")));
        assert!(!is_app_url(&url("http://localhost:18000/")));
        assert!(!is_app_url(&url("https://example.com/")));
        assert!(!is_app_url(&url("file:///etc/passwd")));
    }

    #[test]
    fn navigation_to_other_urls_is_blocked() {
        assert!(on_navigation(&url("tauri://localhost/index.html")));
        assert!(on_navigation(&url("about:srcdoc")));
        assert!(!on_navigation(&url("https://example.com/")));
        assert!(!on_navigation(&url("file:///etc/passwd")));
    }

    #[test]
    fn open_external_accepts_only_absolute_web_urls() {
        assert_eq!(
            external_url("https://example.com/a?b=c").unwrap().as_str(),
            "https://example.com/a?b=c"
        );
        assert!(external_url("http://example.com/").is_ok());
        for bad in [
            "",
            "example.com",
            "/relative/path",
            "javascript:alert(1)",
            "file:///Applications/Calculator.app",
            "nocode://workspace?path=/tmp",
            "tauri://localhost/index.html",
        ] {
            assert!(external_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_web_urls_leave_for_the_browser() {
        assert!(is_external_url(&url("https://example.com/a?b=c")));
        assert!(is_external_url(&url("http://example.com/")));
        assert!(!is_external_url(&url(
            "file:///Applications/Calculator.app"
        )));
        assert!(!is_external_url(&url("javascript:alert(1)")));
        assert!(!is_external_url(&url("nocode://workspace?path=/tmp")));
    }
}
