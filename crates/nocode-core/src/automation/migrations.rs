//! `tasks-index.sqlite` 里定时任务两张表的建表和迁移。
//!
//! 这个库和原版共用：原版用账本表 `tasks_schema_migration` 记录迁移，校验和覆盖整个任务索引
//! （tasks、off_peak_tasks 等），这里只碰 automation 的部分，所以不读也不写账本。每一步都按
//! 「补缺失的东西」写成幂等：原版建过的库什么也不会改，原版之后再打开 Rust 建的库也能补齐其余
//! 部分。0003（`account:*` 供应商迁移）属于账号登录，不移植。

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

use super::types::{ModelSelection, ModelSelectionOptions};

/// 冻结自 `schema-v1.ts` 的 `AUTOMATION_SCHEMA`。
const AUTOMATION_SCHEMA: &str = "
      CREATE TABLE IF NOT EXISTS automations (
        automation_id TEXT PRIMARY KEY,
        title TEXT NOT NULL DEFAULT '',
        cron_expr TEXT NOT NULL,
        prompt TEXT NOT NULL,
        model TEXT,
        provider TEXT,
        mode TEXT,
        thought_level TEXT,
        model_selection TEXT,
        workspace_key TEXT NOT NULL,
        workspace_path TEXT NOT NULL,
        workspace_identity TEXT,
        target_task_id TEXT,
        bot_delivery_target TEXT,
        location_kind TEXT NOT NULL DEFAULT 'local',
        recurring INTEGER NOT NULL DEFAULT 1,
        max_runs INTEGER,
        end_at INTEGER,
        schedule_rule TEXT,
        schedule_edited_by_user INTEGER NOT NULL DEFAULT 0,
        run_count INTEGER NOT NULL DEFAULT 0,
        scheduled_run_count INTEGER NOT NULL DEFAULT 0,
        enabled INTEGER NOT NULL DEFAULT 1,
        lifecycle_status TEXT NOT NULL DEFAULT 'active',
        next_run_at INTEGER,
        last_run_at INTEGER,
        running INTEGER NOT NULL DEFAULT 0,
        claimed_at INTEGER,
        dispatch_status TEXT NOT NULL DEFAULT 'idle',
        dispatch_attempts INTEGER NOT NULL DEFAULT 0,
        retry_at INTEGER,
        last_error TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
      );

      CREATE INDEX IF NOT EXISTS idx_automations_due
      ON automations (enabled, next_run_at);

      CREATE INDEX IF NOT EXISTS idx_automations_retry
      ON automations (enabled, retry_at);

      CREATE INDEX IF NOT EXISTS idx_automations_workspace
      ON automations (workspace_key);

      CREATE TABLE IF NOT EXISTS automation_runs (
        run_id TEXT PRIMARY KEY,
        automation_id TEXT NOT NULL,
        workspace_key TEXT NOT NULL,
        scheduled_at INTEGER,
        trigger TEXT NOT NULL DEFAULT 'schedule',
        model_selection TEXT,
        dispatch_status TEXT NOT NULL DEFAULT 'claimed',
        outcome TEXT,
        session_id TEXT,
        error TEXT,
        attempts INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
      );

      CREATE INDEX IF NOT EXISTS idx_automation_runs_by_automation
      ON automation_runs (automation_id, created_at DESC);
    ";

/// 0001、0004 陆续补上的列；老版本建的表缺它们。
const COLUMNS: [(&str, &str, &str); 13] = [
    ("automations", "target_task_id", "TEXT"),
    ("automations", "bot_delivery_target", "TEXT"),
    ("automations", "mode", "TEXT"),
    ("automations", "end_at", "INTEGER"),
    ("automations", "schedule_rule", "TEXT"),
    (
        "automations",
        "schedule_edited_by_user",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("automations", "thought_level", "TEXT"),
    ("automations", "model_selection", "TEXT"),
    (
        "automations",
        "scheduled_run_count",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("automation_runs", "model_selection", "TEXT"),
    ("automations", "project_id", "TEXT"),
    ("automations", "host_id", "TEXT"),
    ("automations", "additional_directories", "TEXT"),
];

const TARGET_TASK_INDEX: &str = "CREATE INDEX IF NOT EXISTS idx_automations_target_task \
     ON automations(target_task_id) WHERE target_task_id IS NOT NULL";

/// 迁移到当前结构。库级串行：多个进程同时打开时由 `BEGIN IMMEDIATE` 排队。
pub(crate) fn migrate(conn: &mut Connection) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(AUTOMATION_SCHEMA)?;
    for (table, column, definition) in COLUMNS {
        add_column(&tx, table, column, definition)?;
    }
    tx.execute_batch(TARGET_TASK_INDEX)?;
    import_legacy_selections(&tx)?;
    tx.commit()
}

fn has_column(tx: &Transaction<'_>, table: &str, column: &str) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2",
        params![table, column],
        |_| Ok(()),
    )
    .optional()
    .map(|found| found.is_some())
}

