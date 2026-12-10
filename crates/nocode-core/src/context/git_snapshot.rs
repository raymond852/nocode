//! Git 快照：会话上下文公告用的分支、状态与最近提交。
//!
//! 对应原 `adapters/src/context/git-snapshot.ts`。是否在仓库是文件系统事实
//! （向上找 `.git`），不启动 git。自动 git 不是工具调用，不经过权限判定，
//! 所以用 PATH 上的绝对路径，每条命令带固定的配置覆盖和环境，
//! 不运行仓库配置的 hooks、fsmonitor，也不读继承的 `GIT_DIR`。

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// 单条命令超时。
pub const GIT_TIMEOUT: Duration = Duration::from_millis(3_000);
/// 单条命令输出上限；超过视为失败。
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_RECENT_COMMITS: usize = 5;
const MAX_STATUS_CHARS: usize = 2_000;
const MAIN_BRANCH_CANDIDATES: &[&str] = &["main", "master"];

const GIT_HOOK_NAMES: &[&str] = &[
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-commit",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "pre-receive",
    "update",
    "proc-receive",
    "post-receive",
    "post-update",
    "reference-transaction",
    "push-to-checkout",
    "pre-auto-gc",
    "post-rewrite",
    "sendemail-validate",
    "fsmonitor-watchman",
    "p4-changelist",
    "p4-prepare-changelist",
    "p4-post-changelist",
    "p4-pre-submit",
    "post-index-change",
];

const GIT_CONTEXT_ENV: &[(&str, &str)] = &[
    ("GIT_ALLOW_PROTOCOL", "/"),
    (
        "GIT_CONFIG_PARAMETERS",
        "'alias.remote-none=version' 'alias.remote-none.command=version' 'alias.remote-/.command=version' 'fetch.bundleURI=' 'help.autocorrect=0'",
    ),
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_NO_REPLACE_OBJECTS", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_LFS_SKIP_SMUDGE", "1"),
    ("GIT_SSH_COMMAND", "false"),
];

/// 继承来的这些变量会让 git 读另一个仓库、另一份配置。
const INHERITED_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_SHALLOW_FILE",
    "GIT_NAMESPACE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_REFERENCE_BACKEND",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG",
];

/// 公告用的仓库事实。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitContext {
    pub is_git_repository: bool,
    pub branch: Option<String>,
    pub main_branch: Option<String>,
    pub user: Option<String>,
    pub status_lines: Vec<String>,
    pub recent_commits: Vec<String>,
}

/// 向上找第一个含 `.git` 的目录；`.git` 是目录或文件都算（worktree、submodule）。
pub fn find_git_root(directory: &Path) -> Option<PathBuf> {
    let mut current = directory.to_path_buf();
    loop {
        if current.join(".git").exists() {
            return Some(current);
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return None,
        }
    }
}

/// 是否在仓库：按真实路径判断，git 自己也在真实路径下运行。
pub fn is_git_repository(cwd: &Path) -> bool {
    let real = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    find_git_root(&real).is_some()
}

/// 读取快照。阻塞；命令互不依赖，并行执行，卡住的仓库只等一轮超时。
pub fn resolve_git_snapshot(cwd: &Path) -> GitContext {
    if !is_git_repository(cwd) {
        return GitContext::default();
    }
    std::thread::scope(|scope| {
        let branch = scope.spawn(|| resolve_branch(cwd));
        let main_branch = scope.spawn(|| resolve_main_branch(cwd));
        let user = scope.spawn(|| trimmed(&["config", "user.name"], cwd));
        let status = scope.spawn(|| {
            output(
                &[
                    "--no-optional-locks",
                    "status",
                    "--short",
                    "--ignore-submodules=dirty",
                ],
                cwd,
            )
        });
        let commits =
            scope.spawn(|| output(&["--no-optional-locks", "log", "--oneline", "-n", "5"], cwd));
        let joined = |handle: std::thread::ScopedJoinHandle<'_, Option<String>>| {
            handle.join().unwrap_or_default()
        };
        GitContext {
            is_git_repository: true,
            branch: joined(branch),
            main_branch: joined(main_branch),
            user: joined(user),
            status_lines: split_status(joined(status).unwrap_or_default().trim()),
            recent_commits: joined(commits)
                .unwrap_or_default()
                .lines()
                .map(str::trim_end)
                .filter(|line| !line.is_empty())
                .take(MAX_RECENT_COMMITS)
                .map(str::to_string)
                .collect(),
        }
    })
}

/// 无提交时 `rev-parse --abbrev-ref HEAD` 失败，symbolic-ref 不要求有提交；
/// detached 时没有符号引用，退回 HEAD。
fn resolve_branch(cwd: &Path) -> Option<String> {
    Some(trimmed(&["symbolic-ref", "--short", "-q", "HEAD"], cwd).unwrap_or_else(|| "HEAD".into()))
}

