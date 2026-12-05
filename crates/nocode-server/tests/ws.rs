//! WS 集成测试：起服务器（mock LLM 不可用 → 只测协议面），
//! 用 tokio-tungstenite 走 session.new / 未知方法 / shutdown。

use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

/// agent_opts 会改进程级 env（NOCODE_DATA_DIR），测试间必须串行。
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

async fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn agent_opts(home: &std::path::Path) -> nocode_core::AgentOptions {
    std::env::set_var("NOCODE_DATA_DIR", home);
    // 任务库路径还会读家目录下的设置：测试不碰真实家目录
    std::env::set_var("NOCODE_DESKTOP_HOME_DIR", home);
    nocode_core::AgentOptions {
        cwd: Some("/tmp".into()),
        provider: Some("ollama".into()),
        model: Some("test-model".into()),
        auto_approve: true,
        workspaces: Vec::new(),
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn ws_full_flow() {
    let _env_guard = ENV_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let port = free_port().await;
    // ollama 预设指向 localhost:11434 —— 本测试不真正调用模型（无 turn.submit）
    let server = nocode_server::start(nocode_server::ServerOptions { browser: None,
        agent: agent_opts(home.path()),
        port,
        token: None,
        workspaces: vec!["/tmp".into()],
    })
    .await
    .unwrap();

    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&url).await.unwrap();

    // session.new
    ws.send(Message::text(
        r#"{"jsonrpc":"2.0","id":1,"method":"session.new","params":{}}"#,
    ))
    .await
    .unwrap();
    let mut saw_session = false;
    for _ in 0..5 {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let text = match msg {
            Message::Text(t) => t.to_string(),
            _ => continue,
        };
        if text.contains("\"session_id\"") {
            saw_session = true;
            break;
        }
    }
    assert!(saw_session, "no session.new response");

    // 未知方法
    ws.send(Message::text(
        r#"{"jsonrpc":"2.0","id":2,"method":"bogus","params":{}}"#,
    ))
    .await
    .unwrap();
    let mut saw_error = false;
    for _ in 0..5 {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let text = match msg {
            Message::Text(t) => t.to_string(),
            _ => continue,
        };
        if text.contains("unknown method") {
            saw_error = true;
            break;
        }
    }
    assert!(saw_error, "no method-not-found error");
    server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn auth_required_rejects_without_token() {
    let _env_guard = ENV_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let port = free_port().await;
    let server = nocode_server::start(nocode_server::ServerOptions { browser: None,
        agent: agent_opts(home.path()),
        port,
        token: Some("secret-token".into()),
        workspaces: Vec::new(),
    })
    .await
    .unwrap();

    // 无 token → 拒绝
    let result = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws")).await;
    assert!(result.is_err(), "unauthenticated ws should be rejected");

    // 带正确 token → 成功
    let url = format!("ws://127.0.0.1:{port}/ws?token=secret-token");
    let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    drop(ws);

    // server-info 不需要 token
    let body = reqwest_get(&format!("http://127.0.0.1:{port}/api/server-info")).await;
    assert!(body.contains("auth_required"), "{body}");
    let body_unauth = reqwest_status(&format!("http://127.0.0.1:{port}/api/sessions")).await;
    assert_eq!(body_unauth, 401);
    let automations = reqwest_status(&format!("http://127.0.0.1:{port}/api/automations")).await;
    assert_eq!(automations, 401, "定时任务接口同样要鉴权");
    server.shutdown();
}

async fn reqwest_get(url: &str) -> String {
    // 最简单的 HTTP/1.0 GET（避免引入 reqwest 依赖）
    simple_http(url).await
}

async fn reqwest_status(url: &str) -> u16 {
    let text = simple_http(url).await;
    text.split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0)
}

/// 极简 HTTP GET（std TcpStream + block_on）。
async fn simple_http(url: &str) -> String {
    let url = url.trim_start_matches("http://");
    let (host_port, path) = url.split_once('/').unwrap();
    let stream = tokio::net::TcpStream::connect(host_port).await.unwrap();
    let (mut rd, mut wr) = stream.into_split();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    wr.write_all(format!("GET /{path} HTTP/1.0\r\nHost: {host_port}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rd.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).to_string()
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn multi_workspace_sessions_filter() {
    let _env_guard = ENV_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let ws_a = tempfile::tempdir().unwrap(); // project A
    let ws_b = tempfile::tempdir().unwrap(); // project B
    let port = free_port().await;
    let mut opts = agent_opts(home.path());
    opts.cwd = Some(ws_a.path().to_string_lossy().to_string());
    opts.workspaces = vec![ws_b.path().to_string_lossy().to_string()];

    let server = nocode_server::start(nocode_server::ServerOptions { browser: None,
        agent: opts,
        port,
        token: None,
        workspaces: vec![
            ws_a.path().to_string_lossy().to_string(),
            ws_b.path().to_string_lossy().to_string(),
        ],
    })
    .await
    .unwrap();

    // server-info 列出两个项目
    let info = simple_http(&format!("http://127.0.0.1:{port}/api/server-info")).await;
    assert!(info.contains("workspaces"), "{info}");
    // 与 proto.resolve_workspace 一致：用 canonicalize 后的路径比较（macOS /var → /private/var）
    let a = ws_a
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let b = ws_b
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert!(info.contains(a.as_str()), "{info}");
    assert!(info.contains(&b), "{info}");

    // 在 A、B 各建一个会话
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws"))
        .await
        .unwrap();
    ws.send(Message::text(format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"session.new","params":{{"workspace":"{a}"}}}}"#
    )))
    .await
    .unwrap();
    ws.send(Message::text(format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"session.new","params":{{"workspace":"{b}"}}}}"#
    )))
    .await
    .unwrap();
    let mut ok_count = 0;
    for _ in 0..10 {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(t) = msg {
            if t.contains("session_id") {
                ok_count += 1;
            }
        }
        if ok_count == 2 {
            break;
        }
    }
    assert_eq!(ok_count, 2, "both session.new should succeed");

    // 未授权的 workspace 被拒绝
    ws.send(Message::text(
        r#"{"jsonrpc":"2.0","id":3,"method":"session.new","params":{"workspace":"/etc"}}"#,
    ))
    .await
    .unwrap();
    let mut saw_reject = false;
    for _ in 0..10 {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(t) = msg {
            if t.contains("workspace not allowed") {
                saw_reject = true;
                break;
            }
        }
    }
    assert!(saw_reject, "unallowed workspace should be rejected");

    // 按 workspace 过滤会话列表（路径做百分号编码）
    let enc = |s: &str| s.replace('/', "%2F");
    let list_a = simple_http(&format!(
        "http://127.0.0.1:{port}/api/sessions?workspace={}",
        enc(&a)
    ))
    .await;
    let list_b = simple_http(&format!(
        "http://127.0.0.1:{port}/api/sessions?workspace={}",
        enc(&b)
    ))
    .await;
    assert!(
        list_a.contains(&a),
        "list A should contain workspace A: {list_a}"
    );
    assert!(
        !list_a.contains(&b),
        "list A should not contain workspace B: {list_a}"
    );
    assert!(
        list_b.contains(&b),
        "list B should contain workspace B: {list_b}"
    );
    server.shutdown();
}
