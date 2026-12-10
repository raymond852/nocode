//! 选 shell、组环境。对应原 `bash-shell-provider.ts`、`execution-command.ts`、
//! `outputEncoding.ts` 与 `shared/runtimeEnv.ts`。

use std::collections::BTreeMap;
use std::ffi::CString;
use std::path::Path;

pub type ExecutionEnv = BTreeMap<String, String>;

const FIXED_POSIX_SHELL_DIRS: [&str; 4] =
    ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"];

/// 没有 bash/zsh 时退回系统 shell。
const LEGACY_SHELL: &str = "/bin/sh";

/// 只属于 NoCode 运行时的变量，不能漏给工具子进程。原版还会剔除代理和证书变量，再从内部
/// 封存恢复；这里没有那层封存，用户的网络配置保持继承，净效果一致。
const SANITIZED_RUNTIME_ENV_KEYS: [&str; 29] = [
    "NODE_ENV",
    "ELECTRON_RUN_AS_NODE",
    "NODE_NO_WARNINGS",
    "NOCODE_REMOTE_RUNTIME_NETWORK_AUTHORITY",
    "NOCODE_REMOTE_HTTP_PROXY",
    "NOCODE_REMOTE_NO_PROXY",
    "NOCODE_CUA_PERMISSION_BROKER_SOCKET",
    "NOCODE_CUA_PERMISSION_BROKER_TOKEN",
    "NOCODE_CUA_PERMISSION_BROKER_REFRESH_MARKER",
    "NOCODE_CUA_PLUGIN_AUTHORITY",
    "NOCODE_OFFICIAL_ENDPOINT",
    "NOCODE_OFFICIAL_ENDPOINT_TOKEN",
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_SERVICE_NAME",
    "OTEL_RESOURCE_ATTRIBUTES",
    "OTEL_EXPORTER_OTLP_COMPRESSION",
    "NOCODE_MODEL_TELEMETRY_ENABLED",
    "NOCODE_TELEMETRY_DEVICE_MID",
    "NOCODE_TELEMETRY_USER_ID",
    "NOCODE_TELEMETRY_USER_ID_HASH",
    "NOCODE_TELEMETRY_USER_SUBJECT_ID",
    "NOCODE_TELEMETRY_IDENTITY_STATE",
    "NOCODE_TELEMETRY_RUNTIME_SURFACE",
    "NOCODE_TELEMETRY_RUNTIME_DISTRIBUTION",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PosixShellKind {
    Bash,
    Zsh,
}

impl PosixShellKind {
    fn name(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
        }
    }
}

/// 选中的 shell。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedShell {
    pub path: String,
    /// bash/zsh 才有 init 快照和登录 shell；退回系统 shell 时只 `-c`。
    pub posix_bash: bool,
}

fn posix_shell_kind(path: &str) -> Option<PosixShellKind> {
    let name = Path::new(path).file_name()?.to_string_lossy();
    if name.contains("bash") {
        Some(PosixShellKind::Bash)
    } else if name.contains("zsh") {
        Some(PosixShellKind::Zsh)
    } else {
        None
    }
}

fn preferred_posix_shell_kinds(env: &ExecutionEnv) -> [PosixShellKind; 2] {
    let shell = env
        .get("SHELL")
        .map(String::as_str)
        .filter(|shell| !shell.is_empty());
    if shell.and_then(posix_shell_kind) == Some(PosixShellKind::Bash) {
        [PosixShellKind::Bash, PosixShellKind::Zsh]
    } else {
        [PosixShellKind::Zsh, PosixShellKind::Bash]
    }
}

/// `$SHELL` 是 bash/zsh 时优先用它，否则在 PATH 与固定目录里找。
pub fn resolve_posix_bash_shell(
    env: &ExecutionEnv,
    exists: impl Fn(&str) -> bool,
) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(shell) = env.get("SHELL").filter(|shell| !shell.is_empty()) {
        if posix_shell_kind(shell).is_some() {
            candidates.push(shell.clone());
        }
    }
    for kind in preferred_posix_shell_kinds(env) {
        if let Some(path) = env.get("PATH") {
            for entry in path.split(':').filter(|entry| !entry.is_empty()) {
                candidates.push(join_candidate(entry, kind));
            }
        }
        for dir in FIXED_POSIX_SHELL_DIRS {
            candidates.push(join_candidate(dir, kind));
        }
    }

    let mut seen = std::collections::HashSet::new();
    candidates
        .into_iter()
        .find(|candidate| seen.insert(candidate.clone()) && exists(candidate))
}

