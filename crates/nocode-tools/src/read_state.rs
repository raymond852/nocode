//! read-file-state：模型看过哪些文件、看到的是哪个版本。对应原
//! `tool/read-file-state.ts`、`tool/read-file-state-metadata.ts`。
//!
//! 每个文件只有一条记录：Read、Write、Edit 和注入上下文的 MEMORY.md 覆盖同一文件的旧记录，
//! Bash 回填只在还没有记录时补一条。Edit/Write 凭它拒绝未读、部分视图和已过期的写入。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::path_policy::state_key;
use crate::plan_mode::sanitize_session_id;
use crate::text_io::{write_text_file, Revision, TextFile, WriteRequest};

pub const READ_FILE_STATE_SCHEMA_VERSION: u32 = 1;

/// 随上下文注入的文件（MEMORY.md）的记录来源。不是工具名。
pub const CONTEXT_SOURCE: &str = "Context";

/// 存储根下的落盘目录：重启之后 Edit/Write 仍认得之前读过的文件。
const READ_STATE_DIR: &str = "read-file-state";

fn persisted_path(storage_root: &Path, session_id: &str) -> Option<PathBuf> {
    let name = sanitize_session_id(session_id)?;
    Some(
        storage_root
            .join(READ_STATE_DIR)
            .join(format!("{name}.json")),
    )
}

/// 删除会话时调用，清掉它落盘的读取记录。
pub fn remove_persisted_read_state(storage_root: &Path, session_id: &str) {
    if let Some(path) = persisted_path(storage_root, session_id) {
        let _ = std::fs::remove_file(path);
    }
}

/// 一条读取记录。序列化形状即原版持久化到 tool part metadata 的 schemaVersion 1。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadFileEntry {
    pub schema_version: u32,
    /// 产生这条记录的工具（Read/Write/Edit；Bash 回填时为 None，随上下文注入时为
    /// [`CONTEXT_SOURCE`]）。
    pub tool: Option<String>,
    pub path: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    pub is_partial_view: bool,
    pub read_at_ms: u64,
    pub revision_id: String,
    pub mtime_ms: u64,
    pub size_bytes: u64,
}

impl ReadFileEntry {
    /// 完整读取：从头开始、没有 limit、不是部分视图。
    pub fn is_strict_full_read(&self) -> bool {
        !self.is_partial_view && self.offset.unwrap_or(1) <= 1 && self.limit.is_none()
    }

    /// 写入后的记录：模型刚写的内容就是它已知的完整视图。
    pub fn after_write(tool: &str, path: &Path, content: String, revision: &Revision) -> Self {
        Self {
            schema_version: READ_FILE_STATE_SCHEMA_VERSION,
            tool: Some(tool.to_string()),
            path: path.to_string_lossy().into_owned(),
            content,
            offset: None,
            limit: None,
            is_partial_view: false,
            read_at_ms: now_ms(),
            revision_id: revision.id.clone(),
            mtime_ms: revision.mtime_ms_floor(),
            size_bytes: revision.size_bytes,
        }
    }

