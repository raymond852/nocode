//! 内置终端：PTY 活在服务端，经 WebSocket 复用。
//!
//! JSON-RPC `terminal.*` 管生命周期，数据走二进制帧（4 字节大端终端 id + 字节流）。
//! 没有客户端附着时输出进滚动缓冲，切换工作区、刷新页面后重新附着就能接上。

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nocode_protocol::{Envelope, ErrorCode, Request, Response, RpcError};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use crate::terminal_profile::{self, TerminalProfile};
use crate::workspace_fs::resolve_allowed;
use crate::AppState;

/// 滚动缓冲上限（原版 TERMINAL_UNSUBSCRIBED_OUTPUT_MAX_CHARS）。
const SCROLLBACK_BYTES: usize = 1_048_576;
const READ_CHUNK: usize = 16 * 1024;
const FRAME_HEADER: usize = 4;
/// 客户端积压时最多等这么久，之后摘掉它；重新附着会拿到滚动缓冲。
const SEND_PATIENCE: Duration = Duration::from_secs(2);
const SEND_RETRY: Duration = Duration::from_millis(20);
const NOTIF_TERMINAL_EXIT: &str = "terminal.exit";

/// macOS 从 Dock 启动时 PATH 很窄，补上常见路径（原版 DARWIN_GUI_FALLBACK_PATHS）。
const DARWIN_GUI_FALLBACK_PATHS: &[&str] = &[
    "/opt/homebrew/bin",
    "/opt/homebrew/sbin",
    "/usr/local/bin",
    "/usr/local/sbin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
];

#[derive(Clone)]
struct Attached {
    binary: mpsc::Sender<Vec<u8>>,
    outbound: mpsc::Sender<Envelope>,
}

#[derive(Default)]
struct Output {
    scrollback: VecDeque<u8>,
    clients: HashMap<u64, Attached>,
    exit_code: Option<i32>,
}

