//! stdio 连接：子进程 + 换行分隔 JSON。

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use nocode_protocol::{Envelope, ProtocolError, StdioTransport, Transport};
use nocode_providers::config::McpServerEntry;
use regex::{Captures, Regex};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;

use super::client::McpLink;
use super::process_tree::terminate_process_tree;
use super::McpError;
use crate::config::NetworkConfig;

/// stderr 只留尾部，用于失败诊断。
const MCP_STDIO_STDERR_LOG_MAX_CHARS: usize = 4000;

/// 子进程不继承的运行环境变量（大小写不敏感）：只对当前进程有意义，或属于别的边界的凭据。
const SANITIZED_ENV_KEYS: [&str; 29] = [
    "NODE_ENV",
    "ELECTRON_RUN_AS_NODE",
    "NODE_NO_WARNINGS",
    "NOCODE_REMOTE_RUNTIME_NETWORK_AUTHORITY",
    "NOCODE_REMOTE_HTTP_PROXY",
    "NOCODE_REMOTE_NO_PROXY",
    "NOCODE_CUA_PERMISSION_BROKER_SOCKET",
    "NOCODE_CUA_PERMISSION_BROKER_TOKEN",
    "NOCODE_CUA_PERMISSION_BROKER_REFRESH_MARKER",
    "NOCODE_CUA_PLUGIN_AUTHORITY",
    "NOCODE_OFFICIAL_ENDPOINT",
    "NOCODE_OFFICIAL_ENDPOINT_TOKEN",
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_SERVICE_NAME",
    "OTEL_RESOURCE_ATTRIBUTES",
    "OTEL_EXPORTER_OTLP_COMPRESSION",
    "NOCODE_MODEL_TELEMETRY_ENABLED",
    "NOCODE_TELEMETRY_DEVICE_MID",
    "NOCODE_TELEMETRY_USER_ID",
    "NOCODE_TELEMETRY_USER_ID_HASH",
    "NOCODE_TELEMETRY_USER_SUBJECT_ID",
    "NOCODE_TELEMETRY_IDENTITY_STATE",
    "NOCODE_TELEMETRY_RUNTIME_SURFACE",
    "NOCODE_TELEMETRY_RUNTIME_DISTRIBUTION",
];
const TOOL_ENV_PASSTHROUGH_KEY: &str = "NOCODE_TOOL_ENV_PASSTHROUGH_JSON";

fn should_sanitize_env_key(key: &str) -> bool {
    let upper = key.to_uppercase();
    upper == TOOL_ENV_PASSTHROUGH_KEY || SANITIZED_ENV_KEYS.contains(&upper.as_str())
}

/// Windows 上 `cmd /c x` 拆成 `x`：spawn 已经走 shell，再包一层会双重包裹。
pub fn normalize_stdio_command(command: &str, args: &[String]) -> (String, Vec<String>) {
    let lower = command.to_lowercase();
    if cfg!(windows)
        && (lower == "cmd" || lower == "cmd.exe")
        && args.first().map(String::as_str) == Some("/c")
    {
        if let Some(inner) = args.get(1) {
            return (inner.clone(), args[2..].to_vec());
        }
    }
    (command.to_string(), args.to_vec())
}

