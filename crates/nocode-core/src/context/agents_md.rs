//! AGENTS.md 指令发现。
//!
//! 对应原 `adapters/src/context/index.ts`：用户级 `~/.nocode/AGENTS.md` 加上
//! 从工作目录向上到 git 根最近的一个 AGENTS.md，不拼接祖先目录。每个文件读前
//! [`MAX_AGENTS_MD_BYTES`] 字节。

use std::path::{Path, PathBuf};

use super::git_snapshot::find_git_root;

/// 单个 AGENTS.md 的读取上限（100KB）。
pub const MAX_AGENTS_MD_BYTES: usize = 100 * 1024;
pub const AGENTS_FILE: &str = "AGENTS.md";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstructionScope {
    User,
    Workspace,
}

/// 一份已读取的指令文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionSource {
    pub scope: InstructionScope,
    pub file_path: PathBuf,
    pub file_name: String,
    pub content: String,
    pub truncated: bool,
}

impl InstructionSource {
    /// 模型看到的一段：`Contents of <path> (<范围>):` 加正文；正文为空时省略。
    pub fn render(&self) -> Option<String> {
        let body = if self.truncated {
            format!("{}\n\n[File truncated: {}]", self.content, self.file_name)
        } else {
            self.content.clone()
        };
        let body = body.trim();
        if body.is_empty() {
            return None;
        }
        let scope = match self.scope {
            InstructionScope::User => "user's private global instructions for all projects",
            InstructionScope::Workspace => "project instructions, checked into the codebase",
        };
        Some(format!(
            "Contents of {} ({scope}):\n\n{body}",
            self.file_path.display()
        ))
    }
}

/// 用户级指令文件路径（`~/.nocode/AGENTS.md`，受 `NOCODE_DATA_DIR` 覆盖）。
pub fn user_agents_path() -> PathBuf {
    nocode_providers::config::data_dir().join(AGENTS_FILE)
}

/// 从 `start` 向上找最近的 AGENTS.md：到项目根（含）为止，没有项目根时走到文件系统根。
pub fn find_instruction_file(start: &Path, project_root: Option<&Path>) -> Option<PathBuf> {
    let mut current = start.to_path_buf();
    loop {
        let candidate = current.join(AGENTS_FILE);
        if candidate.is_file() {
            return Some(candidate);
        }
        if project_root == Some(current.as_path()) {
            return None;
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return None,
        }
    }
}

/// 读前 `max_bytes` 字节；读不到时不算指令来源。
fn read_source(
    path: PathBuf,
    scope: InstructionScope,
    max_bytes: usize,
) -> Option<InstructionSource> {
    let bytes = std::fs::read(&path).ok()?;
    let end = bytes.len().min(max_bytes);
    Some(InstructionSource {
        scope,
        file_name: AGENTS_FILE.to_string(),
        content: String::from_utf8_lossy(&bytes[..end]).into_owned(),
        truncated: bytes.len() > max_bytes,
        file_path: path,
    })
}

/// 解析指令来源：用户级在前，工作区在后，同一文件只算一次。
pub fn resolve_instructions(cwd: &Path) -> Vec<InstructionSource> {
    resolve_instructions_with(cwd, &user_agents_path())
}

fn resolve_instructions_with(cwd: &Path, user_file: &Path) -> Vec<InstructionSource> {
    let root = find_git_root(cwd);
    let user = user_file.is_file().then(|| user_file.to_path_buf());
    let workspace = find_instruction_file(cwd, root.as_deref());
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut sources = Vec::new();
    for (path, scope) in [
        (user, InstructionScope::User),
        (workspace, InstructionScope::Workspace),
    ] {
        let Some(path) = path else { continue };
        let key = path.canonicalize().unwrap_or_else(|_| path.clone());
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        if let Some(source) = read_source(path, scope, MAX_AGENTS_MD_BYTES) {
            sources.push(source);
        }
    }
    sources
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn nearest_file_wins_over_ancestors() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        write(&repo.join(".git/HEAD"), "ref: refs/heads/main\n");
        write(&repo.join("AGENTS.md"), "repo-level secret: ALPHA\n");
        let nested = repo.join("crates").join("sub");
        write(&nested.join("AGENTS.md"), "crate-level secret: BETA\n");

        let sources = resolve_instructions_with(&nested, &root.path().join("none"));
        assert_eq!(sources.len(), 1, "{sources:?}");
        assert!(sources[0].content.contains("BETA"));
        assert_eq!(sources[0].scope, InstructionScope::Workspace);
    }

    #[test]
    fn walks_up_to_the_git_root_only() {
        let root = tempfile::tempdir().unwrap();
        write(&root.path().join("AGENTS.md"), "outside the repo");
        let repo = root.path().join("repo");
        write(&repo.join(".git/HEAD"), "ref: refs/heads/main\n");
        let nested = repo.join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(find_instruction_file(&nested, Some(&repo)).is_none());

        write(&repo.join("AGENTS.md"), "in the repo");
        assert_eq!(
            find_instruction_file(&nested, Some(&repo)),
            Some(repo.join("AGENTS.md"))
        );
    }

    #[test]
    fn user_file_comes_first_and_duplicates_collapse() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        write(&repo.join(".git/HEAD"), "ref: refs/heads/main\n");
        write(&repo.join("AGENTS.md"), "project");
        let user = root.path().join("home/AGENTS.md");
        write(&user, "personal");

        let sources = resolve_instructions_with(&repo, &user);
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].scope, InstructionScope::User);
        assert_eq!(sources[1].scope, InstructionScope::Workspace);

        // 工作区就是用户目录时不重复
        let sources = resolve_instructions_with(user.parent().unwrap(), &user);
        assert_eq!(sources.len(), 1, "{sources:?}");
    }

    #[test]
    fn render_marks_truncation_and_scope() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("AGENTS.md");
        write(
            &path,
            &format!("{}TAIL_NEVER_SHOWN", "x".repeat(150 * 1024)),
        );
        let source = read_source(
            path.clone(),
            InstructionScope::Workspace,
            MAX_AGENTS_MD_BYTES,
        )
        .unwrap();
        assert!(source.truncated);
        let rendered = source.render().unwrap();
        assert!(rendered.starts_with(&format!(
            "Contents of {} (project instructions, checked into the codebase):\n\n",
            path.display()
        )));
        assert!(
            rendered.ends_with("[File truncated: AGENTS.md]"),
            "{}",
            &rendered[rendered.len() - 60..]
        );
        assert!(!rendered.contains("TAIL_NEVER_SHOWN"));
    }

    #[test]
    fn empty_file_renders_nothing() {
        let source = InstructionSource {
            scope: InstructionScope::User,
            file_path: PathBuf::from("/x/AGENTS.md"),
            file_name: AGENTS_FILE.into(),
            content: "  \n".into(),
            truncated: false,
        };
        assert!(source.render().is_none());
    }
}
