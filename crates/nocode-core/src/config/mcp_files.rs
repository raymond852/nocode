//! 设置页的 MCP 配置文件读写（原版 `mcpSyncService` 的目录配置部分）。
//!
//! 用户级是 `<cli>/config.json` 的 `mcp.servers`，工作区是 `<ws>/.nocode/config.json`；
//! 某一级一个 server 都没有时列出同级 `.agents/mcp.json` 的 `mcpServers`，那里的条目
//! 只能开关。新增、改写、删除总写 NoCode 自己的文件。改写只动这一项，其余内容和键顺序
//! 原样保留；文件读不了或不是 JSON 对象时报错，不当成空文件覆盖。

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value};

use super::{json_config_path, patch_config_file};

/// 条目所在的文件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpFileSource {
    /// `config.json` 的 `mcp.servers`。
    Nocode,
    /// `.agents/mcp.json` 的 `mcpServers`。
    Agents,
}

impl McpFileSource {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "nocode" => Some(Self::Nocode),
            "agents" => Some(Self::Agents),
            _ => None,
        }
    }

    fn keys(self) -> &'static [&'static str] {
        match self {
            Self::Nocode => &["mcp", "servers"],
            Self::Agents => &["mcpServers"],
        }
    }
}

/// 用户级或某个工作区。
#[derive(Debug, Clone, Copy)]
pub enum McpFileScope<'a> {
    User,
    Workspace(&'a Path),
}

impl McpFileScope<'_> {
    /// 这一级在 `source` 里的文件路径。
    pub fn file(self, source: McpFileSource) -> PathBuf {
        match (self, source) {
            (Self::User, McpFileSource::Nocode) => json_config_path(),
            (Self::User, McpFileSource::Agents) => dirs::home_dir()
                .unwrap_or_default()
                .join(".agents")
                .join("mcp.json"),
            (Self::Workspace(root), McpFileSource::Nocode) => {
                root.join(".nocode").join("config.json")
            }
            (Self::Workspace(root), McpFileSource::Agents) => root.join(".agents").join("mcp.json"),
        }
    }
}

/// 列表里的一条 server：原样的 JSON 声明和它所在的文件。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpFileServer {
    pub name: String,
    pub config: Value,
    pub enabled: bool,
    pub source: McpFileSource,
    pub file_path: PathBuf,
}

/// `readDirectoryServersFromPreferredSources`：NoCode 文件有 server 就只列它，否则列 `.agents`。
pub fn list_mcp_file_servers(scope: McpFileScope<'_>) -> Result<Vec<McpFileServer>, String> {
    let servers = read_file_servers(scope, McpFileSource::Nocode)?;
    if !servers.is_empty() {
        return Ok(servers);
    }
    read_file_servers(scope, McpFileSource::Agents)
}

/// 新增或整条替换一条 server（NoCode 文件）；已有的名字留在原位，新名字排在最后。
pub fn upsert_mcp_file_server(
    scope: McpFileScope<'_>,
    name: &str,
    config: Value,
) -> Result<(), String> {
    upsert_mcp_server_in_file(&scope.file(McpFileSource::Nocode), name, config)
}

/// 同 [`upsert_mcp_file_server`]，直接给出 NoCode 配置文件的路径（外部 Agent 导入用）。
pub fn upsert_mcp_server_in_file(path: &Path, name: &str, config: Value) -> Result<(), String> {
    patch_config_file(path, |root| {
        let servers = servers_mut(root, McpFileSource::Nocode);
        migrate_legacy_enable(servers);
        servers.insert(name.to_string(), config);
    })
}

/// 删除一条 server（NoCode 文件），返回是否删掉了；不存在时不写盘。
pub fn delete_mcp_file_server(scope: McpFileScope<'_>, name: &str) -> Result<bool, String> {
    let path = scope.file(McpFileSource::Nocode);
    let present = read_json_object(&path)?
        .as_ref()
        .and_then(|root| servers_at(root, McpFileSource::Nocode))
        .is_some_and(|servers| servers.contains_key(name));
    if !present {
        return Ok(false);
    }
    patch_config_file(&path, |root| {
        servers_mut(root, McpFileSource::Nocode).shift_remove(name);
    })?;
    Ok(true)
}