fn resolve_main_branch(cwd: &Path) -> Option<String> {
    let remote_head = trimmed(
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        cwd,
    );
    let origin_head = remote_head
        .as_deref()
        .map(|head| head.strip_prefix("origin/").unwrap_or(head).to_string());
    let candidates = origin_head
        .into_iter()
        .chain(MAIN_BRANCH_CANDIDATES.iter().map(|name| name.to_string()));
    for candidate in candidates {
        let reference = format!("refs/remotes/origin/{candidate}");
        if run_git(&["show-ref", "--verify", "--quiet", &reference], cwd).0 == Some(0) {
            return Some(candidate);
        }
    }
    Some("main".to_string())
}

fn split_status(status: &str) -> Vec<String> {
    if status.is_empty() {
        return Vec::new();
    }
    let bounded = if status.chars().count() > MAX_STATUS_CHARS {
        let head: String = status.chars().take(MAX_STATUS_CHARS).collect();
        let tool = if cfg!(windows) { "PowerShell" } else { "Bash" };
        format!(
            "{head}\n... (truncated because it exceeds 2k characters. If you need more information, run \"git status\" using {tool})"
        )
    } else {
        status.to_string()
    };
    bounded
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn trimmed(args: &[&str], cwd: &Path) -> Option<String> {
    let text = output(args, cwd)?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn output(args: &[&str], cwd: &Path) -> Option<String> {
    let (code, stdout) = run_git(args, cwd);
    (code == Some(0)).then_some(stdout)
}

/// 命令失败时丢弃输出，不把不可靠的文本写进模型可见的上下文。
fn run_git(args: &[&str], cwd: &Path) -> (Option<i32>, String) {
    let Some(executable) = find_on_path("git") else {
        return (None, String::new());
    };
    let mut command = Command::new(executable);
    command
        .args(automatic_args())
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(automatic_env(std::env::vars()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    nocode_tools::process::hide_console_window(&mut command);
    let spawned = command.spawn();
    let Ok(mut child) = spawned else {
        return (None, String::new());
    };
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(stdout) = stdout {
            let _ = stdout
                .take(MAX_OUTPUT_BYTES as u64 + 1)
                .read_to_end(&mut buffer);
        }
        buffer
    });
    let deadline = Instant::now() + GIT_TIMEOUT;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let buffer = reader.join().unwrap_or_default();
    if code != Some(0) || buffer.len() > MAX_OUTPUT_BYTES {
        return (code.filter(|c| *c != 0), String::new());
    }
    (code, String::from_utf8_lossy(&buffer).into_owned())
}

fn null_device() -> &'static str {
    if cfg!(windows) {
        "\\\\.\\NUL"
    } else {
        "/dev/null"
    }
}

fn config_pairs() -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = [
        ("core.fsmonitor", ""),
        ("core.hooksPath", null_device()),
        ("core.askPass", ""),
        ("protocol.ext.allow", "never"),
        ("submodule.recurse", "false"),
        ("log.showSignature", "false"),
        ("format.pretty", "medium"),
        ("gc.auto", "0"),
        ("maintenance.auto", "false"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect();
    pairs.extend(
        GIT_HOOK_NAMES
            .iter()
            .map(|hook| (format!("hook.{hook}.enabled"), "false".to_string())),
    );
    pairs
}

/// 配置覆盖在前，命令在后。
fn automatic_args() -> Vec<String> {
    config_pairs()
        .into_iter()
        .flat_map(|(key, value)| ["-c".to_string(), format!("{key}={value}")])
        .collect()
}

fn is_inherited_config_entry(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"]
        .iter()
        .any(|prefix| {
            upper
                .strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
        })
}

/// 去掉继承的仓库与配置选择变量，加上固定的安全变量和配置镜像。
fn automatic_env(base: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
    let pairs = config_pairs();
    let mut env: Vec<(String, String)> = Vec::new();
    let mut proxy_command = String::new();
    for (key, value) in base {
        let upper = key.to_ascii_uppercase();
        if key == "GIT_PROXY_COMMAND" {
            proxy_command = value.clone();
        }
        if INHERITED_GIT_ENV.contains(&upper.as_str()) || is_inherited_config_entry(&key) {
            continue;
        }
        let replaced = key != upper && GIT_CONTEXT_ENV.iter().any(|(k, _)| *k == upper);
        if replaced {
            continue;
        }
        let value = if key == "PATH" || (cfg!(windows) && upper == "PATH") {
            absolute_path_entries(&value)
        } else {
            value
        };
        env.push((key, value));
    }
    env.extend(
        GIT_CONTEXT_ENV
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string())),
    );
    env.push(("GIT_CONFIG_COUNT".to_string(), pairs.len().to_string()));
    for (index, (key, value)) in pairs.into_iter().enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{index}"), key));
        env.push((format!("GIT_CONFIG_VALUE_{index}"), value));
    }
    env.push(("GIT_PROXY_COMMAND".to_string(), proxy_command));
    env
}

