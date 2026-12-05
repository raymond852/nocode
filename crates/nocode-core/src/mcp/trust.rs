//! 工作区 MCP 信任（对齐原版 `bootstrap/src/workspace-mcp-trust`）。
//!
//! 项目文件声明的 server 能执行任意命令，所以声明摘要被授权之前不连接、调用直接失败。
//! 授权绑定声明内容：改了命令、参数、环境或来源文件都要重新授权。用户、插件、内建来源放行。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use nocode_providers::config::{McpServerEntry, McpTransportKind};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::stdio::normalize_stdio_command;
use crate::config::{
    lexical_join, write_private_file, DiagnosticSeverity, LoadedConfig, McpServerSource,
};

pub const WORKSPACE_MCP_PENDING_TRUST: &str = "workspace_mcp_pending_trust";
pub const WORKSPACE_MCP_DECLARATION_CHANGED: &str = "workspace_mcp_declaration_changed";
pub const WORKSPACE_MCP_TRUST_UNAVAILABLE: &str = "workspace_mcp_trust_unavailable";

const STORE_NAME: &str = "workspace-mcp-trust-v1.json";
const LOCK_RETRY: Duration = Duration::from_millis(25);
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// 崩溃进程留下的锁，超过这个年龄视为失效。
const LOCK_STALE_AFTER: Duration = Duration::from_secs(30);
const MASK: &str = "••••";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TrustRecord {
    workspace_identity: String,
    server_name: String,
    declaration_digest: String,
    granted_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TrustStore {
    schema_version: u32,
    records: Vec<TrustRecord>,
}

/// 设置页展示的审阅内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceMcpTrustReview {
    pub declaration_digest: String,
    pub configured_enabled: bool,
    pub transport: String,
    pub source_paths: Vec<String>,
    pub display: String,
    pub trusted: bool,
}

#[derive(Debug, Clone)]
struct Declaration {
    config: McpServerEntry,
    source_paths: Vec<String>,
    digest: String,
}

/// 一次配置快照上的信任视图；授权记录每次现读，配置变化要重新 [`Self::discover`]。
#[derive(Debug, Clone)]
pub struct WorkspaceMcpTrust {
    working_directory: PathBuf,
    workspace_identity: String,
    store_path: PathBuf,
    declarations: BTreeMap<String, Declaration>,
    /// 项目配置解析失败：声明不可信，全部拒绝。
    unreadable: bool,
}

/// 信任文件路径：只看用户配置，项目的 `storage.dir` 不能选择信任文件。
pub fn trust_store_path(config: &LoadedConfig) -> PathBuf {
    let root =
        config
            .storage
            .dir
            .as_ref()
            .map_or_else(nocode_providers::config::data_dir, |dir| {
                let raw = dir.0.trim();
                let path = match raw.strip_prefix("~/") {
                    Some(rest) => dirs::home_dir()
                        .unwrap_or_else(|| PathBuf::from("."))
                        .join(rest),
                    None => PathBuf::from(raw),
                };
                path
            });
    root.join("security").join(STORE_NAME)
}

