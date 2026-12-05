//! 项目权限规则持久化：库文件与原版同构，但落在 NoCode 自己的数据目录。
//!
//! 库文件 `~/.nocode/cli/db/db.sqlite`（`storage.sessionDbPath` 可覆盖），规则存在
//! `local_setting(scope='project', scope_id=<project id>, namespace='permission', key='ruleset')`，
//! 旧数据回退到 `permission` 表。建表语句与原版 migration 逐字一致且都是 `if not exists`，
//! 所以 Rust 先建库时，原版之后打开也能照常跑完迁移。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::Value;

use super::rules::PermissionRuleset;

const NAMESPACE: &str = "permission";
const RULESET_KEY: &str = "ruleset";
const SCHEMA_VERSION: i64 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// 项目规则的存取后端（测试可注入内存实现）。
pub trait ProjectRuleStore: Send + Sync {
    /// 读当前项目规则；无记录返回 None。
    fn load(&self) -> Result<Option<PermissionRuleset>, String>;
    fn save(&self, ruleset: &PermissionRuleset) -> Result<(), String>;
}

/// `NOCODE_STORAGE_DIR`、`NOCODE_DATA_DIR`、`NOCODE_DATA_DIR` 依次优先，
/// 否则 `~/.nocode`。
fn storage_root() -> Option<PathBuf> {
    let overrides = [
        "NOCODE_STORAGE_DIR",
        "NOCODE_DATA_DIR",
        "NOCODE_DATA_DIR",
    ];
    if let Some(dir) = overrides
        .iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    Some(nocode_providers::config::data_dir())
}

/// 默认会话库路径 `<root>/cli/db/db.sqlite`（root 基名已是 cli 时不重复）。
pub fn default_session_db_path() -> Option<PathBuf> {
    let root = storage_root()?;
    let cli = if root.file_name().is_some_and(|name| name == "cli") {
        root
    } else {
        root.join("cli")
    };
    Some(cli.join("db").join("db.sqlite"))
}

/// 目录 → 项目 id（原版 `createProjectId`）：`proj_<slug>`，slug 最长 80。
pub fn project_id_for(directory: &Path) -> String {
    let lowered = directory.to_string_lossy().to_lowercase();
    let mut slug = String::with_capacity(lowered.len());
    let mut in_gap = false;
    for c in lowered.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-') {
            slug.push(c);
            in_gap = false;
        } else if !in_gap {
            slug.push('-');
            in_gap = true;
        }
    }
    // JS 的 slice(0, 80) 按 UTF-16 单元计；slug 全是 ASCII，字节下标等价。
    let trimmed = slug.trim_matches('-');
    let cut = &trimmed[..trimmed.len().min(80)];
    if cut.is_empty() {
        "proj_default".to_string()
    } else {
        format!("proj_{cut}")
    }
}

/// 本地 SQLite 实现。
pub struct SqliteRuleStore {
    db_path: PathBuf,
    project_id: String,
}

impl SqliteRuleStore {
    pub fn new(db_path: impl Into<PathBuf>, project_id: impl Into<String>) -> Self {
        Self {
            db_path: db_path.into(),
            project_id: project_id.into(),
        }
    }

