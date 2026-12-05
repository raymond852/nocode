//! 外部打开工作区：`nocode://workspace/open?path=` 链接和 `--open-workspace` 参数。
//!
//! 入口有三个：macOS 的 `RunEvent::Opened`、冷启动 argv、已有实例收到的第二次启动
//! （单实例插件转交 argv）。链接来自浏览器或聊天软件，不等同于用户在应用里选目录：
//! 确认必须发生在任何文件系统探测之前，网络路径直接拒绝（原版 desktopOAuthDeepLink，
//! Windows 的 UNC 路径光是 stat 就会触发 SMB 认证）。`--open-workspace` 由系统
//! 右键菜单传入，属于用户自己的操作，不弹确认。
//!
//! 冷启动时请求可能早于服务端就绪，先排队，`mark_ready` 时一次处理。
//! 登录、支付、分享三类链接属于云端功能，不移植。

use std::sync::Mutex;

use tauri::{AppHandle, Manager, Url};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::close_behavior::show_main_window;
use crate::menu::menu_locale;
use crate::workspace;

const SCHEME: &str = "nocode";
const WORKSPACE_HOST: &str = "workspace";
const OPEN_WORKSPACE_ARG: &str = "--open-workspace";

/// 一次打开请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenRequest {
    /// 外部链接带来的路径：要先经用户确认。
    Link(String),
    /// 用户自己从系统右键菜单发起。
    Path(String),
}

/// 服务端就绪前排队；`None` 表示已就绪。
pub struct Pending(Mutex<Option<Vec<OpenRequest>>>);

impl Default for Pending {
    fn default() -> Self {
        Self(Mutex::new(Some(Vec::new())))
    }
}

/// 是 `nocode://workspace/open` 就取出 path。也接受 `nocode:/workspace/open`，
/// 部分启动器会吃掉一个斜杠。
fn workspace_path_of(url: &Url) -> Option<String> {
    if url.scheme() != SCHEME {
        return None;
    }
    let path = url.path().trim_end_matches('/');
    let is_open = match url.host_str() {
        Some(host) => host == WORKSPACE_HOST && path == "/open",
        None => path == "/workspace/open",
    };
    if !is_open {
        return None;
    }
    url.query_pairs()
        .find(|(key, _)| key == "path")
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty())
}

/// 仅当原路径以 `//` 或 `\\` 开头时才算 UNC；单 `/` 的 Unix 路径不会误判。
fn is_network_path(path: &str) -> bool {
    path.replace('/', "\\").starts_with("\\\\")
}

fn is_absolute(path: &str) -> bool {
    std::path::Path::new(path).is_absolute()
}

/// 去掉一层配对引号。Windows 资源管理器把 `C:\` 代入 `"%1"` 时，末尾的反斜杠和
/// 引号可能被折叠成尾引号，只修正盘符根路径这一种情况。
fn trim_arg(value: &str) -> String {
    let trimmed = value.trim();
    let bytes = trimmed.as_bytes();
    if let (Some(&first), Some(&last)) = (bytes.first(), bytes.last()) {
        if bytes.len() >= 2 && (first == b'"' || first == b'\'') && first == last {
            return trimmed[1..trimmed.len() - 1].to_string();
        }
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (last == b'"' || last == b'\'')
        {
            return format!("{}\\", &trimmed[..trimmed.len() - 1]);
        }
    }
    trimmed.to_string()
}

fn link_in_arg(arg: &str) -> Option<String> {
    let trimmed = arg.trim().trim_matches(|c| c == '"' || c == '\'');
    let start = trimmed.to_ascii_lowercase().find("nocode:")?;
    let candidate = trimmed[start..]
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
        .next()?;
    let url = Url::parse(candidate).ok()?;
    workspace_path_of(&url)
}

/// 从进程参数里找打开请求。链接优先，与原版第二实例的处理顺序一致。
fn request_from_args(args: &[String]) -> Option<OpenRequest> {
    if let Some(path) = args.iter().find_map(|arg| link_in_arg(arg)) {
        return Some(OpenRequest::Link(path));
    }
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let value = if arg == OPEN_WORKSPACE_ARG {
            rest.next().cloned()
        } else {
            arg.strip_prefix(OPEN_WORKSPACE_ARG)
                .and_then(|tail| tail.strip_prefix('='))
                .map(str::to_string)
        };
        if let Some(value) = value {
            let path = trim_arg(&value);
            if !path.is_empty() {
                return Some(OpenRequest::Path(path));
            }
        }
    }
    None
}

