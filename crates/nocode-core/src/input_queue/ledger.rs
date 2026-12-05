//! 输入账本：与原版同一个 SQLite 文件、同一张 `session_input` 表。
//!
//! 行的生命周期 `admitted → promoted / cancelled / discarded / failed`；只有 admitted
//! 能转出去，迟到的结算不会把终态改回来。原版在同一事务里写用户消息和 promoted；Rust
//! 的消息在 JSONL，做不到同事务，所以先写消息再标 promoted：崩溃时最多留一条
//! admitted，续聊时按 `session_resumed` 收口，消息不会丢。
//!
//! 原版表有指向 `session(id)` 的外键，而 Rust 会话不在 `session` 表，账本的连接因此
//! 关掉外键检查（rusqlite 的内置 SQLite 默认打开）。建表语句与原版最终 schema 一致且
//! 是 `if not exists`，原版之后打开同一个库也能照常跑完迁移。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const SESSION_RESUMED: &str = "session_resumed";

const SESSION_INPUT_DDL: &str = "
create table if not exists session_input (
  id text primary key,
  session_id text not null references session(id) on delete cascade,
  kind text not null,
  delivery text not null check(delivery in ('startNow', 'guide', 'queue')),
  payload text not null,
  admitted_sequence integer not null,
  promoted_sequence integer,
  promoted_message_id text,
  status text not null check(status in ('admitted', 'promoted', 'cancelled', 'discarded', 'failed')),
  status_reason text,
  time_created integer not null,
  time_updated integer not null
);
create index if not exists session_input_session_admitted_idx
  on session_input(session_id, admitted_sequence);
create index if not exists session_input_session_status_idx
  on session_input(session_id, status);
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionInputStatus {
    Admitted,
    Promoted,
    Cancelled,
    Discarded,
    Failed,
}

impl SessionInputStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Promoted => "promoted",
            Self::Cancelled => "cancelled",
            Self::Discarded => "discarded",
            Self::Failed => "failed",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "promoted" => Self::Promoted,
            "cancelled" => Self::Cancelled,
            "discarded" => Self::Discarded,
            "failed" => Self::Failed,
            _ => Self::Admitted,
        }
    }
}

/// 账本里的一行。
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInputRecord {
    pub id: String,
    pub session_id: String,
    pub kind: String,
    pub delivery: String,
    pub payload: Value,
    pub admitted_sequence: i64,
    pub promoted_sequence: Option<i64>,
    pub promoted_message_id: Option<String>,
    pub status: SessionInputStatus,
    pub status_reason: Option<String>,
}