struct Terminal {
    id: u32,
    cwd: String,
    shell: String,
    /// 开终端时定下的字体和配色，页面建 xterm 时用。
    profile: TerminalProfile,
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    output: Mutex<Output>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

fn frame(id: u32, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HEADER + bytes.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

/// 切开 `id + payload`。
fn split_frame(bytes: &[u8]) -> Option<(u32, &[u8])> {
    let (head, payload) = bytes.split_at_checked(FRAME_HEADER)?;
    Some((u32::from_be_bytes(head.try_into().ok()?), payload))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// 带路径的直接看文件，裸名沿 PATH 找。
fn is_executable(command: &str, path_env: Option<&OsStr>) -> bool {
    if command.contains(['/', '\\']) {
        return is_executable_file(Path::new(command));
    }
    path_env.is_some_and(|paths| {
        std::env::split_paths(paths)
            .filter(|dir| !dir.as_os_str().is_empty())
            .any(|dir| is_executable_file(&dir.join(command)))
    })
}

/// 按优先级排好的 shell。
fn shell_candidates(windows: bool, env: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let usable = |key: &str| env(key).filter(|value| !value.trim().is_empty());
    if windows {
        // Windows PowerShell 5.1 的 PSReadLine 在 ConPTY 下更容易把输入行空白重绘成黑底，
        // PowerShell 7+ 的终端兼容性更好，优先用已安装的 pwsh。
        ["pwsh.exe".to_string(), "powershell.exe".to_string()]
            .into_iter()
            .chain(usable("ComSpec"))
            .chain(["cmd.exe".to_string()])
            .collect()
    } else {
        // `$SHELL` 可能残留坏路径，校验后按常见 shell 回退，避免终端启动失败
        usable("SHELL")
            .into_iter()
            .chain(["/bin/zsh", "/bin/bash", "/bin/sh"].map(String::from))
            .collect()
    }
}

fn resolve_shell() -> Option<String> {
    let path = std::env::var_os("PATH");
    shell_candidates(cfg!(windows), |key| std::env::var(key).ok())
        .into_iter()
        .find(|shell| is_executable(shell, path.as_deref()))
}

/// `cmd /c ver` 的输出里取版本号，方括号里的说明文字随系统语言变。
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn windows_release(ver_output: &str) -> Option<&str> {
    ver_output
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .find(|part| part.split('.').count() >= 3)
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn parse_windows_build_number(release: &str) -> Option<u32> {
    let build = release.split('.').nth(2)?;
    let digits = build
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(build.len());
    build[..digits].parse().ok()
}

/// 给 xterm 的 `windowsPty`：不开的话 PSReadLine 在 ConPTY 下换行重绘会乱。
#[cfg(windows)]
fn windows_pty() -> Option<Value> {
    use std::os::windows::process::CommandExt as _;
    use std::sync::OnceLock;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    static BUILD: OnceLock<Option<u32>> = OnceLock::new();
    let build = *BUILD.get_or_init(|| {
        let output = std::process::Command::new("cmd.exe")
            .args(["/c", "ver"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        parse_windows_build_number(windows_release(&text)?)
    });
    Some(match build {
        Some(build) => json!({"backend": "conpty", "buildNumber": build}),
        None => json!({"backend": "conpty"}),
    })
}

#[cfg(not(windows))]
fn windows_pty() -> Option<Value> {
    None
}

fn is_c_locale(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None | Some("") => true,
        Some(v) => {
            matches!(v, "C" | "POSIX") || v.starts_with("C.") && !v.to_lowercase().contains("utf")
        }
    }
}

fn is_utf8_locale(value: &str) -> bool {
    let lower = value.to_lowercase();
    lower.contains("utf-8") || lower.contains("utf8")
}

/// 原版 `resolveTerminalEnv`：真实终端要按交互终端启动，locale 缺失时补 UTF-8。
fn terminal_env(env: &HashMap<String, String>) -> HashMap<String, String> {
    let mut next = env.clone();
    let get = |key: &str| env.get(key).map(String::as_str);
    let fallback = [get("LC_ALL"), get("LC_CTYPE"), get("LANG")]
        .into_iter()
        .flatten()
        .find(|v| is_utf8_locale(v))
        .unwrap_or(if cfg!(target_os = "macos") {
            "en_US.UTF-8"
        } else {
            "C.UTF-8"
        })
        .to_string();
    if cfg!(target_os = "macos") {
        let mut entries: Vec<&str> = get("PATH")
            .unwrap_or("")
            .split(':')
            .filter(|p| !p.is_empty())
            .collect();
        for path in DARWIN_GUI_FALLBACK_PATHS {
            if !entries.contains(path) {
                entries.push(path);
            }
        }
        next.insert("PATH".into(), entries.join(":"));
    }
    next.insert("TERM".into(), "xterm-256color".into());
    if get("COLORTERM").is_none_or(|v| v.trim().is_empty()) {
        next.insert("COLORTERM".into(), "truecolor".into());
    }
    if get("CI") == Some("1") && get("TERM") == Some("dumb") {
        next.remove("CI");
    }
    for key in ["LANG", "LC_CTYPE"] {
        if is_c_locale(get(key)) {
            next.insert(key.into(), fallback.clone());
        }
    }
    if get("LC_ALL").is_some() && is_c_locale(get("LC_ALL")) {
        next.insert("LC_ALL".into(), fallback);
    }
    next
}

/// 全部终端。
#[derive(Default)]
pub(crate) struct Terminals {
    map: Mutex<HashMap<u32, Arc<Terminal>>>,
    next_id: AtomicU32,
}

impl Terminals {
    fn get(&self, id: u32) -> Option<Arc<Terminal>> {
        lock(&self.map).get(&id).cloned()
    }

    fn spawn(
        self: &Arc<Self>,
        cwd: &str,
        cols: u16,
        rows: u16,
        profile: TerminalProfile,
    ) -> Result<Arc<Terminal>, String> {
        let shell = resolve_shell().ok_or("no usable shell found")?;
        let pty = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("openpty: {e}"))?;
        let mut command = CommandBuilder::new(&shell);
        command.cwd(cwd);
        command.env_clear();
        let inherited: HashMap<String, String> = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        for (key, value) in terminal_env(&inherited) {
            command.env(key, value);
        }
        let child = pty
            .slave
            .spawn_command(command)
            .map_err(|e| format!("spawn: {e}"))?;
        drop(pty.slave);
        let mut reader = pty
            .master
            .try_clone_reader()
            .map_err(|e| format!("pty reader: {e}"))?;
        let writer = pty
            .master
            .take_writer()
            .map_err(|e| format!("pty writer: {e}"))?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let terminal = Arc::new(Terminal {
            id,
            cwd: cwd.to_string(),
            shell,
            profile,
            writer: Mutex::new(writer),
            master: Mutex::new(pty.master),
            child: Mutex::new(child),
            output: Mutex::default(),
        });
        lock(&self.map).insert(id, terminal.clone());
        let pump = terminal.clone();
        // portable-pty 是阻塞读：每个 PTY 一条线程
        std::thread::spawn(move || {
            let mut buffer = vec![0u8; READ_CHUNK];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => pump.deliver(&buffer[..read]),
                }
            }
            pump.finish();
        });
        Ok(terminal)
    }

    fn close(&self, id: u32) -> bool {
        let Some(terminal) = lock(&self.map).remove(&id) else {
            return false;
        };
        let _ = lock(&terminal.child).kill();
        true
    }

    fn detach_client(&self, client_id: u64) {
        for terminal in lock(&self.map).values() {
            lock(&terminal.output).clients.remove(&client_id);
        }
    }
}

impl Drop for Terminals {
    fn drop(&mut self) {
        for terminal in lock(&self.map).values() {
            let _ = lock(&terminal.child).kill();
        }
    }
}

impl Terminal {
    fn deliver(&self, bytes: &[u8]) {
        let clients: Vec<(u64, Attached)> = {
            let mut output = lock(&self.output);
            output.scrollback.extend(bytes);
            let excess = output.scrollback.len().saturating_sub(SCROLLBACK_BYTES);
            output.scrollback.drain(..excess);
            output
                .clients
                .iter()
                .map(|(id, c)| (*id, c.clone()))
                .collect()
        };
        for (client_id, client) in clients {
            if !send_patiently(&client.binary, frame(self.id, bytes)) {
                lock(&self.output).clients.remove(&client_id);
            }
        }
    }

    /// PTY 读到 EOF：记下退出码，通知附着的客户端。
    fn finish(&self) {
        let code = lock(&self.child)
            .wait()
            .ok()
            .map_or(-1, |status| status.exit_code() as i32);
        let clients: Vec<Attached> = {
            let mut output = lock(&self.output);
            output.exit_code = Some(code);
            output.clients.values().cloned().collect()
        };
        let params = json!({"id": self.id, "code": code});
        for client in clients {
            let _ = client
                .outbound
                .try_send(Envelope::notification(NOTIF_TERMINAL_EXIT, params.clone()));
        }
    }

    fn info(&self) -> Value {
        json!({
            "id": self.id,
            "cwd": self.cwd,
            "shell": self.shell,
            "windows_pty": windows_pty(),
            "font_family": self.profile.font_family,
            "theme": self.profile.theme,
            "exit_code": lock(&self.output).exit_code,
        })
    }
}

/// 读线程里发送：不能永远阻塞在一个卡住的客户端上。
fn send_patiently(tx: &mpsc::Sender<Vec<u8>>, mut bytes: Vec<u8>) -> bool {
    let deadline = std::time::Instant::now() + SEND_PATIENCE;
    loop {
        match tx.try_send(bytes) {
            Ok(()) => return true,
            Err(TrySendError::Closed(_)) => return false,
            Err(TrySendError::Full(back)) => {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                bytes = back;
                std::thread::sleep(SEND_RETRY);
            }
        }
    }
}

#[derive(Deserialize)]
struct CreateParams {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default = "default_cols")]
    cols: u16,
    #[serde(default = "default_rows")]
    rows: u16,
}