/// 冷启动 argv。
pub fn queue_startup_args(app: &AppHandle) {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(request) = request_from_args(&args) {
        submit(app, request);
    }
}

/// 第二次启动：转交的 argv 里没有打开请求时只是把窗口叫回来。
pub fn on_second_instance(app: &AppHandle, args: &[String]) {
    show_main_window(app);
    if let Some(request) = request_from_args(args.get(1..).unwrap_or_default()) {
        submit(app, request);
    }
}

/// macOS 系统把链接投递给当前实例。
#[cfg(target_os = "macos")]
pub fn on_opened(app: &AppHandle, urls: Vec<Url>) {
    for url in urls {
        if let Some(path) = workspace_path_of(&url) {
            submit(app, OpenRequest::Link(path));
        }
    }
}

fn submit(app: &AppHandle, request: OpenRequest) {
    let Some(pending) = app.try_state::<Pending>() else {
        return;
    };
    let mut queue = pending.0.lock().expect("pending poisoned");
    if let Some(queue) = queue.as_mut() {
        queue.push(request);
        return;
    }
    drop(queue);
    dispatch(app, request);
}

/// 服务端和主窗口都就绪后调用一次。
pub fn mark_ready(app: &AppHandle) {
    let Some(pending) = app.try_state::<Pending>() else {
        return;
    };
    let queued = pending.0.lock().expect("pending poisoned").take();
    for request in queued.unwrap_or_default() {
        dispatch(app, request);
    }
}

fn dispatch(app: &AppHandle, request: OpenRequest) {
    match request {
        OpenRequest::Link(path) => confirm_link(app, path),
        OpenRequest::Path(path) => open_local(app, &path),
    }
}

/// 外部链接：先拒绝网络路径，再确认，确认之后才碰文件系统。
fn confirm_link(app: &AppHandle, path: String) {
    if is_network_path(&path) {
        tracing::warn!("[deep-link] 网络工作区路径已拒绝: {path}");
        return;
    }
    show_main_window(app);
    let locale = menu_locale(app);
    let copy = LinkCopy::new(locale);
    let target = app.clone();
    app.dialog()
        .message(format!("{}\n\n{}", copy.message, (copy.detail)(&path)))
        .title(copy.title)
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            copy.open.to_string(),
            copy.cancel.to_string(),
        ))
        .show(move |confirmed| {
            if confirmed {
                open_local(&target, &path);
            }
        });
}

/// 校验后加入项目列表。路径不合法时静默忽略，与原版一致。
fn open_local(app: &AppHandle, path: &str) {
    if !is_valid_local_dir(path) {
        tracing::warn!("[deep-link] 打开工作区路径无效，已忽略: {path}");
        return;
    }
    show_main_window(app);
    let app = app.clone();
    let dir = path.to_string();
    tauri::async_runtime::spawn(async move { workspace::add_workspace(app, dir).await });
}

fn is_valid_local_dir(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\0')
        && !is_network_path(path)
        && is_absolute(path)
        && std::path::Path::new(path).is_dir()
}

/// 确认框文案（原版 resolveExternalWorkspaceOpenDialogCopy）。
struct LinkCopy {
    open: &'static str,
    cancel: &'static str,
    title: &'static str,
    message: &'static str,
    detail: fn(&str) -> String,
}

