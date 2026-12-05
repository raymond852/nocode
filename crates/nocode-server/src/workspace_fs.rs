//! 工作区文件服务：@ 提及候选 + 文本/图片预览。
//!
//! HTTP 契约（走现有 auth layer）：
//! - `GET /api/workspace/files?workspace=&q=&limit=20`
//!   → `{"entries":[{"path":"相对路径","is_dir":bool}]}` —— 遍历整个工作区（最多 20 万项；
//!   跳隐藏文件、内置忽略的目录和编译产物，`.gitignore` 语法：含 `.gitignore` / `.nocodeignore`），
//!   按匹配质量排序。遍历结果按工作区缓存，见 [`cached_entries`]。
//! - `GET /api/workspace/tree?workspace=&dir=`
//!   → `{"entries":[{"name","path","is_dir"}]}` —— 列一层目录，文件树懒加载。
//! - `GET /api/workspace/file?workspace=&path=&offset=&length=`
//!   → 文本 `{"kind":"text","content","offset","total"}`（单次 ≤256KB）
//!   或图片（png/jpg/jpeg/gif/webp ≤10MB）`{"kind":"image","mime","data_base64"}`；
//!   非 UTF-8 → `{"kind":"binary","total"}`。
//!   相对路径按 workspace 解析，canonicalize 后必须仍在 workspace 内，越界 → 403；
//!   绝对路径不限工作区（工具卡片、文件链接传的是模型读写的原始路径）。
//! - `POST /api/workspace/attach?workspace=&name=`
//!   原始字节写 `<workspace>/.nocode/attachments/<ts>-<name>`（≤10MB），
//!   → `{"ok":true,"path":".nocode/attachments/…","size":N}`，供 @ 引用。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use serde_json::json;

use crate::AppState;

/// 单次文本读取上限。
const MAX_TEXT_CHUNK: usize = 256 * 1024;
/// 图片大小上限。
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
/// 附件上传上限（与图片一致）。
const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
/// 搜索遍历的安全上限：再大的仓库也不至于把内存撑爆。
const MAX_ENTRIES: usize = 200_000;
/// 没在递归监听的工作区，缓存过这么久重新遍历。
const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(60);
/// 最多缓存几个工作区的遍历结果。
const MAX_CACHED: usize = 4;

/// 文件树、搜索都不进，改动也不触发刷新的目录（原版内置忽略表，再加 `target`、`dist`、`build`），不分大小写。
/// 隐藏目录另行按 `.` 前缀判定。
const SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "bower_components",
    "jspm_packages",
    "__pycache__",
    "site-packages",
    "venv",
    "coverage",
    "htmlcov",
    "lcov-report",
    "cmakefiles",
    "pods",
    "deriveddata",
    "storybook-static",
    "playwright-report",
    "test-results",
    "allure-results",
    "allure-report",
    "cdk.out",
    "eggs",
    "pip-wheel-metadata",
    "wheels",
    "target",
    "dist",
    "build",
];
const SKIP_DIR_PREFIXES: &[&str] = &["cmake-build-", "bazel-"];
const SKIP_DIR_SUFFIXES: &[&str] = &[".egg-info", ".dist-info"];
/// 不进搜索结果的文件（原版 shouldSkipFile）；`.env`、`.env.*` 另判。文件树照常显示。
const SKIP_SEARCH_FILES: &[&str] = &["coverage.out", "lcov.info"];
const SKIP_SEARCH_EXTENSIONS: &[&str] = &[
    "a",
    "aar",
    "beam",
    "class",
    "dll",
    "dylib",
    "ear",
    "exe",
    "gcda",
    "gcno",
    "gem",
    "hi",
    "idb",
    "ilk",
    "jar",
    "lib",
    "node",
    "nupkg",
    "o",
    "obj",
    "pdb",
    "profdata",
    "profraw",
    "pyc",
    "pyo",
    "rlib",
    "so",
    "tsbuildinfo",
    "war",
];

