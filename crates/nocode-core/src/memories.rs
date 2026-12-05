//! 持久记忆（memories）：每项目独立的 markdown 记忆目录 + MEMORY.md 索引。
//!
//! 对齐原版 ZCode 的记忆机制：`<cli 数据目录>/memories/projects/<slug>-<hash>/memory/`
//! 下每条记忆一个 `.md`（frontmatter：name/description/metadata.type，
//! 旧文件的顶层 `type` 同样可读），`MEMORY.md` 为索引（一行一条），
//! 会话开始时作为指令公告的一部分进入历史；
//! agent 用 Write / Edit 维护这些文件（免确认见 `permission::memory_file`），
//! 设置页只列出文件、交给编辑器打开（[`list_project_memories`]）。
//!
//! 项目键与原版 `resolveProjectMemoryRoot` 一致：词法绝对路径（不解析符号链接）的
//! sha256 前 16 位，目录名由 basename 小写、非 `[a-z0-9._-]` 折叠为 `-` 后截断 48 位。

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use nocode_tools::read_state::ReadFileEntry;
use nocode_tools::text_io::{self, TextFile};
use regex::Regex;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::frontmatter;

/// 设置页记忆查看器里的一个文件（原版 `ProjectMemoryFileSummary`）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMemoryFile {
    pub name: String,
    pub path: PathBuf,
    /// `index`（MEMORY.md）或 `item`。
    pub kind: &'static str,
    pub size: u64,
    /// 修改时间，毫秒时间戳。
    pub updated_at: u64,
}

/// 一个工作区的记忆目录（原版 `ProjectMemoryWorkspaceSummary`）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMemoryWorkspace {
    /// 目录名 `<slug>-<hash>`。
    pub id: String,
    /// 去掉 `-<16 位十六进制>` 的 slug。
    pub label: String,
    pub updated_at: u64,
    pub files: Vec<ProjectMemoryFile>,
}

/// 项目的词法绝对路径（不解析符号链接）。
fn lexical_workspace(workspace: &Path) -> PathBuf {
    std::path::absolute(workspace).unwrap_or_else(|_| workspace.to_path_buf())
}

/// 原版目录名里的 slug：basename 小写、非法字符折叠、截断 48 位。
fn project_slug(workspace: &Path) -> String {
    let name = workspace
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lowered = name.to_lowercase();
    let mut slug = String::with_capacity(lowered.len());
    let mut in_gap = false;
    for c in lowered.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            slug.push(c);
            in_gap = false;
        } else if !in_gap {
            slug.push('-');
            in_gap = true;
        }
    }
    let slug = slug.trim_matches('-');
    let slug: String = slug.chars().take(48).collect();
    if slug.is_empty() {
        "project".to_string()
    } else {
        slug
    }
}

/// 项目记忆目录：`<cli 数据目录>/memories/projects/<slug>-<sha256 前16位>/memory/`。
pub fn project_memory_dir(workspace: &Path) -> PathBuf {
    let absolute = lexical_workspace(workspace);
    let key_source = {
        let text = absolute.to_string_lossy();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text.into_owned()
        }
    };
    let hash = Sha256::digest(key_source.as_bytes());
    let hash: String = hash.iter().take(8).map(|b| format!("{b:02x}")).collect();
    projects_root()
        .join(format!("{}-{hash}", project_slug(&absolute)))
        .join("memory")
}

/// 所有工作区记忆目录的父目录：`<cli 数据目录>/memories/projects`。
pub fn projects_root() -> PathBuf {
    nocode_providers::config::cli_data_dir()
        .join("memories")
        .join("projects")
}

/// `listProjectMemories`：每个工作区记忆目录顶层的 `.md`（MEMORY.md 在前），
/// 工作区按最近修改排序。根目录不存在给空表；根目录是符号链接时报错，
/// 跟随它会读到数据目录之外。工作区目录、`memory` 目录和文件是符号链接的一律跳过。
pub fn list_project_memories() -> std::io::Result<Vec<ProjectMemoryWorkspace>> {
    list_project_memories_in(&projects_root())
}

