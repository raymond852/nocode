//! 会话接口：列表（合并总线实时状态）、元数据、转录、删除，以及「未读」标记。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use nocode_core::proto::{read_transcript, HubEvent, SessionHub};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;

use crate::{session_meta, AppState};

/// 预览只看转录开头：首条用户消息总在这里面。
const PREVIEW_SCAN_BYTES: usize = 64 * 1024;
const PREVIEW_CHARS: usize = 60;

fn json_response(value: &Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

/// 划词辅助对话随父会话存在：不进列表和搜索，删父会话时一起删。
fn is_side_chat(meta: &nocode_core::session::SessionMeta) -> bool {
    meta.task_type.as_deref() == Some(nocode_core::session::TASK_TYPE_SELECTION_SIDE_CHAT)
}

/// 没人看着的会话跑完时标记未读：连接不一定在，标记必须在服务端做。
pub(crate) fn spawn_unread_tracker(hub: &SessionHub) {
    let mut events = hub.subscribe_events();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(HubEvent::TurnFinished {
                    session_id,
                    viewers: 0,
                    ..
                }) => {
                    let _ = session_meta::apply_patch(&session_id, &json!({"unread": true}));
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    });
}

/// core 写的标题转给侧栏；用户改过名的会话列表显示的是 sidecar 里的名字，不转。
pub(crate) fn spawn_title_relay(hub: &SessionHub) {
    let mut events = hub.subscribe_events();
    let hub = hub.clone();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(HubEvent::TitleChanged {
                    session_id,
                    title,
                    previous_title,
                    source,
                }) => {
                    let renamed = session_meta::get(&session_id).is_some_and(|e| e.title.is_some());
                    if !renamed {
                        let update = nocode_protocol::SessionTitleUpdated {
                            title,
                            previous_title,
                            source: source.to_string(),
                        };
                        hub.notify_title(&session_id, &update);
                    }
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    });
}

/// 给系统通知用的任务标题：自定义标题优先，其次会话标题副本，最后首条用户消息。
pub fn session_title(id: &str) -> Option<String> {
    if !session_meta::valid_session_id(id) {
        return None;
    }
    session_meta::get(id)
        .and_then(|entry| entry.title)
        .or_else(|| nocode_core::session::Session::read_meta(id).and_then(|meta| meta.title))
        .or_else(|| session_preview(id))
}

/// 首条用户消息的第一行。只扫文件开头，首轮之后内容不变，按 id 缓存。
fn session_preview(id: &str) -> Option<String> {
    session_preview_in(&nocode_core::session::sessions_dir(), id)
}

fn session_preview_in(dir: &std::path::Path, id: &str) -> Option<String> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().unwrap_or_else(|p| p.into_inner()).get(id) {
        return Some(hit.clone());
    }
    let path = dir.join(format!("{id}.jsonl"));
    let mut buffer = vec![0u8; PREVIEW_SCAN_BYTES];
    let read = {
        use std::io::Read as _;
        std::fs::File::open(path).ok()?.read(&mut buffer).ok()?
    };
    let text = String::from_utf8_lossy(&buffer[..read]);
    let preview = text.lines().find_map(preview_of_line)?;
    cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(id.to_string(), preview.clone());
    Some(preview)
}

/// 单条转录记录 → 首条用户消息的第一行。图片附件会把首条消息行撑到几十 KB
/// 甚至更大，扫描窗口截断时整行 JSON 解析不了，退回原始内容里找文本块。
fn preview_of_line(line: &str) -> Option<String> {
    let Ok(record) = serde_json::from_str::<Value>(line) else {
        return preview_of_truncated_line(line);
    };
    if record["type"] != "message" || record["message"]["role"] != "user" {
        return None;
    }
    let blocks = record["message"]["content"].as_array()?;
    let body = blocks.iter().find_map(|b| b["text"].as_str())?;
    preview_of_text(body)
}

fn preview_of_text(body: &str) -> Option<String> {
    body.lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().chars().take(PREVIEW_CHARS).collect())
}