impl LinkCopy {
    fn new(locale: crate::i18n::Locale) -> Self {
        match locale {
            crate::i18n::Locale::ZhCn => Self {
                open: "打开文件夹",
                cancel: "取消",
                title: "打开外部 NoCode 链接？",
                message: "是否在 NoCode 中打开此文件夹？",
                detail: |path| {
                    format!("{path}\n\n只打开你信任来源的文件夹。项目设置可能影响 agent runtime。")
                },
            },
            crate::i18n::Locale::EnUs => Self {
                open: "Open folder",
                cancel: "Cancel",
                title: "Open external NoCode link?",
                message: "Open this folder in NoCode?",
                detail: |path| {
                    format!("{path}\n\nOnly open folders from sources you trust. Project settings may affect the agent runtime.")
                },
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    fn parsed(url: &str) -> Option<String> {
        workspace_path_of(&Url::parse(url).unwrap())
    }

    #[test]
    fn workspace_url_forms() {
        assert_eq!(
            parsed("nocode://workspace/open?path=/tmp/a").as_deref(),
            Some("/tmp/a")
        );
        assert_eq!(
            parsed("nocode://workspace/open/?path=%2Ftmp%2Fa%20b").as_deref(),
            Some("/tmp/a b")
        );
        assert_eq!(
            parsed("nocode:/workspace/open?path=/tmp/a").as_deref(),
            Some("/tmp/a")
        );
    }

    #[test]
    fn other_urls_are_ignored() {
        assert_eq!(parsed("nocode://oauth/callback?code=1"), None);
        assert_eq!(parsed("nocode://workspace/close?path=/tmp/a"), None);
        assert_eq!(parsed("nocode://workspace/open"), None);
        assert_eq!(parsed("nocode://workspace/open?path="), None);
        assert_eq!(parsed("other://workspace/open?path=/tmp/a"), None);
        assert_eq!(parsed("https://workspace/open?path=/tmp/a"), None);
    }

    #[test]
    fn network_paths_are_detected_before_any_probe() {
        assert!(is_network_path("//server/share"));
        assert!(is_network_path("\\\\server\\share"));
        assert!(is_network_path("\\\\?\\UNC\\server\\share"));
        assert!(!is_network_path("/tmp/a"));
        assert!(!is_network_path("C:\\work"));
    }

    #[test]
    fn local_dir_validation() {
        let dir = std::env::temp_dir();
        let path = dir.to_string_lossy().to_string();
        assert!(is_valid_local_dir(&path));
        assert!(!is_valid_local_dir(""));
        assert!(!is_valid_local_dir("relative/dir"));
        assert!(!is_valid_local_dir(&format!(
            "{path}/nope-{}",
            std::process::id()
        )));
        assert!(!is_valid_local_dir("/tmp/a\0b"));
        assert!(!is_valid_local_dir("//server/share"));
    }

    #[test]
    fn link_is_found_in_args_and_needs_confirmation() {
        assert_eq!(
            request_from_args(&args(&["nocode://workspace/open?path=%2Ftmp%2Fa"])),
            Some(OpenRequest::Link("/tmp/a".into()))
        );
        assert_eq!(
            request_from_args(&args(&[
                "--flag",
                "\"nocode://workspace/open?path=/tmp/a\""
            ])),
            Some(OpenRequest::Link("/tmp/a".into()))
        );
    }

    #[test]
    fn open_workspace_arg_forms_skip_confirmation() {
        assert_eq!(
            request_from_args(&args(&["--open-workspace", "/tmp/a"])),
            Some(OpenRequest::Path("/tmp/a".into()))
        );
        assert_eq!(
            request_from_args(&args(&["--open-workspace=\"/tmp/a b\""])),
            Some(OpenRequest::Path("/tmp/a b".into()))
        );
        assert_eq!(
            request_from_args(&args(&["--open-workspace=C:\""])),
            Some(OpenRequest::Path("C:\\".into()))
        );
        assert_eq!(request_from_args(&args(&["--open-workspace"])), None);
        assert_eq!(request_from_args(&args(&["--open-workspace="])), None);
    }

    #[test]
    fn link_wins_over_path_and_plain_args_mean_nothing() {
        assert_eq!(
            request_from_args(&args(&[
                "--open-workspace",
                "/tmp/b",
                "nocode://workspace/open?path=/tmp/a"
            ])),
            Some(OpenRequest::Link("/tmp/a".into()))
        );
        assert_eq!(request_from_args(&args(&["/tmp/a", "--verbose"])), None);
        assert_eq!(request_from_args(&[]), None);
    }

    #[test]
    fn link_copy_matches_original() {
        let zh = LinkCopy::new(crate::i18n::Locale::ZhCn);
        assert_eq!(zh.title, "打开外部 NoCode 链接？");
        assert!((zh.detail)("/tmp/a").starts_with("/tmp/a\n\n只打开你信任来源的文件夹。"));
        let en = LinkCopy::new(crate::i18n::Locale::EnUs);
        assert_eq!(en.message, "Open this folder in NoCode?");
    }
}