fn starts_with_ignore_case(name: &str, prefix: &str) -> bool {
    name.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn ends_with_ignore_case(name: &str, suffix: &str) -> bool {
    name.len() >= suffix.len()
        && name.as_bytes()[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

/// 内置忽略的目录名（原版 shouldSkipDirectory）。
pub(crate) fn skip_dir(name: &str) -> bool {
    SKIP_DIRS.iter().any(|dir| name.eq_ignore_ascii_case(dir))
        || SKIP_DIR_PREFIXES
            .iter()
            .any(|prefix| starts_with_ignore_case(name, prefix))
        || SKIP_DIR_SUFFIXES
            .iter()
            .any(|suffix| ends_with_ignore_case(name, suffix))
}

/// 搜索时跳过的文件名。
fn skip_search_file(name: &str) -> bool {
    name.eq_ignore_ascii_case(".env")
        || starts_with_ignore_case(name, ".env.")
        || SKIP_SEARCH_FILES
            .iter()
            .any(|file| name.eq_ignore_ascii_case(file))
        || Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                SKIP_SEARCH_EXTENSIONS
                    .iter()
                    .any(|skip| ext.eq_ignore_ascii_case(skip))
            })
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct FsEntry {
    pub path: String,
    pub is_dir: bool,
}

/// 忽略文件的修改时间和大小：变了就重新遍历。
type IgnoreSignature = [Option<(Option<std::time::SystemTime>, u64)>; 3];

struct CacheEntry {
    built: std::time::Instant,
    used: std::time::Instant,
    signature: IgnoreSignature,
    /// 同时来的几次搜索共用一次遍历。
    entries: Arc<tokio::sync::OnceCell<Arc<Vec<FsEntry>>>>,
}

impl CacheEntry {
    fn new(now: std::time::Instant, signature: IgnoreSignature) -> Self {
        Self {
            built: now,
            used: now,
            signature,
            entries: Arc::default(),
        }
    }
}

fn cache() -> &'static Mutex<HashMap<PathBuf, CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 监听到这个工作区有改动：下次搜索重新遍历。
pub(crate) fn invalidate(root: &Path) {
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(root);
}

fn ignore_signature(root: &Path) -> IgnoreSignature {
    [".gitignore", ".nocodeignore", ".git/info/exclude"].map(|name| {
        std::fs::metadata(root.join(name))
            .ok()
            .map(|meta| (meta.modified().ok(), meta.len()))
    })
}

/// workspace → 允许列表（canonical 比较）；不允许返回 None。
pub(crate) fn resolve_allowed(state: &AppState, w: &str) -> Option<PathBuf> {
    let p = PathBuf::from(w);
    if !p.is_dir() {
        return None;
    }
    let canonical = p.canonicalize().unwrap_or(p);
    // 白名单是 std RwLock（临界区无 await，跨同步/异步上下文都可读）
    let list = state.workspaces.read().unwrap_or_else(|e| e.into_inner());
    list.iter()
        .find(|a| PathBuf::from(a) == canonical)
        .map(|_| canonical)
}

fn walk_workspace(root: &Path) -> Vec<FsEntry> {
    let mut out: Vec<FsEntry> = Vec::new();
    for entry in workspace_walker(root).build().flatten() {
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        let rel = rel.to_string_lossy().to_string();
        if rel.is_empty() {
            continue;
        }
        let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
        if !is_dir && skip_search_file(&entry.file_name().to_string_lossy()) {
            continue;
        }
        if out.len() >= MAX_ENTRIES {
            break;
        }
        out.push(FsEntry { is_dir, path: rel });
    }
    out
}

/// 遍历规则：`.gitignore` 语法（含 `.nocodeignore`），隐藏文件和内置忽略的目录始终跳过。
/// 只认工作区以内的忽略文件：上层目录的 `.gitignore`（比如家目录里写着 `*` 的）不能把整个工作区藏掉。
fn workspace_walker(root: &Path) -> ignore::WalkBuilder {
    let mut walker = ignore::WalkBuilder::new(root);
    walker
        .require_git(false)
        .parents(false)
        .add_custom_ignore_filename(".nocodeignore")
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(|entry| {
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            !(is_dir && skip_dir(&entry.file_name().to_string_lossy()))
        });
    walker
}

/// 工作区的遍历结果。一直用到监听报告改动（[`invalidate`]）或者忽略文件变了；
/// 没在递归监听时（`watched` 为假：Linux，或者没有窗口开着这个工作区）另外 60 秒过期。
/// 最多留 4 个工作区，挤掉最久没用的。
async fn cached_entries(root: &Path, watched: bool) -> Arc<Vec<FsEntry>> {
    let signature = ignore_signature(root);
    let cell = {
        let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        let entry = cache
            .entry(root.to_path_buf())
            .or_insert_with(|| CacheEntry::new(now, signature));
        if entry.signature != signature || (!watched && entry.built.elapsed() >= CACHE_TTL) {
            *entry = CacheEntry::new(now, signature);
        }
        entry.used = now;
        let cell = entry.entries.clone();
        while cache.len() > MAX_CACHED {
            let Some(oldest) = cache
                .iter()
                .filter(|(key, _)| key.as_path() != root)
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            cache.remove(&oldest);
        }
        cell
    };
    let root = root.to_path_buf();
    cell.get_or_init(|| async move {
        let walked = tokio::task::spawn_blocking(move || walk_workspace(&root)).await;
        Arc::new(walked.unwrap_or_default())
    })
    .await
    .clone()
}

/// 匹配等级（小者优先）：文件名相等 < 前缀 < 文件名包含 < 路径包含 < 子序列。不匹配返回 None。
fn match_rank(path: &str, query: &str) -> Option<u8> {
    if query.is_empty() {
        return Some(0);
    }
    let lower = path.to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    if name == query {
        Some(0)
    } else if name.starts_with(query) {
        Some(1)
    } else if name.contains(query) {
        Some(2)
    } else if lower.contains(query) {
        Some(3)
    } else {
        let mut chars = lower.chars();
        query.chars().all(|c| chars.any(|p| p == c)).then_some(4)
    }
}

/// GET /api/workspace/tree?workspace=&dir= —— 列一层目录（文件树懒加载）。
/// 遵守忽略规则；目录在前，同类按名称不分大小写排序。
pub(crate) async fn tree(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(ws) = q
        .get("workspace")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return (StatusCode::BAD_REQUEST, "workspace required").into_response();
    };
    let Some(canonical) = resolve_allowed(&state, ws) else {
        return (StatusCode::BAD_REQUEST, "workspace not allowed").into_response();
    };
    let rel = q
        .get("dir")
        .map(|s| s.trim().trim_matches('/'))
        .unwrap_or_default();
    let unsafe_part = Path::new(rel)
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)));
    if unsafe_part {
        return (StatusCode::BAD_REQUEST, "invalid dir").into_response();
    }
    let dir = canonical.join(rel);
    let inside = dir
        .canonicalize()
        .is_ok_and(|d| d.starts_with(&canonical) && d.is_dir());
    if !inside {
        return (StatusCode::NOT_FOUND, "directory not found").into_response();
    }
    let mut entries: Vec<(bool, String, String)> = workspace_walker(&dir)
        .max_depth(Some(1))
        .build()
        .flatten()
        .filter(|entry| entry.depth() == 1)
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            (entry.path().is_dir(), name, path)
        })
        .collect();
    entries.sort_by_key(|(is_dir, name, _)| (!*is_dir, name.to_lowercase()));
    let rows: Vec<serde_json::Value> = entries
        .into_iter()
        .map(|(is_dir, name, path)| json!({"name": name, "path": path, "is_dir": is_dir}))
        .collect();
    (
        [(header::CONTENT_TYPE, "application/json")],
        json!({ "entries": rows }).to_string(),
    )
        .into_response()
}