/// 截断的行：只认消息记录里的文本块。附件解析总是把文本块放在内容最前面，
/// 所以即使后面的图片数据被切掉，文本本身通常仍完整落在窗口里。
fn preview_of_truncated_line(line: &str) -> Option<String> {
    if !line.starts_with(r#"{"type":"message""#) || !line.contains(r#""role":"user""#) {
        return None;
    }
    let rest = line.get(line.find(r#""text":"#)? + r#""text":"#.len()..)?;
    let literal = json_string_literal(rest)?;
    let body: String = serde_json::from_str(literal).ok()?;
    preview_of_text(&body)
}

/// 从第一个 `"` 开始取一个完整的 JSON 字符串字面量（含两端引号）。
fn json_string_literal(text: &str) -> Option<&str> {
    let start = text.find('"')?;
    let mut escaped = false;
    for (offset, c) in text[start + 1..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '"' => return text.get(start..start + offset + 2),
            _ => {}
        }
    }
    None
}

/// 会话列表（含 workspace 元数据 + sidecar 元数据 + 实时状态）；`?workspace=` 过滤，
/// 默认排除 archived，`?includeArchived=1` 返回归档项。
/// 排序 = 置顶优先 → mtime 倒序（list_meta 已按 mtime）。
pub(crate) async fn sessions(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let filter = q.get("workspace").map(|w| {
        let p = std::path::PathBuf::from(w);
        if p.is_dir() {
            p.canonicalize().unwrap_or(p).to_string_lossy().to_string()
        } else {
            w.clone()
        }
    });
    let include_archived = q
        .get("includeArchived")
        .map(|v| v == "1" || v == "true")
        .unwrap_or(false);
    let metas: Vec<nocode_core::session::SessionMeta> =
        nocode_core::session::Session::list_meta()
            .into_iter()
            .filter(|m| !is_side_chat(m))
            .filter(|m| match (&filter, &m.workspace) {
                (Some(w), Some(ws)) => w.trim_end_matches('/') == ws.trim_end_matches('/'),
                (Some(_), None) => false,
                (None, _) => true,
            })
            .collect();
    let meta_map = session_meta::load_all();
    let statuses: HashMap<String, String> = state.hub.session_statuses().into_iter().collect();
    let sessions_dir = nocode_core::session::sessions_dir();
    let mut items: Vec<Value> = Vec::new();
    for m in metas {
        let entry = meta_map.get(&m.id);
        let archived = entry.and_then(|e| e.archived).unwrap_or(false);
        if archived && !include_archived {
            continue;
        }
        let mut v = json!({
            "id": m.id,
            "pinned": entry.and_then(|e| e.pinned).unwrap_or(false),
            "archived": archived,
            "unread": entry.and_then(|e| e.unread).unwrap_or(false),
            "status": statuses.get(&m.id).map(String::as_str).unwrap_or("idle"),
        });
        let obj = v.as_object_mut().expect("object");
        if let Some(ws) = &m.workspace {
            obj.insert("workspace".into(), json!(ws));
        }
        if let Some(ca) = &m.created_at {
            obj.insert("created_at".into(), json!(ca));
        }
        if let Some(outcome) = &m.last_outcome {
            obj.insert("last_outcome".into(), json!(outcome));
        }
        let modified = std::fs::metadata(sessions_dir.join(format!("{}.jsonl", m.id)))
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        if let Some(modified) = modified {
            obj.insert("updated_at_ms".into(), json!(modified.as_millis() as u64));
        }
        // 用户改名（sidecar）优先，其次是 core 写的标题副本（首句/模型生成）；
        // 只有两者都没有时才扫首条用户消息。
        if let Some(title) = entry
            .and_then(|e| e.title.clone())
            .or_else(|| m.title.clone())
        {
            obj.insert("title".into(), json!(title));
        } else if let Some(preview) = session_preview(&m.id) {
            obj.insert("preview".into(), json!(preview));
        }
        items.push(v);
    }
    // 稳定排序：置顶优先，其余保持 mtime 倒序
    items.sort_by_key(|v| !v["pinned"].as_bool().unwrap_or(false));
    json_response(&Value::Array(items))
}

/// 每个工作区最近一个会话的权限模式：在这个工作区新建任务时沿用它。
///
/// `list_meta` 已按 mtime 倒序，第一个命中该工作区的会话就是最近的；它没有
/// 模式记录（老会话）就往前再找一个还没有的。
pub(crate) fn workspace_modes() -> HashMap<String, String> {
    let mut modes: HashMap<String, String> = HashMap::new();
    for meta in nocode_core::session::Session::list_meta() {
        let Some(workspace) = meta.workspace.as_deref().map(|w| w.trim_end_matches('/')) else {
            continue;
        };
        if modes.contains_key(workspace) {
            continue;
        }
        let Some(mode) = session_mode(&meta.id) else {
            continue;
        };
        modes.insert(workspace.to_string(), mode);
    }
    modes
}

/// (会话 id, 文件 mtime) → 权限模式。
type ModeCache = HashMap<String, (std::time::SystemTime, Option<String>)>;

/// 权限模式缓存：mtime 变了说明文件被追加过，缓存作废。
static MODE_CACHE: OnceLock<Mutex<ModeCache>> = OnceLock::new();

/// 会话记录的权限模式；按 mtime 缓存，避免每次请求重读几 MB 的转录。
fn session_mode(id: &str) -> Option<String> {
    let path = nocode_core::session::sessions_dir().join(format!("{id}.jsonl"));
    let mtime = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .ok()?;
    let cache = MODE_CACHE.get_or_init(Default::default);
    if let Some((at, mode)) = cache.lock().unwrap_or_else(|p| p.into_inner()).get(id) {
        if *at == mtime {
            return mode.clone();
        }
    }
    let mode = nocode_core::session::Session::read_mode(id);
    cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(id.to_string(), (mtime, mode.clone()));
    mode
}

/// 任务搜索：只读这么多个最近的转录，保证大数据目录下也不卡。
const SEARCH_MAX_FILES: usize = 300;
const SEARCH_MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const SEARCH_MAX_RESULTS: usize = 50;
const SNIPPET_BEFORE: usize = 30;
const SNIPPET_AFTER: usize = 90;

/// 命中点前后截一段，字符边界安全。
fn snippet_of(text: &str, at: usize, len: usize) -> String {
    let before: String = text[..at]
        .chars()
        .rev()
        .take(SNIPPET_BEFORE)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let after: String = text[at..].chars().take(SNIPPET_AFTER + len).collect();
    format!("{before}{after}")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// 转录里第一个包含 `needle`（已小写）的文本块的片段。
fn search_transcript(path: &std::path::Path, needle: &str) -> Option<String> {
    for message in read_transcript(path, None) {
        for block in message["content"].as_array().into_iter().flatten() {
            let text = match block["type"].as_str() {
                Some("text") => block["text"].as_str(),
                Some("tool_result") => block["content"].as_str(),
                _ => None,
            };
            let Some(text) = text else { continue };
            let lower = text.to_lowercase();
            // 小写后字节偏移可能变化，只有长度不变时才能回到原文取片段
            if let Some(at) = lower.find(needle) {
                let source = if lower.len() == text.len() {
                    text
                } else {
                    lower.as_str()
                };
                return Some(snippet_of(source, at, needle.len()));
            }
        }
    }
    None
}

fn search_sessions(dir: &std::path::Path, needle: &str) -> Vec<Value> {
    let meta_map = session_meta::load_all();
    let mut files: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), entry.path()))
        })
        .collect();
    files.sort_by_key(|file| std::cmp::Reverse(file.0));
    let mut results = Vec::new();
    for (_, size, path) in files.into_iter().take(SEARCH_MAX_FILES) {
        let Some(id) = path.file_stem().map(|s| s.to_string_lossy().to_string()) else {
            continue;
        };
        let meta = meta_map.get(&id);
        if meta.and_then(|m| m.archived).unwrap_or(false) {
            continue;
        }
        let core_meta = nocode_core::session::Session::read_meta(&id);
        if core_meta.as_ref().is_some_and(is_side_chat) {
            continue;
        }
        let title = meta
            .and_then(|m| m.title.clone())
            .or_else(|| core_meta.and_then(|m| m.title))
            .or_else(|| session_preview(&id));
        let title_hit = title
            .as_ref()
            .is_some_and(|t| t.to_lowercase().contains(needle));
        let snippet = (size <= SEARCH_MAX_FILE_BYTES)
            .then(|| search_transcript(&path, needle))
            .flatten();
        if title_hit || snippet.is_some() {
            results.push(json!({"id": id, "title": title, "snippet": snippet}));
            if results.len() >= SEARCH_MAX_RESULTS {
                break;
            }
        }
    }
    results
}

