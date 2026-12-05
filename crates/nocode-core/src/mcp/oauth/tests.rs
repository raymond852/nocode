//! 端到端：回环地址上的假服务器同时扮演 MCP 服务器和授权服务器，测试自己扮演浏览器。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::credentials::{load_pair, publish_credentials};
use super::refresh::lock_path;
use super::store::{acquire_file_lock, base64url, LOCK_RETRY_DELAYS_MS};
use super::*;
use crate::mcp::{McpConnectionState, McpManager, McpManagerOptions, McpPool, McpPoolOptions};

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn form(&self) -> BTreeMap<String, String> {
        let url = Url::parse(&format!("http://x/?{}", self.body)).unwrap();
        url.query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

fn ok(body: Value) -> Reply {
    Reply {
        status: 200,
        headers: Vec::new(),
        body: body.to_string(),
    }
}

fn status(status: u16, body: &str) -> Reply {
    Reply {
        status,
        headers: Vec::new(),
        body: body.to_string(),
    }
}

type Route = Arc<dyn Fn(&Seen, &str) -> Reply + Send + Sync>;

/// 只回应路由给出的内容，并记下全部请求。
struct Fake {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    task: JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fake {
    fn hits(&self, path: &str) -> Vec<Seen> {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .filter(|request| request.path == path)
            .cloned()
            .collect()
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<Seen> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(end) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&data[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_string();
    let path = request_line.next()?.split('?').next()?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = data[header_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(Seen {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

async fn fake(route: Route) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (base, log) = (url.clone(), seen.clone());
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (route, base, log) = (route.clone(), base.clone(), log.clone());
            tokio::spawn(async move {
                let Some(request) = read_request(&mut stream).await else {
                    return;
                };
                log.lock().unwrap().push(request.clone());
                let reply = route(&request, &base);
                let mut head = format!(
                    "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.status,
                    reply.body.len()
                );
                for (name, value) in &reply.headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(reply.body.as_bytes()).await;
            });
        }
    });
    Fake { url, seen, task }
}

/// 授权服务器的元数据和发现端点；其余路径交给 `next`。
fn with_metadata(base: &str, seen: &Seen) -> Option<Reply> {
    match seen.path.as_str() {
        "/.well-known/oauth-protected-resource/mcp" => Some(ok(json!({
            "resource": format!("{base}/mcp"),
            "authorization_servers": [base],
        }))),
        "/.well-known/oauth-authorization-server" => Some(ok(json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "registration_endpoint": format!("{base}/register"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
        }))),
        _ => None,
    }
}

fn store_in(dir: &Path) -> CredentialStore {
    CredentialStore::new(dir.join("credentials.json"), "secret")
}

fn http_entry(url: &str) -> McpServerEntry {
    McpServerEntry {
        transport_type: Some("http".to_string()),
        url: Some(format!("{url}/mcp")),
        ..Default::default()
    }
}

fn code_oauth() -> McpOauthConfig {
    McpOauthConfig::AuthorizationCode {
        client_id: None,
        client_secret: None,
        client_name: None,
        redirect_path: None,
        scope: None,
    }
}

fn key_prefix(entry: &McpServerEntry) -> String {
    let ServerAuth::Code(config) = server_auth(entry) else {
        panic!("expected the authorization code path");
    };
    credential_key_prefix("remote", entry.url.as_deref().unwrap(), &config)
}

const CLIENT: fn() -> Value = || json!({"client_id": "dyn"});

fn tokens(access: &str, refresh: Option<&str>, expires_in: Option<i64>) -> Value {
    let mut tokens = json!({"access_token": access, "token_type": "bearer"});
    if let Some(refresh) = refresh {
        tokens["refresh_token"] = json!(refresh);
    }
    if let Some(expires_in) = expires_in {
        tokens["expires_in"] = json!(expires_in);
    }
    tokens
}

fn auth_for(runtime: &Arc<McpOAuthRuntime>, entry: &McpServerEntry) -> Arc<dyn HttpAuth> {
    request_auth("remote", entry, Some(runtime), &NetworkConfig::default()).unwrap()
}

/// 带一组已发布凭据的运行时。
async fn runtime_with(dir: &Path, entry: &McpServerEntry, issued: Value) -> Arc<McpOAuthRuntime> {
    let runtime = Arc::new(McpOAuthRuntime::with_store(store_in(dir)));
    publish_credentials(
        &runtime.store,
        &key_prefix(entry),
        &CLIENT(),
        None,
        "tx",
        &issued,
    )
    .await
    .unwrap();
    runtime
}

fn mcp_reply(request: &Seen) -> Reply {
    let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    match body.get("method").and_then(Value::as_str) {
        Some("initialize") => ok(json!({"jsonrpc": "2.0", "id": id, "result": {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake", "version": "1"},
        }})),
        Some("tools/list") => ok(json!({"jsonrpc": "2.0", "id": id, "result": {
            "tools": [{"name": "echo", "inputSchema": {"type": "object"}}],
        }})),
        Some(_) if id.is_null() => status(202, ""),
        _ => ok(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
    }
}

fn unauthorized_reply(base: &str) -> Reply {
    Reply {
        status: 401,
        headers: vec![(
            "WWW-Authenticate".to_string(),
            format!("Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\""),
        )],
        body: "{}".to_string(),
    }
}

/// 完整的受保护 MCP 服务器：只认 `valid` 这个 token。
fn protected_server(valid: &'static str, issued: Value) -> Route {
    Arc::new(move |request, base| {
        if let Some(reply) = with_metadata(base, request) {
            return reply;
        }
        match request.path.as_str() {
            "/register" => ok(json!({"client_id": "dyn-client"})),
            "/token" => ok(issued.clone()),
            "/mcp" if request.method == "POST" => {
                if request.header("authorization") == Some(&format!("Bearer {valid}")) {
                    mcp_reply(request)
                } else {
                    unauthorized_reply(base)
                }
            }
            _ => status(404, "{}"),
        }
    })
}

fn manager_with(runtime: Arc<McpOAuthRuntime>, entry: McpServerEntry) -> Arc<McpManager> {
    let manager = McpManager::new(McpManagerOptions {
        pool: Some(McpPool::new(McpPoolOptions {
            idle_grace: Some(Duration::ZERO),
            oauth: Some(runtime),
            ..Default::default()
        })),
        ..Default::default()
    });
    manager.configure_entries(&BTreeMap::from([("remote".to_string(), entry)]));
    manager
}

fn query_of(url: &str) -> BTreeMap<String, String> {
    Url::parse(url)
        .unwrap()
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

async fn wait_for(mut condition: impl FnMut() -> bool, what: &str) {
    for _ in 0..500 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

fn browser() -> Client {
    Client::builder().no_proxy().build().unwrap()
}

/// 扮演浏览器：授权服务器同意后跳回本地回调。
async fn approve(authorization_url: &str, extra: &str) -> reqwest::Response {
    let query = query_of(authorization_url);
    let callback = format!(
        "{}?code=the-code&state={}{extra}",
        query["redirect_uri"], query["state"]
    );
    browser().get(callback).send().await.unwrap()
}

/// 跑一次 `authorize`，等到授权地址出现时把它交给 `browser_step`。
async fn authorize_with(
    runtime: &Arc<McpOAuthRuntime>,
    entry: &McpServerEntry,
    challenge: Option<&str>,
    browser_step: impl FnOnce(String) -> futures::future::BoxFuture<'static, ()> + Send + 'static,
) -> Result<(), McpError> {
    let (sender, receiver) = tokio::sync::oneshot::channel::<String>();
    let sender = Mutex::new(Some(sender));
    let on_pending = move |url: String| {
        if let Some(sender) = sender.lock().unwrap().take() {
            let _ = sender.send(url);
        }
    };
    let driver = tokio::spawn(async move {
        if let Ok(url) = receiver.await {
            browser_step(url).await;
        }
    });
    let result = runtime
        .authorize(
            "remote",
            entry,
            &NetworkConfig::default(),
            challenge,
            &on_pending,
        )
        .await;
    driver.abort();
    result
}

#[tokio::test]
async fn an_unauthorized_server_is_authorized_end_to_end_and_stays_authorized() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(protected_server(
        "issued-access",
        tokens("issued-access", Some("r1"), Some(3600)),
    ))
    .await;
    let entry = http_entry(&server.url);
    let manager = manager_with(
        Arc::new(McpOAuthRuntime::with_store(store_in(dir.path()))),
        entry.clone(),
    );

    // 一拿到授权地址就返回：调用方不用等人点浏览器
    let pending = manager.connect_server("remote").await.unwrap();
    assert_eq!(pending.status, McpConnectionState::Connecting);
    let authorization = pending
        .authorization
        .expect("the authorization url is exposed");
    assert_eq!(authorization.kind, "oauth_authorization_code");

    let query = query_of(&authorization.authorization_url);
    assert_eq!(query["client_id"], "dyn-client");
    assert_eq!(query["resource"], format!("{}/mcp", server.url));
    assert_eq!(query["code_challenge_method"], "S256");
    assert!(query["redirect_uri"].ends_with("/oauth/callback/mcp/remote"));
    assert!(query["redirect_uri"].starts_with("http://127.0.0.1:"));

    let registration: Value = serde_json::from_str(&server.hits("/register")[0].body).unwrap();
    assert_eq!(registration["client_name"], "mcp-client (remote)");
    assert_eq!(
        registration["redirect_uris"],
        json!([query["redirect_uri"]])
    );
    assert_eq!(
        registration["grant_types"],
        json!(["authorization_code", "refresh_token"])
    );

    let page = approve(&authorization.authorization_url, "").await;
    assert_eq!(page.status().as_u16(), 200);
    assert!(page
        .text()
        .await
        .unwrap()
        .starts_with("Authorization successful!"));

    wait_for(
        || manager.status()["remote"].status == McpConnectionState::Connected,
        "the connection to come up after authorization",
    )
    .await;
    let connected = &manager.status()["remote"];
    assert_eq!(connected.tool_count, 1);
    assert!(connected.authorization.is_none());

    let exchange = server.hits("/token")[0].form();
    assert_eq!(exchange["grant_type"], "authorization_code");
    assert_eq!(exchange["code"], "the-code");
    assert_eq!(exchange["client_id"], "dyn-client");
    assert_eq!(exchange["redirect_uri"], query["redirect_uri"]);
    assert_eq!(exchange["resource"], format!("{}/mcp", server.url));
    let digest = Sha256::digest(exchange["code_verifier"].as_bytes());
    assert_eq!(base64url(&digest), query["code_challenge"]);

    // 明文绝不落盘
    let file = std::fs::read_to_string(dir.path().join("credentials.json")).unwrap();
    assert!(!file.contains("issued-access"));
    assert!(!file.contains("dyn-client"));

    // 事务收尾：锁和进行中记录都清掉
    let prefix = key_prefix(&entry);
    let store = store_in(dir.path());
    assert!(!lock_path(store.path(), &prefix, "authz.lock").exists());
    assert!(credentials::load_pending(&store, &prefix)
        .unwrap()
        .is_none());
    let pair = load_pair(&store, &prefix).unwrap().unwrap();
    assert_eq!(pair.issuer.as_deref(), Some(server.url.as_str()));

    // 新进程直接带 token 连上，不再注册、不再授权
    manager.close().await;
    let second = manager_with(
        Arc::new(McpOAuthRuntime::with_store(store_in(dir.path()))),
        entry,
    );
    let status = second.connect_server("remote").await.unwrap();
    assert_eq!(status.status, McpConnectionState::Connected);
    assert_eq!(server.hits("/register").len(), 1);
    assert_eq!(server.hits("/token").len(), 1);
    second.close().await;
}

#[tokio::test]
async fn startup_waits_only_for_the_budget_and_then_leaves_authorization_running() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(protected_server(
        "issued-access",
        tokens("issued-access", None, None),
    ))
    .await;
    let manager = manager_with(
        Arc::new(McpOAuthRuntime::with_store(store_in(dir.path()))),
        http_entry(&server.url),
    );
    let status = manager
        .connect_server_within("remote", Duration::from_millis(250))
        .await
        .unwrap();
    assert_eq!(status.status, McpConnectionState::Connecting);
    let url = status.authorization.unwrap().authorization_url;

    // 预算用完后事务还活着：这时点授权依然能连上
    assert_eq!(approve(&url, "").await.status().as_u16(), 200);
    wait_for(
        || manager.status()["remote"].status == McpConnectionState::Connected,
        "the background authorization to finish",
    )
    .await;
    manager.close().await;
}

#[tokio::test]
async fn a_rejected_token_is_refreshed_and_the_same_request_is_resent() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(protected_server(
        "fresh",
        tokens("fresh", Some("r2"), Some(3600)),
    ))
    .await;
    let entry = http_entry(&server.url);
    // 还没到过期时间，但服务器已经拒绝这个 token
    let runtime = runtime_with(
        dir.path(),
        &entry,
        tokens("revoked", Some("r1"), Some(3600)),
    )
    .await;
    let manager = manager_with(runtime, entry);

    let status = manager.connect_server("remote").await.unwrap();
    assert_eq!(
        status.status,
        McpConnectionState::Connected,
        "{:?}",
        status.error
    );
    assert_eq!(status.tool_count, 1);
    assert_eq!(server.hits("/token")[0].form()["refresh_token"], "r1");
    assert_eq!(server.hits("/register").len(), 0);
    manager.close().await;
}

#[tokio::test]
async fn a_token_near_expiry_is_refreshed_before_the_request() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(protected_server(
        "fresh",
        tokens("fresh", Some("r2"), Some(3600)),
    ))
    .await;
    let entry = http_entry(&server.url);
    let runtime = runtime_with(dir.path(), &entry, tokens("old", Some("r1"), Some(10))).await;
    let auth = auth_for(&runtime, &entry);

    assert_eq!(auth.bearer_token().await.unwrap().as_deref(), Some("fresh"));
    let form = server.hits("/token")[0].form();
    assert_eq!(form["grant_type"], "refresh_token");
    assert_eq!(form["refresh_token"], "r1");
    assert_eq!(form["resource"], format!("{}/mcp", server.url));

    let pair = load_pair(&runtime.store, &key_prefix(&entry))
        .unwrap()
        .unwrap();
    assert_eq!(pair.refresh_token(), Some("r2"));
    assert_eq!(pair.client_information, Some(CLIENT()));

    // 新 token 还早：不再碰网络
    assert_eq!(auth.bearer_token().await.unwrap().as_deref(), Some("fresh"));
    assert_eq!(server.hits("/token").len(), 1);
}

#[tokio::test]
async fn a_server_that_does_not_rotate_keeps_the_old_refresh_token() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(protected_server("fresh", tokens("fresh", None, Some(3600)))).await;
    let entry = http_entry(&server.url);
    let runtime = runtime_with(dir.path(), &entry, tokens("old", Some("r1"), Some(10))).await;
    auth_for(&runtime, &entry).bearer_token().await.unwrap();
    let pair = load_pair(&runtime.store, &key_prefix(&entry))
        .unwrap()
        .unwrap();
    assert_eq!(pair.refresh_token(), Some("r1"));
}

#[tokio::test]
async fn concurrent_refreshes_share_one_token_request() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(protected_server(
        "fresh",
        tokens("fresh", Some("r2"), Some(3600)),
    ))
    .await;
    let entry = http_entry(&server.url);
    let runtime = runtime_with(dir.path(), &entry, tokens("old", Some("r1"), Some(10))).await;
    let (one, two, three) = (
        auth_for(&runtime, &entry),
        auth_for(&runtime, &entry),
        auth_for(&runtime, &entry),
    );
    let results =
        futures::future::join3(one.bearer_token(), two.bearer_token(), three.bearer_token()).await;
    for result in [results.0, results.1, results.2] {
        assert_eq!(result.unwrap().as_deref(), Some("fresh"));
    }
    assert_eq!(server.hits("/token").len(), 1);
}