/// 网络策略转成子进程环境：配置优先，其次 `NOCODE_*` 显式变量。
fn network_env(
    network: &NetworkConfig,
    source: impl Fn(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    let resolved = nocode_providers::NetworkConfig::resolve_with(&network.to_provider(), source);
    nocode_providers::network::subprocess_env(&resolved)
}

type StdioPipe = StdioTransport<ChildStdout, ChildStdin>;

pub struct StdioLink {
    pipe: Arc<StdioPipe>,
    child: tokio::sync::Mutex<Option<Child>>,
    pid: Option<u32>,
    stderr: Arc<StdMutex<String>>,
}

impl StdioLink {
    /// 启动子进程；入站帧经返回的通道送出，进程退出时通道关闭。
    pub fn spawn(
        server_name: &str,
        entry: &McpServerEntry,
        working_directory: Option<&Path>,
        network: &NetworkConfig,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Envelope>), McpError> {
        let (program, args) = normalize_stdio_command(&entry.command, &entry.args);
        let mut command = Command::new(&program);
        command
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (key, _) in std::env::vars_os() {
            if key.to_str().is_some_and(should_sanitize_env_key) {
                command.env_remove(key);
            }
        }
        command.envs(network_env(network, |key| std::env::var(key).ok()));
        command.envs(&entry.env);
        if let Some(cwd) = resolve_cwd(entry, working_directory) {
            command.current_dir(cwd);
        }
        // npx / node 这类 launcher 是控制台程序，GUI 壳下别闪控制台窗口
        nocode_tools::process::hide_console_window_async(&mut command);

        let mut child = command.spawn().map_err(|e| {
            McpError::Spawn(format!(
                "MCP server {server_name} failed to start: {program}: {e}"
            ))
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Spawn("no stdout".to_string()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Spawn("no stdin".to_string()))?;
        let pid = child.id();
        let pipe = Arc::new(StdioTransport::new(stdout, stdin));
        let stderr = Arc::new(StdMutex::new(String::new()));
        if let Some(pipe_err) = child.stderr.take() {
            tokio::spawn(collect_stderr(
                server_name.to_string(),
                pipe_err,
                stderr.clone(),
            ));
        }
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(read_frames(server_name.to_string(), pipe.clone(), tx));
        let link = Self {
            pipe,
            child: tokio::sync::Mutex::new(Some(child)),
            pid,
            stderr,
        };
        Ok((Arc::new(link), rx))
    }
}

fn resolve_cwd(
    entry: &McpServerEntry,
    working_directory: Option<&Path>,
) -> Option<std::path::PathBuf> {
    match (&entry.cwd, working_directory) {
        (Some(cwd), Some(base)) => Some(crate::config::lexical_join(base, cwd)),
        (Some(cwd), None) => Some(std::path::PathBuf::from(cwd)),
        (None, Some(base)) => Some(base.to_path_buf()),
        (None, None) => None,
    }
}

/// 非 JSON 行跳过：有些 server 会往 stdout 打启动横幅。
async fn read_frames(server: String, pipe: Arc<StdioPipe>, tx: mpsc::UnboundedSender<Envelope>) {
    loop {
        match pipe.read().await {
            Ok(message) => {
                if tx.send(message).is_err() {
                    return;
                }
            }
            Err(ProtocolError::Parse(e)) => {
                tracing::debug!(%server, "MCP stdout line ignored: {e}");
            }
            Err(ProtocolError::LineTooLong { len, .. }) => {
                tracing::warn!(%server, len, "MCP stdout line too long");
            }
            Err(e) => {
                tracing::debug!(%server, "MCP stdout closed: {e}");
                return;
            }
        }
    }
}

async fn collect_stderr(server: String, mut pipe: ChildStderr, buffer: Arc<StdMutex<String>>) {
    let mut chunk = [0u8; 4096];
    loop {
        let read = match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        let text = String::from_utf8_lossy(&chunk[..read]).into_owned();
        tracing::debug!(%server, stderr = %sanitize_stderr(&text), "MCP stdio stderr");
        let mut buffer = buffer.lock().unwrap_or_else(|p| p.into_inner());
        buffer.push_str(&text);
        keep_tail(&mut buffer, MCP_STDIO_STDERR_LOG_MAX_CHARS);
    }
}

fn keep_tail(buffer: &mut String, max_chars: usize) {
    let total = buffer.chars().count();
    if total > max_chars {
        let cut = buffer
            .char_indices()
            .nth(total - max_chars)
            .map_or(0, |(index, _)| index);
        buffer.drain(..cut);
    }
}

#[async_trait::async_trait]
impl McpLink for StdioLink {
    async fn send(&self, message: &Envelope) -> Result<(), McpError> {
        self.pipe
            .write(message)
            .await
            .map_err(|e| McpError::Transport(e.to_string()))
    }

    async fn close(&self) {
        if let Some(pid) = self.pid {
            if let Err(e) = terminate_process_tree(pid).await {
                tracing::warn!("{e}");
            }
        }
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }

    fn recent_stderr(&self) -> Option<String> {
        let buffer = self.stderr.lock().unwrap_or_else(|p| p.into_inner());
        (!buffer.is_empty()).then(|| sanitize_stderr(&buffer))
    }
}

const SENSITIVE_KEY: &str = r"(?:api[_-]?key|access[_-]?key|secret(?:[_-]?key)?|private[_-]?key|token|password|passwd|pass|mysql_pass|mysql_password)";

struct StderrRedactor {
    bearer: Regex,
    authorization: Regex,
    query: Regex,
    json_double: Regex,
    json_single: Regex,
    assignment: Regex,
    userinfo: Regex,
}

fn redactor() -> &'static StderrRedactor {
    static REDACTOR: OnceLock<StderrRedactor> = OnceLock::new();
    REDACTOR.get_or_init(|| {
        let compile = |pattern: String| Regex::new(&pattern).expect("stderr redaction pattern");
        StderrRedactor {
            bearer: compile(r#"(?i)(bearer\s+)[^\s"']+"#.to_string()),
            authorization: compile(
                r"(?i)(\bauthorization\b\s*[:=]\s*)(bearer\s+)?[^\r\n]+".to_string(),
            ),
            query: compile(format!(r"(?i)([?&]{SENSITIVE_KEY}=)[^&\s]+")),
            json_double: compile(format!(r#"(?i)(["']{SENSITIVE_KEY}["']\s*:\s*)"[^"\n]*""#)),
            json_single: compile(format!(r#"(?i)(["']{SENSITIVE_KEY}["']\s*:\s*)'[^'\n]*'"#)),
            assignment: compile(format!(
                r#"(?i)(\b{SENSITIVE_KEY}\b\s*[:=]\s*)(["']?)[^\s"',;)}}]+"#
            )),
            userinfo: compile(r"(?i)([a-z][a-z0-9+.-]*://)[^:\s/@]+:[^@\s/]+@".to_string()),
        }
    })
}

/// 脱敏 stderr：日志和失败诊断都可能带凭据。
pub fn sanitize_stderr(text: &str) -> String {
    let r = redactor();
    let result = r.bearer.replace_all(text, "${1}[Redacted]");
    let result = r.authorization.replace_all(&result, |caps: &Captures<'_>| {
        let bearer = if caps.get(2).is_some() { "Bearer " } else { "" };
        format!("{}{bearer}[Redacted]", &caps[1])
    });
    let result = r.query.replace_all(&result, "${1}[Redacted]");
    let result = r.json_double.replace_all(&result, "${1}\"[Redacted]\"");
    let result = r.json_single.replace_all(&result, "${1}'[Redacted]'");
    let result = r.assignment.replace_all(&result, "${1}${2}[Redacted]");
    r.userinfo
        .replace_all(&result, "${1}[Redacted]@")
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_secrets_are_redacted() {
        assert_eq!(
            sanitize_stderr("Authorization: Bearer abc.def"),
            "Authorization: Bearer [Redacted]"
        );
        assert_eq!(
            sanitize_stderr("got bearer abc123 from x"),
            "got bearer [Redacted] from x"
        );
        assert_eq!(
            sanitize_stderr("GET /x?api_key=sk-1&page=2 HTTP"),
            "GET /x?api_key=[Redacted] HTTP"
        );
        assert_eq!(
            sanitize_stderr(r#"{"password": "hunter2", "user": "a"}"#),
            r#"{"password": "[Redacted]", "user": "a"}"#
        );
        assert_eq!(
            sanitize_stderr("TOKEN=abc123 next"),
            "TOKEN=[Redacted] next"
        );
        assert_eq!(
            sanitize_stderr("secret_key: 'xyz', other"),
            "secret_key: '[Redacted]', other"
        );
        assert_eq!(
            sanitize_stderr("postgres://admin:pw@db:5432/x"),
            "postgres://[Redacted]@db:5432/x"
        );
        assert_eq!(
            sanitize_stderr("nothing sensitive here"),
            "nothing sensitive here"
        );
    }

    #[test]
    fn tail_keeps_last_chars_on_char_boundaries() {
        let mut buffer = "你好世界abc".to_string();
        keep_tail(&mut buffer, 4);
        assert_eq!(buffer, "界abc");
        let mut short = "ab".to_string();
        keep_tail(&mut short, 4);
        assert_eq!(short, "ab");
    }

    #[test]
    fn cwd_resolution_prefers_declaration_over_workspace() {
        let mut entry = McpServerEntry::default();
        let base = Path::new("/w");
        assert_eq!(
            resolve_cwd(&entry, Some(base)).as_deref(),
            Some(Path::new("/w"))
        );
        assert_eq!(resolve_cwd(&entry, None), None);
        entry.cwd = Some("sub/../srv".to_string());
        assert_eq!(
            resolve_cwd(&entry, Some(base)).as_deref(),
            Some(Path::new("/w/srv"))
        );
        entry.cwd = Some("/abs".to_string());
        assert_eq!(
            resolve_cwd(&entry, Some(base)).as_deref(),
            Some(Path::new("/abs"))
        );
    }

    #[test]
    fn network_policy_maps_to_all_proxy_variables() {
        let env = network_env(
            &NetworkConfig {
                http_proxy: Some(crate::config::NonEmptyString("p:8080".to_string())),
                ca_cert_file: Some(crate::config::NonEmptyString("/ca.pem".to_string())),
                ..Default::default()
            },
            |_| Some("ignored".to_string()),
        );
        assert_eq!(env["HTTPS_PROXY"], "http://p:8080");
        assert_eq!(env["all_proxy"], "http://p:8080");
        assert_eq!(env["SSL_CERT_FILE"], "/ca.pem");
        assert_eq!(
            env["NO_PROXY"], "ignored",
            "explicit NOCODE_NO_PROXY applies when unset"
        );

        let none = network_env(&NetworkConfig::default(), |_| None);
        assert!(none.is_empty());
        let explicit = network_env(&NetworkConfig::default(), |key| {
            (key == "NOCODE_HTTP_PROXY").then(|| "socks5://proxy".to_string())
        });
        assert_eq!(explicit["http_proxy"], "socks5://proxy");
    }

    #[test]
    fn inherited_runtime_keys_are_dropped() {
        for key in [
            "NODE_ENV",
            "OTEL_SERVICE_NAME",
            "NOCODE_TOOL_ENV_PASSTHROUGH_JSON",
        ] {
            assert!(should_sanitize_env_key(key), "{key}");
        }
        for key in [
            "PATH",
            "HOME",
            "NOCODE_DATA_DIR",
            "http_proxy",
            "NO_PROXY",
            "npm_config_proxy",
        ] {
            assert!(!should_sanitize_env_key(key), "{key}");
        }
    }

    #[cfg(unix)]
    mod process {
        use super::*;
        use crate::mcp::client::{McpClient, RequestOptions};
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        /// 真实子进程：sh 脚本按行回 canned JSON，stderr 打一条带密钥的日志。
        const SERVER: &str = r#"#!/bin/sh
echo "boot TOKEN=abc123" >&2
echo "not json on stdout"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"sh","version":"1"}}}\n' "$id" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"t","inputSchema":{"type":"object","properties":{"a":{"type":"string"}}}}]}}\n' "$id" ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"cwd=%s"}]}}\n' "$id" "$(pwd)" ;;
    *'"method":"quit"'*) exit 3 ;;
  esac
done
"#;

        fn write_server(dir: &Path) -> String {
            let path = dir.join("server.sh");
            std::fs::write(&path, SERVER).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_string_lossy().into_owned()
        }

        fn options() -> RequestOptions {
            RequestOptions::with_timeout(Duration::from_secs(5), "timed out")
        }

        #[tokio::test]
        async fn real_process_round_trip_keeps_stderr_and_cwd() {
            let dir = tempfile::tempdir().unwrap();
            let work = dir.path().join("work");
            std::fs::create_dir(&work).unwrap();
            let entry = McpServerEntry {
                command: write_server(dir.path()),
                ..Default::default()
            };
            let (link, incoming) =
                StdioLink::spawn("sh", &entry, Some(&work), &NetworkConfig::default()).unwrap();
            let client = McpClient::start("sh", link, incoming);
            client.initialize("2025-11-25", options()).await.unwrap();
            let tools = client.list_tools(options()).await.unwrap();
            assert_eq!(tools[0]["inputSchema"]["properties"]["a"]["type"], "string");
            let result = client
                .call_tool("t", serde_json::json!({}), None, options())
                .await
                .unwrap();
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.ends_with("/work"), "{text}");
            tokio::time::timeout(Duration::from_secs(2), async {
                while client.recent_stderr().is_none() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                client.recent_stderr().as_deref(),
                Some("boot TOKEN=[Redacted]\n")
            );
            client.close().await;
        }

        #[tokio::test]
        async fn process_exit_closes_the_client_and_fails_pending_calls() {
            let dir = tempfile::tempdir().unwrap();
            let entry = McpServerEntry {
                command: write_server(dir.path()),
                ..Default::default()
            };
            let (link, incoming) =
                StdioLink::spawn("sh", &entry, None, &NetworkConfig::default()).unwrap();
            let client = McpClient::start("sh", link, incoming);
            client.initialize("2025-11-25", options()).await.unwrap();
            let error = client
                .request("quit", serde_json::json!({}), options())
                .await
                .unwrap_err();
            assert!(matches!(error, McpError::Closed), "{error}");
            tokio::time::timeout(Duration::from_secs(2), client.closed())
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn spawn_failure_names_the_server_and_program() {
            let entry = McpServerEntry {
                command: "/nonexistent/nocode-mcp".to_string(),
                ..Default::default()
            };
            let error = StdioLink::spawn("bad", &entry, None, &NetworkConfig::default())
                .err()
                .unwrap();
            assert!(matches!(error, McpError::Spawn(_)));
            assert!(
                error.to_string().contains("MCP server bad failed to start"),
                "{error}"
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn cmd_wrapper_only_unwraps_on_windows() {
        let args = vec!["/c".to_string(), "npx".to_string()];
        assert_eq!(
            normalize_stdio_command("cmd", &args),
            ("cmd".to_string(), args)
        );
    }
}
