//! 工具路径策略。对应原 `tool/path-policy.ts`、`tool/path-normalization.ts`。
//!
//! 原版有意不限制在工作区内：子 agent 可能要读用户指定的同级仓库或外部文件，
//! 越界访问交给权限层判断，这里只做解析与规范化。

use std::path::{Component, Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

pub const EMPTY_PATH_MESSAGE: &str = "Tool path must not be empty";

/// 解析工具入参里的路径：绝对路径只规范化，相对路径相对当前工作目录。
pub fn resolve_tool_path(input: &str, cwd: &Path) -> Result<PathBuf, String> {
    if input.is_empty() {
        return Err(EMPTY_PATH_MESSAGE.to_string());
    }
    let requested = Path::new(input);
    Ok(if requested.is_absolute() {
        normalize_path(requested)
    } else {
        normalize_path(&cwd.join(requested))
    })
}

/// 词法规范化（等价 node 的 `path.normalize`）：去掉 `.`、折叠 `..`，不访问文件系统。
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// read-file-state 的键：规范化后再做 NFC（macOS 的文件名常是 NFD）。
pub fn state_key(path: &Path) -> String {
    normalize_path(path).to_string_lossy().nfc().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_path_is_rejected() {
        assert_eq!(
            resolve_tool_path("", Path::new("/w")).unwrap_err(),
            EMPTY_PATH_MESSAGE
        );
    }

    #[test]
    fn relative_paths_resolve_against_cwd_and_outside_paths_are_allowed() {
        let cwd = Path::new("/work/repo/src");
        assert_eq!(
            resolve_tool_path("a.rs", cwd).unwrap(),
            Path::new("/work/repo/src/a.rs")
        );
        assert_eq!(
            resolve_tool_path("../../other/b.rs", cwd).unwrap(),
            Path::new("/work/other/b.rs")
        );
        assert_eq!(
            resolve_tool_path("/etc/./hosts", cwd).unwrap(),
            Path::new("/etc/hosts")
        );
    }

    #[test]
    fn state_key_folds_nfd_to_nfc() {
        assert_eq!(
            state_key(Path::new("/w/cafe\u{301}.txt")),
            "/w/caf\u{e9}.txt"
        );
        assert_eq!(state_key(Path::new("/w/./a/../b.txt")), "/w/b.txt");
    }
}