fn failing_token_endpoint(reply: fn() -> Reply) -> Route {
    Arc::new(move |request, base| {
        if let Some(metadata) = with_metadata(base, request) {
            return metadata;
        }
        reply()
    })
}

#[tokio::test]
async fn invalid_grant_clears_tokens_keeps_the_client_and_requires_authorization() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(failing_token_endpoint(|| {
        status(400, r#"{"error":"invalid_grant"}"#)
    }))
    .await;
    let entry = http_entry(&server.url);
    let runtime = runtime_with(dir.path(), &entry, tokens("old", Some("r1"), Some(10))).await;

    let error = auth_for(&runtime, &entry).bearer_token().await.unwrap_err();
    match error {
        McpError::Unauthorized { message, .. } => assert_eq!(
            message,
            "MCP server remote requires interactive OAuth authorization (invalid_grant)"
        ),
        other => panic!("expected Unauthorized, got {other:?}"),
    }
    let pair = load_pair(&runtime.store, &key_prefix(&entry))
        .unwrap()
        .unwrap();
    assert_eq!(pair.tokens, None);
    assert_eq!(pair.client_information, Some(CLIENT()));
}

#[tokio::test]
async fn a_dynamic_client_rejected_by_the_server_is_dropped_entirely() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(failing_token_endpoint(|| {
        status(401, r#"{"error":"invalid_client"}"#)
    }))
    .await;
    let entry = http_entry(&server.url);
    let runtime = runtime_with(dir.path(), &entry, tokens("old", Some("r1"), Some(3600))).await;

    assert!(!auth_for(&runtime, &entry)
        .on_unauthorized(None)
        .await
        .unwrap());
    assert_eq!(
        load_pair(&runtime.store, &key_prefix(&entry)).unwrap(),
        None
    );
}

