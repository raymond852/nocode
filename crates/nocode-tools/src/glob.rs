//! Glob：按模式查文件。对应原 `handlers/glob.ts` 与 `adapters/src/fs/index.ts` 的 searchFiles。
//!
//! 只跳过版本控制目录，隐藏文件照常匹配，不看 `.gitignore`；只算常规文件，不跟
//! 符号链接；按修改时间倒序，最多 100 条。

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Value};
use walkdir::WalkDir;

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};
use crate::path_policy::resolve_tool_path;
use crate::traits::{PermissionKind, Tool};
use crate::{optional_str, required_str};

const MAX_GLOB_RESULTS: usize = 100;
const MAX_GLOB_MODEL_BYTES: usize = 100_000;
const GLOB_TOOL_DESCRIPTION: &str = "Fast file pattern matching. Supports glob patterns like \"**/*.js\" or \"src/**/*.ts\". Returns matching file paths sorted by modification time.";
const TRUNCATED_NOTICE: &str =
    "(Results are truncated. Consider using a more specific path or pattern.)";

/// 搜索时排除的版本控制目录（Glob 与 Grep 共用）。
pub const VCS_DIRECTORIES: &[&str] = &[".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];

pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "Glob"
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(30))
    }

    fn description(&self) -> &str {
        GLOB_TOOL_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "The glob pattern to match files against"},
                "path": {
                    "type": "string",
                    "description": "The directory to search in. If not specified, the current working directory will be used. IMPORTANT: Omit this field to use the default directory. DO NOT enter \"undefined\" or \"null\" - simply omit it for the default behavior. Must be a valid directory path if provided."
                }
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::artifact(MAX_GLOB_MODEL_BYTES, MAX_GLOB_MODEL_BYTES)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let pattern = match required_str(input, "pattern") {
            Ok(p) => p,
            Err(e) => return ToolOutcome::err(e),
        };
        let cwd = ctx.cwd();
        let root = match optional_str(input, "path").filter(|p| !p.is_empty()) {
            Some(path) => match resolve_tool_path(path, &cwd) {
                Ok(root) => root,
                Err(e) => return ToolOutcome::err(e),
            },
            None => cwd.clone(),
        };
        let cancel = ctx.cancel.clone();
        let searched = tokio::task::spawn_blocking(move || {
            search_files(&root, &pattern, MAX_GLOB_RESULTS, || cancel.is_cancelled())
        })
        .await;
        match searched {
            Ok(Ok(found)) => ToolOutcome::ok(format_results(&found, &cwd)),
            Ok(Err(message)) => ToolOutcome::err(message),
            Err(e) => ToolOutcome::err(format!("glob task failed: {e}")),
        }
    }
}

pub struct GlobResult {
    pub files: Vec<PathBuf>,
    pub truncated: bool,
}

fn format_results(found: &GlobResult, cwd: &Path) -> String {
    if found.files.is_empty() {
        return "No files found".to_string();
    }
    let mut lines: Vec<String> = found
        .files
        .iter()
        .map(|f| to_display_path(f, cwd))
        .collect();
    if found.truncated {
        lines.push(TRUNCATED_NOTICE.to_string());
    }
    lines.join("\n")
}

/// 工作目录内显示相对路径，其余显示绝对路径。
pub fn to_display_path(path: &Path, cwd: &Path) -> String {
    match path.strip_prefix(cwd) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative.to_string_lossy().into_owned(),
        _ => path.to_string_lossy().into_owned(),
    }
}