fn add_column(
    tx: &Transaction<'_>,
    table: &str,
    column: &str,
    definition: &str,
) -> rusqlite::Result<()> {
    if has_column(tx, table, column)? {
        return Ok(());
    }
    tx.execute_batch(&format!(
        "ALTER TABLE {table} ADD COLUMN {column} {definition}"
    ))?;
    if table == "automations" && column == "scheduled_run_count" {
        tx.execute_batch("UPDATE automations SET scheduled_run_count=run_count")?;
    }
    Ok(())
}

/// 冻结 0002 的编码，不跟随运行时的 provider 表。子代理 profile 里旧的 `builtin:*` 也按它换成模板 id。
pub(crate) fn legacy_provider_name(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "builtin:bigmodel" => "bigmodel-api",
        "builtin:zai" => "zai-api",
        "builtin:bigmodel-start-plan" => "account:bigmodel-start-plan",
        "builtin:zai-start-plan" => "account:zai-start-plan",
        "builtin:bigmodel-coding-plan" => "account:bigmodel-individual-coding-plan",
        "builtin:zai-coding-plan" => "account:zai-individual-coding-plan",
        _ => return None,
    })
}

/// `decodeURIComponent`，失败时原样返回（同 `decodeComponent`）。
fn decode_component(value: &str) -> String {
    fn decode(value: &str) -> Option<String> {
        let bytes = value.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' {
                let hex = value.get(index + 1..index + 3)?;
                if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                out.push(u8::from_str_radix(hex, 16).ok()?);
                index += 3;
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8(out).ok()
    }
    decode(value).unwrap_or_else(|| value.to_string())
}

/// 旧三列（model / provider / thought_level）→ 结构化模型意图。认不出身份返回 `None`。
fn decode_legacy_selection(
    model: Option<&str>,
    provider: Option<&str>,
    thought_level: Option<&str>,
) -> Option<ModelSelection> {
    let value = model?.trim();
    if value.is_empty() {
        return None;
    }
    let mut provider = provider.map_or(String::new(), |p| p.trim().to_string());
    let mut model = value.to_string();
    let mut reasoning_level = thought_level.map(|level| level.trim().to_string());

    if let Some(body) = value.strip_prefix("custom:") {
        let separator = body.find(':')?;
        let parts: Vec<&str> = body.split(':').collect();
        if parts.len() >= 3 && parts[0] == "builtin" {
            provider = format!("builtin:{}", parts[1]);
            model = decode_component(&parts[2..].join(":"));
        } else {
            provider = decode_component(&body[..separator]);
            model = decode_component(&body[separator + 1..]);
        }
    } else if let Some((head, tail)) = value.split_once('/') {
        provider = head.to_string();
        model = tail.to_string();
        if let Some(level_separator) = model.find('$') {
            if level_separator > 0 && level_separator < model.len() - 1 {
                let level = model[level_separator + 1..].trim().to_string();
                if level.is_empty() {
                    return None;
                }
                model.truncate(level_separator);
                reasoning_level = Some(level);
            }
        }
    } else if provider == "glm" || provider == "nocode" {
        // 旧 provider=glm/nocode 是执行后端，不是供应商身份。
        return None;
    }

    let provider = provider.trim();
    let model = model.trim();
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    let provider_id = if provider.starts_with("builtin:") {
        legacy_provider_name(provider)?.to_string()
    } else {
        provider.to_string()
    };
    Some(ModelSelection {
        provider_id,
        model_id: model.to_string(),
        options: reasoning_level
            .filter(|level| !level.is_empty())
            .map(|level| ModelSelectionOptions {
                reasoning_level: Some(level),
            }),
    })
}