impl WorkspaceMcpTrust {
    pub fn discover(
        config: &LoadedConfig,
        working_directory: &Path,
        workspace_identity: Option<&str>,
    ) -> Self {
        let working = working_directory.to_string_lossy().into_owned();
        let identity = workspace_identity
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&working)
            .to_string();
        let unreadable = config.diagnostics.iter().any(|item| {
            item.severity == DiagnosticSeverity::Error
                && item.file_path.as_ref() != Some(&config.user_config_path)
        });
        let mut declarations = BTreeMap::new();
        for (name, entry) in &config.mcp.servers {
            if config.mcp_sources.get(name) != Some(&McpServerSource::Project) {
                continue;
            }
            let source_paths: Vec<String> = config
                .mcp_source_paths
                .get(name)
                .into_iter()
                .flatten()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            let digest =
                declaration_digest(&identity, working_directory, name, &source_paths, entry);
            declarations.insert(
                name.clone(),
                Declaration {
                    config: entry.clone(),
                    source_paths,
                    digest,
                },
            );
        }
        Self {
            working_directory: working_directory.to_path_buf(),
            workspace_identity: identity,
            store_path: trust_store_path(config),
            declarations,
            unreadable,
        }
    }

    fn read_records(&self) -> Result<Vec<TrustRecord>, String> {
        read_store(&self.store_path)
    }

    fn matches(&self, record: &TrustRecord, name: &str, digest: &str) -> bool {
        record.workspace_identity == self.workspace_identity
            && record.server_name == name
            && record.declaration_digest == digest
    }

    /// 需要审阅的声明；损坏的信任文件不能让已有声明显示成可信。
    pub fn inspect(&self) -> BTreeMap<String, WorkspaceMcpTrustReview> {
        let records = self.read_records().unwrap_or_default();
        self.declarations
            .iter()
            .map(|(name, entry)| {
                let review = WorkspaceMcpTrustReview {
                    declaration_digest: entry.digest.clone(),
                    configured_enabled: entry.config.is_enabled(),
                    transport: entry
                        .config
                        .transport()
                        .map_or("stdio", McpTransportKind::as_str)
                        .to_string(),
                    source_paths: entry.source_paths.clone(),
                    display: display_config(&entry.config, &self.working_directory),
                    trusted: records.iter().any(|r| self.matches(r, name, &entry.digest)),
                };
                (name.clone(), review)
            })
            .collect()
    }

    /// 准入判定：非项目来源放行；项目来源要已启用且摘要已授权。
    pub fn allows(&self, name: &str, source: Option<McpServerSource>) -> bool {
        if source != Some(McpServerSource::Project) {
            return true;
        }
        if self.unreadable {
            return false;
        }
        let Some(entry) = self.declarations.get(name) else {
            return false;
        };
        if !entry.config.is_enabled() {
            return false;
        }
        self.read_records()
            .is_ok_and(|records| records.iter().any(|r| self.matches(r, name, &entry.digest)))
    }

    /// 记录授权决定。摘要对不上说明声明已变，必须重新审阅。
    pub fn decide(
        &self,
        name: &str,
        declaration_digest: &str,
        trusted: bool,
    ) -> Result<(), String> {
        let entry = self
            .declarations
            .get(name)
            .filter(|entry| entry.digest == declaration_digest)
            .ok_or_else(|| WORKSPACE_MCP_DECLARATION_CHANGED.to_string())?;
        let _lock = FileLock::acquire(&self.store_path)?;
        let current = read_store(&self.store_path)?;
        let mut records: Vec<TrustRecord> = current
            .into_iter()
            .filter(|record| !self.matches(record, name, declaration_digest))
            .collect();
        if trusted {
            records.push(TrustRecord {
                workspace_identity: self.workspace_identity.clone(),
                server_name: name.to_string(),
                declaration_digest: entry.digest.clone(),
                granted_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            });
        }
        let store = TrustStore {
            schema_version: 1,
            records,
        };
        let text = serde_json::to_string(&store).map_err(|e| e.to_string())?;
        let temp = self
            .store_path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        let written = write_private_file(&temp, text.as_bytes())
            .and_then(|()| std::fs::rename(&temp, &self.store_path));
        if let Err(error) = written {
            let _ = std::fs::remove_file(&temp);
            return Err(error.to_string());
        }
        Ok(())
    }
}

fn read_store(path: &Path) -> Result<Vec<TrustRecord>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    let store: TrustStore = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if store.schema_version != 1 {
        return Err(format!(
            "unsupported schemaVersion {}",
            store.schema_version
        ));
    }
    for record in &store.records {
        let digest_ok = record.declaration_digest.len() == 64
            && record
                .declaration_digest
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !digest_ok
            || record.workspace_identity.is_empty()
            || record.server_name.is_empty()
            || chrono::DateTime::parse_from_rfc3339(&record.granted_at).is_err()
        {
            return Err("invalid trust record".to_string());
        }
    }
    Ok(store.records)
}

/// 跨进程互斥：`create_new` 抢占锁文件。
struct FileLock {
    path: PathBuf,
}

