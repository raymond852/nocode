//! Shell 初始化快照。对应原 `shell-init-snapshot.ts`。
//!
//! 用户的 rc 文件可能很慢。第一次用登录 shell 跑一遍，把函数、别名、选项和 PATH 存成一个
//! 脚本，之后每条命令 source 它，不再走登录流程。创建失败时退回登录 shell。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::process::Command;
use tokio::sync::Mutex;

use super::shell::{shell_quote_always, ExecutionEnv};

const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_RETENTION_DAYS: u64 = 30;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Zsh,
    Sh,
}

impl ShellKind {
    fn name(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Sh => "sh",
        }
    }
}

pub fn detect_shell_kind(shell_path: &str) -> ShellKind {
    let name = Path::new(shell_path)
        .file_name()
        .map_or(String::new(), |name| name.to_string_lossy().to_lowercase());
    if name.contains("zsh") {
        ShellKind::Zsh
    } else if name.contains("bash") {
        ShellKind::Bash
    } else {
        ShellKind::Sh
    }
}

fn shell_config_path(kind: ShellKind, env: &ExecutionEnv) -> PathBuf {
    let home = env
        .get("HOME")
        .filter(|home| !home.is_empty())
        .or_else(|| env.get("USERPROFILE"))
        .map_or("", String::as_str);
    let file = match kind {
        ShellKind::Zsh => ".zshrc",
        ShellKind::Bash => ".bashrc",
        ShellKind::Sh => ".profile",
    };
    Path::new(home).join(file)
}

fn shell_double_quote(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$")
        .replace('`', "\\`");
    format!("\"{escaped}\"")
}

fn alias_lines() -> Vec<&'static str> {
    vec![
        r##"echo "# Aliases" >> "$SNAPSHOT_FILE""##,
        r#"# Filter out winpty aliases on Windows to avoid "stdin is not a tty" errors"#,
        r#"# Git Bash automatically creates aliases like "alias node='winpty node.exe'" for"#,
        r#"# programs that need Win32 Console in mintty, but winpty fails when there's no TTY"#,
        r#"if [[ "$OSTYPE" == "msys" ]] || [[ "$OSTYPE" == "cygwin" ]]; then"#,
        r#"  alias | grep -v "='winpty " | sed 's/^alias //g' | sed 's/^/alias -- /' | head -n 1000 >> "$SNAPSHOT_FILE""#,
        "else",
        r#"  alias | sed 's/^alias //g' | sed 's/^/alias -- /' | head -n 1000 >> "$SNAPSHOT_FILE""#,
        "fi",
    ]
}

fn snapshot_export_lines(kind: ShellKind) -> Vec<&'static str> {
    let mut lines = if kind == ShellKind::Zsh {
        vec![
            r##"echo "# Functions" >> "$SNAPSHOT_FILE""##,
            "",
            "# Force autoload all functions first",
            "typeset -f > /dev/null 2>&1",
            "",
            "# Now get user function names - filter completion functions (single underscore prefix)",
            "# but keep double-underscore helpers (e.g. __zsh_like_cd from mise, __pyenv_init)",
            "typeset +f | grep -vE '^_[^_]' | while read func; do",
            r#"  typeset -f "$func" >> "$SNAPSHOT_FILE""#,
            "done",
            "",
            r##"echo "# Shell Options" >> "$SNAPSHOT_FILE""##,
            r#"setopt | sed 's/^/setopt /' | head -n 1000 >> "$SNAPSHOT_FILE""#,
        ]
    } else {
        vec![
            r##"echo "# Functions" >> "$SNAPSHOT_FILE""##,
            "",
            "# Force autoload all functions first",
            "declare -f > /dev/null 2>&1",
            "",
            "# Now get user function names - filter completion functions (single underscore prefix)",
            "# but keep double-underscore helpers (e.g. __zsh_like_cd from mise, __pyenv_init)",
            "declare -F | cut -d' ' -f3 | grep -vE '^_[^_]' | while read func; do",
            "  # Encode the function to base64, preserving all special characters",
            r#"  encoded_func=$(declare -f "$func" | base64 )"#,
            "  # Write the function definition to the snapshot",
            r#"  echo "eval \"\$(echo '$encoded_func' | base64 -d)\" > /dev/null 2>&1" >> "$SNAPSHOT_FILE""#,
            "done",
            "",
            r##"echo "# Shell Options" >> "$SNAPSHOT_FILE""##,
            r#"shopt -p | head -n 1000 >> "$SNAPSHOT_FILE""#,
            r#"set -o | grep "on" | awk '{print "set -o " $1}' | head -n 1000 >> "$SNAPSHOT_FILE""#,
            r#"echo "shopt -s expand_aliases" >> "$SNAPSHOT_FILE""#,
        ]
    };
    lines.extend(alias_lines());
    lines
}