/// GET /api/sessions/search?q= → 按标题和转录内容搜索，返回片段。
pub(crate) async fn session_search(Query(q): Query<HashMap<String, String>>) -> Response {
    let needle = q
        .get("q")
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    if needle.is_empty() {
        return json_response(&json!({"results": []}));
    }
    let dir = nocode_core::session::sessions_dir();
    let results = tokio::task::spawn_blocking(move || search_sessions(&dir, &needle))
        .await
        .unwrap_or_default();
    json_response(&json!({ "results": results }))
}

/// 子 agent 转录：`?session_id=<父会话>&agent_id=`，或 `&tool_use_id=`（还在跑、结果里还没有
/// agentId 的前台子 agent）。按父会话运行目录里的 metadata.json 找到子会话，再读
/// `sessions/subagents/<子会话>.jsonl`。运行中可以轮询。
pub(crate) async fn subagent_transcript(Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(parent) = q
        .get("session_id")
        .filter(|id| session_meta::valid_session_id(id))
        .cloned()
    else {
        return (StatusCode::BAD_REQUEST, "session_id required").into_response();
    };
    let present = |key: &str| q.get(key).filter(|value| !value.is_empty()).cloned();
    let (agent_id, tool_use_id) = (present("agent_id"), present("tool_use_id"));
    if agent_id.is_none() && tool_use_id.is_none() {
        return (StatusCode::BAD_REQUEST, "agent_id or tool_use_id required").into_response();
    }
    let messages = tokio::task::spawn_blocking(move || {
        use nocode_core::subagent::{child_session_for, RunRef};
        let run = match (&agent_id, &tool_use_id) {
            (Some(agent_id), _) => RunRef::Agent(agent_id),
            (None, Some(call_id)) => RunRef::ToolUse(call_id),
            (None, None) => return None,
        };
        let storage = nocode_providers::config::data_dir();
        let child = child_session_for(&storage, &parent, run)?;
        let path = nocode_core::session::sessions_dir()
            .join("subagents")
            .join(format!("{child}.jsonl"));
        path.is_file().then(|| read_transcript(&path, None))
    })
    .await
    .unwrap_or_default();
    match messages {
        Some(messages) => json_response(&Value::Array(messages)),
        None => (StatusCode::NOT_FOUND, "subagent transcript not found").into_response(),
    }
}