    /// 随上下文注入的文件：模型在上下文里看到了全文，可以直接 Edit/Write；注入前被改写过
    /// （去掉 frontmatter、截断）时记成部分视图，仍要先 Read。它不是 Read 的视图，之后的
    /// Read 照常给正文，不回 Wasted call 存根（原版 `seededFromContext` 会回）。
    pub fn from_context(path: &Path, file: &TextFile, is_partial_view: bool) -> Self {
        Self {
            schema_version: READ_FILE_STATE_SCHEMA_VERSION,
            tool: Some(CONTEXT_SOURCE.to_string()),
            path: path.to_string_lossy().into_owned(),
            content: file.content.clone(),
            offset: None,
            limit: None,
            is_partial_view,
            read_at_ms: now_ms(),
            revision_id: file.revision.id.clone(),
            mtime_ms: file.revision.mtime_ms_floor(),
            size_bytes: file.revision.size_bytes,
        }
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// 单会话的读取记录表。键是规范化 + NFC 的路径。
#[derive(Debug, Default)]
pub struct ReadFileState {
    entries: HashMap<String, ReadFileEntry>,
}

impl ReadFileState {
    pub fn get(&self, path: &Path) -> Option<&ReadFileEntry> {
        self.entries.get(&state_key(path))
    }

    /// 写入记录，覆盖同一文件的旧记录。
    pub fn set(&mut self, entry: ReadFileEntry) {
        self.entries
            .insert(state_key(Path::new(&entry.path)), entry);
    }

    /// 只在这个文件还没有记录时补一条（Bash 回填用）。
    pub fn set_if_absent(&mut self, entry: ReadFileEntry) -> bool {
        let key = state_key(Path::new(&entry.path));
        if self.entries.contains_key(&key) {
            return false;
        }
        self.entries.insert(key, entry);
        true
    }

    /// 全部记录，供运行时持久化后冷恢复。
    pub fn snapshot(&self) -> Vec<ReadFileEntry> {
        self.entries.values().cloned().collect()
    }

    /// 从持久化记录恢复。版本不符的记录丢弃：缺新鲜度信息的旧记录不能冒充已读。
    pub fn restore(&mut self, entries: impl IntoIterator<Item = ReadFileEntry>) {
        for entry in entries {
            if entry.schema_version == READ_FILE_STATE_SCHEMA_VERSION
                && !entry.revision_id.is_empty()
            {
                self.set(entry);
            }
        }
    }

    /// 整表换成给定的记录（压缩后用：被摘要掉的读取模型已经看不到了）。
    pub fn replace(&mut self, entries: impl IntoIterator<Item = ReadFileEntry>) {
        self.entries.clear();
        self.restore(entries);
    }

    /// 读落盘的记录。读不出来就当没有：模型重新读一遍文件即可。
    pub(crate) fn load(storage_root: &Path, session_id: &str) -> Self {
        let mut state = Self::default();
        let Some(path) = persisted_path(storage_root, session_id) else {
            return state;
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return state,
            Err(e) => {
                tracing::warn!("failed to read the read-file state {}: {e}", path.display());
                return state;
            }
        };
        match serde_json::from_str::<Vec<ReadFileEntry>>(&text) {
            Ok(entries) => state.restore(entries),
            Err(e) => tracing::warn!("ignoring malformed read-file state {}: {e}", path.display()),
        }
        state
    }

    /// 整表写盘；没有记录时删掉旧文件。
    pub(crate) fn save(&self, storage_root: &Path, session_id: &str) -> Result<(), String> {
        let Some(path) = persisted_path(storage_root, session_id) else {
            return Ok(());
        };
        if self.entries.is_empty() {
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        let text = serde_json::to_string(&self.snapshot()).map_err(|e| e.to_string())?;
        write_text_file(
            &path,
            &text,
            WriteRequest {
                create_parents: true,
                ..Default::default()
            },
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> ReadFileEntry {
        ReadFileEntry {
            schema_version: READ_FILE_STATE_SCHEMA_VERSION,
            tool: Some("Read".to_string()),
            path: path.to_string(),
            content: "c".to_string(),
            offset: None,
            limit: None,
            is_partial_view: false,
            read_at_ms: 1,
            revision_id: "mtime:1:size:1".to_string(),
            mtime_ms: 1,
            size_bytes: 1,
        }
    }

    #[test]
    fn one_entry_per_path_even_across_unicode_forms() {
        let mut state = ReadFileState::default();
        state.set(entry("/w/cafe\u{301}.txt"));
        state.set(entry("/w/caf\u{e9}.txt"));
        assert_eq!(state.entries.len(), 1);
        assert!(state.get(Path::new("/w/./caf\u{e9}.txt")).is_some());
    }

    #[test]
    fn set_if_absent_never_replaces_a_real_read() {
        let mut state = ReadFileState::default();
        state.set(entry("/w/a"));
        let mut backfill = entry("/w/a");
        backfill.tool = None;
        assert!(!state.set_if_absent(backfill));
        assert_eq!(
            state.get(Path::new("/w/a")).unwrap().tool.as_deref(),
            Some("Read")
        );
    }

    #[test]
    fn strict_full_read_excludes_ranges_and_partial_views() {
        let mut e = entry("/w/a");
        assert!(e.is_strict_full_read());
        e.offset = Some(1);
        assert!(e.is_strict_full_read());
        e.offset = Some(2);
        assert!(!e.is_strict_full_read());
        e.offset = None;
        e.limit = Some(5);
        assert!(!e.is_strict_full_read());
        e.limit = None;
        e.is_partial_view = true;
        assert!(!e.is_strict_full_read());
    }

    #[test]
    fn snapshot_round_trips_through_the_persisted_shape() {
        let mut state = ReadFileState::default();
        state.set(entry("/w/a"));
        let json = serde_json::to_value(state.snapshot()).unwrap();
        assert_eq!(json[0]["schemaVersion"], 1);
        assert_eq!(json[0]["isPartialView"], false);
        assert_eq!(json[0]["readAtMs"], 1);
        let back: Vec<ReadFileEntry> = serde_json::from_value(json).unwrap();
        let mut restored = ReadFileState::default();
        restored.restore(back);
        assert_eq!(
            restored.get(Path::new("/w/a")),
            state.get(Path::new("/w/a"))
        );
    }

    #[test]
    fn restore_drops_entries_without_a_revision() {
        let mut stale = entry("/w/a");
        stale.revision_id.clear();
        let mut state = ReadFileState::default();
        state.restore([stale]);
        assert!(state.entries.is_empty());
    }
}