/// GET /api/workspace/files —— 文件搜索与 @ 提及候选（按匹配质量排序）。
pub(crate) async fn files(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(ws) = q
        .get("workspace")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return (StatusCode::BAD_REQUEST, "workspace required").into_response();
    };
    let Some(canonical) = resolve_allowed(&state, ws) else {
        return (StatusCode::BAD_REQUEST, "workspace not allowed").into_response();
    };
    let query = q.get("q").map(|s| s.to_lowercase()).unwrap_or_default();
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 200);

    let watched = state.watchers.watching_recursively(&canonical);
    let all = cached_entries(&canonical, watched).await;
    let mut matched: Vec<(u8, &FsEntry)> = all
        .iter()
        .filter_map(|e| Some((match_rank(&e.path, &query)?, e)))
        .collect();
    // 匹配质量优先，其次浅层，同层按路径字典序
    matched.sort_by_key(|(rank, e)| (*rank, e.path.matches('/').count(), e.path.clone()));
    matched.truncate(limit);
    let matched: Vec<&FsEntry> = matched.into_iter().map(|(_, e)| e).collect();
    let entries: Vec<serde_json::Value> = matched
        .iter()
        .map(|e| json!({"path": e.path, "is_dir": e.is_dir}))
        .collect();
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&json!({ "entries": entries })).unwrap_or_default(),
    )
        .into_response()
}