/// 创建快照的脚本。
pub fn build_creation_script(
    config_exists: bool,
    config_path: &Path,
    path_value: &str,
    kind: ShellKind,
    snapshot_path: &Path,
) -> String {
    let config = config_path.to_string_lossy();
    let config_source_line = if config_exists {
        format!("source {} < /dev/null", shell_double_quote(&config))
    } else {
        "# No user config file to source".to_string()
    };
    let export_lines: Vec<&str> = if config_exists {
        snapshot_export_lines(kind)
    } else if kind == ShellKind::Zsh {
        Vec::new()
    } else {
        vec![r#"echo "shopt -s expand_aliases" >> "$SNAPSHOT_FILE""#]
    };

    let mut lines: Vec<String> = vec![
        format!("SNAPSHOT_FILE={}", shell_quote_always(&snapshot_path.to_string_lossy())),
        config_source_line,
        String::new(),
        "# First, create/clear the snapshot file".to_string(),
        r##"echo "# Snapshot file" >| "$SNAPSHOT_FILE""##.to_string(),
        String::new(),
        "# When this file is sourced, we first unalias to avoid conflicts".to_string(),
        r#"# This is necessary because aliases get "frozen" inside function definitions at definition time,"#.to_string(),
        "# which can cause unexpected behavior when functions use commands that conflict with aliases".to_string(),
        r##"echo "# Unset all aliases to avoid conflicts with functions" >> "$SNAPSHOT_FILE""##.to_string(),
        r#"echo "unalias -a 2>/dev/null || true" >> "$SNAPSHOT_FILE""#.to_string(),
        String::new(),
    ];
    lines.extend(export_lines.iter().map(|line| line.to_string()));
    lines.extend([
        String::new(),
        "# Add PATH to the file".to_string(),
        r#"cat >> "$SNAPSHOT_FILE" << 'PATH_END_NOCODE_SHELL_INIT_SNAPSHOT'"#.to_string(),
        format!("export PATH={}", shell_quote_always(path_value)),
        "PATH_END_NOCODE_SHELL_INIT_SNAPSHOT".to_string(),
        String::new(),
        "# Exit silently on success, only report errors".to_string(),
        r#"if [ ! -f "$SNAPSHOT_FILE" ]; then"#.to_string(),
        r#"  echo "Error: Snapshot file was not created at $SNAPSHOT_FILE" >&2"#.to_string(),
        "  exit 1".to_string(),
        "fi".to_string(),
    ]);
    lines.join("\n")
}

fn snapshot_file_name(kind: ShellKind) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("snapshot-{}-{millis}-{}.sh", kind.name(), &random[..6])
}

fn snapshots_dir(root: &Path) -> PathBuf {
    root.join("shell-snapshots")
}

async fn create_snapshot(root: &Path, shell_path: &str, env: &ExecutionEnv) -> Option<PathBuf> {
    let kind = detect_shell_kind(shell_path);
    let dir = snapshots_dir(root);
    tokio::fs::create_dir_all(&dir).await.ok()?;
    cleanup_stale_snapshots(&dir, DEFAULT_RETENTION_DAYS);

    let snapshot_path = dir.join(snapshot_file_name(kind));
    let config_path = shell_config_path(kind, env);
    let script = build_creation_script(
        config_path.exists(),
        &config_path,
        env.get("PATH").map_or("", String::as_str),
        kind,
        &snapshot_path,
    );

    // 只看退出码和产物，输出直接丢弃，也就不需要原版的 1MiB 缓冲上限
    let mut command = Command::new(shell_path);
    command
        .args(["-c", "-l", &script])
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    crate::process::hide_console_window_async(&mut command);
    let status = tokio::time::timeout(SNAPSHOT_TIMEOUT, command.status())
        .await
        .ok()?
        .ok()?;
    if !status.success() {
        return None;
    }
    tokio::fs::metadata(&snapshot_path)
        .await
        .ok()?
        .is_file()
        .then_some(snapshot_path)
}