/// GET /api/sessions/{id}/paths → 任务菜单「复制任务路径」「复制日志路径」用的：会话文件
/// （不存在时是 null）和当天的日志文件（今天还没写过日志也给）。
pub(crate) async fn session_paths(Path(id): Path<String>) -> Response {
    if !session_meta::valid_session_id(&id) {
        return (StatusCode::BAD_REQUEST, "invalid session id").into_response();
    }
    let file = nocode_core::session::sessions_dir().join(format!("{id}.jsonl"));
    json_response(&json!({
        "session_file": file.exists().then(|| file.to_string_lossy().into_owned()),
        "log_file": nocode_core::logs::today_file().to_string_lossy(),
    }))
}

/// PATCH /api/sessions/{id} {title?|pinned?|archived?|unread?} → 更新 sidecar 元数据。
/// 改名后广播 `session.title_updated`，别的窗口不用等列表刷新。
pub(crate) async fn session_patch(
    State(state): State<AppState>,
    Path(id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if !session_meta::valid_session_id(&id) {
        return (StatusCode::BAD_REQUEST, "invalid session id").into_response();
    }
    let renaming = body.get("title").is_some();
    let previous = renaming.then(|| session_title(&id)).flatten();
    match session_meta::apply_patch(&id, &body) {
        Ok(entry) => {
            if renaming {
                notify_rename(&state.hub, &id, entry.title.is_some(), previous);
            }
            // 返回完整生效值（pinned/archived/unread 恒有；title 缺省 = 未设置）
            let mut v = entry.to_json(&id);
            let obj = v.as_object_mut().expect("object");
            obj.insert("ok".into(), json!(true));
            obj.entry("pinned").or_insert(json!(false));
            obj.entry("archived").or_insert(json!(false));
            obj.entry("unread").or_insert(json!(false));
            json_response(&v)
        }
        Err(session_meta::PatchError::NoFields) => (
            StatusCode::BAD_REQUEST,
            "no updatable fields (title/pinned/archived/unread)",
        )
            .into_response(),
        Err(session_meta::PatchError::BadField(m)) => (StatusCode::BAD_REQUEST, m).into_response(),
        Err(session_meta::PatchError::Io(e)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, e).into_response()
        }
    }
}

/// 清掉自定义标题时回到 core 的标题（或首条消息），来源跟着回去。
fn notify_rename(hub: &SessionHub, id: &str, custom: bool, previous: Option<String>) {
    let Some(title) = session_title(id) else {
        return;
    };
    if previous.as_deref() == Some(title.as_str()) {
        return;
    }
    let source = if custom {
        "custom"
    } else {
        nocode_core::session::Session::read_meta(id)
            .and_then(|meta| meta.title_source)
            .unwrap_or_default()
            .as_str()
    };
    let update = nocode_protocol::SessionTitleUpdated {
        title,
        previous_title: previous,
        source: source.to_string(),
    };
    hub.notify_title(id, &update);
}