fn list_project_memories_in(root: &Path) -> std::io::Result<Vec<ProjectMemoryWorkspace>> {
    match std::fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(std::io::Error::other(format!(
                "Project Memory directory is not a regular directory: {}",
                root.display()
            )))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    let mut workspaces = Vec::new();
    for entry in std::fs::read_dir(root)?.flatten() {
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let memory_root = entry.path().join("memory");
        if !std::fs::symlink_metadata(&memory_root).is_ok_and(|metadata| metadata.is_dir()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&memory_root) else {
            continue;
        };
        let mut files: Vec<ProjectMemoryFile> = entries
            .flatten()
            .filter_map(|file| {
                let name = file.file_name().into_string().ok()?;
                if !name.ends_with(".md") || !file.file_type().ok()?.is_file() {
                    return None;
                }
                let metadata = std::fs::symlink_metadata(file.path()).ok()?;
                metadata.is_file().then(|| ProjectMemoryFile {
                    kind: if name == "MEMORY.md" { "index" } else { "item" },
                    size: metadata.len(),
                    updated_at: modified_ms(&metadata),
                    path: file.path(),
                    name,
                })
            })
            .collect();
        if files.is_empty() {
            continue;
        }
        files.sort_by(|a, b| {
            (a.kind != "index")
                .cmp(&(b.kind != "index"))
                .then_with(|| natural_cmp(&a.name, &b.name))
        });
        workspaces.push(ProjectMemoryWorkspace {
            label: workspace_label(&id),
            updated_at: files.iter().map(|file| file.updated_at).max().unwrap_or(0),
            id,
            files,
        });
    }
    workspaces.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| natural_cmp(&a.id, &b.id))
    });
    Ok(workspaces)
}

fn modified_ms(metadata: &std::fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// 近似 `localeCompare(…, "en")`：先不分大小写，再按原文。
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

/// `resolveWorkspaceLabel`：`/^(.*)-[a-f0-9]{16}$/i` 的前半段，空了就用原名。
fn workspace_label(id: &str) -> String {
    let split = id.len().saturating_sub(17);
    if id.len() >= 17 && id.is_char_boundary(split) {
        let (slug, suffix) = id.split_at(split);
        let hex = &suffix[1..];
        if suffix.starts_with('-') && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let slug = slug.trim();
            if !slug.is_empty() {
                return slug.to_string();
            }
        }
    }
    id.to_string()
}

/// 旧版 NoCode 的项目记忆目录（整条路径转义），只用于一次性迁移。
fn legacy_project_memory_dirs(workspace: &Path) -> Vec<PathBuf> {
    let canonical = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let key: String = canonical
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    vec![nocode_providers::config::data_dir()
        .join("memories")
        .join("projects")
        .join(&key)
        .join("memory")]
}

/// 返回项目记忆目录，并在首次使用时把旧目录里的 `.md` 复制过来（不覆盖已有文件）。
pub fn ensure_project_memory_dir(workspace: &Path) -> PathBuf {
    let dir = project_memory_dir(workspace);
    for legacy in legacy_project_memory_dirs(workspace) {
        if legacy != dir {
            migrate_markdown(&legacy, &dir);
        }
    }
    dir
}

/// 把 `from` 下的 `.md` 复制到 `to`；目标已存在的文件不覆盖。失败只告警。
fn migrate_markdown(from: &Path, to: &Path) {
    if !from.is_dir() {
        return;
    }
    if index_path(to).is_file() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(from) else {
        return;
    };
    let mut copied = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file()
            || !path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        let target = to.join(name);
        if target.exists() {
            continue;
        }
        if let Err(error) = std::fs::create_dir_all(to) {
            tracing::warn!("memory migrate dir {}: {error}", to.display());
            return;
        }
        match std::fs::copy(&path, &target) {
            Ok(_) => copied += 1,
            Err(error) => tracing::warn!("memory migrate {}: {error}", path.display()),
        }
    }
    if copied > 0 {
        tracing::info!(
            "migrated {copied} memory file(s) from {} to {}",
            from.display(),
            to.display()
        );
    }
}

