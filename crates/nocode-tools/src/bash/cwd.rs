//! Bash 工作目录的捕获与落地。对应原 `cwd-capture.ts` 与 `bash-cwd-policy.ts`。
//!
//! 每次调用都是新 shell，`cd` 能跨调用保留靠的是：命令成功后把 `pwd -P` 写到临时文件，
//! 进程结束后由这里决定是否采纳。

use std::fs;
use std::path::{Component, Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

use super::shell::shell_quote_always;
use crate::path_policy::normalize_path;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CwdDecision {
    pub next_working_directory: Option<PathBuf>,
    pub stderr_suffix: Option<String>,
}

/// 每次 Bash 仍启动新 shell；成功后只把最终 `pwd -P` 写回，不能持久化 env/alias/function。
pub fn posix_cwd_capture_command(command: &str, cwd_file: &Path) -> String {
    [
        command.to_string(),
        "__nocode_status=$?".to_string(),
        format!(
            "if [ \"$__nocode_status\" -eq 0 ]; then pwd -P > {}; fi",
            shell_quote_always(&cwd_file.to_string_lossy())
        ),
        "exit \"$__nocode_status\"".to_string(),
    ]
    .join("\n")
}

/// 读取并删除捕获文件。不是目录或读不到时返回 None。
pub fn read_captured_cwd(cwd_file: &Path) -> Option<PathBuf> {
    let captured = fs::read_to_string(cwd_file);
    // cwd 捕获只影响内部会话状态，清理失败不能影响工具结果
    let _ = fs::remove_file(cwd_file);
    let text = captured.ok()?;
    let value = text.strip_suffix('\n').map_or(text.as_str(), |rest| {
        rest.strip_suffix('\r').unwrap_or(rest)
    });
    if value.is_empty() {
        return None;
    }
    let path = Path::new(value);
    if !fs::metadata(path).ok()?.is_dir() {
        return None;
    }
    fs::canonicalize(path).ok()
}

/// 主线程 Bash 成功后保留项目内 cwd；离开项目边界时回到工作区根，并把提示放进 stderr。
pub fn decide_cwd_policy(
    completed: bool,
    exit_code: Option<i32>,
    resolved_cwd: Option<&Path>,
    workspace_root: &Path,
    subagent_scope: bool,
) -> CwdDecision {
    if !completed || exit_code != Some(0) || subagent_scope {
        return CwdDecision::default();
    }
    let Some(resolved_cwd) = resolved_cwd else {
        return CwdDecision::default();
    };

    let mut pairs = vec![(
        normalize_boundary(resolved_cwd),
        normalize_boundary(workspace_root),
    )];
    // cwd 捕获得到的是物理路径，而 session root 可能是 symlink，收集等价边界再判断
    if let (Ok(real_cwd), Ok(real_root)) = (
        fs::canonicalize(resolved_cwd),
        fs::canonicalize(workspace_root),
    ) {
        pairs.push((
            normalize_boundary(&real_cwd),
            normalize_boundary(&real_root),
        ));
    }

    // 规范化只用于判断边界；写回一律用 workspace root 的写法，否则同一目录换了写法，
    // 上层按字符串比较会报出假的目录变化。
    for (cwd, root) in &pairs {
        if let Some(relative) = relative_inside(root, cwd) {
            let next = if relative.as_os_str().is_empty() {
                workspace_root.to_path_buf()
            } else {
                workspace_root.join(relative)
            };
            return CwdDecision {
                next_working_directory: Some(next),
                stderr_suffix: None,
            };
        }
    }
    CwdDecision {
        next_working_directory: Some(workspace_root.to_path_buf()),
        stderr_suffix: Some(format!(
            "Shell cwd was reset to {}",
            workspace_root.display()
        )),
    }
}

/// 把重置提示接到 stderr 后面。
pub fn append_cwd_stderr_suffix(stderr: &str, suffix: Option<&str>) -> String {
    let Some(suffix) = suffix else {
        return stderr.to_string();
    };
    let trimmed = stderr.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        suffix.to_string()
    } else {
        format!("{trimmed}\n{suffix}")
    }
}

fn normalize_boundary(path: &Path) -> PathBuf {
    let normalized: String = normalize_path(path).to_string_lossy().nfc().collect();
    if let Some(rest) = normalized.strip_prefix("/private/var/") {
        return PathBuf::from(format!("/var/{rest}"));
    }
    if let Some(rest) = normalized.strip_prefix("/private/tmp") {
        if rest.is_empty() || rest.starts_with('/') {
            return PathBuf::from(format!("/tmp{rest}"));
        }
    }
    PathBuf::from(normalized)
}

/// `child` 在 `parent` 内时返回相对路径。
fn relative_inside(parent: &Path, child: &Path) -> Option<PathBuf> {
    child.strip_prefix(parent).ok().map(Path::to_path_buf)
}