fn default_cols() -> u16 {
    80
}

fn default_rows() -> u16 {
    24
}

#[derive(Deserialize)]
struct IdParams {
    id: u32,
}

#[derive(Deserialize)]
struct ResizeParams {
    id: u32,
    cols: u16,
    rows: u16,
}

/// 一条 WS 连接的终端端点。
pub(crate) struct TerminalClient {
    id: u64,
    state: AppState,
    outbound: mpsc::Sender<Envelope>,
    binary: mpsc::Sender<Vec<u8>>,
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::new(ErrorCode::InvalidParams, message)
}

fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| invalid(e.to_string()))
}

impl TerminalClient {
    pub(crate) fn new(
        state: AppState,
        outbound: mpsc::Sender<Envelope>,
        binary: mpsc::Sender<Vec<u8>>,
    ) -> Self {
        static NEXT_CLIENT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT_CLIENT.fetch_add(1, Ordering::SeqCst),
            state,
            outbound,
            binary,
        }
    }

    fn attach(&self, terminal: &Terminal) -> Result<(), RpcError> {
        let mut output = lock(&terminal.output);
        if !output.scrollback.is_empty() {
            let backlog: Vec<u8> = output.scrollback.iter().copied().collect();
            for chunk in backlog.chunks(READ_CHUNK) {
                self.binary
                    .try_send(frame(terminal.id, chunk))
                    .map_err(|_| RpcError::internal("terminal client is not reading"))?;
            }
        }
        output.clients.insert(
            self.id,
            Attached {
                binary: self.binary.clone(),
                outbound: self.outbound.clone(),
            },
        );
        Ok(())
    }

    fn handle(&self, req: Request) -> Result<Value, RpcError> {
        let terminals = &self.state.terminals;
        let find = |id: u32| {
            terminals
                .get(id)
                .ok_or_else(|| invalid(format!("no terminal with id {id}")))
        };
        match req.method.as_str() {
            "terminal.create" => {
                let params: CreateParams = parse(req.params)?;
                let requested = params
                    .cwd
                    .filter(|c| !c.is_empty())
                    .or_else(|| self.state.default_workspace.clone())
                    .ok_or_else(|| invalid("cwd required"))?;
                let cwd = resolve_allowed(&self.state, &requested)
                    .ok_or_else(|| invalid(format!("workspace not allowed: {requested}")))?;
                let terminal = terminals
                    .spawn(
                        &cwd.to_string_lossy(),
                        params.cols,
                        params.rows,
                        terminal_profile::resolve(),
                    )
                    .map_err(RpcError::internal)?;
                self.attach(&terminal)?;
                Ok(terminal.info())
            }
            "terminal.attach" => {
                let terminal = find(parse::<IdParams>(req.params)?.id)?;
                self.attach(&terminal)?;
                Ok(terminal.info())
            }
            "terminal.list" => {
                let map = lock(&terminals.map);
                let mut rows: Vec<&Arc<Terminal>> = map.values().collect();
                rows.sort_by_key(|t| t.id);
                Ok(json!({"terminals": rows.iter().map(|t| t.info()).collect::<Vec<_>>()}))
            }
            "terminal.resize" => {
                let params: ResizeParams = parse(req.params)?;
                let terminal = find(params.id)?;
                let size = PtySize {
                    rows: params.rows,
                    cols: params.cols,
                    pixel_width: 0,
                    pixel_height: 0,
                };
                lock(&terminal.master)
                    .resize(size)
                    .map_err(|e| RpcError::internal(e.to_string()))?;
                Ok(json!({"ok": true}))
            }
            "terminal.close" => {
                let id = parse::<IdParams>(req.params)?.id;
                if terminals.close(id) {
                    Ok(json!({"ok": true}))
                } else {
                    Err(invalid(format!("no terminal with id {id}")))
                }
            }
            other => Err(RpcError::new(
                ErrorCode::MethodNotFound,
                format!("unknown method `{other}`"),
            )),
        }
    }

    /// 截下 `terminal.*` 请求，其余原样交回。
    pub(crate) async fn intercept(&self, env: Envelope) -> Option<Envelope> {
        match env {
            Envelope::Request(req) if req.method.starts_with("terminal.") => {
                let id = req.id.clone();
                let response = match self.handle(req) {
                    Ok(value) => Response::ok(id, value),
                    Err(error) => Response::err(id, error),
                };
                let _ = self.outbound.send(Envelope::Response(response)).await;
                None
            }
            other => Some(other),
        }
    }

    /// 客户端键入。
    pub(crate) fn write_frame(&self, bytes: &[u8]) {
        let Some((id, payload)) = split_frame(bytes) else {
            return;
        };
        if let Some(terminal) = self.state.terminals.get(id) {
            let mut writer = lock(&terminal.writer);
            let _ = writer.write_all(payload).and_then(|()| writer.flush());
        }
    }

    pub(crate) fn detach(&self) {
        self.state.terminals.detach_client(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_short_frames_are_rejected() {
        let bytes = frame(7, b"ls\n");
        assert_eq!(split_frame(&bytes), Some((7, &b"ls\n"[..])));
        assert_eq!(split_frame(&[0, 0, 1]), None);
        assert_eq!(split_frame(&frame(1, b"")), Some((1, &b""[..])));
    }

    #[test]
    fn windows_prefers_powershell_7_then_the_system_shells() {
        let env =
            |key: &str| (key == "ComSpec").then(|| r"C:\Windows\system32\cmd.exe".to_string());
        assert_eq!(
            shell_candidates(true, env),
            [
                "pwsh.exe",
                "powershell.exe",
                r"C:\Windows\system32\cmd.exe",
                "cmd.exe"
            ]
        );
        assert_eq!(
            shell_candidates(true, |_| None),
            ["pwsh.exe", "powershell.exe", "cmd.exe"]
        );
    }

    #[test]
    fn unix_tries_the_env_shell_first_and_ignores_a_blank_one() {
        let env = |key: &str| (key == "SHELL").then(|| "/opt/bin/fish".to_string());
        assert_eq!(
            shell_candidates(false, env),
            ["/opt/bin/fish", "/bin/zsh", "/bin/bash", "/bin/sh"]
        );
        assert_eq!(
            shell_candidates(false, |_| Some("  ".to_string())),
            ["/bin/zsh", "/bin/bash", "/bin/sh"]
        );
    }

    #[test]
    fn bare_commands_are_looked_up_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("tool");
        std::fs::write(&tool, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = dir.path().as_os_str();
        assert!(is_executable("tool", Some(path)));
        assert!(!is_executable("missing", Some(path)));
        assert!(!is_executable("tool", None));
        assert!(is_executable(tool.to_str().unwrap(), None));
        assert!(!is_executable("/no/such/shell", Some(path)));
        assert!(
            !is_executable(dir.path().to_str().unwrap(), None),
            "目录不算"
        );
    }

    #[test]
    fn windows_build_number_comes_from_localized_ver_output() {
        let release = windows_release("\r\nMicrosoft Windows [Version 10.0.22631.4037]\r\n");
        assert_eq!(release, Some("10.0.22631.4037"));
        assert_eq!(parse_windows_build_number(release.unwrap()), Some(22631));
        assert_eq!(
            windows_release("Microsoft Windows [版本 10.0.19045.3803]"),
            Some("10.0.19045.3803")
        );
        assert_eq!(windows_release("no version here 1.2"), None);
        assert_eq!(parse_windows_build_number("10.0"), None);
    }

    #[test]
    fn env_keeps_utf8_locales_and_repairs_c_locales() {
        let env: HashMap<String, String> = [
            ("LANG", "C"),
            ("LC_ALL", "POSIX"),
            ("LC_CTYPE", "zh_CN.UTF-8"),
            ("TERM", "dumb"),
            ("CI", "1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let next = terminal_env(&env);
        assert_eq!(next["TERM"], "xterm-256color");
        assert_eq!(next["COLORTERM"], "truecolor");
        assert_eq!(next["LANG"], "zh_CN.UTF-8");
        assert_eq!(next["LC_ALL"], "zh_CN.UTF-8");
        assert_eq!(next["LC_CTYPE"], "zh_CN.UTF-8");
        assert!(!next.contains_key("CI"));
    }

    #[test]
    fn spawned_shell_echoes_through_the_scrollback() {
        let terminals = Arc::new(Terminals::default());
        let dir = tempfile::tempdir().unwrap();
        let terminal = terminals
            .spawn(
                dir.path().to_str().unwrap(),
                80,
                24,
                TerminalProfile::default(),
            )
            .expect("spawn");
        {
            let mut writer = lock(&terminal.writer);
            writer.write_all(b"echo nocode-$((40+2))\nexit\n").unwrap();
            writer.flush().unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (done, text) = {
                let output = lock(&terminal.output);
                let bytes: Vec<u8> = output.scrollback.iter().copied().collect();
                (
                    output.exit_code.is_some(),
                    String::from_utf8_lossy(&bytes).into_owned(),
                )
            };
            if done && text.contains("nocode-42") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no output: {text}");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(terminals.close(terminal.id));
        assert!(!terminals.close(terminal.id));
    }
}