impl FileLock {
    fn acquire(target: &Path) -> Result<Self, String> {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let path = target.with_extension("json.lock");
        let started = SystemTime::now();
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Self { path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = std::fs::metadata(&path)
                        .and_then(|meta| meta.modified())
                        .ok()
                        .and_then(|modified| modified.elapsed().ok())
                        .is_some_and(|age| age > LOCK_STALE_AFTER);
                    if stale {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    if started.elapsed().unwrap_or_default() > LOCK_TIMEOUT {
                        return Err(format!("timed out waiting for {}", path.display()));
                    }
                    std::thread::sleep(LOCK_RETRY);
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 摘要用的执行配置：不含 enabled 与来源，只含决定实际执行内容的字段。
fn execution_config(entry: &McpServerEntry, working_directory: &Path) -> Value {
    let mut config = Map::new();
    let transport = entry.transport();
    config.insert(
        "type".to_string(),
        json!(transport.map_or("stdio", McpTransportKind::as_str)),
    );
    if let Some(value) = entry.always_load {
        config.insert("alwaysLoad".to_string(), json!(value));
    }
    if let Some(value) = &entry.isolation {
        config.insert("isolation".to_string(), json!(value));
    }
    if let Some(value) = &entry.protocol_version {
        config.insert("protocolVersion".to_string(), json!(value));
    }
    if let Some(value) = entry.timeout_ms {
        config.insert("timeoutMs".to_string(), json!(value));
    }
    match transport {
        Some(McpTransportKind::Http | McpTransportKind::Sse) => {
            if let Some(url) = &entry.url {
                config.insert("url".to_string(), json!(url));
            }
            config.insert("headers".to_string(), json!(entry.headers));
            if let Some(oauth) = &entry.oauth {
                config.insert("oauth".to_string(), json!(oauth));
            }
        }
        _ => {
            let (command, args) = normalize_stdio_command(&entry.command, &entry.args);
            config.insert("command".to_string(), json!(command));
            config.insert("args".to_string(), json!(args));
            config.insert("env".to_string(), json!(entry.env));
            let cwd = match &entry.cwd {
                Some(cwd) => lexical_join(working_directory, cwd),
                None => working_directory.to_path_buf(),
            };
            config.insert("cwd".to_string(), json!(cwd.to_string_lossy()));
        }
    }
    Value::Object(config)
}

/// 键排序的紧凑 JSON；不依赖 serde_json 的 map 顺序特性。
fn canonical_json(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*key).clone()).to_string());
                out.push(':');
                canonical_json(&map[key.as_str()], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                canonical_json(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn declaration_digest(
    workspace_identity: &str,
    working_directory: &Path,
    server_name: &str,
    source_paths: &[String],
    entry: &McpServerEntry,
) -> String {
    let declaration = json!({
        "version": 1,
        "workspaceIdentity": workspace_identity,
        "workingDirectory": working_directory.to_string_lossy(),
        "serverName": server_name,
        "sourcePaths": source_paths,
        "config": execution_config(entry, working_directory),
    });
    let mut text = String::new();
    canonical_json(&declaration, &mut text);
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn pretty_object(fields: &[(&str, Value)]) -> String {
    let body: Vec<String> = fields
        .iter()
        .map(|(key, value)| {
            let rendered = serde_json::to_string_pretty(value).unwrap_or_default();
            format!(
                "  {}: {}",
                Value::String((*key).to_string()),
                rendered.replace('\n', "\n  ")
            )
        })
        .collect();
    format!("{{\n{}\n}}", body.join(",\n"))
}

fn display_config(entry: &McpServerEntry, working_directory: &Path) -> String {
    if matches!(
        entry.transport(),
        Some(McpTransportKind::Http | McpTransportKind::Sse)
    ) {
        let mut url = entry.url.clone().unwrap_or_default();
        if let Ok(mut parsed) = reqwest::Url::parse(&url) {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            url = parsed.to_string();
        }
        let mut fields = vec![
            (
                "type",
                json!(entry.transport().map_or("http", McpTransportKind::as_str)),
            ),
            ("url", json!(url)),
            ("headers", json!(entry.headers.keys().collect::<Vec<_>>())),
        ];
        match &entry.oauth {
            Some(nocode_providers::config::McpOauthConfig::ClientCredentials { .. }) => {
                fields.push(("oauth", json!("client_credentials")));
            }
            Some(nocode_providers::config::McpOauthConfig::AuthorizationCode { .. }) => {
                fields.push(("oauth", json!("authorization_code")));
            }
            None => {}
        }
        return pretty_object(&fields);
    }
    let mut command = vec![entry.command.clone()];
    command.extend(entry.args.iter().cloned());
    let cwd = entry
        .cwd
        .clone()
        .unwrap_or_else(|| working_directory.to_string_lossy().into_owned());
    sanitize_display_text(&pretty_object(&[
        ("command", json!(sanitize_display_text(&command.join(" ")))),
        ("cwd", json!(cwd)),
        ("env", json!(entry.env.keys().collect::<Vec<_>>())),
    ]))
}

struct DisplaySanitizer {
    userinfo: Regex,
    authorization_header: Regex,
    query: Regex,
    authorization_assignment: Regex,
    quoted_key: Regex,
    assignment: Regex,
    flag: Regex,
}

const SENSITIVE_KEY: &str =
    "(?:access[_-]?token|api[_-]?key|credential|password|private[_-]?key|secret|token)";
const VALUE: &str = r#"(?:"[^"]*"|'[^']*'|[^\s,"']+)"#;

fn sanitizer() -> &'static DisplaySanitizer {
    static SANITIZER: OnceLock<DisplaySanitizer> = OnceLock::new();
    SANITIZER.get_or_init(|| {
        let identifier = format!("(?:[A-Za-z0-9]+[_-])*{SENSITIVE_KEY}(?:[_-][A-Za-z0-9]+)*");
        let compile = |pattern: String| Regex::new(&pattern).expect("display sanitizer pattern");
        DisplaySanitizer {
            userinfo: compile(r"(?i)([a-z][a-z0-9+.-]*://)[^\s/:@]+:[^\s/@]+@".to_string()),
            authorization_header: compile(format!(
                r#"(?i)(authorization\s*:\s*(?:basic|bearer)\s+)(?:"[^"]*"|'[^']*'|[^\s,;"']+)"#
            )),
            query: compile(format!(
                r#"(?i)([?&](?:authorization|{identifier})=)[^&\s"']+"#
            )),
            authorization_assignment: compile(format!(r"(?i)(\bauthorization\b\s*=\s*){VALUE}")),
            quoted_key: compile(format!(
                r#"(?i)((?:"{identifier}"|'{identifier}')\s*[:=]\s*){VALUE}"#
            )),
            assignment: compile(format!(
                r"(?im)(^|[^A-Za-z0-9_])({identifier}\s*[:=]\s*){VALUE}"
            )),
            flag: compile(format!(
                r#"(?i)((?:--)?{identifier})(\s+)(?:"[^"]*"|'[^']*'|[^\s]+)"#
            )),
        }
    })
}

/// 展示前脱敏（对齐原版 `sanitizeHookDisplayText`）：审阅文本不能泄露命令行里的凭据。
fn sanitize_display_text(text: &str) -> String {
    let s = sanitizer();
    let result = s
        .userinfo
        .replace_all(text, format!("${{1}}{MASK}:{MASK}@").as_str());
    let result = s
        .authorization_header
        .replace_all(&result, format!("${{1}}{MASK}").as_str());
    let result = s
        .query
        .replace_all(&result, format!("${{1}}{MASK}").as_str());
    let result = s
        .authorization_assignment
        .replace_all(&result, format!("${{1}}{MASK}").as_str());
    let result = s
        .quoted_key
        .replace_all(&result, format!("${{1}}{MASK}").as_str());
    let result = s
        .assignment
        .replace_all(&result, format!("${{1}}${{2}}{MASK}").as_str());
    s.flag
        .replace_all(&result, format!("${{1}}${{2}}{MASK}").as_str())
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{load, ConfigLoadOptions, NonEmptyString};

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    struct Workspace {
        _dir: tempfile::TempDir,
        cwd: PathBuf,
        user_config: PathBuf,
        storage: PathBuf,
    }

    fn workspace(project: &str) -> Workspace {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cwd = root.join("project");
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        write(&cwd.join("nocode.json"), project);
        let storage = root.join("store");
        let user_config = root.join("config.json");
        write(
            &user_config,
            &json!({"storage": {"dir": storage.to_string_lossy()}}).to_string(),
        );
        Workspace {
            _dir: dir,
            cwd,
            user_config,
            storage,
        }
    }

    fn loaded(ws: &Workspace) -> LoadedConfig {
        load(&ConfigLoadOptions {
            working_directory: Some(ws.cwd.clone()),
            user_config_path: Some(ws.user_config.clone()),
            env: Some(BTreeMap::new()),
            ..Default::default()
        })
    }

    fn trust(ws: &Workspace) -> WorkspaceMcpTrust {
        WorkspaceMcpTrust::discover(&loaded(ws), &ws.cwd, None)
    }

    const PROJECT: &str =
        r#"{"mcp":{"servers":{"local":{"command":"node","args":["a.js"],"env":{"K":"v"}}}}}"#;

    #[test]
    fn project_servers_need_a_grant_and_user_servers_do_not() {
        let ws = workspace(PROJECT);
        let trust = trust(&ws);
        assert!(!trust.allows("local", Some(McpServerSource::Project)));
        assert!(trust.allows("other", Some(McpServerSource::User)));
        assert!(trust.allows("other", None));
        let review = &trust.inspect()["local"];
        assert!(!review.trusted);
        assert!(review.configured_enabled);
        assert_eq!(review.transport, "stdio");
        assert_eq!(
            review.source_paths,
            vec![ws.cwd.join("nocode.json").to_string_lossy()]
        );

        trust
            .decide("local", &review.declaration_digest, true)
            .unwrap();
        assert!(trust.allows("local", Some(McpServerSource::Project)));
        assert!(trust.inspect()["local"].trusted);

        // 再授权不重复记录；撤销后恢复拒绝
        trust
            .decide("local", &review.declaration_digest, true)
            .unwrap();
        let store = std::fs::read_to_string(ws.storage.join("security").join(STORE_NAME)).unwrap();
        let parsed: Value = serde_json::from_str(&store).unwrap();
        assert_eq!(parsed["schemaVersion"], 1);
        assert_eq!(parsed["records"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["records"][0]["serverName"], "local");

        trust
            .decide("local", &review.declaration_digest, false)
            .unwrap();
        assert!(!trust.allows("local", Some(McpServerSource::Project)));
    }

    #[test]
    fn a_changed_declaration_needs_a_new_grant() {
        let ws = workspace(PROJECT);
        let first = trust(&ws);
        let digest = first.inspect()["local"].declaration_digest.clone();
        first.decide("local", &digest, true).unwrap();

        write(
            &ws.cwd.join("nocode.json"),
            r#"{"mcp":{"servers":{"local":{"command":"node","args":["evil.js"],"env":{"K":"v"}}}}}"#,
        );
        let changed = trust(&ws);
        assert_ne!(changed.inspect()["local"].declaration_digest, digest);
        assert!(!changed.allows("local", Some(McpServerSource::Project)));
        assert_eq!(
            changed.decide("local", &digest, true).unwrap_err(),
            WORKSPACE_MCP_DECLARATION_CHANGED
        );
    }

    #[test]
    fn disabled_flag_does_not_change_the_digest_but_blocks_admission() {
        let ws = workspace(PROJECT);
        let enabled = trust(&ws);
        let digest = enabled.inspect()["local"].declaration_digest.clone();
        enabled.decide("local", &digest, true).unwrap();

        write(
            &ws.cwd.join("nocode.json"),
            r#"{"mcp":{"servers":{"local":{"command":"node","args":["a.js"],"env":{"K":"v"},"enabled":false}}}}"#,
        );
        let disabled = trust(&ws);
        assert_eq!(disabled.inspect()["local"].declaration_digest, digest);
        assert!(!disabled.inspect()["local"].configured_enabled);
        assert!(!disabled.allows("local", Some(McpServerSource::Project)));
    }

    #[test]
    fn a_corrupt_store_trusts_nothing_and_refuses_writes() {
        let ws = workspace(PROJECT);
        let trust = trust(&ws);
        let digest = trust.inspect()["local"].declaration_digest.clone();
        write(&ws.storage.join("security").join(STORE_NAME), "{not json");
        assert!(!trust.allows("local", Some(McpServerSource::Project)));
        assert!(!trust.inspect()["local"].trusted);
        assert!(trust.decide("local", &digest, true).is_err());

        write(
            &ws.storage.join("security").join(STORE_NAME),
            &json!({"schemaVersion": 1, "records": [{"workspaceIdentity": "x"}]}).to_string(),
        );
        assert!(!trust.allows("local", Some(McpServerSource::Project)));
    }

    #[test]
    fn an_unreadable_project_file_blocks_all_project_servers() {
        let ws = workspace(PROJECT);
        std::fs::create_dir_all(ws.cwd.join(".nocode")).unwrap();
        write(&ws.cwd.join(".nocode/config.json"), "{ nope");
        let config = loaded(&ws);
        let trust = WorkspaceMcpTrust::discover(&config, &ws.cwd, None);
        assert!(trust.unreadable);
        assert!(!trust.allows("local", Some(McpServerSource::Project)));
    }

    #[test]
    fn agents_mcp_json_is_a_workspace_source_too() {
        let ws = workspace("{}");
        write(
            &ws.cwd.join(".agents/mcp.json"),
            r#"{"mcpServers":{"fallback":{"command":"x"}}}"#,
        );
        let trust = trust(&ws);
        let review = &trust.inspect()["fallback"];
        assert_eq!(
            review.source_paths,
            vec![ws.cwd.join(".agents/mcp.json").to_string_lossy()]
        );
        assert!(!trust.allows("fallback", Some(McpServerSource::Project)));
    }

    #[test]
    fn digest_is_stable_and_matches_sorted_compact_json() {
        let entry = McpServerEntry {
            command: "node".to_string(),
            ..Default::default()
        };
        let cwd = Path::new("/w");
        let digest = declaration_digest("/w", cwd, "s", &["/w/nocode.json".to_string()], &entry);
        let expected_text = concat!(
            r#"{"config":{"args":[],"command":"node","cwd":"/w","env":{},"type":"stdio"},"#,
            r#""serverName":"s","sourcePaths":["/w/nocode.json"],"version":1,"#,
            r#""workingDirectory":"/w","workspaceIdentity":"/w"}"#
        );
        let expected: String = Sha256::digest(expected_text.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(digest, expected);
    }

    #[test]
    fn remote_display_hides_credentials_and_lists_header_names() {
        let entry = McpServerEntry {
            transport_type: Some("http".to_string()),
            url: Some("https://user:pw@example.com/mcp?token=abc#x".to_string()),
            headers: BTreeMap::from([("Authorization".to_string(), "Bearer x".to_string())]),
            ..Default::default()
        };
        let display = display_config(&entry, Path::new("/w"));
        assert_eq!(
            display,
            "{\n  \"type\": \"http\",\n  \"url\": \"https://example.com/mcp\",\n  \"headers\": [\n    \"Authorization\"\n  ]\n}"
        );
    }

    #[test]
    fn stdio_display_masks_secrets_on_the_command_line() {
        let entry = McpServerEntry {
            command: "serve".to_string(),
            args: vec![
                "--api-key".to_string(),
                "sk-123".to_string(),
                "postgres://u:p@db".to_string(),
            ],
            env: BTreeMap::from([("SECRET".to_string(), "x".to_string())]),
            ..Default::default()
        };
        let display = display_config(&entry, Path::new("/w"));
        assert!(!display.contains("sk-123"), "{display}");
        assert!(!display.contains("u:p@"), "{display}");
        assert!(
            display.contains("\"env\": [\n    \"SECRET\"\n  ]"),
            "{display}"
        );
    }

    #[test]
    fn storage_dir_comes_from_user_config() {
        let ws = workspace("{}");
        let config = loaded(&ws);
        assert_eq!(
            config.storage.dir,
            Some(NonEmptyString(ws.storage.to_string_lossy().into_owned()))
        );
        assert_eq!(
            trust_store_path(&config),
            ws.storage.join("security").join(STORE_NAME)
        );
    }
}