#[tokio::test]
async fn a_configured_client_rejected_by_the_server_is_a_configuration_error() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(failing_token_endpoint(|| {
        status(401, r#"{"error":"invalid_client"}"#)
    }))
    .await;
    let entry = McpServerEntry {
        oauth: Some(McpOauthConfig::AuthorizationCode {
            client_id: Some("static".to_string()),
            client_secret: None,
            client_name: None,
            redirect_path: None,
            scope: None,
        }),
        ..http_entry(&server.url)
    };
    let runtime = runtime_with(dir.path(), &entry, tokens("old", Some("r1"), Some(3600))).await;
    let error = auth_for(&runtime, &entry)
        .on_unauthorized(None)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "MCP server remote OAuth client was rejected by the authorization server (invalid_client). The configured clientId is not usable; fix the MCP oauth configuration."
    );
    assert!(load_pair(&runtime.store, &key_prefix(&entry))
        .unwrap()
        .unwrap()
        .tokens
        .is_some());
}

#[tokio::test]
async fn a_temporary_failure_keeps_credentials_and_only_fails_after_a_401() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(failing_token_endpoint(|| status(503, "busy"))).await;
    let entry = http_entry(&server.url);
    let runtime = runtime_with(dir.path(), &entry, tokens("old", Some("r1"), Some(10))).await;
    let auth = auth_for(&runtime, &entry);

    // 主动刷新失败：现值还没被拒绝，继续用
    assert_eq!(auth.bearer_token().await.unwrap().as_deref(), Some("old"));
    // 401 之后再用现值必然再 401，也不能误判成要交互授权
    assert_eq!(
        auth.on_unauthorized(None).await.unwrap_err().to_string(),
        "MCP server remote OAuth token refresh failed temporarily"
    );
    let pair = load_pair(&runtime.store, &key_prefix(&entry))
        .unwrap()
        .unwrap();
    assert_eq!(pair.access_token(), Some("old"));
    assert_eq!(pair.refresh_token(), Some("r1"));
}

