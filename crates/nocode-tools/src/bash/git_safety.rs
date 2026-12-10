//! git 只读判定的运行时检查。对应原 `bash-git-runtime-safety.ts`。
//!
//! `git status` 这类命令看着只读，但会加载目标目录的 hooks 和 config：恶意仓库可以借此
//! 执行代码。这里判断工作目录的 `.git` 是否可信，不可信时 git 命令一律要审批。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use super::parser::BashInvocation;
use super::readonly::strip_safe_command_wrappers;

const MAX_GITDIR_FILE_BYTES: u64 = 32 * 1024;
const MAX_GIT_HEAD_BYTES: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitDirectoryState {
    None,
    Trusted,
    Unsafe,
}

fn command_name(part: &BashInvocation) -> &str {
    strip_safe_command_wrappers(&part.argv)
        .first()
        .map_or(part.name.as_str(), String::as_str)
}

pub fn analysis_contains_git_command(commands: &[BashInvocation]) -> bool {
    commands.iter().any(|part| command_name(part) == "git")
}

/// git 可能在目标目录加载 hooks/config；普通 `cd && grep/find` 仍可只读放行。
pub fn analysis_contains_git_and_directory_change(commands: &[BashInvocation]) -> bool {
    let has_git = analysis_contains_git_command(commands);
    let has_directory_change = commands
        .iter()
        .any(|part| matches!(command_name(part), "cd" | "pushd" | "popd"));
    has_git && has_directory_change
}

/// 工作目录的 git 环境是否不可信。没有工作目录时不做判断。
pub fn is_git_runtime_context_unsafe(cwd: Option<&Path>) -> bool {
    let Some(cwd) = cwd else {
        return false;
    };
    let Some(cwd_canonical) = canonical_path(cwd) else {
        return true;
    };
    match classify_dot_git_directory(cwd, &cwd_canonical) {
        GitDirectoryState::Trusted => return false,
        GitDirectoryState::Unsafe => return true,
        GitDirectoryState::None => {}
    }

    let mut current = cwd;
    loop {
        if has_bare_git_indicators(current) {
            return true;
        }
        let Some(parent) = current.parent() else {
            return false;
        };
        match classify_dot_git_directory(parent, &cwd_canonical) {
            GitDirectoryState::Trusted => return false,
            GitDirectoryState::Unsafe => return true,
            GitDirectoryState::None => {}
        }
        current = parent;
    }
}

fn classify_dot_git_directory(directory: &Path, cwd_canonical: &str) -> GitDirectoryState {
    let dot_git = directory.join(".git");
    let Ok(info) = fs::symlink_metadata(&dot_git) else {
        return GitDirectoryState::None;
    };
    if info.file_type().is_symlink() {
        let Ok(target) = fs::read_link(&dot_git) else {
            return GitDirectoryState::Unsafe;
        };
        let target = if target.is_absolute() {
            target
        } else {
            directory.join(target)
        };
        return classify_git_dir_target(&target, cwd_canonical);
    }
    if info.is_file() {
        if info.len() > MAX_GITDIR_FILE_BYTES {
            return GitDirectoryState::Unsafe;
        }
        let Ok(bytes) = fs::read(&dot_git) else {
            return GitDirectoryState::None;
        };
        let content = String::from_utf8_lossy(&bytes);
        if content.contains('\0') {
            return GitDirectoryState::Unsafe;
        }
        let Some(target) = content.strip_prefix("gitdir: ") else {
            return GitDirectoryState::None;
        };
        let target = PathBuf::from(target.trim_end_matches(['\r', '\n']));
        let target = if target.is_absolute() {
            target
        } else {
            directory.join(target)
        };
        return classify_git_dir_target(&target, cwd_canonical);
    }
    if info.is_dir() && has_trusted_git_directory(&dot_git) {
        return GitDirectoryState::Trusted;
    }
    GitDirectoryState::None
}

fn classify_git_dir_target(target: &Path, cwd_canonical: &str) -> GitDirectoryState {
    let Some(canonical) = canonical_path(target) else {
        return GitDirectoryState::Unsafe;
    };
    if path_is_same_or_inside(&canonical, cwd_canonical) || !path_has_git_segment(&canonical) {
        return GitDirectoryState::Unsafe;
    }
    if has_valid_git_head(Path::new(&canonical)) || has_valid_git_head(target) {
        GitDirectoryState::Trusted
    } else {
        GitDirectoryState::None
    }
}

fn has_trusted_git_directory(directory: &Path) -> bool {
    if !has_valid_git_head(directory) {
        return false;
    }
    for child in ["objects", "refs"] {
        let path = directory.join(child);
        if !fs::metadata(&path).is_ok_and(|info| info.is_dir()) || !is_traversable(&path) {
            return false;
        }
    }
    fs::metadata(directory.join("commondir")).is_err()
}

#[cfg(unix)]
fn is_traversable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: path 是以 NUL 结尾的合法 C 字符串，access 不保留指针。
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

/// Windows 没有 X 位：目录存在且可读元数据即可遍历。
#[cfg(windows)]
fn is_traversable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|info| info.is_dir())
}