fn join_candidate(dir: &str, kind: PosixShellKind) -> String {
    Path::new(dir)
        .join(kind.name())
        .to_string_lossy()
        .into_owned()
}

#[cfg(unix)]
fn is_executable(path: &str) -> bool {
    let Ok(path) = CString::new(path) else {
        return false;
    };
    // SAFETY: path 是以 NUL 结尾的合法 C 字符串，access 不保留指针。
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

/// Windows 没有 X 位：普通文件存在即可执行。
#[cfg(windows)]
fn is_executable(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|info| info.is_file())
}

/// 选本次执行用的 shell。测试固定走 `/bin/bash`，不受开发机默认 shell 影响。
pub fn resolve_execution_shell(env: &ExecutionEnv) -> ResolvedShell {
    if cfg!(test) {
        return ResolvedShell {
            path: "/bin/bash".to_string(),
            posix_bash: true,
        };
    }
    match resolve_posix_bash_shell(env, is_executable) {
        Some(path) => ResolvedShell {
            path,
            posix_bash: true,
        },
        None => ResolvedShell {
            path: LEGACY_SHELL.to_string(),
            posix_bash: false,
        },
    }
}

fn should_sanitize_runtime_env_key(key: &str) -> bool {
    let upper = key.to_uppercase();
    SANITIZED_RUNTIME_ENV_KEYS.contains(&upper.as_str())
}

fn is_utf8_locale(value: Option<&String>) -> bool {
    value.is_some_and(|value| value.to_ascii_lowercase().replace('-', "").contains("utf8"))
}

fn is_missing_or_c_locale(value: Option<&String>) -> bool {
    let normalized = value.map_or(String::new(), |value| value.trim().to_uppercase());
    normalized.is_empty() || normalized == "C" || normalized == "POSIX"
}

fn fallback_utf8_locale(env: &ExecutionEnv) -> String {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|key| {
            env.get(*key)
                .filter(|value| is_utf8_locale(Some(value)))
                .cloned()
        })
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "en_US.UTF-8"
            } else {
                "C.UTF-8"
            }
            .to_string()
        })
}

/// Bash 的输出是给 UI 和模型的 Unicode 文本。GUI 或远程 host 可能继承 C/POSIX locale，
/// wc、ls 这类系统工具会先把中文路径替换成 `??`，之后再也恢复不了；只在 locale 缺失或
/// 明确是 C/POSIX 时补 UTF-8。
pub fn apply_execution_text_env(env: &mut ExecutionEnv) {
    let fallback = fallback_utf8_locale(env);
    if is_missing_or_c_locale(env.get("LANG")) {
        env.insert("LANG".to_string(), fallback.clone());
    }
    if is_missing_or_c_locale(env.get("LC_CTYPE")) {
        env.insert("LC_CTYPE".to_string(), fallback.clone());
    }
    if env.contains_key("LC_ALL") && is_missing_or_c_locale(env.get("LC_ALL")) {
        env.insert("LC_ALL".to_string(), fallback);
    }
    env.insert("PYTHONIOENCODING".to_string(), "utf-8".to_string());
    env.insert("PYTHONUTF8".to_string(), "1".to_string());
}

/// 子进程环境：继承当前进程，去掉运行时变量，补文本编码。
pub fn build_execution_env(source: impl IntoIterator<Item = (String, String)>) -> ExecutionEnv {
    let mut env: ExecutionEnv = source
        .into_iter()
        .filter(|(key, _)| !should_sanitize_runtime_env_key(key))
        .collect();
    apply_execution_text_env(&mut env);
    env
}

/// 当前进程的环境。非 UTF-8 的值按有损转换，与 Node 的 `process.env` 一致。
pub fn current_process_env() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os().map(|(key, value)| {
        (
            key.to_string_lossy().into_owned(),
            value.to_string_lossy().into_owned(),
        )
    })
}

/// shell 专属的环境覆盖。
pub fn shell_env_overlay(shell: &ResolvedShell, env: &mut ExecutionEnv) {
    if shell.posix_bash {
        env.insert("GIT_EDITOR".to_string(), "true".to_string());
        env.insert("SHELL".to_string(), shell.path.clone());
    }
}