/// 附件文件名安全化：只取 basename，只保留字母/数字/`.`/`-`/`_`/空格。
fn attachment_name(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment");
    let mut out: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '-'
            }
        })
        .collect();
    while out.starts_with('.') {
        out.remove(0);
    }
    let trimmed = out.trim().to_string();
    if trimmed.is_empty() {
        "attachment".to_string()
    } else {
        trimmed.chars().take(120).collect()
    }
}

/// POST /api/workspace/attach —— 原始字节附件写入工作区 `.nocode/attachments`。
pub(crate) async fn attach(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(ws) = q
        .get("workspace")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return (StatusCode::BAD_REQUEST, "workspace required").into_response();
    };
    let Some(canonical) = resolve_allowed(&state, ws) else {
        return (StatusCode::BAD_REQUEST, "workspace not allowed").into_response();
    };
    if body.is_empty() {
        return (StatusCode::BAD_REQUEST, "empty attachment").into_response();
    }
    if body.len() > MAX_ATTACHMENT_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "attachment too large (max 10MB)",
        )
            .into_response();
    }
    let name = attachment_name(q.get("name").map(String::as_str).unwrap_or("attachment"));
    let dir = canonical.join(".nocode").join("attachments");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("mkdir: {e}")).into_response();
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut filename = format!("{stamp}-{name}");
    let mut n = 1;
    while dir.join(&filename).exists() {
        filename = format!("{stamp}-{n}-{name}");
        n += 1;
    }
    let path = dir.join(&filename);
    if let Err(e) = std::fs::write(&path, &body) {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("write: {e}")).into_response();
    }
    let rel = format!(".nocode/attachments/{filename}");
    (
        [(header::CONTENT_TYPE, "application/json")],
        json!({"ok": true, "path": rel, "size": body.len()}).to_string(),
    )
        .into_response()
}