/// 删掉超过保留期的快照。失败不影响执行。
fn cleanup_stale_snapshots(dir: &Path, retention_days: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let retention = DAY * retention_days as u32;
    let mut deleted = 0;
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().ends_with(".sh") {
            continue;
        }
        let Ok(info) = entry.metadata() else {
            continue;
        };
        let stale = info.is_file()
            && info
                .modified()
                .ok()
                .and_then(|at| at.elapsed().ok())
                .is_some_and(|age| age > retention);
        if stale && std::fs::remove_file(entry.path()).is_ok() {
            deleted += 1;
        }
    }
    deleted
}

fn cache() -> &'static Mutex<HashMap<String, Option<PathBuf>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<PathBuf>>>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// 每个 (root, shell) 只创建一次；失败结果也缓存，不用每条命令都重试 10 秒。
pub async fn get_or_create_snapshot(
    root: &Path,
    shell_path: &str,
    env: &ExecutionEnv,
) -> Option<PathBuf> {
    let key = format!("{}:posix:{shell_path}", root.display());
    let mut cache = cache().lock().await;
    let snapshot = match cache.get(&key) {
        Some(existing) => existing.clone(),
        None => {
            let created = create_snapshot(root, shell_path, env).await;
            cache.insert(key, created.clone());
            created
        }
    };
    // 临时清理可能已删掉文件，这时退回登录 shell
    snapshot.filter(|path| path.exists())
}

/// zsh 下先关掉 EXTENDED_GLOB 再跑命令。快照（或 rc 文件）会回放用户的
/// `setopt extendedglob`，此时 `^x`、`p#e` 也做文件名展开——`sort ^x` 会展开出
/// 目录里 `-` 开头的文件名当选项，而只读判定按 bash 规则只把 `* ? [` 当 glob。
/// 关掉后两边一致，`git show HEAD^` 也不再报 no matches found。要放在 source
/// 快照之后，所以包在命令上，再交给 [`apply_snapshot_source`]。
pub fn disable_zsh_extended_glob(command: &str, shell_path: &str) -> String {
    if detect_shell_kind(shell_path) == ShellKind::Zsh {
        format!("unsetopt extended_glob 2>/dev/null\n{command}")
    } else {
        command.to_string()
    }
}