    fn read(&self) -> Result<Option<String>, rusqlite::Error> {
        let conn = Connection::open_with_flags(
            &self.db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        if table_exists(&conn, "local_setting")? {
            let value: Option<String> = conn
                .query_row(
                    "select value from local_setting where scope = 'project' and scope_id = ?1 \
                     and namespace = ?2 and key = ?3",
                    params![self.project_id, NAMESPACE, RULESET_KEY],
                    |row| row.get(0),
                )
                .optional()?;
            if value.is_some() {
                return Ok(value);
            }
        }
        if table_exists(&conn, "permission")? {
            return conn
                .query_row(
                    "select data from permission where project_id = ?1",
                    params![self.project_id],
                    |row| row.get(0),
                )
                .optional();
        }
        Ok(None)
    }

    fn write(&self, value: &str) -> Result<(), rusqlite::Error> {
        let mut conn = Connection::open(&self.db_path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        let tx = conn.transaction()?;
        tx.execute_batch(LOCAL_SETTING_DDL)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        tx.execute(
            "insert into local_setting \
             (scope, scope_id, namespace, key, value, schema_version, time_created, time_updated) \
             values ('project', ?1, ?2, ?3, ?4, ?5, ?6, ?6) \
             on conflict(scope, scope_id, namespace, key) do update set \
             value = excluded.value, schema_version = excluded.schema_version, \
             time_updated = excluded.time_updated",
            params![
                self.project_id,
                NAMESPACE,
                RULESET_KEY,
                value,
                SCHEMA_VERSION,
                now
            ],
        )?;
        tx.commit()
    }
}

/// 原版 migration `0002_local_setting`。
const LOCAL_SETTING_DDL: &str = "
create table if not exists local_setting (
  scope text not null,
  scope_id text not null,
  namespace text not null,
  key text not null,
  value text not null,
  schema_version integer not null,
  time_created integer not null,
  time_updated integer not null,
  primary key (scope, scope_id, namespace, key)
);
create index if not exists local_setting_scope_idx on local_setting(scope, scope_id);
create index if not exists local_setting_namespace_key_idx on local_setting(namespace, key);
";

fn table_exists(conn: &Connection, name: &str) -> Result<bool, rusqlite::Error> {
    conn.query_row(
        "select 1 from sqlite_master where type = 'table' and name = ?1",
        params![name],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
}

impl ProjectRuleStore for SqliteRuleStore {
    fn load(&self) -> Result<Option<PermissionRuleset>, String> {
        // 库不存在 = 没有规则；只读路径绝不创建文件。
        if !self.db_path.exists() {
            return Ok(None);
        }
        let text = self.read().map_err(|e| e.to_string())?;
        match text {
            None => Ok(None),
            Some(text) => serde_json::from_str::<Value>(&text)
                .map(|value| Some(PermissionRuleset::from_value(value)))
                .map_err(|e| e.to_string()),
        }
    }

    fn save(&self, ruleset: &PermissionRuleset) -> Result<(), String> {
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let value = serde_json::to_string(&ruleset.to_value()).map_err(|e| e.to_string())?;
        self.write(&value).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::rules::{PermissionRule, PermissionUpdate, RuleBehavior};
    use serde_json::json;

    fn sample() -> PermissionRuleset {
        let mut ruleset = PermissionRuleset::default();
        ruleset.apply(&[PermissionUpdate::add_rules(
            RuleBehavior::Allow,
            vec![PermissionRule::new("Bash", Some("npm run build:*"))],
        )]);
        ruleset
    }

    #[test]
    fn project_ids_match_the_original_slug() {
        assert_eq!(
            project_id_for(Path::new("/Users/Me/git/My Project")),
            "proj_users-me-git-my-project"
        );
        assert_eq!(project_id_for(Path::new("///")), "proj_default");
        let long = format!("/{}", "a".repeat(100));
        assert_eq!(project_id_for(Path::new(&long)).len(), 5 + 80);
    }

    #[test]
    fn default_path_lives_under_the_cli_root() {
        let path = default_session_db_path().unwrap();
        assert!(path.ends_with("cli/db/db.sqlite"), "{}", path.display());
    }

    #[test]
    fn missing_database_reads_empty_and_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/db.sqlite");
        let store = SqliteRuleStore::new(&path, "proj_x");
        assert_eq!(store.load().unwrap(), None);
        assert!(!path.exists());
    }

    #[test]
    fn saves_into_local_setting_with_the_original_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db/db.sqlite");
        let store = SqliteRuleStore::new(&path, "proj_x");
        store.save(&sample()).unwrap();
        store.save(&sample()).unwrap();

        assert_eq!(store.load().unwrap().unwrap().allow, sample().allow);
        let conn = Connection::open(&path).unwrap();
        let (value, version): (String, i64) = conn
            .query_row(
                "select value, schema_version from local_setting \
                 where scope='project' and scope_id='proj_x' and namespace='permission' and key='ruleset'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(version, 1);
        let parsed: Value = serde_json::from_str(&value).unwrap();
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["allow"][0]["toolName"], "Bash");
        assert_eq!(parsed["allow"][0]["ruleContent"], "npm run build:*");
    }

    #[test]
    fn projects_do_not_share_rules() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        SqliteRuleStore::new(&path, "proj_a")
            .save(&sample())
            .unwrap();
        assert_eq!(SqliteRuleStore::new(&path, "proj_b").load().unwrap(), None);
    }

    #[test]
    fn falls_back_to_the_legacy_permission_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "create table permission (project_id text primary key, data text not null);",
        )
        .unwrap();
        conn.execute(
            "insert into permission (project_id, data) values ('proj_old', ?1)",
            params![json!({"deny": [{"toolName": "Write"}]}).to_string()],
        )
        .unwrap();
        drop(conn);
        let loaded = SqliteRuleStore::new(&path, "proj_old")
            .load()
            .unwrap()
            .unwrap();
        assert_eq!(loaded.deny, vec![PermissionRule::new("Write", None)]);
    }

    #[test]
    fn corrupt_value_is_an_error_not_an_empty_ruleset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let store = SqliteRuleStore::new(&path, "proj_x");
        store.save(&sample()).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute("update local_setting set value = 'not json'", [])
            .unwrap();
        drop(conn);
        assert!(store.load().is_err());
    }
}