/// 开关一条 server，写回它所在的文件：停用写 `enabled: false`，启用删掉 `enabled` 和旧的
/// `enable`（启用是默认态）。条目不存在或不是对象时不写盘，返回 false。
pub fn set_mcp_file_server_enabled(
    scope: McpFileScope<'_>,
    source: McpFileSource,
    name: &str,
    enabled: bool,
) -> Result<bool, String> {
    let path = scope.file(source);
    let present = read_json_object(&path)?
        .as_ref()
        .and_then(|root| servers_at(root, source))
        .is_some_and(|servers| servers.get(name).is_some_and(Value::is_object));
    if !present {
        return Ok(false);
    }
    patch_config_file(&path, |root| {
        if let Some(Value::Object(server)) = servers_mut(root, source).get_mut(name) {
            set_enabled(server, enabled);
        }
    })?;
    Ok(true)
}

fn read_file_servers(
    scope: McpFileScope<'_>,
    source: McpFileSource,
) -> Result<Vec<McpFileServer>, String> {
    let path = scope.file(source);
    let Some(mut root) = read_json_object(&path)? else {
        return Ok(Vec::new());
    };
    let Some(servers) = servers_at(&root, source) else {
        return Ok(Vec::new());
    };
    let mut servers = servers.clone();
    if migrate_legacy_enable(&mut servers) {
        // 旧的 `enable` 就地折叠成 `enabled` 写回；写不了不影响这次读到的结果
        *servers_mut(&mut root, source) = servers.clone();
        if let Err(error) = super::atomic_write_json(&path, &Value::Object(root)) {
            tracing::warn!("mcp config: cannot rewrite legacy enable flags: {error}");
        }
    }
    Ok(servers
        .into_iter()
        .map(|(name, config)| McpFileServer {
            enabled: config.get("enabled") != Some(&Value::Bool(false)),
            name,
            config,
            source,
            file_path: path.clone(),
        })
        .collect())
}

/// 缺文件给 None；读不了、不是 JSON 或不是对象都报错。
fn read_json_object(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Unable to read MCP config file {}: {error}",
                path.display()
            ))
        }
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        Ok(_) => Err(format!(
            "MCP config file {} must be a JSON object",
            path.display()
        )),
        Err(error) => Err(format!(
            "Unable to parse MCP config file {}: {error}",
            path.display()
        )),
    }
}

fn servers_at(root: &Map<String, Value>, source: McpFileSource) -> Option<&Map<String, Value>> {
    let mut current = root;
    for key in source.keys() {
        current = current.get(*key)?.as_object()?;
    }
    Some(current)
}

fn servers_mut(root: &mut Map<String, Value>, source: McpFileSource) -> &mut Map<String, Value> {
    super::object_at(root, source.keys())
}

fn set_enabled(server: &mut Map<String, Value>, enabled: bool) {
    server.shift_remove("enable");
    if enabled {
        server.shift_remove("enabled");
    } else {
        server.insert("enabled".to_string(), Value::Bool(false));
    }
}

