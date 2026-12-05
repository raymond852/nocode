//! 登录 shell 环境（原版 runtimeLoginShellEnvCapture + runtimeCommandEnv）。
//!
//! 从 Finder、launchd 或桌面环境启动时，进程里没有用户在 shell profile 配的 PATH，
//! Bash 工具和 MCP 服务器就找不到 Homebrew、nvm 装的命令。启动时跑一次登录 shell，
//! 把 PATH 和白名单里的变量补回本进程，子进程自然继承。
//!
//! 必须在 `main` 最前面、任何线程起来之前调用：`set_var` 和并发读环境不安全。
//! 代价是 profile 很慢时窗口晚出现，最多 4 秒。

use std::collections::HashMap;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::{Duration, Instant};

const START_MARKER: &str = "__NOCODE_LOGIN_ENV_START__";
const END_MARKER: &str = "__NOCODE_LOGIN_ENV_END__";
#[cfg(unix)]
const CAPTURE_TIMEOUT: Duration = Duration::from_millis(4_000);
#[cfg(unix)]
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

#[cfg(target_os = "macos")]
const BOOTSTRAP_PATH: &str = "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin";
#[cfg(not(target_os = "macos"))]
const BOOTSTRAP_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// 工具输出按 UTF-8 消费，Python 子进程不能跟随系统代码页（Windows 上常是 GBK）。
const PYTHON_UTF8_ENV: [(&str, &str); 2] = [("PYTHONIOENCODING", "utf-8"), ("PYTHONUTF8", "1")];

/// 只继承工具链定位和版本管理器需要的变量。不做宽继承，免得把 NODE_OPTIONS
/// 这类变量带进 agent 运行时，也不把 shell 里的令牌带给工具。
const INHERITED_KEYS: &[&str] = &[
    "KUBECONFIG",
    "KUBE_CONFIG_PATH",
    "KUBECTL_KUBECONFIG",
    "SSH_AUTH_SOCK",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_SDK_LOAD_CONFIG",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "LANG",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "TERM",
    "COLORTERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "NPM_CONFIG_USERCONFIG",
    "NPM_CONFIG_PREFIX",
    "PNPM_HOME",
    "NVM_DIR",
    "NVM_CD_FLAGS",
    "VOLTA_HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "GOPATH",
    "GOROOT",
    "GOENV_ROOT",
    "GVM_ROOT",
    "JAVA_HOME",
    "JENV_ROOT",
    "SDKMAN_DIR",
    "SDKMAN_CANDIDATES_DIR",
    "SDKMAN_PLATFORM",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "PYENV_ROOT",
    "PYENV_VERSION",
    "PIP_CONFIG_FILE",
    "MY_RUBY_HOME",
    "GEM_HOME",
    "GEM_PATH",
    "RUBIES",
    "CHRUBY_ROOT",
    "RBENV_ROOT",
    "NODENV_ROOT",
];
const INHERITED_PREFIXES: &[&str] = &[
    "LC_",
    "FNM_",
    "PYENV_VIRTUALENV_",
    "DIRENV_",
    "MISE_",
    "AUTOENV_",
    "GVM_",
    "RVM_",
];

/// 代理与证书：Bash、MCP 这些子进程和 WebFetch 用。模型请求只认 `network` 配置，不读它们。
const NETWORK_KEYS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
];
const PACKAGE_MANAGER_PREFIXES: &[&str] = &["NPM_CONFIG_", "YARN_", "PNPM_"];
const PACKAGE_MANAGER_NETWORK_KEYS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "CAFILE",
    "CA",
];

/// 把登录 shell 的环境补进本进程。
pub fn apply() {
    #[cfg(unix)]
    let snapshot = capture();
    #[cfg(not(unix))]
    let snapshot = None;
    let base_path = std::env::var("PATH").ok();
    for (key, value) in env_patch(base_path.as_deref(), snapshot.as_ref()) {
        std::env::set_var(key, value);
    }
}

/// 要写回进程的变量。采集失败时 PATH 也要带上系统目录兜底：GUI 进程原有的 PATH
/// 只有系统目录，后面 spawn npx 这类命令会找不到。
fn env_patch(
    base_path: Option<&str>,
    snapshot: Option<&HashMap<String, String>>,
) -> Vec<(String, String)> {
    let mut patch: Vec<(String, String)> = snapshot
        .into_iter()
        .flatten()
        .filter(|(key, _)| should_inherit(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    patch.extend(
        PYTHON_UTF8_ENV
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string())),
    );
    let login_path = snapshot
        .and_then(|snapshot| snapshot.get("PATH"))
        .map(|path| path.trim())
        .filter(|path| !path.is_empty());
    if let Some(path) = login_path {
        patch.push(("PATH".into(), path.to_string()));
    } else if cfg!(unix) {
        patch.push(("PATH".into(), bootstrap_path(base_path)));
    }
    patch
}