fn has_valid_git_head(directory: &Path) -> bool {
    static HEAD: OnceLock<Regex> = OnceLock::new();
    let pattern = HEAD.get_or_init(|| {
        Regex::new(r"^ref:[ \t]*refs/|^[0-9a-f]{40}([0-9a-f]{24})?[ \t\n\r]*$")
            .expect("静态正则合法")
    });
    let head_path = directory.join("HEAD");
    let Ok(info) = fs::symlink_metadata(&head_path) else {
        return false;
    };
    if !info.is_file() || info.len() > MAX_GIT_HEAD_BYTES {
        return false;
    }
    let Ok(bytes) = fs::read(&head_path) else {
        return false;
    };
    let head: String = String::from_utf8_lossy(&bytes).chars().take(255).collect();
    pattern.is_match(&head)
}

fn has_bare_git_indicators(directory: &Path) -> bool {
    if let Ok(head) = fs::symlink_metadata(directory.join("HEAD")) {
        if head.is_file() || head.file_type().is_symlink() {
            return true;
        }
    }
    ["objects", "refs"]
        .iter()
        .any(|child| fs::metadata(directory.join(child)).is_ok())
}

fn canonical_path(path: &Path) -> Option<String> {
    let real = fs::canonicalize(path).ok()?;
    let text = real.to_string_lossy().replace('\\', "/");
    Some(text.nfc().collect::<String>().to_lowercase())
}

fn path_is_same_or_inside(path: &str, base: &str) -> bool {
    let prefix = if base.ends_with('/') {
        base.to_string()
    } else {
        format!("{base}/")
    };
    path == base || path.starts_with(&prefix)
}

fn path_has_git_segment(path: &str) -> bool {
    path.split(['\\', '/'])
        .any(|segment| segment.eq_ignore_ascii_case(".git"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash::parser::analyze_bash_command;
    use tempfile::tempdir;

    fn make_git_dir(dir: &Path) {
        fs::create_dir_all(dir.join("objects")).unwrap();
        fs::create_dir_all(dir.join("refs")).unwrap();
        fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    }

    #[test]
    fn git_with_directory_change_is_flagged() {
        let both = analyze_bash_command("cd /tmp && git status");
        assert!(analysis_contains_git_and_directory_change(&both.commands));
        let plain = analyze_bash_command("cd /tmp && ls");
        assert!(!analysis_contains_git_and_directory_change(&plain.commands));
        let wrapped = analyze_bash_command("command git status");
        assert!(analysis_contains_git_command(&wrapped.commands));
    }

    #[test]
    fn ordinary_repositories_are_trusted() {
        let root = tempdir().unwrap();
        let repo = root.path().join("repo");
        make_git_dir(&repo.join(".git"));
        assert!(!is_git_runtime_context_unsafe(Some(&repo)));
        let nested = repo.join("src/inner");
        fs::create_dir_all(&nested).unwrap();
        assert!(!is_git_runtime_context_unsafe(Some(&nested)));
    }

    #[test]
    fn missing_or_foreign_directories_are_unsafe() {
        let root = tempdir().unwrap();
        assert!(is_git_runtime_context_unsafe(Some(
            &root.path().join("gone")
        )));

        // 工作目录本身长得像裸仓库
        let bare = root.path().join("bare");
        make_git_dir(&bare);
        assert!(is_git_runtime_context_unsafe(Some(&bare)));
    }

    #[test]
    #[cfg(unix)]
    fn dot_git_symlinks_into_the_tree_are_unsafe() {
        let root = tempdir().unwrap();
        let repo = root.path().join("repo");
        let inside = repo.join("not-really-git");
        make_git_dir(&inside);
        std::os::unix::fs::symlink(&inside, repo.join(".git")).unwrap();
        assert!(is_git_runtime_context_unsafe(Some(&repo)));
    }

    #[test]
    fn gitdir_files_must_point_at_a_real_git_directory() {
        let root = tempdir().unwrap();
        let main = root.path().join("main/.git/worktrees/wt");
        make_git_dir(&main);
        let worktree = root.path().join("wt");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", main.display()),
        )
        .unwrap();
        assert!(!is_git_runtime_context_unsafe(Some(&worktree)));

        let evil = root.path().join("evil");
        fs::create_dir_all(evil.join("payload")).unwrap();
        fs::write(evil.join(".git"), "gitdir: payload\n").unwrap();
        assert!(is_git_runtime_context_unsafe(Some(&evil)));

        let binary = root.path().join("binary");
        fs::create_dir_all(&binary).unwrap();
        fs::write(binary.join(".git"), "gitdir: \0").unwrap();
        assert!(is_git_runtime_context_unsafe(Some(&binary)));
    }

    #[test]
    fn head_contents_are_validated() {
        let root = tempdir().unwrap();
        let dir = root.path().join("g");
        make_git_dir(&dir);
        assert!(has_valid_git_head(&dir));
        fs::write(dir.join("HEAD"), format!("{}\n", "a".repeat(40))).unwrap();
        assert!(has_valid_git_head(&dir));
        fs::write(dir.join("HEAD"), "not a head\n").unwrap();
        assert!(!has_valid_git_head(&dir));
        fs::write(dir.join("HEAD"), "x".repeat(5000)).unwrap();
        assert!(!has_valid_git_head(&dir));
    }

    #[test]
    fn commondir_marks_a_directory_untrusted() {
        let root = tempdir().unwrap();
        let dir = root.path().join("g");
        make_git_dir(&dir);
        assert!(has_trusted_git_directory(&dir));
        fs::write(dir.join("commondir"), "../..").unwrap();
        assert!(!has_trusted_git_directory(&dir));
    }
}