/// 待更新字段；`None` 保持原值。
#[derive(Debug, Clone, Default)]
pub(super) struct SessionInputPatch<'a> {
    pub delivery: Option<&'a str>,
    pub queue_position: Option<usize>,
    pub fallback_reason: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct SessionInputLedger {
    db_path: PathBuf,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn sql_error(error: rusqlite::Error) -> String {
    format!("session input ledger: {error}")
}

impl SessionInputLedger {
    pub fn new(db_path: impl Into<PathBuf>) -> Self {
        Self {
            db_path: db_path.into(),
        }
    }

    /// 默认会话库 `<root>/cli/db/db.sqlite`；没有 home 目录时返回 None。
    pub fn at_default_path() -> Option<Self> {
        crate::config::load(&Default::default())
            .session_db_path()
            .or_else(crate::permission::default_session_db_path)
            .map(Self::new)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn open(&self) -> Result<Connection, String> {
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("session input ledger: {}: {e}", parent.display()))?;
        }
        let conn = Connection::open(&self.db_path).map_err(sql_error)?;
        conn.busy_timeout(BUSY_TIMEOUT).map_err(sql_error)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(sql_error)?;
        conn.pragma_update(None, "foreign_keys", "OFF")
            .map_err(sql_error)?;
        conn.execute_batch(SESSION_INPUT_DDL).map_err(sql_error)?;
        Ok(conn)
    }

    /// 准入。`admitted_sequence` 按会话单调分配；同 id 重入只修正内容，保留原序与状态。
    pub fn admit(
        &self,
        id: &str,
        session_id: &str,
        kind: &str,
        delivery: &str,
        payload: &Value,
    ) -> Result<(), String> {
        let conn = self.open()?;
        let now = now_ms();
        conn.execute(
            "insert into session_input (
               id, session_id, kind, delivery, payload,
               admitted_sequence, status, time_created, time_updated
             )
             values (
               ?1, ?2, ?3, ?4, ?5,
               (select coalesce(max(admitted_sequence), -1) + 1
                from session_input where session_id = ?2),
               'admitted', ?6, ?6
             )
             on conflict(id) do update set
               kind = excluded.kind,
               delivery = excluded.delivery,
               payload = excluded.payload,
               time_updated = excluded.time_updated",
            params![id, session_id, kind, delivery, payload.to_string(), now],
        )
        .map_err(sql_error)?;
        Ok(())
    }

    /// 排序、回退同步到账本，重启诊断才看得到真实内容。只动 admitted 的行。
    pub(super) fn update(
        &self,
        session_id: &str,
        updates: &[(String, SessionInputPatch<'_>)],
    ) -> Result<(), String> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut conn = self.open()?;
        let tx = conn.transaction().map_err(sql_error)?;
        for (id, patch) in updates {
            let row: Option<(String, String)> = tx
                .query_row(
                    "select delivery, payload from session_input
                     where id = ?1 and session_id = ?2 and status = 'admitted'",
                    params![id, session_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(sql_error)?;
            let Some((delivery, payload)) = row else {
                continue;
            };
            let mut payload: Value = serde_json::from_str(&payload).unwrap_or_else(|_| json!({}));
            apply_patch(&mut payload, patch);
            tx.execute(
                "update session_input set delivery = ?1, payload = ?2, time_updated = ?3
                 where id = ?4 and session_id = ?5 and status = 'admitted'",
                params![
                    patch.delivery.unwrap_or(&delivery),
                    payload.to_string(),
                    now_ms(),
                    id,
                    session_id
                ],
            )
            .map_err(sql_error)?;
        }
        tx.commit().map_err(sql_error)
    }

    /// 用户消息已写入历史：admitted → promoted。
    pub fn promote(&self, id: &str, session_id: &str, message_id: &str) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "update session_input
             set status = 'promoted',
                 promoted_message_id = ?1,
                 promoted_sequence = (
                   select coalesce(max(promoted_sequence), -1) + 1
                   from session_input where session_id = ?2
                 ),
                 time_updated = ?3
             where id = ?4 and session_id = ?2 and status = 'admitted'",
            params![message_id, session_id, now_ms(), id],
        )
        .map_err(sql_error)?;
        Ok(())
    }

    /// 收口未终态的记录：promoted 之后迟到的结算不得回退状态。
    pub fn settle(
        &self,
        id: &str,
        session_id: &str,
        status: SessionInputStatus,
        reason: &str,
    ) -> Result<(), String> {
        let conn = self.open()?;
        conn.execute(
            "update session_input set status = ?1, status_reason = ?2, time_updated = ?3
             where id = ?4 and session_id = ?5 and status = 'admitted'",
            params![status.as_str(), reason, now_ms(), id, session_id],
        )
        .map_err(sql_error)?;
        Ok(())
    }

    pub fn list(
        &self,
        session_id: &str,
        status: Option<SessionInputStatus>,
    ) -> Result<Vec<SessionInputRecord>, String> {
        let conn = self.open()?;
        let mut statement = conn
            .prepare(
                "select id, session_id, kind, delivery, payload, admitted_sequence,
                        promoted_sequence, promoted_message_id, status, status_reason
                 from session_input
                 where session_id = ?1 and (?2 is null or status = ?2)
                 order by admitted_sequence",
            )
            .map_err(sql_error)?;
        let rows = statement
            .query_map(
                params![session_id, status.map(SessionInputStatus::as_str)],
                |row| {
                    let payload: String = row.get(4)?;
                    let status: String = row.get(8)?;
                    Ok(SessionInputRecord {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        kind: row.get(2)?,
                        delivery: row.get(3)?,
                        payload: serde_json::from_str(&payload).unwrap_or_else(|_| json!({})),
                        admitted_sequence: row.get(5)?,
                        promoted_sequence: row.get(6)?,
                        promoted_message_id: row.get(7)?,
                        status: SessionInputStatus::parse(&status),
                        status_reason: row.get(9)?,
                    })
                },
            )
            .map_err(sql_error)?;
        rows.collect::<Result<_, _>>().map_err(sql_error)
    }

    /// 续聊清扫：重启不保留队列，残留的 admitted 留痕 discarded / session_resumed。
    /// 账本库还不存在时什么都不做，续聊不该为此建库。
    pub fn discard_admitted_on_resume(&self, session_id: &str) -> Result<usize, String> {
        if !self.db_path.is_file() {
            return Ok(0);
        }
        let conn = self.open()?;
        conn.execute(
            "update session_input set status = 'discarded', status_reason = ?1, time_updated = ?2
             where session_id = ?3 and status = 'admitted'",
            params![SESSION_RESUMED, now_ms(), session_id],
        )
        .map_err(sql_error)
    }
}