/// 记忆目录里的索引文件名；指令公告注入它，压缩后的文件恢复排除它。
pub const MEMORY_INDEX_FILE_NAME: &str = "MEMORY.md";
const MEMORY_INDEX_LINE_LIMIT: usize = 200;
const MEMORY_INDEX_CHARACTER_LIMIT: usize = 25_000;
/// 被截掉的第一行的预览上限（含省略号）。
const OMITTED_LINE_PREVIEW_MAX_CHARS: usize = 80;
const OMITTED_LINE_PREVIEW_ELLIPSIS: char = '…';

fn index_path(dir: &Path) -> PathBuf {
    dir.join(MEMORY_INDEX_FILE_NAME)
}

/// 记忆类型：`metadata.type`，旧文件写在顶层。
pub(crate) fn memory_type(text: &str, entries: &[(String, String)]) -> Option<String> {
    frontmatter::nested(text, "metadata", "type")
        .or_else(|| frontmatter::get(entries, "type").map(str::to_string))
}

fn leading_frontmatter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\A---\s*\n.*?---\s*\n?").expect("valid regex"))
}

fn html_comment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<!--.*?-->").expect("valid regex"))
}

/// 代码围栏的开闭标记：(字符, 长度)。
fn code_fence(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let marker = trimmed.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let length = trimmed.chars().take_while(|c| *c == marker).count();
    (length >= 3).then_some((marker, length))
}