/// DELETE /api/sessions/{id} → 先停掉运行中的 turn，再删 sessions/{id}.jsonl + sidecar 条目；
/// 它的划词辅助对话一起删（原版 `OWNED_CHILD_TASK_TYPES`）。
pub(crate) async fn session_delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    if !session_meta::valid_session_id(&id) {
        return (StatusCode::BAD_REQUEST, "invalid session id").into_response();
    }
    let file = nocode_core::session::sessions_dir().join(format!("{id}.jsonl"));
    let jsonl_exists = file.exists();
    let had_meta = session_meta::get(&id).is_some();
    if !jsonl_exists && !had_meta {
        return (StatusCode::NOT_FOUND, "session not found").into_response();
    }
    state.hub.stop_session(&id).await;
    if jsonl_exists {
        if let Err(e) = std::fs::remove_file(&file) {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("remove: {e}")).into_response();
        }
    }
    session_meta::remove(&id);
    nocode_core::session::remove_tool_state(&id);
    let side_chats: Vec<String> = nocode_core::session::Session::list_meta()
        .into_iter()
        .filter(|meta| is_side_chat(meta) && meta.parent_id.as_deref() == Some(id.as_str()))
        .map(|meta| meta.id)
        .collect();
    for child in side_chats {
        state.hub.stop_session(&child).await;
        let path = nocode_core::session::sessions_dir().join(format!("{child}.jsonl"));
        if let Err(e) = std::fs::remove_file(&path) {
            tracing::warn!("cannot remove side chat {child}: {e}");
        }
        session_meta::remove(&child);
        nocode_core::session::remove_tool_state(&child);
    }
    json_response(&json!({"ok": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_returns_a_snippet_from_message_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s1.jsonl");
        let line = json!({
            "type": "message",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "中文前缀 The Quick brown fox"}]},
        });
        std::fs::write(&path, format!("{line}\n")).unwrap();
        let snippet = search_transcript(&path, "quick").expect("hit");
        assert!(snippet.contains("Quick brown"), "{snippet}");
        assert!(search_transcript(&path, "absent").is_none());
    }

    fn write_attachment_session(dir: &std::path::Path, id: &str, text: &str, image_bytes: usize) {
        let meta =
            json!({"type": "meta", "session_id": id, "created_at": "2026-01-01T00:00:00+08:00"});
        let line = json!({
            "type": "message",
            "message": {
                "role": "user",
                "content": [
                    {"type": "text", "text": text},
                    {"type": "image", "media_type": "image/png", "data": "A".repeat(image_bytes)},
                ],
            },
        });
        std::fs::write(dir.join(format!("{id}.jsonl")), format!("{meta}\n{line}\n")).unwrap();
    }

    #[test]
    fn preview_comes_from_a_short_first_message() {
        let dir = tempfile::tempdir().unwrap();
        write_attachment_session(dir.path(), "short-preview-1", "fix the login", 8);
        assert_eq!(
            session_preview_in(dir.path(), "short-preview-1").as_deref(),
            Some("fix the login")
        );
    }

    #[test]
    fn preview_survives_an_image_line_past_the_scan_window() {
        let dir = tempfile::tempdir().unwrap();
        // 首条消息带图片，整行超过扫描窗口；文本块仍在窗口内
        write_attachment_session(
            dir.path(),
            "attachment-preview-1",
            "设置按钮应该放在红色框那里",
            200_000,
        );
        assert_eq!(
            session_preview_in(dir.path(), "attachment-preview-1").as_deref(),
            Some("设置按钮应该放在红色框那里")
        );
    }

    #[test]
    fn truncated_preview_extraction_handles_escaped_quotes() {
        let dir = tempfile::tempdir().unwrap();
        write_attachment_session(
            dir.path(),
            "attachment-preview-2",
            "say \"hi\" then stop",
            200_000,
        );
        assert_eq!(
            session_preview_in(dir.path(), "attachment-preview-2").as_deref(),
            Some("say \"hi\" then stop")
        );
    }

    #[test]
    fn preview_uses_the_first_line_of_multiline_text() {
        let dir = tempfile::tempdir().unwrap();
        write_attachment_session(dir.path(), "attachment-preview-3", "first\nsecond", 8);
        assert_eq!(
            session_preview_in(dir.path(), "attachment-preview-3").as_deref(),
            Some("first")
        );
    }

    #[test]
    fn snippet_cuts_on_character_boundaries() {
        let text = "中".repeat(100) + "needle" + &"文".repeat(200);
        let at = text.find("needle").unwrap();
        let snippet = snippet_of(&text, at, "needle".len());
        assert!(snippet.contains("needle"));
        assert_eq!(
            snippet.chars().count(),
            SNIPPET_BEFORE + SNIPPET_AFTER + "needle".len()
        );
    }
}