#[tokio::test]
async fn a_token_without_a_refresh_token_is_used_until_the_server_rejects_it() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(failing_token_endpoint(|| status(500, "unused"))).await;
    let entry = http_entry(&server.url);
    let runtime = runtime_with(dir.path(), &entry, tokens("old", None, Some(10))).await;
    let auth = auth_for(&runtime, &entry);
    assert_eq!(auth.bearer_token().await.unwrap().as_deref(), Some("old"));
    assert!(!auth.on_unauthorized(None).await.unwrap());
    assert!(server.hits("/token").is_empty());
}

#[tokio::test]
async fn nothing_stored_means_no_token_and_no_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let entry = http_entry("http://127.0.0.1:9");
    let runtime = Arc::new(McpOAuthRuntime::with_store(store_in(dir.path())));
    let auth = auth_for(&runtime, &entry);
    assert_eq!(auth.bearer_token().await.unwrap(), None);
    assert!(!auth.on_unauthorized(None).await.unwrap());
}

#[tokio::test]
async fn client_credentials_fetch_a_token_only_after_a_challenge() {
    let server = fake(protected_server(
        "cc-token",
        tokens("cc-token", None, Some(60)),
    ))
    .await;
    let entry = McpServerEntry {
        oauth: Some(McpOauthConfig::ClientCredentials {
            client_id: "svc".to_string(),
            client_secret: "s3cret".to_string(),
            client_name: None,
            scope: Some("read".to_string()),
        }),
        ..http_entry(&server.url)
    };
    let dir = tempfile::tempdir().unwrap();
    let runtime = Arc::new(McpOAuthRuntime::with_store(store_in(dir.path())));
    assert!(
        runtime_for(&entry, Some(&runtime)).is_none(),
        "no interactive step for this grant"
    );
    let auth = auth_for(&runtime, &entry);

    assert_eq!(auth.bearer_token().await.unwrap(), None);
    assert!(server.hits("/token").is_empty());

    assert!(auth.on_unauthorized(None).await.unwrap());
    assert_eq!(
        auth.bearer_token().await.unwrap().as_deref(),
        Some("cc-token")
    );
    let request = &server.hits("/token")[0];
    let form = request.form();
    assert_eq!(form["grant_type"], "client_credentials");
    assert_eq!(form["scope"], "read");
    assert_eq!(form["resource"], format!("{}/mcp", server.url));
    let basic = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "svc:s3cret");
    assert_eq!(
        request.header("authorization"),
        Some(format!("Basic {basic}").as_str())
    );
    assert!(
        !dir.path().join("credentials.json").exists(),
        "these tokens stay in memory"
    );
}