/// 0002：把旧三列转成 `model_selection`。无法确定身份的留 SQL NULL（派发时报错，避免静默换模型），
/// 本来就没选模型的写 JSON null（跟随 Workspace 首选）。只填 SQL NULL 的行，重复运行没有效果。
fn import_legacy_selections(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let mut rows = tx.prepare(
        "SELECT automation_id, model, provider, thought_level FROM automations
         WHERE model IS NOT NULL AND model_selection IS NULL",
    )?;
    let legacy = rows
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(rows);
    for (automation_id, model, provider, thought_level) in legacy {
        let decoded = decode_legacy_selection(
            model.as_deref(),
            provider.as_deref(),
            thought_level.as_deref(),
        );
        let encoded = decoded.and_then(|selection| serde_json::to_string(&selection).ok());
        if let Some(encoded) = encoded {
            tx.execute(
                "UPDATE automations SET model_selection = ?1 WHERE automation_id = ?2",
                params![encoded, automation_id],
            )?;
        }
    }
    tx.execute_batch(
        "UPDATE automations SET model_selection='null'
         WHERE model_selection IS NULL AND (model IS NULL OR trim(model)='')",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn columns(conn: &Connection, table: &str) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY name")
            .unwrap();
        let names = statement
            .query_map([table], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        names
    }

    fn indexes(conn: &Connection) -> Vec<String> {
        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='index' AND name LIKE 'idx_%' ORDER BY name")
            .unwrap();
        let names = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        names
    }

    /// 最早发布版本的表：没有后来加的任何列。
    fn oldest_schema(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE automations (
               automation_id TEXT PRIMARY KEY,
               title TEXT NOT NULL DEFAULT '',
               cron_expr TEXT NOT NULL,
               prompt TEXT NOT NULL,
               model TEXT,
               provider TEXT,
               workspace_key TEXT NOT NULL,
               workspace_path TEXT NOT NULL,
               workspace_identity TEXT,
               location_kind TEXT NOT NULL DEFAULT 'local',
               recurring INTEGER NOT NULL DEFAULT 1,
               max_runs INTEGER,
               run_count INTEGER NOT NULL DEFAULT 0,
               enabled INTEGER NOT NULL DEFAULT 1,
               lifecycle_status TEXT NOT NULL DEFAULT 'active',
               next_run_at INTEGER,
               last_run_at INTEGER,
               running INTEGER NOT NULL DEFAULT 0,
               claimed_at INTEGER,
               dispatch_status TEXT NOT NULL DEFAULT 'idle',
               dispatch_attempts INTEGER NOT NULL DEFAULT 0,
               retry_at INTEGER,
               last_error TEXT,
               created_at INTEGER NOT NULL,
               updated_at INTEGER NOT NULL
             );
             CREATE TABLE automation_runs (
               run_id TEXT PRIMARY KEY,
               automation_id TEXT NOT NULL,
               workspace_key TEXT NOT NULL,
               scheduled_at INTEGER,
               trigger TEXT NOT NULL DEFAULT 'schedule',
               dispatch_status TEXT NOT NULL DEFAULT 'claimed',
               outcome TEXT,
               session_id TEXT,
               error TEXT,
               attempts INTEGER NOT NULL DEFAULT 0,
               created_at INTEGER NOT NULL,
               updated_at INTEGER NOT NULL
             );",
        )
        .unwrap();
    }

    fn insert_old(conn: &Connection, id: &str, model: Option<&str>, provider: Option<&str>) {
        conn.execute(
            "INSERT INTO automations (automation_id, cron_expr, prompt, model, provider,
               workspace_key, workspace_path, run_count, created_at, updated_at)
             VALUES (?1, '* * * * *', 'p', ?2, ?3, '/w', '/w', 7, 1, 1)",
            params![id, model, provider],
        )
        .unwrap();
    }

    fn selection(conn: &Connection, id: &str) -> Option<String> {
        conn.query_row(
            "SELECT model_selection FROM automations WHERE automation_id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn fresh_database_gets_the_full_shape() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn).unwrap();
        let automations = columns(&conn, "automations");
        assert_eq!(automations.len(), 37, "{automations:?}");
        for column in [
            "project_id",
            "host_id",
            "additional_directories",
            "bot_delivery_target",
            "scheduled_run_count",
        ] {
            assert!(automations.iter().any(|name| name == column), "{column}");
        }
        assert_eq!(columns(&conn, "automation_runs").len(), 13);
        assert_eq!(
            indexes(&conn),
            vec![
                "idx_automation_runs_by_automation",
                "idx_automations_due",
                "idx_automations_retry",
                "idx_automations_target_task",
                "idx_automations_workspace",
            ]
        );
    }

    #[test]
    fn migrating_twice_changes_nothing() {
        let mut conn = Connection::open_in_memory().unwrap();
        oldest_schema(&conn);
        insert_old(&conn, "a", Some("zai/glm-5$high"), None);
        migrate(&mut conn).unwrap();
        let (first_columns, first_indexes, first_selection) = (
            columns(&conn, "automations"),
            indexes(&conn),
            selection(&conn, "a"),
        );
        migrate(&mut conn).unwrap();
        migrate(&mut conn).unwrap();
        assert_eq!(columns(&conn, "automations"), first_columns);
        assert_eq!(indexes(&conn), first_indexes);
        assert_eq!(selection(&conn, "a"), first_selection);
    }

    #[test]
    fn old_tables_gain_missing_columns_and_backfill_scheduled_runs() {
        let mut conn = Connection::open_in_memory().unwrap();
        oldest_schema(&conn);
        insert_old(&conn, "a", None, None);
        migrate(&mut conn).unwrap();
        let (scheduled, run_count): (i64, i64) = conn
            .query_row(
                "SELECT scheduled_run_count, run_count FROM automations WHERE automation_id='a'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((scheduled, run_count), (7, 7));
        assert!(columns(&conn, "automation_runs")
            .iter()
            .any(|name| name == "model_selection"));
    }

    #[test]
    fn scheduled_run_count_is_not_backfilled_twice() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn).unwrap();
        conn.execute_batch(
            "INSERT INTO automations (automation_id, cron_expr, prompt, workspace_key,
               workspace_path, run_count, scheduled_run_count, created_at, updated_at)
             VALUES ('a', '* * * * *', 'p', '/w', '/w', 9, 2, 1, 1)",
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        let scheduled: i64 = conn
            .query_row("SELECT scheduled_run_count FROM automations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(scheduled, 2);
    }

    #[test]
    fn legacy_rows_are_imported_like_migration_0002() {
        let mut conn = Connection::open_in_memory().unwrap();
        oldest_schema(&conn);
        insert_old(&conn, "plain", Some("zai/glm-5"), None);
        insert_old(&conn, "level", Some("zai/glm-5$high"), None);
        insert_old(&conn, "backend", Some("glm-5"), Some("nocode"));
        insert_old(&conn, "followed", None, None);
        insert_old(&conn, "blank", Some("  "), None);
        insert_old(
            &conn,
            "custom",
            Some("custom:my%20provider:model%2Fname"),
            None,
        );
        insert_old(&conn, "builtin", Some("custom:builtin:zai:glm:5"), None);
        insert_old(&conn, "unknown", Some("custom:builtin:nope:glm"), None);
        migrate(&mut conn).unwrap();

        assert_eq!(
            selection(&conn, "plain").as_deref(),
            Some(r#"{"providerId":"zai","modelId":"glm-5"}"#)
        );
        assert_eq!(
            selection(&conn, "level").as_deref(),
            Some(r#"{"providerId":"zai","modelId":"glm-5","options":{"reasoningLevel":"high"}}"#)
        );
        assert_eq!(selection(&conn, "backend"), None);
        assert_eq!(selection(&conn, "followed").as_deref(), Some("null"));
        assert_eq!(selection(&conn, "blank").as_deref(), Some("null"));
        assert_eq!(
            selection(&conn, "custom").as_deref(),
            Some(r#"{"providerId":"my provider","modelId":"model/name"}"#)
        );
        assert_eq!(
            selection(&conn, "builtin").as_deref(),
            Some(r#"{"providerId":"zai-api","modelId":"glm:5"}"#)
        );
        assert_eq!(selection(&conn, "unknown"), None);
    }

    #[test]
    fn import_never_overwrites_a_selection_that_is_already_there() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn).unwrap();
        conn.execute_batch(
            r#"INSERT INTO automations (automation_id, cron_expr, prompt, model, model_selection,
                 workspace_key, workspace_path, created_at, updated_at)
               VALUES ('a', '* * * * *', 'p', 'zai/old', '{"providerId":"p","modelId":"m"}',
                 '/w', '/w', 1, 1)"#,
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        assert_eq!(
            selection(&conn, "a").as_deref(),
            Some(r#"{"providerId":"p","modelId":"m"}"#)
        );
    }

    #[test]
    fn decode_component_matches_decode_uri_component() {
        assert_eq!(decode_component("a%20b"), "a b");
        assert_eq!(decode_component("%E4%B8%AD"), "中");
        assert_eq!(decode_component("中%20"), "中 ");
        // 非法转义原样保留。
        assert_eq!(decode_component("100%"), "100%");
        assert_eq!(decode_component("%zz"), "%zz");
        assert_eq!(decode_component("%E4"), "%E4");
    }

    #[test]
    fn hostile_legacy_values_do_not_panic() {
        for value in [
            "custom:",
            "custom::",
            "custom:builtin:",
            "/",
            "/x",
            "x/",
            "a/$",
            "a/b$",
            "a/$b",
        ] {
            let _ = decode_legacy_selection(Some(value), Some("p"), Some("t"));
        }
        assert_eq!(
            decode_legacy_selection(Some("a/b$"), None, None).map(|s| s.model_id),
            Some("b$".into())
        );
        assert_eq!(decode_legacy_selection(None, None, None), None);
    }
}