/// 在命令前 source 快照。source 失败不影响命令。
pub fn apply_snapshot_source(command: &str, snapshot: Option<&Path>) -> String {
    match snapshot {
        Some(path) => {
            format!(
                ". {} 2>/dev/null || true\n{command}",
                shell_quote_always(&path.to_string_lossy())
            )
        }
        None => command.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn fake_home(dir: &Path) -> ExecutionEnv {
        [
            ("HOME".to_string(), dir.display().to_string()),
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn shell_kinds_follow_the_basename() {
        assert_eq!(detect_shell_kind("/bin/zsh"), ShellKind::Zsh);
        assert_eq!(detect_shell_kind("/usr/local/bin/BASH"), ShellKind::Bash);
        assert_eq!(detect_shell_kind("/bin/dash"), ShellKind::Sh);
    }

    #[test]
    fn config_paths_depend_on_the_shell() {
        let env = fake_home(Path::new("/h"));
        assert_eq!(
            shell_config_path(ShellKind::Zsh, &env),
            PathBuf::from("/h/.zshrc")
        );
        assert_eq!(
            shell_config_path(ShellKind::Bash, &env),
            PathBuf::from("/h/.bashrc")
        );
        assert_eq!(
            shell_config_path(ShellKind::Sh, &env),
            PathBuf::from("/h/.profile")
        );
    }

    #[test]
    fn script_sources_the_config_only_when_present() {
        let without = build_creation_script(
            false,
            Path::new("/h/.bashrc"),
            "/bin",
            ShellKind::Bash,
            Path::new("/s/a.sh"),
        );
        assert!(without.starts_with("SNAPSHOT_FILE='/s/a.sh'\n# No user config file to source\n"));
        assert!(without.contains("echo \"shopt -s expand_aliases\" >> \"$SNAPSHOT_FILE\""));
        assert!(without.contains("export PATH='/bin'\nPATH_END_NOCODE_SHELL_INIT_SNAPSHOT"));

        let with = build_creation_script(
            true,
            Path::new("/h/$x/.zshrc"),
            "/bin",
            ShellKind::Zsh,
            Path::new("/s/a.sh"),
        );
        assert!(with.contains("source \"/h/\\$x/.zshrc\" < /dev/null"));
        assert!(with.contains("typeset +f"));
        assert!(!with.contains("declare -F"));
    }

    #[test]
    fn source_line_is_optional_and_quoted() {
        assert_eq!(apply_snapshot_source("ls", None), "ls");
        assert_eq!(
            apply_snapshot_source("ls", Some(Path::new("/s/a b.sh"))),
            ". '/s/a b.sh' 2>/dev/null || true\nls"
        );
    }

    #[test]
    fn extended_glob_is_switched_off_only_for_zsh() {
        assert_eq!(
            disable_zsh_extended_glob("ls", "/bin/zsh"),
            "unsetopt extended_glob 2>/dev/null\nls"
        );
        assert_eq!(disable_zsh_extended_glob("ls", "/bin/bash"), "ls");
    }

    /// 用户 rc 里开了 extendedglob、快照照样回放时，命令里的 `^x` 仍按字面传。
    #[tokio::test]
    async fn zsh_commands_run_without_the_users_extended_glob() {
        let zsh = "/bin/zsh";
        if !Path::new(zsh).exists() {
            return;
        }
        let home = tempdir().unwrap();
        std::fs::write(home.path().join(".zshrc"), "setopt extendedglob\n").unwrap();
        let root = tempdir().unwrap();
        let snapshot = create_snapshot(root.path(), zsh, &fake_home(home.path()))
            .await
            .expect("snapshot");
        let work = tempdir().unwrap();
        for name in ["-n", "x", "y"] {
            std::fs::write(work.path().join(name), "").unwrap();
        }
        let run = |command: &str| {
            let output = std::process::Command::new(zsh)
                .args(["-fc", &apply_snapshot_source(command, Some(&snapshot))])
                .current_dir(work.path())
                .env_clear()
                .env("HOME", home.path())
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        // 对照：快照确实回放了 extendedglob，`^x` 展开成 `-n y`，`-n` 成了 echo 的选项
        assert_eq!(run("echo ^x"), "y");
        assert_eq!(run(&disable_zsh_extended_glob("echo ^x", zsh)), "^x\n");
    }

    #[tokio::test]
    async fn snapshot_captures_functions_aliases_and_path() {
        let home = tempdir().unwrap();
        std::fs::write(
            home.path().join(".bashrc"),
            "shopt -s expand_aliases\nmy_fn() { echo from-snapshot; }\nalias my_alias='echo aliased'\n",
        )
        .unwrap();
        let root = tempdir().unwrap();
        let env = fake_home(home.path());

        let snapshot = create_snapshot(root.path(), "/bin/bash", &env)
            .await
            .expect("snapshot");
        assert!(snapshot.starts_with(root.path().join("shell-snapshots")));
        let name = snapshot.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("snapshot-bash-") && name.ends_with(".sh"),
            "{name}"
        );

        let script = apply_snapshot_source("my_fn; echo \"$PATH\"", Some(&snapshot));
        let output = std::process::Command::new("/bin/bash")
            .args(["-c", &script])
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("from-snapshot"), "{text}");
        assert!(text.contains("/usr/bin:/bin"), "{text}");
    }

    #[tokio::test]
    async fn broken_login_shells_produce_no_snapshot() {
        let root = tempdir().unwrap();
        let env = fake_home(root.path());
        assert_eq!(
            create_snapshot(root.path(), "/nonexistent/bash", &env).await,
            None
        );
    }

    #[test]
    fn only_old_shell_scripts_are_cleaned() {
        let root = tempdir().unwrap();
        let old = root.path().join("old.sh");
        let fresh = root.path().join("fresh.sh");
        let other = root.path().join("old.txt");
        for path in [&old, &fresh, &other] {
            std::fs::write(path, "x").unwrap();
        }
        let long_ago = SystemTime::now() - DAY * 40;
        for path in [&old, &other] {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(long_ago).unwrap();
        }
        assert_eq!(
            cleanup_stale_snapshots(root.path(), DEFAULT_RETENTION_DAYS),
            1
        );
        assert!(!old.exists() && fresh.exists() && other.exists());
    }
}