#[tokio::test]
async fn client_credentials_connect_end_to_end() {
    let server = fake(protected_server(
        "cc-token",
        tokens("cc-token", None, Some(60)),
    ))
    .await;
    let entry = McpServerEntry {
        oauth: Some(McpOauthConfig::ClientCredentials {
            client_id: "svc".to_string(),
            client_secret: "s3cret".to_string(),
            client_name: None,
            scope: None,
        }),
        ..http_entry(&server.url)
    };
    let dir = tempfile::tempdir().unwrap();
    let manager = manager_with(
        Arc::new(McpOAuthRuntime::with_store(store_in(dir.path()))),
        entry,
    );
    let status = manager.connect_server("remote").await.unwrap();
    assert_eq!(
        status.status,
        McpConnectionState::Connected,
        "{:?}",
        status.error
    );
    manager.close().await;
}

#[tokio::test]
async fn a_configured_client_skips_registration_and_authenticates_with_its_secret() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(protected_server("a", tokens("a", None, None))).await;
    let entry = McpServerEntry {
        oauth: Some(McpOauthConfig::AuthorizationCode {
            client_id: Some("static".to_string()),
            client_secret: Some("shh".to_string()),
            client_name: None,
            redirect_path: Some("cb".to_string()),
            scope: Some("read".to_string()),
        }),
        ..http_entry(&server.url)
    };
    let runtime = Arc::new(McpOAuthRuntime::with_store(store_in(dir.path())));
    authorize_with(&runtime, &entry, None, |url| {
        Box::pin(async move {
            let query = query_of(&url);
            assert_eq!(query["client_id"], "static");
            assert_eq!(query["scope"], "read");
            assert!(query["redirect_uri"].ends_with("/cb"));
            approve(&url, "").await;
        })
    })
    .await
    .unwrap();
    assert!(server.hits("/register").is_empty());
    let exchange = &server.hits("/token")[0];
    assert!(exchange
        .header("authorization")
        .is_some_and(|value| value.starts_with("Basic ")));
    assert!(!exchange.form().contains_key("client_secret"));
}