fn search_files(
    root: &Path,
    pattern: &str,
    max_results: usize,
    cancelled: impl Fn() -> bool,
) -> Result<GlobResult, String> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return Err("Glob pattern must not be empty".to_string());
    }
    let info =
        std::fs::metadata(root).map_err(|e| crate::text_io::map_io_error(e, root).message)?;
    if !info.is_dir() {
        return Err(format!(
            "Glob search path must be a directory: {}",
            root.display()
        ));
    }
    let matcher = GlobMatcher::new(pattern)?;
    let mut matches: Vec<(PathBuf, SystemTime)> = Vec::new();
    for entry in walk_files(root) {
        if cancelled() {
            return Err("Glob was cancelled before file matches were returned".to_string());
        }
        let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
        let relative = relative.to_string_lossy();
        let name = entry.file_name().to_string_lossy();
        if matcher.is_match(&relative, &name) {
            let mtime = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            matches.push((entry.into_path(), mtime));
        }
    }
    matches.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let truncated = matches.len() > max_results;
    matches.truncate(max_results);
    Ok(GlobResult {
        files: matches.into_iter().map(|(path, _)| path).collect(),
        truncated,
    })
}

/// 遍历目录下的常规文件，跳过版本控制目录，不跟符号链接。
pub fn walk_files(root: &Path) -> impl Iterator<Item = walkdir::DirEntry> {
    WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0
                || !VCS_DIRECTORIES.contains(&entry.file_name().to_string_lossy().as_ref())
        })
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
}

/// 原版的 glob 匹配：相对路径匹配；模式不含 `/` 时也按文件名匹配。
pub struct GlobMatcher {
    regex: Regex,
    match_basename: bool,
}

impl GlobMatcher {
    pub fn new(pattern: &str) -> Result<Self, String> {
        let normalized = pattern.replace('\\', "/");
        let normalized = normalized.strip_prefix("./").unwrap_or(&normalized);
        let regex = Regex::new(&glob_to_regex(normalized))
            .map_err(|e| format!("Invalid glob pattern: {pattern}: {e}"))?;
        Ok(Self {
            regex,
            match_basename: !normalized.contains('/'),
        })
    }

    pub fn is_match(&self, relative: &str, file_name: &str) -> bool {
        self.regex.is_match(relative) || (self.match_basename && self.regex.is_match(file_name))
    }
}