fn image_mime(ext: &str) -> Option<&'static str> {
    match ext {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// GET /api/workspace/file —— 文本（分页）/ 图片（base64）预览。
pub(crate) async fn file(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(requested) = q.get("path").map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "path required").into_response();
    };
    let requested = Path::new(requested);
    let file_canon = if requested.is_absolute() {
        // 工具卡片、消息里的文件链接传的是模型 Read/Edit 的原始路径，常在所有工作区
        // 之外（/tmp 下的截图等）。原版查看器也按原路径直接读；能调这个接口就能开
        // 终端，工作区在这里不是安全边界。
        let Ok(path) = requested.canonicalize() else {
            return (StatusCode::NOT_FOUND, "file not found").into_response();
        };
        path
    } else {
        let Some(ws) = q
            .get("workspace")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        else {
            return (StatusCode::BAD_REQUEST, "workspace required").into_response();
        };
        let Some(canonical) = resolve_allowed(&state, ws) else {
            return (StatusCode::BAD_REQUEST, "workspace not allowed").into_response();
        };
        // 相对路径只在工作区内解析：拒绝 `..`，软链指出去也算越界
        if requested
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return (StatusCode::FORBIDDEN, "path escapes workspace").into_response();
        }
        let Ok(path) = canonical.join(requested).canonicalize() else {
            return (StatusCode::NOT_FOUND, "file not found").into_response();
        };
        if !path.starts_with(&canonical) {
            return (StatusCode::FORBIDDEN, "path escapes workspace").into_response();
        }
        path
    };
    if !file_canon.is_file() {
        return (StatusCode::BAD_REQUEST, "not a file").into_response();
    }

    let Ok(meta) = std::fs::metadata(&file_canon) else {
        return (StatusCode::NOT_FOUND, "file not found").into_response();
    };
    let total = meta.len() as usize;

    // 图片：整文件 base64
    let ext = file_canon
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if let Some(mime) = image_mime(&ext) {
        if total as u64 > MAX_IMAGE_BYTES {
            return (StatusCode::PAYLOAD_TOO_LARGE, "image too large").into_response();
        }
        let Ok(bytes) = std::fs::read(&file_canon) else {
            return (StatusCode::NOT_FOUND, "file not found").into_response();
        };
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        return (
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_string(&json!({
                "kind": "image",
                "mime": mime,
                "data_base64": data,
            }))
            .unwrap_or_default(),
        )
            .into_response();
    }

    // 文本：offset/length 分页，单次 ≤256KB
    let offset = q
        .get("offset")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0)
        .min(total);
    let length = q
        .get("length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(MAX_TEXT_CHUNK)
        .min(MAX_TEXT_CHUNK);
    let Ok(bytes) = std::fs::read(&file_canon) else {
        return (StatusCode::NOT_FOUND, "file not found").into_response();
    };
    let end = (offset + length).min(total);
    let slice = bytes.get(offset..end).unwrap_or(&[]);
    match utf8_prefix(slice, end < total) {
        Some(text) => (
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_string(&json!({
                "kind": "text",
                "content": text,
                "offset": offset,
                "next_offset": offset + text.len(),
                "total": total,
            }))
            .unwrap_or_default(),
        )
            .into_response(),
        None => (
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_string(&json!({ "kind": "binary", "total": total })).unwrap_or_default(),
        )
            .into_response(),
    }
}