#[tokio::test]
async fn insufficient_scope_reauthorizes_with_the_union_of_scopes() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(protected_server("a", tokens("a", None, None))).await;
    let entry = McpServerEntry {
        oauth: Some(McpOauthConfig::AuthorizationCode {
            client_id: None,
            client_secret: None,
            client_name: None,
            redirect_path: None,
            scope: Some("read".to_string()),
        }),
        ..http_entry(&server.url)
    };
    let mut granted = tokens("old", Some("r1"), Some(3600));
    granted["scope"] = json!("read profile");
    let runtime = runtime_with(dir.path(), &entry, granted).await;
    let challenge = r#"Bearer error="insufficient_scope", scope="write""#;
    authorize_with(&runtime, &entry, Some(challenge), |url| {
        Box::pin(async move {
            assert_eq!(query_of(&url)["scope"], "read profile write");
            approve(&url, "").await;
        })
    })
    .await
    .unwrap();
    let registration: Value = serde_json::from_str(&server.hits("/register")[0].body).unwrap();
    assert_eq!(registration["scope"], "read profile write");
    // 换了一代凭据，旧 refresh token 不再可用
    let pair = load_pair(&runtime.store, &key_prefix(&entry))
        .unwrap()
        .unwrap();
    assert_eq!(pair.access_token(), Some("a"));
}

#[tokio::test]
async fn resource_scopes_are_requested_when_nothing_is_configured() {
    let dir = tempfile::tempdir().unwrap();
    let route: Route = Arc::new(|request, base| match request.path.as_str() {
        "/.well-known/oauth-protected-resource/mcp" => ok(json!({
            "resource": format!("{base}/mcp"),
            "authorization_servers": [base],
            "scopes_supported": ["mcp:read", "mcp:write"],
        })),
        _ => protected_server("a", tokens("a", None, None))(request, base),
    });
    let server = fake(route).await;
    let entry = http_entry(&server.url);
    let runtime = Arc::new(McpOAuthRuntime::with_store(store_in(dir.path())));
    authorize_with(&runtime, &entry, None, |url| {
        Box::pin(async move {
            assert_eq!(query_of(&url)["scope"], "mcp:read mcp:write");
            approve(&url, "").await;
        })
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_user_denial_fails_at_once_and_stores_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(protected_server("a", tokens("a", None, None))).await;
    let entry = http_entry(&server.url);
    let runtime = Arc::new(McpOAuthRuntime::with_store(store_in(dir.path())));
    let error = authorize_with(&runtime, &entry, None, |url| {
        Box::pin(async move {
            let query = query_of(&url);
            let denied = format!(
                "{}?state={}&error=access_denied",
                query["redirect_uri"], query["state"]
            );
            assert_eq!(
                browser()
                    .get(denied)
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16(),
                400
            );
        })
    })
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "OAuth authorization was rejected by the authorization server: access_denied"
    );
    assert!(server.hits("/token").is_empty());
    assert_eq!(
        load_pair(&runtime.store, &key_prefix(&entry)).unwrap(),
        None
    );
}

#[tokio::test]
async fn a_callback_from_another_issuer_is_refused_before_the_exchange() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(protected_server("a", tokens("a", None, None))).await;
    let entry = http_entry(&server.url);
    let runtime = Arc::new(McpOAuthRuntime::with_store(store_in(dir.path())));
    let error = authorize_with(&runtime, &entry, None, |url| {
        Box::pin(async move {
            approve(&url, "&iss=https%3A%2F%2Fevil.example").await;
        })
    })
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "MCP server remote OAuth callback came from an unexpected issuer: https://evil.example"
    );
    assert!(server.hits("/token").is_empty());
}