fn glob_to_regex(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut regex = String::from("^");
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '*' if chars.get(index + 1) == Some(&'*') => {
                if chars.get(index + 2) == Some(&'/') {
                    regex.push_str("(?:.*/)?");
                    index += 3;
                } else {
                    regex.push_str(".*");
                    index += 2;
                }
                continue;
            }
            '*' => regex.push_str("[^/]*"),
            '?' => regex.push_str("[^/]"),
            '{' => {
                if let Some(end) = chars[index + 1..].iter().position(|c| *c == '}') {
                    let inner: String = chars[index + 1..index + 1 + end].iter().collect();
                    let alternatives: Vec<String> = inner.split(',').map(regex::escape).collect();
                    regex.push_str(&format!("(?:{})", alternatives.join("|")));
                    index += end + 2;
                    continue;
                }
                regex.push_str("\\{");
            }
            other => regex.push_str(&regex::escape(&other.to_string())),
        }
        index += 1;
    }
    regex.push('$');
    regex
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;
    use tempfile::tempdir;

    fn set_mtime(path: &Path, seconds_ago: u64) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(seconds_ago))
            .unwrap();
    }

    async fn glob(ctx: &ToolContext, input: Value) -> ToolOutcome {
        GlobTool.execute(&input, ctx).await
    }

    #[test]
    fn patterns_translate_like_the_original() {
        let m = GlobMatcher::new("**/*.rs").unwrap();
        assert!(m.is_match("a.rs", "a.rs"));
        assert!(m.is_match("src/deep/a.rs", "a.rs"));
        assert!(!m.is_match("a.rsx", "a.rsx"));

        let single = GlobMatcher::new("src/*.rs").unwrap();
        assert!(single.is_match("src/a.rs", "a.rs"));
        assert!(!single.is_match("src/x/a.rs", "a.rs"));

        let basename = GlobMatcher::new("*.{ts,tsx}").unwrap();
        assert!(basename.is_match("deep/er/a.tsx", "a.tsx"));
        assert!(!basename.is_match("deep/a.js", "a.js"));

        let leading = GlobMatcher::new("./src/?.rs").unwrap();
        assert!(leading.is_match("src/a.rs", "a.rs"));
        assert!(!leading.is_match("src/ab.rs", "ab.rs"));
    }

    #[tokio::test]
    async fn newest_first_then_path() {
        let dir = tempdir().unwrap();
        for (name, age) in [
            ("old.txt", 300),
            ("new.txt", 100),
            ("b.txt", 200),
            ("a.txt", 200),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, "x").unwrap();
            set_mtime(&path, age);
        }
        // 同一时刻的文件按路径排，需要完全相同的 mtime
        let reference = fs::metadata(dir.path().join("a.txt"))
            .unwrap()
            .modified()
            .unwrap();
        fs::File::options()
            .write(true)
            .open(dir.path().join("b.txt"))
            .unwrap()
            .set_modified(reference)
            .unwrap();
        let out = glob(&ToolContext::new(dir.path()), json!({"pattern": "*.txt"})).await;
        assert_eq!(out.output, "new.txt\na.txt\nb.txt\nold.txt");
    }

    #[tokio::test]
    async fn hidden_files_match_but_vcs_directories_do_not() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::create_dir_all(dir.path().join(".config")).unwrap();
        fs::create_dir_all(dir.path().join("target")).unwrap();
        fs::write(dir.path().join(".git/hook.txt"), "").unwrap();
        fs::write(dir.path().join(".config/c.txt"), "").unwrap();
        fs::write(dir.path().join(".gitignore"), "target\n").unwrap();
        fs::write(dir.path().join("target/t.txt"), "").unwrap();
        let out = glob(
            &ToolContext::new(dir.path()),
            json!({"pattern": "**/*.txt"}),
        )
        .await;
        let mut lines: Vec<_> = out.output.lines().collect();
        lines.sort();
        assert_eq!(lines, vec![".config/c.txt", "target/t.txt"]);
    }

    #[tokio::test]
    async fn no_match_is_a_success() {
        let dir = tempdir().unwrap();
        let out = glob(&ToolContext::new(dir.path()), json!({"pattern": "*.nope"})).await;
        assert!(out.ok);
        assert_eq!(out.output, "No files found");
    }

    #[tokio::test]
    async fn caps_at_100_with_the_notice() {
        let dir = tempdir().unwrap();
        for i in 0..101 {
            fs::write(dir.path().join(format!("f{i}.txt")), "").unwrap();
        }
        let out = glob(&ToolContext::new(dir.path()), json!({"pattern": "*.txt"})).await;
        assert_eq!(out.output.lines().count(), 101);
        assert!(out.output.ends_with(TRUNCATED_NOTICE));
    }

    #[tokio::test]
    async fn path_outside_cwd_shows_absolute_results() {
        let dir = tempdir().unwrap();
        let other = tempdir().unwrap();
        let file = other.path().join("x.txt");
        fs::write(&file, "").unwrap();
        let out = glob(
            &ToolContext::new(dir.path()),
            json!({"pattern": "*.txt", "path": other.path()}),
        )
        .await;
        assert_eq!(out.output, file.display().to_string());
    }

    #[tokio::test]
    async fn invalid_input_reports_original_messages() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("x.txt");
        fs::write(&file, "").unwrap();
        let ctx = ToolContext::new(dir.path());
        let empty = glob(&ctx, json!({"pattern": "  "})).await;
        assert_eq!(empty.output, "Glob pattern must not be empty");
        let not_dir = glob(&ctx, json!({"pattern": "*", "path": "x.txt"})).await;
        assert_eq!(
            not_dir.output,
            format!("Glob search path must be a directory: {}", file.display())
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn symlinks_are_not_listed() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("real.txt");
        fs::write(&real, "").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link.txt")).unwrap();
        let out = glob(&ToolContext::new(dir.path()), json!({"pattern": "*.txt"})).await;
        assert_eq!(out.output, "real.txt");
    }
}
