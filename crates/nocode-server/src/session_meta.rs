//! 会话 sidecar 元数据（server 私有，不改 nocode-core 会话格式）。
//!
//! 存储：`data_dir()/sessions-meta.json`，结构 `{"sessions":{"<id>":{...}}}`。
//! 字段：title / pinned / archived / unread。`SessionRecord::Meta`
//! 目前只有 session_id/created_at/workspace/provider/model（session.rs:18-27），
//! 后续 core 原生 meta 落地时可整体迁移。

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// 会话 id 只允许文件名字符，防路径穿越。
pub(crate) fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SessionMetaEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread: Option<bool>,
}

impl SessionMetaEntry {
    pub(crate) fn to_json(&self, id: &str) -> serde_json::Value {
        let mut v = serde_json::json!({ "id": id });
        let obj = v.as_object_mut().expect("object");
        if let Some(t) = &self.title {
            obj.insert("title".into(), serde_json::json!(t));
        }
        if let Some(p) = self.pinned {
            obj.insert("pinned".into(), serde_json::json!(p));
        }
        if let Some(a) = self.archived {
            obj.insert("archived".into(), serde_json::json!(a));
        }
        if let Some(u) = self.unread {
            obj.insert("unread".into(), serde_json::json!(u));
        }
        v
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct MetaFile {
    #[serde(default)]
    sessions: HashMap<String, SessionMetaEntry>,
}

/// sidecar 路径：与会话目录同源（`data_dir()/sessions-meta.json`）。
pub(crate) fn path() -> PathBuf {
    nocode_providers::config::data_dir().join("sessions-meta.json")
}

/// 进程内读写串行化（无 await 持锁；跨进程冲突以最后写赢兜底）。
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn load_all() -> HashMap<String, SessionMetaEntry> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    read_unlocked()
}

fn read_unlocked() -> HashMap<String, SessionMetaEntry> {
    let Ok(text) = std::fs::read_to_string(path()) else {
        return HashMap::new();
    };
    // 旧格式（裸 map）也兼容：顶层没有 sessions 键时按 map 读
    if let Ok(file) = serde_json::from_str::<MetaFile>(&text) {
        return file.sessions;
    }
    serde_json::from_str::<HashMap<String, SessionMetaEntry>>(&text).unwrap_or_default()
}

fn write_unlocked(sessions: &HashMap<String, SessionMetaEntry>) -> Result<(), String> {
    let p = path();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(&MetaFile {
        sessions: sessions.clone(),
    })
    .map_err(|e| e.to_string())?;
    // 临时文件 + 改名，避免半截 JSON
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

pub(crate) fn get(id: &str) -> Option<SessionMetaEntry> {
    load_all().get(id).cloned()
}

/// 应用 PATCH（只认 title/pinned/archived/unread）。
/// title 传空串 = 清除自定义标题（回到默认展示）。
pub(crate) fn apply_patch(
    id: &str,
    body: &serde_json::Value,
) -> Result<SessionMetaEntry, PatchError> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut sessions = read_unlocked();
    let mut entry = sessions.remove(id).unwrap_or_default();
    let mut touched = false;
    match body.get("title") {
        Some(serde_json::Value::String(t)) => {
            let t = t.trim();
            entry.title = if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            };
            touched = true;
        }
        Some(_) => return Err(PatchError::BadField("title must be a string".into())),
        None => {}
    }
    for (key, slot) in [
        ("pinned", &mut entry.pinned),
        ("archived", &mut entry.archived),
        ("unread", &mut entry.unread),
    ] {
        match body.get(key) {
            Some(serde_json::Value::Bool(b)) => {
                *slot = Some(*b);
                touched = true;
            }
            Some(_) => return Err(PatchError::BadField(format!("{key} must be a bool"))),
            None => {}
        }
    }
    if !touched {
        return Err(PatchError::NoFields);
    }
    sessions.insert(id.to_string(), entry.clone());
    if let Err(e) = write_unlocked(&sessions) {
        return Err(PatchError::Io(e));
    }
    Ok(entry)
}

/// 删除 sidecar 条目（会话文件删除时同步清理）。
pub(crate) fn remove(id: &str) {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut sessions = read_unlocked();
    if sessions.remove(id).is_some() {
        let _ = write_unlocked(&sessions);
    }
}

#[derive(Debug)]
pub(crate) enum PatchError {
    NoFields,
    BadField(String),
    Io(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_session_id_rejects_traversal() {
        assert!(valid_session_id("20250101-120000-abc123"));
        assert!(!valid_session_id("../etc"));
        assert!(!valid_session_id(""));
        assert!(!valid_session_id("a/b"));
    }

    #[test]
    fn entry_to_json_skips_unset() {
        let e = SessionMetaEntry {
            title: Some("t".into()),
            ..Default::default()
        };
        let v = e.to_json("id1");
        assert_eq!(v["id"], "id1");
        assert_eq!(v["title"], "t");
        assert!(v.get("pinned").is_none());
    }
}