#[tokio::test]
async fn an_unfinished_authorization_times_out_and_releases_everything() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(protected_server("a", tokens("a", None, None))).await;
    let entry = http_entry(&server.url);
    let runtime = Arc::new(
        McpOAuthRuntime::with_store(store_in(dir.path()))
            .with_transaction_ttl(Duration::from_millis(150)),
    );
    let redirect = Arc::new(Mutex::new(None));
    let seen = redirect.clone();
    let error = authorize_with(&runtime, &entry, None, move |url| {
        Box::pin(async move {
            *seen.lock().unwrap() = Some(query_of(&url)["redirect_uri"].clone());
        })
    })
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "MCP server remote OAuth authorization timed out"
    );

    let prefix = key_prefix(&entry);
    assert!(credentials::load_pending(&runtime.store, &prefix)
        .unwrap()
        .is_none());
    assert!(!lock_path(runtime.store.path(), &prefix, "authz.lock").exists());
    let callback = redirect.lock().unwrap().clone().unwrap();
    assert!(
        browser().get(callback).send().await.is_err(),
        "the callback port is closed"
    );
}

#[tokio::test]
async fn a_second_transaction_follows_the_leader_and_reports_it_is_still_in_progress() {
    let dir = tempfile::tempdir().unwrap();
    let entry = http_entry("http://127.0.0.1:9");
    let runtime = Arc::new(
        McpOAuthRuntime::with_store(store_in(dir.path()))
            .with_transaction_ttl(Duration::from_millis(200)),
    );
    let prefix = key_prefix(&entry);
    let lease = lock_path(runtime.store.path(), &prefix, "authz");
    let _leader = acquire_file_lock(&lease, &LOCK_RETRY_DELAYS_MS, 100, 1000)
        .await
        .unwrap();
    credentials::publish_pending(
        &runtime.store,
        &prefix,
        &credentials::PendingAuthorization {
            attempt_id: "leader".to_string(),
            authorization_url: "http://as.example/authorize?from=leader".to_string(),
            baseline_generation: None,
            expires_at: now_ms() + 60_000,
            state: "s".to_string(),
        },
    )
    .await
    .unwrap();

    let projected = Arc::new(Mutex::new(Vec::new()));
    let sink = projected.clone();
    let on_pending = move |url: String| sink.lock().unwrap().push(url);
    let error = runtime
        .authorize(
            "remote",
            &entry,
            &NetworkConfig::default(),
            None,
            &on_pending,
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "MCP server remote OAuth authorization is still in progress; complete it in the browser and reconnect"
    );
    assert_eq!(
        *projected.lock().unwrap(),
        ["http://as.example/authorize?from=leader"]
    );
    // follower 不能删 leader 的记录
    assert!(credentials::load_pending(&runtime.store, &prefix)
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn a_follower_succeeds_as_soon_as_the_leader_publishes() {
    let dir = tempfile::tempdir().unwrap();
    let entry = http_entry("http://127.0.0.1:9");
    let runtime = Arc::new(McpOAuthRuntime::with_store(store_in(dir.path())));
    let prefix = key_prefix(&entry);
    let lease = lock_path(runtime.store.path(), &prefix, "authz");
    let _leader = acquire_file_lock(&lease, &LOCK_RETRY_DELAYS_MS, 100, 1000)
        .await
        .unwrap();

    let publisher = runtime.clone();
    let publish_prefix = prefix.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        publish_credentials(
            &publisher.store,
            &publish_prefix,
            &CLIENT(),
            None,
            "tx",
            &tokens("won", None, None),
        )
        .await
        .unwrap();
    });
    runtime
        .authorize("remote", &entry, &NetworkConfig::default(), None, &|_| {})
        .await
        .unwrap();
}

#[tokio::test]
async fn a_cancelled_authorization_does_not_strand_the_lease() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(protected_server("a", tokens("a", None, None))).await;
    let entry = http_entry(&server.url);
    let runtime = Arc::new(McpOAuthRuntime::with_store(store_in(dir.path())));
    let network = NetworkConfig::default();
    let on_pending = |_: String| {};
    let attempt = runtime.authorize("remote", &entry, &network, None, &on_pending);
    assert!(tokio::time::timeout(Duration::from_millis(200), attempt)
        .await
        .is_err());
    let lock = lock_path(runtime.store.path(), &key_prefix(&entry), "authz.lock");
    assert!(
        !lock.exists(),
        "dropping the transaction releases the lease"
    );
}