/// 分页边界可能切开多字节字符：文件未读完时退回到最后一个完整字符，下一页从那里接着读。
fn utf8_prefix(slice: &[u8], truncated: bool) -> Option<&str> {
    match std::str::from_utf8(slice) {
        Ok(text) => Some(text),
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&slice[..e.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_boundary_inside_a_character_backs_off_only_when_more_follows() {
        let text = "ab中".as_bytes();
        // 切在「中」中间：还有下文时退回，文件真的到头则是坏字节
        assert_eq!(utf8_prefix(&text[..3], true), Some("ab"));
        assert_eq!(utf8_prefix(&text[..3], false), None);
        assert_eq!(utf8_prefix(text, false), Some("ab中"));
        assert_eq!(utf8_prefix(&[b'a', 0xff, b'b'], true), None);
    }

    fn write(p: &Path, content: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    #[test]
    fn rank_prefers_file_name_over_path_over_subsequence() {
        assert_eq!(match_rank("src/main.rs", "main.rs"), Some(0));
        assert_eq!(match_rank("src/main.rs", "mai"), Some(1));
        assert_eq!(match_rank("src/domain.rs", "main"), Some(2));
        assert_eq!(match_rank("src/main.rs", "src/m"), Some(3));
        assert_eq!(match_rank("src/main.rs", "smr"), Some(4));
        assert_eq!(match_rank("src/main.rs", "xyz"), None);
    }

    #[test]
    fn walk_honours_gitignore_syntax() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join(".gitignore"), "*.log\n/generated/\n");
        write(&dir.path().join("keep.rs"), "");
        write(&dir.path().join("trace.log"), "");
        write(&dir.path().join("generated/out.rs"), "");
        let paths: Vec<String> = walk_workspace(dir.path())
            .into_iter()
            .map(|e| e.path)
            .collect();
        assert_eq!(paths, vec!["keep.rs".to_string()]);
    }

    #[test]
    fn ignore_files_above_the_workspace_do_not_apply() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join(".gitignore"), "*\n");
        write(&dir.path().join("project/.gitignore"), "*.log\n");
        write(&dir.path().join("project/keep.rs"), "");
        write(&dir.path().join("project/trace.log"), "");
        let paths: Vec<String> = walk_workspace(&dir.path().join("project"))
            .into_iter()
            .map(|e| e.path)
            .collect();
        assert_eq!(paths, vec!["keep.rs".to_string()]);
    }

    #[test]
    fn walk_skips_hidden_and_skip_dirs_and_respects_nocodeignore() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("src/main.rs"), "fn main() {}");
        write(&dir.path().join("node_modules/x.js"), "x");
        write(&dir.path().join(".git/config"), "git");
        write(&dir.path().join(".hidden/f"), "h");
        write(&dir.path().join("vendor/lib.rs"), "v");
        write(&dir.path().join(".nocodeignore"), "# 注释\nvendor\n");
        let entries = walk_workspace(dir.path());
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"src/main.rs"));
        assert!(paths.contains(&"src"));
        assert!(!paths.iter().any(|p| p.contains("node_modules")));
        assert!(!paths.iter().any(|p| p.contains(".git")));
        assert!(!paths.iter().any(|p| p.contains(".hidden")));
        assert!(!paths.iter().any(|p| p.contains("vendor")));
    }

    #[test]
    fn built_in_skip_lists_match_the_original_case_insensitively() {
        for name in [
            "node_modules",
            "Pods",
            "DerivedData",
            "CMakeFiles",
            "cmake-build-debug",
            "bazel-out",
            "pkg.egg-info",
            "numpy-1.0.dist-info",
            "target",
        ] {
            assert!(skip_dir(name), "{name}");
        }
        for name in ["src", "cmake", "bazel", "egg-info-notes", "builds", "中文"] {
            assert!(!skip_dir(name), "{name}");
        }
        for name in [
            ".env",
            ".ENV.local",
            "coverage.out",
            "lcov.info",
            "a.PYC",
            "lib.so",
            "x.o",
        ] {
            assert!(skip_search_file(name), "{name}");
        }
        for name in [".envrc", "env.rs", "main.rs", "Makefile", "so", "中文.md"] {
            assert!(!skip_search_file(name), "{name}");
        }
    }

    #[test]
    fn search_walk_has_no_depth_limit_and_skips_build_products() {
        let dir = tempfile::tempdir().unwrap();
        let deep = "a/b/c/d/e/f/g/h/i/j/deep.rs";
        write(&dir.path().join(deep), "");
        write(&dir.path().join("cache.pyc"), "");
        write(&dir.path().join("Pods/Lib/a.m"), "");
        write(&dir.path().join("cmake-build-x/main.o"), "");
        let paths: Vec<String> = walk_workspace(dir.path())
            .into_iter()
            .map(|e| e.path)
            .collect();
        assert!(paths.contains(&deep.to_string()));
        assert!(!paths
            .iter()
            .any(|p| p.ends_with(".pyc") || p.starts_with("Pods") || p.starts_with("cmake-build")));
    }

    /// 缓存是全局的：只在这一个测试里用，免得并行的测试互相挤掉。
    #[tokio::test]
    async fn search_cache_lasts_until_invalidated_and_keeps_four_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root.join("a.rs"), "");
        let names = |entries: Arc<Vec<FsEntry>>| -> Vec<String> {
            entries.iter().map(|e| e.path.clone()).collect()
        };
        assert_eq!(names(cached_entries(&root, true).await), ["a.rs"]);
        // 递归监听着：没有事件就一直用缓存
        write(&root.join("b.rs"), "");
        assert_eq!(names(cached_entries(&root, true).await), ["a.rs"]);
        invalidate(&root);
        assert_eq!(names(cached_entries(&root, true).await), ["a.rs", "b.rs"]);
        // 忽略文件变了也重新遍历
        write(&root.join(".gitignore"), "b.rs\n");
        assert_eq!(names(cached_entries(&root, true).await), ["a.rs"]);

        let others: Vec<tempfile::TempDir> = (0..MAX_CACHED)
            .map(|_| tempfile::tempdir().unwrap())
            .collect();
        for other in &others {
            cached_entries(&other.path().canonicalize().unwrap(), true).await;
        }
        let cache = cache().lock().unwrap_or_else(|e| e.into_inner());
        assert!(!cache.contains_key(&root));
        assert!(cache.len() <= MAX_CACHED);
    }
}