/// 等价 node 的 `path.relative`：两边都是绝对路径时的相对写法。
pub fn relative_path(base: &Path, target: &Path) -> String {
    let base: Vec<Component<'_>> = base.components().collect();
    let target: Vec<Component<'_>> = target.components().collect();
    let shared = base.iter().zip(&target).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = vec!["..".to_string(); base.len() - shared];
    parts.extend(
        target[shared..]
            .iter()
            .map(|part| part.as_os_str().to_string_lossy().into_owned()),
    );
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn wrapper_preserves_the_exit_status() {
        let text = posix_cwd_capture_command("ls", Path::new("/t/it's"));
        assert_eq!(
            text,
            "ls\n__nocode_status=$?\nif [ \"$__nocode_status\" -eq 0 ]; then pwd -P > '/t/it'\\''s'; fi\nexit \"$__nocode_status\""
        );
    }

    #[test]
    fn captured_directory_is_resolved_and_the_file_removed() {
        let root = tempdir().unwrap();
        let file = root.path().join("cwd");
        fs::write(&file, format!("{}\n", root.path().display())).unwrap();
        assert_eq!(
            read_captured_cwd(&file),
            Some(fs::canonicalize(root.path()).unwrap())
        );
        assert!(!file.exists());
    }

    #[test]
    fn bad_captures_yield_nothing() {
        let root = tempdir().unwrap();
        let file = root.path().join("cwd");
        assert_eq!(read_captured_cwd(&file), None);
        fs::write(&file, "\n").unwrap();
        assert_eq!(read_captured_cwd(&file), None);
        fs::write(&file, format!("{}\n", file.display())).unwrap();
        assert_eq!(read_captured_cwd(&file), None);
    }

    #[test]
    #[cfg(unix)]
    fn inside_workspace_uses_the_root_spelling() {
        let root = tempdir().unwrap();
        let real = fs::canonicalize(root.path()).unwrap();
        let link = real.join("link");
        let target = real.join("target");
        fs::create_dir_all(target.join("sub")).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // session root 是 symlink，捕获到的是物理路径
        let decision = decide_cwd_policy(true, Some(0), Some(&target.join("sub")), &link, false);
        assert_eq!(decision.next_working_directory, Some(link.join("sub")));
        assert_eq!(decision.stderr_suffix, None);

        let same = decide_cwd_policy(true, Some(0), Some(&target), &link, false);
        assert_eq!(same.next_working_directory, Some(link));
    }

    #[test]
    fn leaving_the_workspace_resets_with_a_notice() {
        let root = Path::new("/workspace/project");
        let decision = decide_cwd_policy(true, Some(0), Some(Path::new("/elsewhere")), root, false);
        assert_eq!(decision.next_working_directory.as_deref(), Some(root));
        assert_eq!(
            decision.stderr_suffix.as_deref(),
            Some("Shell cwd was reset to /workspace/project")
        );
        // 同前缀的兄弟目录不算在工作区内
        let sibling = decide_cwd_policy(
            true,
            Some(0),
            Some(Path::new("/workspace/project2")),
            root,
            false,
        );
        assert!(sibling.stderr_suffix.is_some());
    }

    #[test]
    fn nothing_changes_on_failure_or_in_subagents() {
        let root = Path::new("/w");
        let cwd = Some(Path::new("/w/a"));
        assert_eq!(
            decide_cwd_policy(false, Some(0), cwd, root, false),
            CwdDecision::default()
        );
        assert_eq!(
            decide_cwd_policy(true, Some(1), cwd, root, false),
            CwdDecision::default()
        );
        assert_eq!(
            decide_cwd_policy(true, Some(0), None, root, false),
            CwdDecision::default()
        );
        assert_eq!(
            decide_cwd_policy(true, Some(0), cwd, root, true),
            CwdDecision::default()
        );
    }

    #[test]
    fn private_aliases_compare_equal() {
        assert_eq!(
            normalize_boundary(Path::new("/private/tmp/a")),
            PathBuf::from("/tmp/a")
        );
        assert_eq!(
            normalize_boundary(Path::new("/private/tmp")),
            PathBuf::from("/tmp")
        );
        assert_eq!(
            normalize_boundary(Path::new("/private/var/x")),
            PathBuf::from("/var/x")
        );
        assert_eq!(
            normalize_boundary(Path::new("/private/tmpfoo")),
            PathBuf::from("/private/tmpfoo")
        );
    }

    #[test]
    fn stderr_suffix_replaces_trailing_newlines() {
        assert_eq!(append_cwd_stderr_suffix("", None), "");
        assert_eq!(
            append_cwd_stderr_suffix("oops\r\n\n", Some("reset")),
            "oops\nreset"
        );
        assert_eq!(append_cwd_stderr_suffix("\n", Some("reset")), "reset");
    }

    #[test]
    fn relative_path_matches_node() {
        assert_eq!(
            relative_path(Path::new("/a/b"), Path::new("/a/b/c.txt")),
            "c.txt"
        );
        assert_eq!(
            relative_path(Path::new("/a/b"), Path::new("/a/c/d")),
            "../c/d"
        );
        assert_eq!(relative_path(Path::new("/a"), Path::new("/a")), "");
    }
}