/// PATH 只留绝对路径条目，git 不会从工作目录启动外部程序。
fn absolute_path_entries(value: &str) -> String {
    let kept: Vec<PathBuf> = std::env::split_paths(value)
        .filter(|entry| entry.is_absolute())
        .collect();
    match std::env::join_paths(&kept) {
        Ok(joined) if !kept.is_empty() => joined.to_string_lossy().into_owned(),
        _ => null_device().to_string(),
    }
}

/// 只查 PATH 条目，不查工作目录：工作区里放一个 git 不能被自动 git 运行。
fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let names: Vec<String> = if cfg!(windows) {
        vec![format!("{name}.com"), format!("{name}.exe")]
    } else {
        vec![name.to_string()]
    };
    std::env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .flat_map(|directory| names.iter().map(move |file| directory.join(file)))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 在临时目录初始化一个带一次提交的 git 仓库。
    fn init_repo() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(tmp.path())
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap()
        };
        assert!(run(&["init", "-q", "-b", "trunk"]).status.success());
        assert!(run(&["config", "user.email", "t@example.com"])
            .status
            .success());
        assert!(run(&["config", "user.name", "tester"]).status.success());
        assert!(run(&["commit", "--allow-empty", "-m", "init commit msg"])
            .status
            .success());
        tmp
    }

    #[test]
    fn non_git_dir_is_not_a_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let context = resolve_git_snapshot(tmp.path());
        assert_eq!(context, GitContext::default());
    }

    #[test]
    fn repository_snapshot_reads_each_field() {
        let tmp = init_repo();
        std::fs::write(tmp.path().join("new.txt"), "x").unwrap();
        let context = resolve_git_snapshot(tmp.path());
        assert!(context.is_git_repository);
        assert_eq!(context.branch.as_deref(), Some("trunk"));
        assert_eq!(context.main_branch.as_deref(), Some("main"));
        assert_eq!(context.user.as_deref(), Some("tester"));
        assert_eq!(context.status_lines, vec!["?? new.txt".to_string()]);
        assert_eq!(context.recent_commits.len(), 1);
        assert!(context.recent_commits[0].contains("init commit msg"));
    }

    #[test]
    fn repository_without_commits_keeps_the_branch_name() {
        let tmp = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q", "-b", "fresh"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(init.status.success());
        let context = resolve_git_snapshot(tmp.path());
        assert_eq!(context.branch.as_deref(), Some("fresh"));
        assert!(context.recent_commits.is_empty());
    }

    #[test]
    fn git_file_marks_a_worktree_as_repository() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".git"), "gitdir: /elsewhere").unwrap();
        let nested = tmp.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(find_git_root(&nested), Some(tmp.path().to_path_buf()));
    }

    #[test]
    fn status_is_cut_at_two_thousand_characters() {
        let status = "M file\n".repeat(400);
        let lines = split_status(status.trim());
        let last = lines.last().unwrap();
        assert!(
            last.starts_with("... (truncated because it exceeds 2k characters."),
            "{last}"
        );
        assert!(lines.len() < 400);
    }

    #[test]
    fn automatic_env_drops_inherited_repository_selection() {
        let base = vec![
            ("GIT_DIR".to_string(), "/other".to_string()),
            ("git_dir".to_string(), "/other".to_string()),
            ("GIT_CONFIG_KEY_0".to_string(), "core.pager".to_string()),
            ("PATH".to_string(), "/usr/bin:relative/dir".to_string()),
            ("HOME".to_string(), "/home/me".to_string()),
        ];
        let env = automatic_env(base.into_iter());
        let get = |key: &str| {
            env.iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("GIT_DIR"), None);
        assert_eq!(get("git_dir"), None);
        assert_eq!(get("HOME"), Some("/home/me"));
        assert_eq!(get("PATH"), Some("/usr/bin"));
        assert_eq!(get("GIT_TERMINAL_PROMPT"), Some("0"));
        // 继承的 KEY_0 被配置镜像取代
        assert_eq!(get("GIT_CONFIG_KEY_0"), Some("core.fsmonitor"));
    }

    #[test]
    fn repository_hooks_are_disabled_by_the_overrides() {
        assert!(automatic_args().iter().any(|arg| arg == "core.fsmonitor="));
        assert!(automatic_args()
            .iter()
            .any(|arg| arg == "hook.pre-commit.enabled=false"));
    }
}