fn apply_patch(payload: &mut Value, patch: &SessionInputPatch<'_>) {
    let Some(object) = payload.as_object_mut() else {
        return;
    };
    let intent = object
        .entry("intent")
        .or_insert_with(|| json!({}))
        .as_object_mut();
    let Some(intent) = intent else { return };
    if let Some(position) = patch.queue_position {
        intent.insert("queuePosition".into(), json!(position));
    }
    if let Some(delivery) = patch.delivery {
        intent.insert("admittedDelivery".into(), json!(delivery));
    }
    if let Some(reason) = patch.fallback_reason {
        intent.insert("fallbackReasonCode".into(), json!(reason));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger() -> (tempfile::TempDir, SessionInputLedger) {
        let dir = tempfile::tempdir().unwrap();
        let ledger = SessionInputLedger::new(dir.path().join("nested/db.sqlite"));
        (dir, ledger)
    }

    fn admit(ledger: &SessionInputLedger, id: &str, session: &str) {
        ledger
            .admit(id, session, "sendText", "queue", &json!({"text": id}))
            .unwrap();
    }

    #[test]
    fn admitted_sequence_is_per_session_and_stable_on_reentry() {
        let (_dir, ledger) = ledger();
        admit(&ledger, "a", "s1");
        admit(&ledger, "b", "s1");
        admit(&ledger, "c", "s2");
        ledger
            .admit("a", "s1", "sendText", "guide", &json!({"text": "changed"}))
            .unwrap();
        let rows = ledger.list("s1", None).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.admitted_sequence).collect::<Vec<_>>(),
            [0, 1]
        );
        assert_eq!(rows[0].delivery, "guide");
        assert_eq!(rows[0].payload["text"], "changed");
        assert_eq!(ledger.list("s2", None).unwrap()[0].admitted_sequence, 0);
    }

    #[test]
    fn terminal_statuses_are_not_overwritten() {
        let (_dir, ledger) = ledger();
        admit(&ledger, "a", "s1");
        admit(&ledger, "b", "s1");
        ledger.promote("a", "s1", "msg-1").unwrap();
        ledger.promote("b", "s1", "msg-2").unwrap();
        ledger
            .settle("a", "s1", SessionInputStatus::Cancelled, "user_removed")
            .unwrap();
        let rows = ledger
            .list("s1", Some(SessionInputStatus::Promoted))
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].promoted_message_id.as_deref(), Some("msg-1"));
        assert_eq!(rows[0].promoted_sequence, Some(0));
        assert_eq!(rows[1].promoted_sequence, Some(1));
        assert_eq!(rows[0].status_reason, None);
    }

    #[test]
    fn every_terminal_status_round_trips() {
        let (_dir, ledger) = ledger();
        for (id, status) in [
            ("a", SessionInputStatus::Cancelled),
            ("b", SessionInputStatus::Discarded),
            ("c", SessionInputStatus::Failed),
        ] {
            admit(&ledger, id, "s1");
            ledger.settle(id, "s1", status, "why").unwrap();
            let rows = ledger.list("s1", Some(status)).unwrap();
            assert_eq!(rows[0].id, id);
            assert_eq!(rows[0].status_reason.as_deref(), Some("why"));
        }
    }

    #[test]
    fn updates_only_touch_admitted_rows() {
        let (_dir, ledger) = ledger();
        admit(&ledger, "a", "s1");
        admit(&ledger, "b", "s1");
        ledger.promote("b", "s1", "msg").unwrap();
        ledger
            .update(
                "s1",
                &[
                    (
                        "a".to_string(),
                        SessionInputPatch {
                            delivery: Some("guide"),
                            queue_position: Some(3),
                            fallback_reason: Some("guide.noToolBoundary"),
                        },
                    ),
                    (
                        "b".to_string(),
                        SessionInputPatch {
                            queue_position: Some(9),
                            ..Default::default()
                        },
                    ),
                ],
            )
            .unwrap();
        let rows = ledger.list("s1", None).unwrap();
        assert_eq!(rows[0].delivery, "guide");
        assert_eq!(rows[0].payload["intent"]["queuePosition"], 3);
        assert_eq!(
            rows[0].payload["intent"]["fallbackReasonCode"],
            "guide.noToolBoundary"
        );
        assert!(rows[1].payload["intent"]["queuePosition"].is_null());
    }

    #[test]
    fn resume_sweep_discards_only_this_sessions_admitted_rows() {
        let (_dir, ledger) = ledger();
        admit(&ledger, "a", "s1");
        admit(&ledger, "b", "s1");
        admit(&ledger, "c", "s2");
        ledger.promote("b", "s1", "msg").unwrap();
        assert_eq!(ledger.discard_admitted_on_resume("s1").unwrap(), 1);
        let row = &ledger
            .list("s1", Some(SessionInputStatus::Discarded))
            .unwrap()[0];
        assert_eq!(row.id, "a");
        assert_eq!(row.status_reason.as_deref(), Some("session_resumed"));
        assert_eq!(
            ledger
                .list("s2", Some(SessionInputStatus::Admitted))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn resume_sweep_does_not_create_the_database() {
        let (_dir, ledger) = ledger();
        assert_eq!(ledger.discard_admitted_on_resume("s1").unwrap(), 0);
        assert!(!ledger.db_path().exists());
    }

    /// 原版建的库：`session` 表存在、Rust 会话不在表里，外键不能挡住写入。
    #[test]
    fn writes_to_a_database_created_by_the_original() {
        let (_dir, ledger) = ledger();
        std::fs::create_dir_all(ledger.db_path().parent().unwrap()).unwrap();
        let conn = Connection::open(ledger.db_path()).unwrap();
        conn.execute_batch("create table session (id text primary key);")
            .unwrap();
        conn.execute_batch(SESSION_INPUT_DDL).unwrap();
        drop(conn);
        admit(&ledger, "a", "rust-session");
        assert_eq!(ledger.list("rust-session", None).unwrap().len(), 1);
    }
}