/// `migrateLegacyEnableFlag`：带旧 `enable` 的条目折叠成 `enabled`，冲突时以停用为准。
fn migrate_legacy_enable(servers: &mut Map<String, Value>) -> bool {
    let mut changed = false;
    for config in servers.values_mut() {
        let Value::Object(server) = config else {
            continue;
        };
        if !server.contains_key("enable") {
            continue;
        }
        changed = true;
        let disabled = server.get("enable") == Some(&Value::Bool(false))
            || server.get("enabled") == Some(&Value::Bool(false));
        if disabled {
            // 停用标记留在原来 `enabled` 的位置（没有就排到最后）
            server.shift_remove("enable");
            server.insert("enabled".to_string(), Value::Bool(false));
        } else {
            set_enabled(server, true);
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn workspace_servers_keep_file_order_and_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let file = ws.join(".nocode/config.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            r#"{"zeta":1,"mcp":{"timeout":5,"servers":{"b":{"type":"stdio","command":"b"},"a":{"type":"http","url":"https://a"}}},"alpha":true}"#,
        )
        .unwrap();
        let scope = McpFileScope::Workspace(ws);
        let names: Vec<String> = list_mcp_file_servers(scope)
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["b", "a"]);

        upsert_mcp_file_server(scope, "c", json!({"type":"stdio","command":"c"})).unwrap();
        upsert_mcp_file_server(scope, "b", json!({"type":"stdio","command":"b2"})).unwrap();
        let rows = list_mcp_file_servers(scope).unwrap();
        let names: Vec<&str> = rows.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["b", "a", "c"]);
        assert_eq!(rows[0].config["command"], "b2");
        assert_eq!(rows[0].source, McpFileSource::Nocode);
        let text = read(&file);
        assert!(text.ends_with("}\n"), "{text}");
        assert!(text.find("\"zeta\"").unwrap() < text.find("\"mcp\"").unwrap());
        assert!(text.find("\"mcp\"").unwrap() < text.find("\"alpha\"").unwrap());
        assert!(text.contains("\"timeout\": 5"), "{text}");

        assert!(delete_mcp_file_server(scope, "b").unwrap());
        assert!(!delete_mcp_file_server(scope, "missing").unwrap());
        let names: Vec<String> = list_mcp_file_servers(scope)
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["a", "c"]);
    }

    #[test]
    fn toggling_writes_enabled_false_and_clears_it_on_enable() {
        let dir = tempfile::tempdir().unwrap();
        let scope = McpFileScope::Workspace(dir.path());
        upsert_mcp_file_server(scope, "s", json!({"type":"stdio","command":"x"})).unwrap();
        assert!(set_mcp_file_server_enabled(scope, McpFileSource::Nocode, "s", false).unwrap());
        let row = &list_mcp_file_servers(scope).unwrap()[0];
        assert!(!row.enabled);
        assert_eq!(row.config["enabled"], false);
        assert!(set_mcp_file_server_enabled(scope, McpFileSource::Nocode, "s", true).unwrap());
        let row = &list_mcp_file_servers(scope).unwrap()[0];
        assert!(row.enabled);
        assert!(row.config.get("enabled").is_none(), "{}", row.config);
        assert!(
            !set_mcp_file_server_enabled(scope, McpFileSource::Nocode, "nope", false).unwrap()
        );
    }

    #[test]
    fn agents_file_is_listed_only_when_nocode_has_no_servers() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let agents = ws.join(".agents/mcp.json");
        std::fs::create_dir_all(agents.parent().unwrap()).unwrap();
        std::fs::write(
            &agents,
            r#"{"mcpServers":{"shared":{"command":"npx","enable":false}},"other":1}"#,
        )
        .unwrap();
        let scope = McpFileScope::Workspace(ws);
        let rows = list_mcp_file_servers(scope).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source, McpFileSource::Agents);
        assert!(!rows[0].enabled, "legacy enable:false wins");
        // 旧字段已就地迁移
        let text = read(&agents);
        assert!(!text.contains("\"enable\""), "{text}");
        assert!(text.contains("\"enabled\": false"), "{text}");
        assert!(text.contains("\"other\": 1"), "{text}");

        assert!(set_mcp_file_server_enabled(scope, McpFileSource::Agents, "shared", true).unwrap());
        assert!(list_mcp_file_servers(scope).unwrap()[0].enabled);

        upsert_mcp_file_server(scope, "own", json!({"type":"stdio","command":"x"})).unwrap();
        let rows = list_mcp_file_servers(scope).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "own");
        assert_eq!(rows[0].source, McpFileSource::Nocode);
    }

    #[test]
    fn broken_files_are_reported_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".nocode/config.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{broken").unwrap();
        let scope = McpFileScope::Workspace(dir.path());
        assert!(list_mcp_file_servers(scope)
            .unwrap_err()
            .contains("Unable to parse"));
        assert!(upsert_mcp_file_server(scope, "a", json!({})).is_err());
        assert!(delete_mcp_file_server(scope, "a").is_err());
        assert_eq!(read(&file), "{broken");
        std::fs::write(&file, "[1]").unwrap();
        assert!(list_mcp_file_servers(scope)
            .unwrap_err()
            .contains("must be a JSON object"));
    }
}