fn should_inherit(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    INHERITED_KEYS.contains(&upper.as_str())
        || INHERITED_PREFIXES
            .iter()
            .any(|prefix| upper.len() > prefix.len() && upper.starts_with(prefix))
        || NETWORK_KEYS.contains(&upper.as_str())
        || PACKAGE_MANAGER_PREFIXES.iter().any(|prefix| {
            upper
                .strip_prefix(prefix)
                .is_some_and(|rest| PACKAGE_MANAGER_NETWORK_KEYS.contains(&rest))
        })
}

/// 系统目录排在前面，再接原有 PATH，去重保序。
fn bootstrap_path(base_path: Option<&str>) -> String {
    let mut entries: Vec<&str> = Vec::new();
    for entry in BOOTSTRAP_PATH
        .split(':')
        .chain(base_path.unwrap_or("").split(':'))
    {
        if !entry.is_empty() && !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    entries.join(":")
}

/// 取最后一组标记之间的内容：profile 自己的输出可能夹在前面。
fn parse_snapshot(raw: &str) -> Option<HashMap<String, String>> {
    let start_marker = format!("{START_MARKER}\0");
    let end_marker = format!("{END_MARKER}\0");
    let start = raw.rfind(&start_marker)? + start_marker.len();
    let end = raw.rfind(&end_marker)?;
    let body = raw.get(start..end)?;
    let mut snapshot = HashMap::new();
    for entry in body.split('\0') {
        let Some((key, value)) = entry.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if is_env_key(key) {
            snapshot.insert(key.to_string(), value.to_string());
        }
    }
    Some(snapshot)
}

fn is_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(unix)]
fn capture() -> Option<HashMap<String, String>> {
    let base_path = std::env::var("PATH").ok();
    let shell = resolve_shell(std::env::var("SHELL").ok().as_deref())?;
    capture_with(
        &shell,
        base_path.as_deref(),
        CAPTURE_TIMEOUT,
        MAX_OUTPUT_BYTES,
    )
}

#[cfg(unix)]
fn capture_with(
    shell: &Path,
    base_path: Option<&str>,
    timeout: Duration,
    max_output: usize,
) -> Option<HashMap<String, String>> {
    let output = run_shell(shell, base_path, timeout, max_output)?;
    parse_snapshot(&String::from_utf8_lossy(&output))
}

#[cfg(unix)]
fn resolve_shell(env_shell: Option<&str>) -> Option<PathBuf> {
    [
        env_shell,
        Some("/bin/zsh"),
        Some("/bin/bash"),
        Some("/bin/sh"),
    ]
    .into_iter()
    .flatten()
    .map(PathBuf::from)
    .find(|path| is_executable(path))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(unix)]
fn shell_args(shell: &Path) -> [String; 2] {
    let command = format!("printf '%s\\0' '{START_MARKER}'; env -0; printf '%s\\0' '{END_MARKER}'");
    let text = shell.to_string_lossy();
    let flag = if text.ends_with("/zsh") || text.ends_with("/bash") {
        "-ilc"
    } else {
        "-lc"
    };
    [flag.to_string(), command]
}

/// 跑登录 shell 收 stdout。profile 可能起继承管道的后代进程，只杀 shell 等不到管道
/// 关闭，所以放进独立会话，到期或超量时整组杀掉。
#[cfg(unix)]
fn run_shell(
    shell: &Path,
    base_path: Option<&str>,
    timeout: Duration,
    max_output: usize,
) -> Option<Vec<u8>> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicUsize;
    use std::sync::{mpsc, Arc};

    let mut command = Command::new(shell);
    command
        .args(shell_args(shell))
        .env("PATH", bootstrap_path(base_path))
        .env("TERM", "dumb")
        .env("CI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: setsid 是 async-signal-safe，子进程 fork 后只调这一个函数。
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn().ok()?;
    let group = child.id() as libc::pid_t;
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;

    let total = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = mpsc::channel();
    spawn_reader(stdout, true, total.clone(), max_output, sender.clone());
    spawn_reader(stderr, false, total, max_output, sender);

    let deadline = Instant::now() + timeout;
    let mut output = None;
    let mut open_pipes = 2;
    let mut overflowed = false;
    while open_pipes > 0 && !overflowed {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining) {
            Ok(ReaderDone::Finished(bytes)) => {
                open_pipes -= 1;
                if bytes.is_some() {
                    output = bytes;
                }
            }
            Ok(ReaderDone::Overflowed) => overflowed = true,
            Err(_) => break,
        }
    }
    if open_pipes > 0 {
        // SAFETY: 向自己创建的进程组发信号，组已不存在时只返回错误。
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
        let _ = child.wait();
        return None;
    }
    // 管道都关了但 shell 没退的情况：等待也受总时限约束
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return status.success().then_some(output?),
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    // SAFETY: 同上。
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
    let _ = child.wait();
    None
}