/// 只删顶层 HTML 注释块；列表、引用、段落内和代码块里的注释模型照常看到。
fn strip_top_level_html_comments(content: &str) -> String {
    if !content.contains("<!--") {
        return content.to_string();
    }
    let mut out = String::with_capacity(content.len());
    let mut fence: Option<(char, usize)> = None;
    let mut lines = content.split_inclusive('\n');
    while let Some(line) = lines.next() {
        if let Some((marker, length)) = fence {
            if code_fence(line).is_some_and(|(m, l)| m == marker && l >= length) {
                fence = None;
            }
            out.push_str(line);
            continue;
        }
        if let Some(opening) = code_fence(line) {
            fence = Some(opening);
            out.push_str(line);
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();
        if indent > 3 || !line.trim_start().starts_with("<!--") {
            out.push_str(line);
            continue;
        }
        let mut block = line.to_string();
        while !block.contains("-->") {
            match lines.next() {
                Some(next) => block.push_str(next),
                None => break,
            }
        }
        if !block.contains("-->") {
            out.push_str(&block);
            continue;
        }
        let without_comments = html_comment_re().replace_all(&block, "");
        if !without_comments.trim().is_empty() {
            out.push_str(&without_comments);
        }
    }
    out
}

fn format_bytes(value: usize) -> String {
    let one_decimal = |number: f64| {
        let text = format!("{number:.1}");
        text.strip_suffix(".0").map(str::to_string).unwrap_or(text)
    };
    let kilobytes = value as f64 / 1024.0;
    if kilobytes < 1.0 {
        return format!("{value} bytes");
    }
    if kilobytes < 1024.0 {
        return format!("{}KB", one_decimal(kilobytes));
    }
    let megabytes = kilobytes / 1024.0;
    if megabytes < 1024.0 {
        return format!("{}MB", one_decimal(megabytes));
    }
    format!("{}GB", one_decimal(megabytes / 1024.0))
}

/// 预览尽量停在词边界。
fn preview_omitted_line(line: &str) -> String {
    if line.chars().count() <= OMITTED_LINE_PREVIEW_MAX_CHARS {
        return line.to_string();
    }
    let prefix: String = line
        .chars()
        .take(OMITTED_LINE_PREVIEW_MAX_CHARS - 1)
        .collect();
    let words = prefix
        .rfind(char::is_whitespace)
        .map(|boundary| prefix[..boundary].trim_end())
        .unwrap_or_default();
    let kept = if words.chars().count() > OMITTED_LINE_PREVIEW_MAX_CHARS / 2 {
        words
    } else {
        prefix.trim_end()
    };
    format!("{kept}{OMITTED_LINE_PREVIEW_ELLIPSIS}")
}

/// 索引进入上下文前的形态：去掉 frontmatter 与顶层注释，超过 200 行或 25_000 字符时
/// 截断并附 WARNING 行。
pub fn format_project_memory_index_content(content: &str) -> String {
    let without_frontmatter = leading_frontmatter_re().replace(content, "");
    format_memory_index_content(&strip_top_level_html_comments(&without_frontmatter))
}

pub(crate) fn format_memory_index_content(content: &str) -> String {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = trimmed.split('\n').collect();
    let line_count = lines.len();
    let chars: Vec<char> = trimmed.chars().collect();
    let character_count = chars.len();
    let line_truncated = line_count > MEMORY_INDEX_LINE_LIMIT;
    let character_truncated = character_count > MEMORY_INDEX_CHARACTER_LIMIT;
    if !line_truncated && !character_truncated {
        return trimmed.to_string();
    }

    let mut kept = if line_truncated {
        lines[..MEMORY_INDEX_LINE_LIMIT].join("\n").chars().count()
    } else {
        character_count
    };
    if kept > MEMORY_INDEX_CHARACTER_LIMIT {
        let final_newline = chars[..=MEMORY_INDEX_CHARACTER_LIMIT]
            .iter()
            .rposition(|c| *c == '\n')
            .filter(|position| *position > 0);
        kept = final_newline.unwrap_or(MEMORY_INDEX_CHARACTER_LIMIT);
    }
    let truncated: String = chars[..kept].iter().collect();

    let size_description = match (line_truncated, character_truncated) {
        (false, true) => format!(
            "{} (limit: {}) — index entries are too long",
            format_bytes(character_count),
            format_bytes(MEMORY_INDEX_CHARACTER_LIMIT)
        ),
        (true, false) => format!("{line_count} lines (limit: {MEMORY_INDEX_LINE_LIMIT})"),
        _ => format!("{line_count} lines and {}", format_bytes(character_count)),
    };

    let retained_lines = if chars.get(kept) == Some(&'\n') {
        truncated.split('\n').count()
    } else {
        0
    };
    let omitted_line: String = chars
        .iter()
        .skip(kept + 1)
        .take_while(|c| **c != '\n')
        .collect();
    let preview = preview_omitted_line(omitted_line.trim());
    let omitted_description = if retained_lines == 0 {
        format!("everything after the first {kept} characters of line 1 was cut off")
    } else {
        let quoted = if preview.is_empty() {
            String::new()
        } else {
            format!(" (\"{preview}\")")
        };
        format!(
            "{} of {line_count} lines were cut off, starting at line {}{quoted}",
            line_count - retained_lines,
            retained_lines + 1
        )
    };
    format!(
        "{truncated}\n\n> WARNING: MEMORY.md is {size_description}. Only part of it was loaded: {omitted_description}. Keep index entries to one line under ~200 chars; move detail into topic files."
    )
}

/// MEMORY.md 原文与版本；缺失或不可读视为没有这个来源。
pub fn read_index_file(dir: &Path) -> Option<TextFile> {
    text_io::read_text_file(&index_path(dir)).ok()
}

/// MEMORY.md 进上下文后的读取记录（原版 `seededFromContext`）：模型在指令公告里看到了它，
/// 不必先 Read 就能 Edit。注入前去掉了 frontmatter、注释或截断过时只算部分视图；只差首尾
/// 空白不算（原版连这也算，以换行结尾的索引就总要先 Read）。没进上下文时没有记录。
pub fn index_read_entry(dir: &Path, file: &TextFile) -> Option<ReadFileEntry> {
    let shown = format_project_memory_index_content(&file.content);
    if shown.is_empty() {
        return None;
    }
    let partial = shown != file.content.trim();
    Some(ReadFileEntry::from_context(&index_path(dir), file, partial))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        (dir, ws)
    }

    #[test]
    fn catalog_lists_top_level_markdown_with_the_index_first() {
        let _data = crate::test_env::DataDir::new();
        let (guard, base) = temp_workspace();
        let ws = base.join("My Repo");
        std::fs::create_dir_all(&ws).unwrap();
        assert!(list_project_memories().unwrap().is_empty(), "no root yet");

        let dir = ensure_project_memory_dir(&ws);
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        for name in ["b.md", "MEMORY.md", "A.md", "notes.txt", "nested/c.md"] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        // 没有 .md 的工作区不出现
        let empty = projects_root()
            .join("empty-0123456789abcdef")
            .join("memory");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(empty.join("readme.txt"), "x").unwrap();
        #[cfg(unix)]
        {
            let elsewhere = base.join("elsewhere").join("memory");
            std::fs::create_dir_all(&elsewhere).unwrap();
            std::fs::write(elsewhere.join("leak.md"), "x").unwrap();
            std::os::unix::fs::symlink(
                base.join("elsewhere"),
                projects_root().join("link-0123456789abcdef"),
            )
            .unwrap();
            std::os::unix::fs::symlink(dir.join("A.md"), dir.join("alias.md")).unwrap();
        }

        let catalog = list_project_memories().unwrap();
        assert_eq!(catalog.len(), 1, "{catalog:?}");
        let workspace = &catalog[0];
        assert_eq!(workspace.label, "my-repo");
        assert_eq!(
            dir.parent().unwrap().file_name().unwrap().to_str().unwrap(),
            workspace.id
        );
        let names: Vec<&str> = workspace.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["MEMORY.md", "A.md", "b.md"]);
        assert_eq!(workspace.files[0].kind, "index");
        assert_eq!(workspace.files[1].kind, "item");
        assert_eq!(workspace.files[1].size, 1);
        assert_eq!(
            workspace.updated_at,
            workspace.files.iter().map(|f| f.updated_at).max().unwrap()
        );
        drop(guard);
    }

    #[cfg(unix)]
    #[test]
    fn catalog_refuses_a_symlinked_root() {
        let base = tempfile::tempdir().unwrap();
        let real = base.path().join("real");
        std::fs::create_dir_all(real.join("w-0123456789abcdef").join("memory")).unwrap();
        let link = base.path().join("projects");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(list_project_memories_in(&link).is_err());
        assert!(list_project_memories_in(&real).unwrap().is_empty());
        assert!(list_project_memories_in(&base.path().join("missing"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn workspace_labels_drop_the_hash_suffix() {
        assert_eq!(workspace_label("nocode-0123456789abcdef"), "nocode");
        assert_eq!(workspace_label("a-b-0123456789ABCDEF"), "a-b");
        assert_eq!(workspace_label("-0123456789abcdef"), "-0123456789abcdef");
        assert_eq!(workspace_label("plain"), "plain");
        assert_eq!(workspace_label("x-0123456789abcdeg"), "x-0123456789abcdeg");
        assert_eq!(workspace_label("项目-0123456789abcdef"), "项目");
    }

    #[test]
    fn project_key_sanitizes_path() {
        let (guard, ws) = temp_workspace();
        std::fs::create_dir_all(&ws).unwrap();
        let canonical = ws.canonicalize().unwrap();
        let dir = project_memory_dir(&canonical);
        let key = dir.parent().unwrap().file_name().unwrap().to_str().unwrap();
        assert!(
            !key.contains('/'),
            "sanitized key must not contain slashes: {key}"
        );
        assert!(key.contains("ws"), "key keeps last segment: {key}");
        drop(guard);
    }

    #[test]
    fn index_format_strips_frontmatter_and_top_level_comments() {
        let content = "---\ntitle: x\n---\n<!-- drafts -->\n- [A](a.md) — hook\n- item <!-- kept -->\n```\n<!-- in code -->\n```\n";
        let formatted = format_project_memory_index_content(content);
        assert_eq!(
            formatted,
            "- [A](a.md) — hook\n- item <!-- kept -->\n```\n<!-- in code -->\n```"
        );
    }

    #[test]
    fn multiline_comment_block_is_removed_with_trailing_text_kept() {
        let content = "<!-- one\ntwo --> tail\n- entry\n";
        assert_eq!(
            format_project_memory_index_content(content),
            "tail\n- entry"
        );
    }

    #[test]
    fn index_within_limits_is_unchanged() {
        assert_eq!(
            format_project_memory_index_content("  - a\n- b\n"),
            "- a\n- b"
        );
        assert_eq!(format_project_memory_index_content(" \n "), "");
    }

    #[test]
    fn the_index_counts_as_read_unless_the_context_rewrote_it() {
        let dir = tempfile::tempdir().unwrap();
        let entry = |content: &str| {
            std::fs::write(index_path(dir.path()), content).unwrap();
            index_read_entry(dir.path(), &read_index_file(dir.path()).unwrap())
        };
        // trim 掉的结尾换行不算改写：模型看到了全部内容
        let plain = entry("- [A](a.md) — hook\n").unwrap();
        assert!(!plain.is_partial_view);
        assert_eq!(plain.content, "- [A](a.md) — hook\n");
        assert_eq!(plain.path, index_path(dir.path()).to_string_lossy());
        assert_eq!(
            plain.tool.as_deref(),
            Some(nocode_tools::read_state::CONTEXT_SOURCE)
        );
        assert!(entry("---\ntitle: x\n---\n- a\n").unwrap().is_partial_view);
        let long: String = (1..=205).map(|i| format!("- line {i}\n")).collect();
        assert!(entry(&long).unwrap().is_partial_view);
        assert!(entry(" \n ").is_none());
    }

    #[test]
    fn too_many_lines_are_cut_with_a_warning() {
        let content: String = (1..=205).map(|i| format!("- line {i}\n")).collect();
        let formatted = format_project_memory_index_content(&content);
        assert!(formatted.contains("- line 200\n\n> WARNING: MEMORY.md is 205 lines (limit: 200). Only part of it was loaded: 5 of 205 lines were cut off, starting at line 201 (\"- line 201\"). Keep index entries to one line under ~200 chars; move detail into topic files."), "{}", &formatted[formatted.len() - 260..]);
        assert!(!formatted.contains("- line 201\n"));
    }

    #[test]
    fn long_single_line_reports_the_character_cut() {
        let formatted = format_project_memory_index_content(&"x".repeat(30_000));
        assert!(formatted.contains("> WARNING: MEMORY.md is 29.3KB (limit: 24.4KB) — index entries are too long. Only part of it was loaded: everything after the first 25000 characters of line 1 was cut off."), "{}", &formatted[formatted.len() - 240..]);
    }

    #[test]
    fn long_lines_cut_at_a_line_boundary() {
        let line = "y".repeat(1_000);
        let content: String = (0..40).map(|_| format!("{line}\n")).collect();
        let formatted = format_project_memory_index_content(&content);
        assert!(
            formatted.contains("16 of 40 lines were cut off, starting at line 25"),
            "{}",
            &formatted[formatted.len() - 300..]
        );
    }

    #[test]
    fn long_omitted_line_preview_stops_at_a_word() {
        let line = format!("{} {}", "word ".repeat(30).trim_end(), "z".repeat(40));
        let preview = preview_omitted_line(&line);
        assert!(preview.ends_with("word…"), "{preview}");
        assert!(preview.chars().count() <= 80);
    }
}