#[test]
fn only_the_authorization_code_path_gets_an_interactive_step() {
    let runtime = Arc::new(McpOAuthRuntime::with_store(CredentialStore::new(
        "x".into(),
        "s",
    )));
    let plain = http_entry("http://mcp.example");
    assert!(runtime_for(&plain, Some(&runtime)).is_some());
    assert!(runtime_for(&plain, None).is_none());
    assert!(
        matches!(server_auth(&plain), ServerAuth::Code(config) if config == CodeConfig::default())
    );

    let with_header = McpServerEntry {
        headers: BTreeMap::from([("AUTHORIZATION".to_string(), "Bearer x".to_string())]),
        ..plain.clone()
    };
    assert!(runtime_for(&with_header, Some(&runtime)).is_none());
    assert!(request_auth("s", &with_header, Some(&runtime), &NetworkConfig::default()).is_none());

    // 显式配置优先于请求头
    let explicit = McpServerEntry {
        oauth: Some(code_oauth()),
        ..with_header
    };
    assert!(runtime_for(&explicit, Some(&runtime)).is_some());

    let stdio = McpServerEntry {
        command: "server".to_string(),
        ..Default::default()
    };
    assert!(runtime_for(&stdio, Some(&runtime)).is_none());
    assert!(request_auth("s", &stdio, Some(&runtime), &NetworkConfig::default()).is_none());
}

#[test]
fn key_prefix_matches_the_value_the_original_computes() {
    // Node: createHash("sha256").update(fields.join("\n")).digest("hex").slice(0, 24)
    let config = CodeConfig {
        client_id: Some("cid".to_string()),
        scope: Some("read write".to_string()),
        redirect_path: Some("cb".to_string()),
        ..Default::default()
    };
    assert_eq!(
        credential_key_prefix("linear", "https://mcp.example.com/mcp", &config),
        "mcp:oauth:83ac21e9e68f29aba369d2bb"
    );
}

#[test]
fn callback_paths_encode_the_server_name_like_encode_uri_component() {
    assert_eq!(
        encode_uri_component("a b/c!~*()_-.é"),
        "a%20b%2Fc!~*()_-.%C3%A9"
    );
    assert_eq!(
        normalize_callback_path(None, "a b"),
        "/oauth/callback/mcp/a%20b"
    );
    assert_eq!(normalize_callback_path(Some("cb"), "s"), "/cb");
    assert_eq!(normalize_callback_path(Some("/cb"), "s"), "/cb");
}

#[test]
fn challenges_are_read_only_from_bearer_headers() {
    let parsed = parse_challenge(Some(
        r#"Bearer realm="x", error="insufficient_scope", scope="a b", resource_metadata="https://r/.well-known/x""#,
    ));
    assert_eq!(parsed.error.as_deref(), Some("insufficient_scope"));
    assert_eq!(parsed.scope.as_deref(), Some("a b"));
    assert_eq!(
        parsed.resource_metadata_url.as_deref(),
        Some("https://r/.well-known/x")
    );

    let unquoted = parse_challenge(Some("bearer error=invalid_token, scope=read"));
    assert_eq!(unquoted.error.as_deref(), Some("invalid_token"));
    assert_eq!(unquoted.scope.as_deref(), Some("read"));

    assert_eq!(
        parse_challenge(Some("Basic realm=\"x\"")),
        Challenge::default()
    );
    assert_eq!(parse_challenge(Some("Bearer")), Challenge::default());
    assert_eq!(parse_challenge(None), Challenge::default());
    let bad_url = parse_challenge(Some(r#"Bearer resource_metadata="not a url""#));
    assert_eq!(bad_url.resource_metadata_url, None);
}

/// 授权服务器的响应体限长：超大的 JSON 直接拒绝，错误正文截断后再报。
#[tokio::test]
async fn oversized_oauth_responses_are_refused_or_truncated() {
    let huge = "x".repeat(2 * 1024 * 1024);
    let ok_body = format!(r#"{{"client_id":"{huge}"}}"#);
    let accepting = fake(Arc::new(move |_, _| Reply {
        status: 201,
        headers: Vec::new(),
        body: ok_body.clone(),
    }))
    .await;
    let failing = fake(Arc::new(move |_, _| status(400, &huge))).await;
    let register = |base: String| async move {
        super::flow::register_client(&browser(), &base, None, &json!({}), None).await
    };

    let error = register(accepting.url.clone()).await.unwrap_err();
    assert_eq!(error.to_string(), "OAuth response body exceeds size limit");

    let message = register(failing.url.clone()).await.unwrap_err().to_string();
    assert!(
        message.starts_with("HTTP 400: Invalid OAuth error response"),
        "{}",
        &message[..80]
    );
    assert!(message.ends_with("…[truncated]"));
    assert!(message.len() < 70 * 1024, "{}", message.len());
}