/// 单引号转义。
pub fn shell_quote_always(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> ExecutionEnv {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn shell_env_var_wins_when_it_is_bash_or_zsh() {
        let vars = env(&[("SHELL", "/opt/x/bash"), ("PATH", "/a:/b")]);
        assert_eq!(
            resolve_posix_bash_shell(&vars, |_| true).as_deref(),
            Some("/opt/x/bash")
        );
    }

    #[test]
    fn other_shells_fall_back_to_path_then_fixed_dirs() {
        let vars = env(&[("SHELL", "/usr/local/bin/fish"), ("PATH", "/a::/b")]);
        let visited = std::cell::RefCell::new(Vec::new());
        let found = resolve_posix_bash_shell(&vars, |candidate| {
            visited.borrow_mut().push(candidate.to_string());
            candidate == "/usr/bin/bash"
        });
        assert_eq!(found.as_deref(), Some("/usr/bin/bash"));
        let visited = visited.into_inner();
        // 非 bash 的 $SHELL 时 zsh 优先，空的 PATH 段被跳过
        assert_eq!(&visited[..3], ["/a/zsh", "/b/zsh", "/bin/zsh"]);
        assert!(
            visited.iter().position(|p| p == "/a/bash").unwrap()
                > visited
                    .iter()
                    .position(|p| p == "/opt/homebrew/bin/zsh")
                    .unwrap()
        );
    }

    #[test]
    fn bash_shell_prefers_bash_candidates() {
        let vars = env(&[("SHELL", "/gone/bash"), ("PATH", "/a")]);
        let found = resolve_posix_bash_shell(&vars, |candidate| candidate != "/gone/bash");
        assert_eq!(found.as_deref(), Some("/a/bash"));
    }

    #[test]
    fn no_executable_candidate_yields_none() {
        assert_eq!(resolve_posix_bash_shell(&env(&[]), |_| false), None);
    }

    #[test]
    fn runtime_variables_are_removed_but_network_ones_stay() {
        let out = build_execution_env(env(&[
            ("NODE_ENV", "production"),
            ("node_env", "x"),
            ("OTEL_SERVICE_NAME", "a"),
            ("NOCODE_OFFICIAL_ENDPOINT_TOKEN", "t"),
            ("HTTP_PROXY", "http://proxy"),
            ("KEEP", "1"),
        ]));
        assert!(!out.contains_key("NODE_ENV"));
        assert!(!out.contains_key("node_env"));
        assert!(!out.contains_key("OTEL_SERVICE_NAME"));
        assert!(!out.contains_key("NOCODE_OFFICIAL_ENDPOINT_TOKEN"));
        assert_eq!(out["HTTP_PROXY"], "http://proxy");
        assert_eq!(out["KEEP"], "1");
    }

    #[test]
    fn c_locale_is_replaced_and_utf8_is_kept() {
        let mut vars = env(&[("LANG", "C"), ("LC_ALL", "POSIX")]);
        apply_execution_text_env(&mut vars);
        let expected = if cfg!(target_os = "macos") {
            "en_US.UTF-8"
        } else {
            "C.UTF-8"
        };
        assert_eq!(vars["LANG"], expected);
        assert_eq!(vars["LC_CTYPE"], expected);
        assert_eq!(vars["LC_ALL"], expected);
        assert_eq!(vars["PYTHONUTF8"], "1");
        assert_eq!(vars["PYTHONIOENCODING"], "utf-8");

        let mut inherited = env(&[("LANG", "zh_CN.UTF-8"), ("LC_CTYPE", "C")]);
        apply_execution_text_env(&mut inherited);
        assert_eq!(inherited["LANG"], "zh_CN.UTF-8");
        assert_eq!(inherited["LC_CTYPE"], "zh_CN.UTF-8");
        assert!(!inherited.contains_key("LC_ALL"));
    }

    #[test]
    fn overlay_sets_git_editor_for_bash_shells_only() {
        let mut vars = ExecutionEnv::new();
        shell_env_overlay(
            &ResolvedShell {
                path: "/bin/sh".into(),
                posix_bash: false,
            },
            &mut vars,
        );
        assert!(vars.is_empty());
        shell_env_overlay(
            &ResolvedShell {
                path: "/bin/bash".into(),
                posix_bash: true,
            },
            &mut vars,
        );
        assert_eq!(vars["GIT_EDITOR"], "true");
        assert_eq!(vars["SHELL"], "/bin/bash");
    }

    #[test]
    fn quoting_survives_single_quotes() {
        assert_eq!(shell_quote_always("a'b"), "'a'\\''b'");
    }
}