#[cfg(unix)]
enum ReaderDone {
    /// 管道读到头；stdout 带内容，stderr 不留。
    Finished(Option<Vec<u8>>),
    Overflowed,
}

/// stdout 和 stderr 共用一个字节上限。
#[cfg(unix)]
fn spawn_reader(
    mut pipe: impl std::io::Read + Send + 'static,
    keep: bool,
    total: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    max_output: usize,
    sender: std::sync::mpsc::Sender<ReaderDone>,
) {
    use std::sync::atomic::Ordering;

    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if total.fetch_add(read, Ordering::Relaxed) + read > max_output {
                        let _ = sender.send(ReaderDone::Overflowed);
                        return;
                    }
                    if keep {
                        kept.extend_from_slice(&chunk[..read]);
                    }
                }
            }
        }
        let _ = sender.send(ReaderDone::Finished(keep.then_some(kept)));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrapped(body: &str) -> String {
        format!("noise before\n{START_MARKER}\0{body}{END_MARKER}\0noise after")
    }

    #[test]
    fn snapshot_takes_the_last_marker_pair_and_skips_bad_keys() {
        let raw = format!(
            "{START_MARKER}\0OLD=1\0{END_MARKER}\0{}",
            wrapped("PATH=/a:/b\0A=x=y\0MULTI=line1\nline2\0not a key=1\0=empty\0plain\0")
        );
        let snapshot = parse_snapshot(&raw).unwrap();
        assert_eq!(snapshot["PATH"], "/a:/b");
        assert_eq!(snapshot["A"], "x=y");
        assert_eq!(snapshot["MULTI"], "line1\nline2");
        assert_eq!(snapshot.len(), 3);
    }

    #[test]
    fn snapshot_needs_both_markers_in_order() {
        assert!(parse_snapshot("no markers").is_none());
        assert!(parse_snapshot(&format!("{START_MARKER}\0A=1\0")).is_none());
        assert!(parse_snapshot(&format!("{END_MARKER}\0A=1\0{START_MARKER}\0")).is_none());
    }

    #[test]
    fn whitelist_is_case_insensitive_and_keeps_secrets_out() {
        for key in [
            "LANG",
            "LC_ALL",
            "lc_ctype",
            "SSH_AUTH_SOCK",
            "NVM_DIR",
            "FNM_DIR",
            "gvm_root",
            "rvm_path",
            "MISE_SHELL",
            "PYENV_VIRTUALENV_DISABLE_PROMPT",
            "HTTPS_PROXY",
            "http_proxy",
            "no_proxy",
            "SSL_CERT_FILE",
            "npm_config_https_proxy",
            "yarn_cafile",
            "PNPM_PROXY",
        ] {
            assert!(should_inherit(key), "{key}");
        }
        for key in [
            "NODE_OPTIONS",
            "ANTHROPIC_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "LC_",
            "CI",
            "HOME",
            "npm_config_registry",
        ] {
            assert!(!should_inherit(key), "{key}");
        }
    }

    #[test]
    fn login_path_wins_and_failure_falls_back_to_system_dirs() {
        let snapshot = HashMap::from([
            ("PATH".to_string(), "  /login/bin:/usr/bin\n".to_string()),
            ("JAVA_HOME".to_string(), "/jdk".to_string()),
            ("NODE_OPTIONS".to_string(), "--inspect".to_string()),
        ]);
        let patch: HashMap<_, _> = env_patch(Some("/usr/bin"), Some(&snapshot))
            .into_iter()
            .collect();
        assert_eq!(patch["PATH"], "/login/bin:/usr/bin");
        assert_eq!(patch["JAVA_HOME"], "/jdk");
        assert_eq!(patch["PYTHONUTF8"], "1");
        assert_eq!(patch["PYTHONIOENCODING"], "utf-8");
        assert!(!patch.contains_key("NODE_OPTIONS"));

        let patch: HashMap<_, _> = env_patch(Some("/custom:/usr/bin"), None)
            .into_iter()
            .collect();
        if cfg!(unix) {
            let path = &patch["PATH"];
            assert!(path.starts_with(BOOTSTRAP_PATH), "{path}");
            assert!(path.ends_with(":/custom"), "{path}");
            assert_eq!(
                path.matches("/usr/bin").count(),
                BOOTSTRAP_PATH.matches("/usr/bin").count()
            );
        } else {
            assert!(!patch.contains_key("PATH"));
        }
    }

    #[cfg(unix)]
    mod capture {
        use super::super::*;
        use std::os::unix::fs::PermissionsExt;

        struct TempDir(PathBuf);

        impl TempDir {
            fn new(name: &str) -> Self {
                let dir = std::env::temp_dir()
                    .join(format!("nocode-shell-env-{name}-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                Self(dir)
            }

            fn script(&self, body: &str) -> PathBuf {
                let path = self.0.join("fake-shell");
                std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
                path
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        const LONG: Duration = Duration::from_secs(10);

        /// 假 shell 收到真实参数：`-lc <命令>`，交给 /bin/sh 执行。
        #[test]
        fn runs_the_capture_command_with_a_bootstrap_env() {
            let dir = TempDir::new("real");
            let shell =
                dir.script("echo profile noise\nexport FROM_PROFILE=yes\nexec /bin/sh -c \"$2\"");
            let snapshot = capture_with(&shell, Some("/custom"), LONG, MAX_OUTPUT_BYTES).unwrap();
            assert_eq!(snapshot["FROM_PROFILE"], "yes");
            assert_eq!(snapshot["TERM"], "dumb");
            assert_eq!(snapshot["CI"], "1");
            assert!(
                snapshot["PATH"].starts_with(BOOTSTRAP_PATH),
                "{}",
                snapshot["PATH"]
            );
            assert!(snapshot["PATH"].ends_with(":/custom"));
        }

        #[test]
        fn nonzero_exit_is_a_failed_capture() {
            let dir = TempDir::new("exit");
            let shell = dir.script("/bin/sh -c \"$2\"\nexit 3");
            assert!(capture_with(&shell, None, LONG, MAX_OUTPUT_BYTES).is_none());
        }

        #[test]
        fn hanging_profile_is_killed_at_the_deadline() {
            let dir = TempDir::new("hang");
            let pid_file = dir.0.join("pid");
            let shell = dir.script(&format!(
                "echo $$ > '{}'\nexec sleep 30",
                pid_file.display()
            ));
            let started = Instant::now();
            // 期限不能太短：macOS 第一次执行刚写出来的脚本要先过系统扫描，300ms 内
            // 脚本还没跑到写 pid 那行就被杀了
            assert!(
                capture_with(&shell, None, Duration::from_millis(2000), MAX_OUTPUT_BYTES).is_none()
            );
            assert!(started.elapsed() < Duration::from_secs(5));
            let pid: i32 = std::fs::read_to_string(pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            // SAFETY: 信号 0 只探测进程是否存在。
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        }

        /// shell 退出了，后代还拿着 stdout：不能一直等管道。
        #[test]
        fn background_child_holding_stdout_does_not_outlive_the_deadline() {
            let dir = TempDir::new("daemon");
            let shell = dir.script("sleep 30 &\nexit 0");
            let started = Instant::now();
            assert!(
                capture_with(&shell, None, Duration::from_millis(300), MAX_OUTPUT_BYTES).is_none()
            );
            assert!(started.elapsed() < Duration::from_secs(5));
        }

        #[test]
        fn output_over_the_limit_is_dropped() {
            let dir = TempDir::new("flood");
            let shell = dir.script("yes 0123456789abcdef");
            let started = Instant::now();
            assert!(capture_with(&shell, None, LONG, 64 * 1024).is_none());
            assert!(started.elapsed() < LONG);
        }

        #[test]
        fn shell_resolution_skips_missing_and_non_executable_paths() {
            let dir = TempDir::new("resolve");
            let plain = dir.0.join("plain");
            std::fs::write(&plain, "").unwrap();
            let chosen = resolve_shell(Some(plain.to_str().unwrap())).unwrap();
            assert_ne!(chosen, plain);
            let script = dir.script("exit 0");
            assert_eq!(
                resolve_shell(Some(script.to_str().unwrap())).unwrap(),
                script
            );
            assert_ne!(
                resolve_shell(Some("/no/such/shell")).unwrap(),
                Path::new("/no/such/shell")
            );
        }

        #[test]
        fn interactive_flag_only_for_zsh_and_bash() {
            assert_eq!(shell_args(Path::new("/bin/zsh"))[0], "-ilc");
            assert_eq!(shell_args(Path::new("/usr/local/bin/bash"))[0], "-ilc");
            assert_eq!(shell_args(Path::new("/usr/local/bin/fish"))[0], "-lc");
            assert_eq!(shell_args(Path::new("/bin/sh"))[0], "-lc");
        }
    }
}
