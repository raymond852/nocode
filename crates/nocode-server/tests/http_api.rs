//! HTTP API 集成测试：项目管理（W1）/ 会话 sidecar 元数据（W2）/ 工作区文件服务（W4）。
//! 走真实 Router（axum），agent 用 ollama 预设占位（不真正调用模型）。
//! agent_opts 会改进程级 env（NOCODE_DATA_DIR），测试间必须串行。

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 一个测试断言失败不应毒化后续测试（锁只用于 env 串行化）。
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

async fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct TestServer {
    port: u16,
    server: nocode_server::RunningServer,
}

/// 起服务器：`data_dir` 由调用方持有（重启持久化测试需要跨 server 复用同一目录）。
async fn start_server(
    data_dir: &std::path::Path,
    cwd: &std::path::Path,
    workspaces: Vec<String>,
) -> TestServer {
    std::env::set_var("NOCODE_DATA_DIR", data_dir);
    // 任务库路径还会读家目录下的设置：测试不碰真实家目录
    std::env::set_var("NOCODE_DESKTOP_HOME_DIR", data_dir);
    let port = free_port().await;
    let server = nocode_server::start(nocode_server::ServerOptions { browser: None,
        agent: nocode_core::AgentOptions {
            cwd: Some(cwd.to_string_lossy().to_string()),
            provider: Some("ollama".into()),
            model: Some("test-model".into()),
            auto_approve: true,
            workspaces: Vec::new(),
        },
        port,
        token: None,
        workspaces,
    })
    .await
    .unwrap();
    TestServer { port, server }
}

impl TestServer {
    async fn http(&self, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
        simple_http(self.port, method, path, body).await
    }
}

/// 极简 HTTP/1.0 客户端（避免引入 reqwest 依赖，对齐 tests/ws.rs 做法）。
async fn simple_http(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let (mut rd, mut wr) = stream.into_split();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body_bytes = body.unwrap_or("").as_bytes();
    let req = format!(
        "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body_bytes.len()
    );
    wr.write_all(req.as_bytes()).await.unwrap();
    wr.write_all(body_bytes).await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rd.read_to_end(&mut buf)).await;
    let text = String::from_utf8_lossy(&buf).to_string();
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

/// 起一个只接一次连接的假 HTTP 服务，返回固定响应。
async fn serve_http_once(reply: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 8192];
        let _ = socket.read(&mut buf).await;
        let _ = socket.write_all(reply.as_bytes()).await;
    });
    (port, task)
}

fn enc(s: &str) -> String {
    s.replace('/', "%2F")
}

// ---------- 没有项目的启动 ----------

#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn without_projects_the_conversation_workspace_is_usable_but_not_a_project() {
    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    std::env::set_var("NOCODE_DATA_DIR", data_dir.path());
    std::env::set_var("NOCODE_DESKTOP_HOME_DIR", data_dir.path());
    let port = free_port().await;
    let server = nocode_server::start(nocode_server::ServerOptions { browser: None,
        agent: nocode_core::AgentOptions {
            cwd: None,
            provider: Some("ollama".into()),
            model: Some("test-model".into()),
            auto_approve: true,
            workspaces: Vec::new(),
        },
        port,
        token: None,
        workspaces: Vec::new(),
    })
    .await
    .unwrap();
    let ts = TestServer { port, server };

    let (status, body) = ts.http("GET", "/api/server-info", None).await;
    assert_eq!(status, 200, "{body}");
    let info: serde_json::Value = serde_json::from_str(&body).unwrap();
    // 进程 cwd 不算项目：从 Finder 启动时它是 `/`
    assert_eq!(info["workspaces"], serde_json::json!([]));
    let conversation = info["conversation_workspace"].as_str().unwrap().to_string();
    let expected = data_dir
        .path()
        .canonicalize()
        .unwrap()
        .join("workspace")
        .join("default");
    assert_eq!(conversation, expected.to_string_lossy());
    assert!(expected.is_dir());

    let (_, body) = ts.http("GET", "/api/projects", None).await;
    assert_eq!(body, "[]");
    // 文件接口对这个目录放行
    std::fs::write(expected.join("note.txt"), "x").unwrap();
    let (status, body) = ts
        .http(
            "GET",
            &format!("/api/workspace/files?workspace={}", enc(&conversation)),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("note.txt"), "{body}");
    // 白名单以外的目录照旧拒绝
    let (status, _) = ts
        .http("GET", "/api/workspace/files?workspace=%2Fusr", None)
        .await;
    assert_eq!(status, 400);
    ts.server.shutdown();
}

// ---------- 在编辑器中打开 ----------

#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn editor_open_rejects_paths_and_editors_outside_the_allow_lists() {
    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let ts = start_server(
        data_dir.path(),
        workspace.path(),
        vec![workspace.path().to_string_lossy().to_string()],
    )
    .await;
    let root = workspace
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();

    let (status, body) = ts.http("GET", "/api/editors", None).await;
    assert_eq!(status, 200, "{body}");
    let editors: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(editors.is_array(), "{body}");

    // 走不到启动应用：路径不在工作区
    let far = outside.path().to_string_lossy().to_string();
    let open = |editor: &str, path: &str| format!(r#"{{"editor":"{editor}","path":"{path}"}}"#);
    let (status, _) = ts
        .http("POST", "/api/editors/open", Some(&open("finder", &far)))
        .await;
    assert_eq!(status, 400);
    let (status, _) = ts
        .http(
            "POST",
            "/api/editors/open",
            Some(&open("finder", &format!("{root}/../{}", "x"))),
        )
        .await;
    assert_eq!(status, 400);
    // 走不到启动应用：编辑器不在表里，路径合法也不行
    let (status, body) = ts
        .http("POST", "/api/editors/open", Some(&open("sh", &root)))
        .await;
    assert_eq!(status, 404, "{body}");

    // 打开方式：只给工作区里的文件查，目录没有可选的应用
    let far_file = outside.path().join("x.txt");
    std::fs::write(&far_file, "x").unwrap();
    let query = |path: &str| format!("/api/editors/apps?path={}", urlencoding(path));
    let (status, _) = ts
        .http("GET", &query(&far_file.to_string_lossy()), None)
        .await;
    assert_eq!(status, 400);
    let (status, body) = ts.http("GET", &query(&root), None).await;
    assert_eq!((status, body.as_str()), (200, "[]"));
    // 走不到启动应用：路径不在工作区、不是文件、应用不在这次查出的列表里
    std::fs::write(workspace.path().join("note.txt"), "x").unwrap();
    let note = format!("{root}/note.txt");
    let open_with = |path: &str, app: &str| format!(r#"{{"path":"{path}","app":"{app}"}}"#);
    for (path, status) in [(far_file.to_string_lossy().to_string(), 400), (root.clone(), 400)] {
        let (got, _) = ts
            .http("POST", "/api/editors/open-with", Some(&open_with(&path, "/bin/sh")))
            .await;
        assert_eq!(got, status, "{path}");
    }
    let (status, body) = ts
        .http("POST", "/api/editors/open-with", Some(&open_with(&note, "/bin/sh")))
        .await;
    assert_eq!(status, 404, "{body}");
    ts.server.shutdown();
}

fn urlencoding(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

// ---------- W1：项目管理 ----------

#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn projects_crud_children_and_persistence() {
    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    let ws_a = tempfile::tempdir().unwrap(); // startup
    let ws_b = tempfile::tempdir().unwrap(); // user
    let deep = ws_a.path().join("sub");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::create_dir_all(ws_a.path().join(".hidden")).unwrap();
    std::fs::write(ws_a.path().join("file.txt"), "x").unwrap();

    let ts = start_server(
        data_dir.path(),
        ws_a.path(),
        vec![ws_a.path().to_string_lossy().to_string()],
    )
    .await;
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

    // 初始：startup 项
    let (status, body) = ts.http("GET", "/api/projects", None).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("\"startup\"") && body.contains(a.as_str()),
        "{body}"
    );

    // POST 添加 user 项目 → 201；重复 → 200 且不重复入库
    let (status, body) = ts
        .http(
            "POST",
            "/api/projects",
            Some(&format!(r#"{{"path":"{b}"}}"#)),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    assert!(body.contains("\"user\""), "{body}");
    let (status, body) = ts
        .http(
            "POST",
            "/api/projects",
            Some(&format!(r#"{{"path":"{b}"}}"#)),
        )
        .await;
    assert_eq!(status, 200, "duplicate should be 200: {body}");
    // 持久化文件存在且只含一份
    let store =
        std::fs::read_to_string(nocode_providers::config::data_dir().join("projects.json"))
            .unwrap();
    assert_eq!(store.matches(b.as_str()).count(), 1, "{store}");

    // POST 非目录 → 400
    let (status, _) = ts
        .http(
            "POST",
            "/api/projects",
            Some(r#"{"path":"/definitely/not/a/dir"}"#),
        )
        .await;
    assert_eq!(status, 400);

    // children：startup 项目的一级子目录（跳隐藏目录、只列目录）
    let (status, body) = ts
        .http(
            "GET",
            &format!("/api/projects/children?path={}", enc(&a)),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("sub"), "{body}");
    assert!(!body.contains(".hidden"), "{body}");
    assert!(!body.contains("file.txt"), "{body}");
    // 允许项目的后代目录可继续浏览
    let deep_enc = enc(&deep.to_string_lossy());
    let (status, _) = ts
        .http(
            "GET",
            &format!("/api/projects/children?path={deep_enc}"),
            None,
        )
        .await;
    assert_eq!(status, 200);
    // 越界 → 400
    let (status, _) = ts
        .http("GET", "/api/projects/children?path=%2Fetc", None)
        .await;
    assert_eq!(status, 400, "out-of-scope children should 400");

    // DELETE startup 项 → 409
    let (status, _) = ts
        .http(
            "DELETE",
            "/api/projects",
            Some(&format!(r#"{{"path":"{a}"}}"#)),
        )
        .await;
    assert_eq!(status, 409, "startup delete should conflict");

    // DELETE user 项 → 200，列表不再包含
    let (status, _) = ts
        .http(
            "DELETE",
            "/api/projects",
            Some(&format!(r#"{{"path":"{b}"}}"#)),
        )
        .await;
    assert_eq!(status, 200);
    let (_, body) = ts.http("GET", "/api/projects", None).await;
    assert!(!body.contains(b.as_str()), "{body}");

    // 重启 server：user 项目持久化、运行时白名单包含
    let (status, _) = ts
        .http(
            "POST",
            "/api/projects",
            Some(&format!(r#"{{"path":"{b}"}}"#)),
        )
        .await;
    assert_eq!(status, 201);
    ts.server.shutdown();

    let ts2 = start_server(
        data_dir.path(),
        ws_a.path(),
        vec![ws_a.path().to_string_lossy().to_string()],
    )
    .await;
    let (status, body) = ts2.http("GET", "/api/projects", None).await;
    assert_eq!(status, 200);
    assert!(
        body.contains(b.as_str()),
        "user project must survive restart: {body}"
    );
    let (_, info) = ts2.http("GET", "/api/server-info", None).await;
    assert!(
        info.contains(b.as_str()),
        "live whitelist should include user project: {info}"
    );
    ts2.server.shutdown();
}

// ---------- W2：会话 sidecar 元数据 ----------

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn sessions_meta_patch_sort_archive_delete() {
    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    let ws_a = tempfile::tempdir().unwrap();
    let ts = start_server(
        data_dir.path(),
        ws_a.path(),
        vec![ws_a.path().to_string_lossy().to_string()],
    )
    .await;

    // 直接经 core 建两个会话（同 data_dir）
    let s1 = nocode_core::session::Session::create(
        Some(ws_a.path().to_string_lossy().to_string()),
        "ollama".into(),
        "test-model".into(),
    );
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let s2 = nocode_core::session::Session::create(
        Some(ws_a.path().to_string_lossy().to_string()),
        "ollama".into(),
        "test-model".into(),
    );
    let s1_id = s1.id.clone();
    let s2_id = s2.id.clone();
    drop(s1);
    drop(s2);

    // GET 基础字段（mtime 倒序：s2 在前）
    let (_, body) = ts.http("GET", "/api/sessions", None).await;
    assert!(body.contains(&s1_id) && body.contains(&s2_id), "{body}");
    assert!(
        body.find(s2_id.as_str()).unwrap() < body.find(s1_id.as_str()).unwrap(),
        "newer session first: {body}"
    );

    // PATCH title
    let (status, body) = ts
        .http(
            "PATCH",
            &format!("/api/sessions/{s1_id}"),
            Some(r#"{"title":"我的会话"}"#),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let (_, body) = ts.http("GET", "/api/sessions", None).await;
    assert!(body.contains("我的会话"), "{body}");

    // PATCH pinned：旧会话置顶后应排最前
    let (status, _) = ts
        .http(
            "PATCH",
            &format!("/api/sessions/{s1_id}"),
            Some(r#"{"pinned":true}"#),
        )
        .await;
    assert_eq!(status, 200);
    let (_, body) = ts.http("GET", "/api/sessions", None).await;
    assert!(
        body.find(s1_id.as_str()).unwrap() < body.find(s2_id.as_str()).unwrap(),
        "pinned first: {body}"
    );

    // PATCH archived：默认不显示；includeArchived=1 可见
    let (status, _) = ts
        .http(
            "PATCH",
            &format!("/api/sessions/{s2_id}"),
            Some(r#"{"archived":true}"#),
        )
        .await;
    assert_eq!(status, 200);
    let (_, body) = ts.http("GET", "/api/sessions", None).await;
    assert!(
        !body.contains(s2_id.as_str()),
        "archived hidden by default: {body}"
    );
    let (_, body) = ts
        .http("GET", "/api/sessions?includeArchived=1", None)
        .await;
    assert!(
        body.contains(s2_id.as_str()),
        "archived visible with flag: {body}"
    );

    // PATCH 无可更新字段 → 400
    let (status, _) = ts
        .http(
            "PATCH",
            &format!("/api/sessions/{s1_id}"),
            Some(r#"{"bogus":1}"#),
        )
        .await;
    assert_eq!(status, 400);

    // 重启后元数据保持（同 data_dir）
    ts.server.shutdown();
    let ts2 = start_server(
        data_dir.path(),
        ws_a.path(),
        vec![ws_a.path().to_string_lossy().to_string()],
    )
    .await;
    let (_, body) = ts2
        .http("GET", "/api/sessions?includeArchived=1", None)
        .await;
    assert!(body.contains("我的会话"), "title survives restart: {body}");
    assert!(
        body.contains("\"pinned\":true"),
        "pinned survives restart: {body}"
    );

    // DELETE：jsonl 文件消失 + sidecar 条目消失
    let (status, body) = ts2
        .http("DELETE", &format!("/api/sessions/{s1_id}"), None)
        .await;
    assert_eq!(status, 200, "{body}");
    let jsonl = nocode_core::session::sessions_dir().join(format!("{s1_id}.jsonl"));
    assert!(!jsonl.exists(), "jsonl must be deleted");
    let (_, body) = ts2
        .http("GET", "/api/sessions?includeArchived=1", None)
        .await;
    assert!(!body.contains(s1_id.as_str()), "{body}");
    // 重复 DELETE → 404
    let (status, _) = ts2
        .http("DELETE", &format!("/api/sessions/{s1_id}"), None)
        .await;
    assert_eq!(status, 404);
    ts2.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn server_info_reports_the_last_permission_mode_of_each_workspace() {
    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    let ws_a = tempfile::tempdir().unwrap();
    let ws_b = tempfile::tempdir().unwrap();
    let ts = start_server(
        data_dir.path(),
        ws_a.path(),
        vec![ws_a.path().to_string_lossy().to_string()],
    )
    .await;

    // A 里两个任务：旧的是 build，最近的是 yolo
    let mut old = nocode_core::session::Session::create(
        Some(ws_a.path().to_string_lossy().to_string()),
        "ollama".into(),
        "test-model".into(),
    );
    old.set_mode("build");
    drop(old);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let mut recent = nocode_core::session::Session::create(
        Some(ws_a.path().to_string_lossy().to_string()),
        "ollama".into(),
        "test-model".into(),
    );
    recent.set_mode("yolo");
    drop(recent);
    // B 里一个任务：plan
    let mut other = nocode_core::session::Session::create(
        Some(ws_b.path().to_string_lossy().to_string()),
        "ollama".into(),
        "test-model".into(),
    );
    other.set_mode("plan");
    drop(other);

    let (status, body) = ts.http("GET", "/api/server-info", None).await;
    assert_eq!(status, 200, "{body}");
    let info: serde_json::Value = serde_json::from_str(&body).unwrap();
    let modes = &info["workspace_modes"];
    assert_eq!(
        modes[ws_a.path().to_string_lossy().as_ref()],
        "yolo",
        "newest task wins: {body}"
    );
    assert_eq!(
        modes[ws_b.path().to_string_lossy().as_ref()],
        "plan",
        "{body}"
    );
    ts.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn session_list_shows_the_core_title_for_attachment_turns() {
    use nocode_providers::{ContentBlock, Message, Role};

    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    let ws_a = tempfile::tempdir().unwrap();
    let ts = start_server(
        data_dir.path(),
        ws_a.path(),
        vec![ws_a.path().to_string_lossy().to_string()],
    )
    .await;

    // 首条消息带图片，整行远大于预览扫描窗口；标题副本必须优先于 id 兜底
    let first = "设置按钮应该放在红色框那里";
    let mut session = nocode_core::session::Session::create(
        Some(ws_a.path().to_string_lossy().to_string()),
        "ollama".into(),
        "test-model".into(),
    );
    session.push(Message::new(
        Role::User,
        vec![
            ContentBlock::Text { text: first.into() },
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: "A".repeat(200_000),
                name: None,
            },
        ],
    ));
    session.set_title(first, nocode_core::session::TitleSource::FirstInput);
    let id = session.id.clone();
    drop(session);

    let (status, body) = ts.http("GET", "/api/sessions", None).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&format!("\"id\":\"{id}\"")), "{body}");
    assert!(body.contains(&format!("\"title\":\"{first}\"")), "{body}");
    ts.server.shutdown();
}

// ---------- W4：工作区文件服务 ----------

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn workspace_files_and_file_escape_guard() {
    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    let ws_a = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws_a.path().join("src")).unwrap();
    std::fs::write(
        ws_a.path().join("src/main.rs"),
        "fn main() {}\nprintln!(\"hi\");\n",
    )
    .unwrap();
    std::fs::write(ws_a.path().join("README.md"), "# hello").unwrap();
    std::fs::create_dir_all(ws_a.path().join("node_modules/pkg")).unwrap();
    std::fs::write(ws_a.path().join("node_modules/pkg/index.js"), "x").unwrap();
    std::fs::create_dir_all(ws_a.path().join(".git")).unwrap();
    std::fs::write(ws_a.path().join(".git/config"), "git").unwrap();

    let ts = start_server(
        data_dir.path(),
        ws_a.path(),
        vec![ws_a.path().to_string_lossy().to_string()],
    )
    .await;
    let ws = enc(&ws_a.path().canonicalize().unwrap().to_string_lossy());

    // files?q=main → 命中 src/main.rs，跳过 node_modules/.git
    let (status, body) = ts
        .http(
            "GET",
            &format!("/api/workspace/files?workspace={ws}&q=main"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("src/main.rs"), "{body}");
    assert!(!body.contains("node_modules"), "{body}");
    // 全量列出：目录带 is_dir
    let (_, body) = ts
        .http(
            "GET",
            &format!("/api/workspace/files?workspace={ws}&limit=50"),
            None,
        )
        .await;
    assert!(
        body.contains(r#""is_dir":true"#) && body.contains("src/main.rs"),
        "{body}"
    );
    assert!(!body.contains(".git"), "{body}");
    // 不允许的 workspace → 400
    let (status, _) = ts
        .http("GET", "/api/workspace/files?workspace=%2Fetc", None)
        .await;
    assert_eq!(status, 400);

    // file：文本内容 + offset/length 分页
    let (status, body) = ts
        .http(
            "GET",
            &format!("/api/workspace/file?workspace={ws}&path=src%2Fmain.rs"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("\"kind\":\"text\"") && body.contains("fn main()"),
        "{body}"
    );
    let (_, body) = ts
        .http(
            "GET",
            &format!("/api/workspace/file?workspace={ws}&path=src%2Fmain.rs&offset=2&length=2"),
            None,
        )
        .await;
    // "fn main() {}" 的字节 [2..4) = " m"
    assert!(body.contains("\"content\":\" m\""), "offset paging: {body}");

    // 相对路径越界（..）→ 403
    let (status, _) = ts
        .http(
            "GET",
            &format!("/api/workspace/file?workspace={ws}&path=..%2F..%2Fetc%2Fpasswd"),
            None,
        )
        .await;
    assert_eq!(status, 403, "traversal must be forbidden");
    // 相对路径经软链指到工作区外 → 403
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(elsewhere.path().join("secret.txt"), "s").unwrap();
    std::os::unix::fs::symlink(
        elsewhere.path().join("secret.txt"),
        ws_a.path().join("link.txt"),
    )
    .unwrap();
    let (status, _) = ts
        .http(
            "GET",
            &format!("/api/workspace/file?workspace={ws}&path=link.txt"),
            None,
        )
        .await;
    assert_eq!(status, 403, "symlink escape must be forbidden");
    // 绝对路径：落在允许工作区内 → 200（工具卡片"打开"传模型 Read 的原始绝对路径）
    let (status, body) = ts
        .http(
            "GET",
            &format!(
                "/api/workspace/file?workspace={}&path={}",
                ws,
                enc(&format!(
                    "{}/src/main.rs",
                    ws_a.path().canonicalize().unwrap().to_string_lossy()
                ))
            ),
            None,
        )
        .await;
    assert_eq!(status, 200, "absolute inside allowed workspace: {body}");
    assert!(body.contains("fn main()"), "{body}");
    // 缺失文件 → 404
    let (status, _) = ts
        .http(
            "GET",
            &format!("/api/workspace/file?workspace={ws}&path=nope.txt"),
            None,
        )
        .await;
    assert_eq!(status, 404);
    ts.server.shutdown();
}

/// 附件上传：原始字节写入 `.nocode/attachments`，返回 @ 可用的相对路径；
/// 文件名穿越只取 basename，不允许的 workspace → 400。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn workspace_attachment_upload() {
    let _env = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let ts = start_server(
        data_dir.path(),
        ws.path(),
        vec![ws.path().to_string_lossy().to_string()],
    )
    .await;
    let w = enc(&ws.path().canonicalize().unwrap().to_string_lossy());

    let (status, body) = ts
        .http(
            "POST",
            &format!("/api/workspace/attach?workspace={w}&name=notes.txt"),
            Some("hello attachment"),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(".nocode/attachments/") && body.contains("notes.txt"),
        "{body}"
    );
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rel = value["path"].as_str().unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.path().join(rel)).unwrap(),
        "hello attachment"
    );

    // 穿越文件名只保留 basename，仍落在 attachments 内
    let (status, body) = ts
        .http(
            "POST",
            &format!("/api/workspace/attach?workspace={w}&name=..%2F..%2Fevil.txt"),
            Some("x"),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("evil.txt") && !body.contains("attachments/.."),
        "{body}"
    );

    let (status, _) = ts
        .http(
            "POST",
            "/api/workspace/attach?workspace=%2Fetc&name=a.txt",
            Some("x"),
        )
        .await;
    assert_eq!(status, 400);
    ts.server.shutdown();
}

/// API 格式（api_format）：anthropic 写 kind、openai 清 kind、列表回显。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn settings_api_format_roundtrip() {
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ts = start_server(
        dir.path(),
        cwd.path(),
        vec![cwd.path().to_string_lossy().to_string()],
    )
    .await;

    // zai 预设 + anthropic 格式 → [providers.zai].kind = "anthropic"
    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(r#"{"provider":"zai","api_key":"sk-z","api_format":"anthropic","set_default":false}"#),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let cfg = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(cfg.contains("kind = \"anthropic\""), "kind written: {cfg}");
    let (_, body) = ts.http("GET", "/api/settings/providers", None).await;
    assert!(body.contains("\"api_format\":\"anthropic\""), "{body}");

    // 改回 openai → kind 被清理
    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(r#"{"provider":"zai","api_format":"openai","set_default":false}"#),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let cfg = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(!cfg.contains("kind ="), "kind removed: {cfg}");
    let (_, body) = ts.http("GET", "/api/settings/providers", None).await;
    assert!(body.contains("\"api_format\":\"openai\""), "{body}");
    let (status, _) = ts.http("GET", "/api/settings/provider", None).await;
    assert_eq!(status, 200);

    ts.server.shutdown();
}

/// 网络出口：校验、写入 [network] 不碰别的配置、清空后整段删除。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn settings_network_roundtrip() {
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ts = start_server(
        dir.path(),
        cwd.path(),
        vec![cwd.path().to_string_lossy().to_string()],
    )
    .await;
    let config = dir.path().join("config.toml");
    std::fs::write(&config, "[providers.zai]\napi_key = \"sk-keep\"\n").unwrap();

    let (status, _) = ts
        .http(
            "POST",
            "/api/settings/network",
            Some(r#"{"http_proxy":"http://"}"#),
        )
        .await;
    assert_eq!(status, 400);
    let (status, _) = ts
        .http(
            "POST",
            "/api/settings/network",
            Some(r#"{"ca_cert_file":"/no/such/root-ca.pem"}"#),
        )
        .await;
    assert_eq!(status, 400);

    let body =
        r#"{"http_proxy":" 127.0.0.1:7890 ","no_proxy":"localhost,.corp","ca_cert_file":""}"#;
    let (status, text) = ts.http("POST", "/api/settings/network", Some(body)).await;
    assert_eq!(status, 200, "{text}");
    let saved = std::fs::read_to_string(&config).unwrap();
    assert!(saved.contains("sk-keep"), "{saved}");
    assert!(saved.contains("http_proxy = \"127.0.0.1:7890\""), "{saved}");
    let (_, text) = ts.http("GET", "/api/settings/network", None).await;
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["http_proxy"], "127.0.0.1:7890");
    assert_eq!(value["no_proxy"], "localhost,.corp");
    assert_eq!(value["ca_cert_file"], "");

    let (status, _) = ts
        .http(
            "POST",
            "/api/settings/network",
            Some(r#"{"http_proxy":"","no_proxy":""}"#),
        )
        .await;
    assert_eq!(status, 200);
    let saved = std::fs::read_to_string(&config).unwrap();
    assert!(!saved.contains("[network]"), "{saved}");
    assert!(saved.contains("sk-keep"), "{saved}");

    // 读不懂的配置文件不覆盖
    std::fs::write(&config, "this is = = not toml").unwrap();
    let (status, _) = ts
        .http("POST", "/api/settings/network", Some(r#"{"no_proxy":"x"}"#))
        .await;
    assert_eq!(status, 409);
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        "this is = = not toml"
    );

    ts.server.shutdown();
}

/// 工具搜索模式：默认 off，写 `v2/setting.json`，非法值拒绝。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn settings_tool_search_roundtrip() {
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ts = start_server(
        dir.path(),
        cwd.path(),
        vec![cwd.path().to_string_lossy().to_string()],
    )
    .await;

    let (status, body) = ts.http("GET", "/api/settings/tool-search", None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["mode"],
        "off"
    );

    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/tool-search",
            Some(r#"{"mode":"local"}"#),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let (_, body) = ts.http("GET", "/api/settings/tool-search", None).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["mode"],
        "local"
    );
    let saved = std::fs::read_to_string(dir.path().join("v2/setting.json")).unwrap();
    assert!(saved.contains("\"toolSearchMode\""), "{saved}");
    assert!(saved.contains("\"local\""), "{saved}");

    let (status, _) = ts
        .http(
            "POST",
            "/api/settings/tool-search",
            Some(r#"{"mode":"native"}"#),
        )
        .await;
    assert_eq!(status, 400);
    ts.server.shutdown();
}

/// 自定义供应商显示名：只改 label，provider id 和模型选择不受影响。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn settings_provider_label_roundtrip() {
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ts = start_server(
        dir.path(),
        cwd.path(),
        vec![cwd.path().to_string_lossy().to_string()],
    )
    .await;

    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(
                r#"{"provider":"opencode","api_key":"sk-1","base_url":"https://opencode.ai/zen/go/v1","api_format":"openai","models":["kimi-k3"],"model":"kimi-k3","set_default":false}"#,
            ),
        )
        .await;
    assert_eq!(status, 200, "{body}");

    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(r#"{"provider":"opencode","label":" 公司网关 "}"#),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let (_, body) = ts.http("GET", "/api/settings/providers", None).await;
    let rows: serde_json::Value = serde_json::from_str(&body).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "opencode")
        .expect("opencode row");
    assert_eq!(row["label"], "公司网关", "{body}");
    assert_eq!(row["model"], "kimi-k3", "{body}");
    let saved = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(saved.contains("label = \"公司网关\""), "{saved}");

    let (status, _) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(r#"{"provider":"opencode","label":""}"#),
        )
        .await;
    assert_eq!(status, 200);
    let (_, body) = ts.http("GET", "/api/settings/providers", None).await;
    let rows: serde_json::Value = serde_json::from_str(&body).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "opencode")
        .unwrap();
    assert!(row["label"].is_null(), "{body}");
    ts.server.shutdown();
}

/// 自定义请求头（网关会话标识）：写入 [providers.X.headers]、列表回显、清除。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn settings_provider_headers_roundtrip() {
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ts = start_server(
        dir.path(),
        cwd.path(),
        vec![cwd.path().to_string_lossy().to_string()],
    )
    .await;

    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(r#"{"provider":"custom","api_key":"sk-1","base_url":"http://127.0.0.1:9/v1","headers":{"x-opencode-session":"sess-1"},"set_default":false}"#),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let cfg = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(
        cfg.contains("[providers.custom.headers]") && cfg.contains("x-opencode-session"),
        "{cfg}"
    );

    let (status, body) = ts.http("GET", "/api/settings/providers", None).await;
    assert_eq!(status, 200);
    assert!(body.contains("x-opencode-session"), "{body}");

    // 空对象 = 清除
    let (status, _) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(r#"{"provider":"custom","headers":{},"set_default":false}"#),
        )
        .await;
    assert_eq!(status, 200);
    let cfg = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(
        !cfg.contains("x-opencode-session"),
        "headers cleared: {cfg}"
    );

    ts.server.shutdown();
}

/// 多模型配置（设置面板）：set_default=false 只加条目不动默认；切默认；默认不可删。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn settings_multi_model_add_default_delete() {
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ts = start_server(
        dir.path(),
        cwd.path(),
        vec![cwd.path().to_string_lossy().to_string()],
    )
    .await;

    // 初始：provider 走 ollama 预设占位（agent_opts 指定），config.toml 尚为空
    // 1) set_default=false 添加第二个条目：不动 [default]（config 里尚无 default 段）
    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(r#"{"provider":"custom","api_key":"sk-1","base_url":"http://127.0.0.1:9/v1","model":"m-a","set_default":false}"#),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let cfg = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(cfg.contains("[providers.custom]"), "entry written: {cfg}");
    assert!(
        !cfg.contains("[default]"),
        "default untouched when set_default=false: {cfg}"
    );
    // Key 不再以明文落盘：config.toml 无 api_key，凭据文件里是密文
    assert!(!cfg.contains("api_key"), "key must not be plaintext: {cfg}");
    let credentials = dir.path().join("v2/credentials.json");
    assert!(credentials.exists(), "credential store written");
    let raw = std::fs::read_to_string(&credentials).unwrap();
    assert!(!raw.contains("sk-1"), "credential is encrypted: {raw}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("config.toml"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "config.toml is private");
        let mode = std::fs::metadata(&credentials)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "credentials.json is private");
    }

    // 2) 列表应含 custom 条目
    let (status, body) = ts.http("GET", "/api/settings/providers", None).await;
    assert_eq!(status, 200);
    assert!(body.contains("custom"), "list contains custom: {body}");

    // 2b) 多模型列表：models 数组写入 config.toml 并在列表回显
    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(
                r#"{"provider":"custom","models":["m-a","m-b"],"model":"m-a","set_default":false}"#,
            ),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let cfg = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(
        cfg.contains("models") && cfg.contains("m-a") && cfg.contains("m-b"),
        "models written: {cfg}"
    );
    let (status, body) = ts.http("GET", "/api/settings/providers", None).await;
    assert_eq!(status, 200);
    assert!(body.contains("\"m-b\""), "models echoed: {body}");

    // 2c) 预置模板接口（添加供应商面板）
    let (status, body) = ts.http("GET", "/api/settings/presets", None).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("\"zai\"") && body.contains("glm-4.7"),
        "{body}"
    );

    // 3) 切默认到 custom
    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/default",
            Some(r#"{"provider":"custom"}"#),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let cfg = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(
        cfg.contains("provider = \"custom\""),
        "default switched: {cfg}"
    );

    // 4) 删除当前默认 provider：没有其它可接管的供应商 → 清空 [default]
    let (status, body) = ts
        .http("DELETE", "/api/settings/providers/custom", None)
        .await;
    assert_eq!(status, 200, "{body}");
    let cfg = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(
        !cfg.contains("provider = \"custom\""),
        "default cleared: {cfg}"
    );
    assert!(!cfg.contains("[default]"), "default table removed: {cfg}");

    // 5) 添加另一个 provider 并删除它（非默认可删）
    let (status, _) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(r#"{"provider":"deepseek","api_key":"sk-2","set_default":false}"#),
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = ts
        .http("DELETE", "/api/settings/providers/deepseek", None)
        .await;
    assert_eq!(status, 200);
    let (status, body) = ts.http("GET", "/api/settings/providers", None).await;
    assert_eq!(status, 200);
    assert!(!body.contains("deepseek"), "deleted entry gone: {body}");

    ts.server.shutdown();
}

/// 删除当前默认 provider 时，自动切换到另一个已配置、有 Key 的供应商。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn settings_delete_default_provider_switches_to_other_provider() {
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ts = start_server(
        dir.path(),
        cwd.path(),
        vec![cwd.path().to_string_lossy().to_string()],
    )
    .await;

    for (name, model) in [("alpha", "a-model"), ("beta", "b-model")] {
        let (status, body) = ts
            .http(
                "POST",
                "/api/settings/provider",
                Some(&format!(
                    r#"{{"provider":"{name}","api_key":"sk-{name}","base_url":"http://127.0.0.1:9/v1","model":"{model}","set_default":false}}"#
                )),
            )
            .await;
        assert_eq!(status, 200, "{body}");
    }
    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/default",
            Some(r#"{"provider":"alpha","model":"a-model"}"#),
        )
        .await;
    assert_eq!(status, 200, "{body}");

    let (status, body) = ts
        .http("DELETE", "/api/settings/providers/alpha", None)
        .await;
    assert_eq!(status, 200, "{body}");
    let result: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(result["default_provider"], "beta", "{body}");
    assert_eq!(result["default_model"], "b-model", "{body}");
    let cfg = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(!cfg.contains("[providers.alpha]"), "entry removed: {cfg}");
    assert!(
        cfg.contains("provider = \"beta\""),
        "default switched: {cfg}"
    );

    let (status, body) = ts.http("GET", "/api/settings/providers", None).await;
    assert_eq!(status, 200);
    assert!(!body.contains("\"alpha\""), "alpha gone: {body}");
    assert!(body.contains("\"beta\""), "beta remains: {body}");

    ts.server.shutdown();
}

/// 模型开关/上下文覆盖/视觉覆盖与目录规则合并后回显。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn settings_model_meta_and_toggles_roundtrip() {
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ts = start_server(
        dir.path(),
        cwd.path(),
        vec![cwd.path().to_string_lossy().to_string()],
    )
    .await;

    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(
                r#"{"provider":"opencode","api_key":"sk-1","base_url":"https://opencode.ai/zen/go/v1","api_format":"openai","models":["kimi-k3","deepseek-v4-pro"],"model":"kimi-k3","set_default":false}"#,
            ),
        )
        .await;
    assert_eq!(status, 200, "{body}");

    // 停用第二个模型、覆盖第一个模型的上下文/视觉
    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(
                r#"{"provider":"opencode","models":["kimi-k3","deepseek-v4-pro"],"model":"kimi-k3","disabled_models":["deepseek-v4-pro"],"model_configs":{"kimi-k3":{"context_window":262144,"supports_image":false}},"set_default":false}"#,
            ),
        )
        .await;
    assert_eq!(status, 200, "{body}");

    let (status, body) = ts.http("GET", "/api/settings/providers", None).await;
    assert_eq!(status, 200);
    let rows: serde_json::Value = serde_json::from_str(&body).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "opencode")
        .expect("opencode row");
    assert_eq!(row["model_meta"]["kimi-k3"]["context_window"], 262144);
    assert_eq!(row["model_meta"]["kimi-k3"]["vision"], false);
    assert_eq!(row["model_meta"]["kimi-k3"]["enabled"], true);
    // 站点规则（opencode.ai/zen/go/v1）给 deepseek-v4-pro 补 1M 上下文
    assert_eq!(
        row["model_meta"]["deepseek-v4-pro"]["context_window"],
        1_000_000
    );
    assert_eq!(row["model_meta"]["deepseek-v4-pro"]["enabled"], false);
    assert_eq!(row["enabled"], true);
    assert_eq!(row["has_api_key"], true);

    // 供应商总开关
    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/provider",
            Some(r#"{"provider":"opencode","enabled":false}"#),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = ts.http("GET", "/api/settings/providers", None).await;
    assert_eq!(status, 200);
    let rows: serde_json::Value = serde_json::from_str(&body).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "opencode")
        .expect("opencode row");
    assert_eq!(row["enabled"], false);

    // 预设模板也带模型元数据
    let (status, body) = ts.http("GET", "/api/settings/presets", None).await;
    assert_eq!(status, 200);
    let presets: serde_json::Value = serde_json::from_str(&body).unwrap();
    let zai = presets
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "zai")
        .expect("zai preset");
    let models = zai["models"].as_array().unwrap();
    let meta = zai["model_meta"].as_object().unwrap();
    assert!(!models.is_empty());
    assert!(meta.contains_key(models[0].as_str().unwrap()));

    ts.server.shutdown();
}

/// 模型连通性测试：最小流式探测成功；无 Key 时返回 auth，不误报成功。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn settings_test_model_connectivity() {
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ts = start_server(
        dir.path(),
        cwd.path(),
        vec![cwd.path().to_string_lossy().to_string()],
    )
    .await;

    // 假 OpenAI 兼容端点：一次 SSE 流，finish 后结束
    let (port, mock) = serve_http_once(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n\
data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
data: [DONE]\n\n",
    )
    .await;

    let body = format!(
        r#"{{"provider":"mock","api_key":"sk-test","base_url":"http://127.0.0.1:{port}/v1","api_format":"openai","models":["m"],"model":"m","set_default":false}}"#
    );
    let (status, text) = ts.http("POST", "/api/settings/provider", Some(&body)).await;
    assert_eq!(status, 200, "{text}");

    let (status, text) = ts
        .http(
            "POST",
            "/api/settings/provider/test",
            Some(r#"{"provider":"mock","model":"m"}"#),
        )
        .await;
    assert_eq!(status, 200, "{text}");
    let result: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(result["ok"], true, "{text}");
    assert!(result["latency_ms"].is_number(), "{text}");
    mock.await.unwrap();

    // 401 → auth，而不是误报成功
    let (port, mock) = serve_http_once(
        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n\
{\"error\":{\"message\":\"bad key\"}}",
    )
    .await;
    let body = format!(
        r#"{{"provider":"badkey","api_key":"sk-bad","base_url":"http://127.0.0.1:{port}/v1","api_format":"openai","models":["m"],"model":"m","set_default":false}}"#
    );
    let (status, text) = ts.http("POST", "/api/settings/provider", Some(&body)).await;
    assert_eq!(status, 200, "{text}");
    let (status, text) = ts
        .http(
            "POST",
            "/api/settings/provider/test",
            Some(r#"{"provider":"badkey","model":"m"}"#),
        )
        .await;
    assert_eq!(status, 200, "{text}");
    let result: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(result["ok"], false, "{text}");
    assert_eq!(result["code"], "auth", "{text}");
    mock.await.unwrap();

    ts.server.shutdown();
}

/// MCP 设置页：config.toml 的旧条目搬进 cli/config.json；增删改、开关写回所在文件。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn mcp_settings_write_the_original_config_files() {
    use serde_json::{json, Value};
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ws = cwd.path().to_string_lossy().to_string();
    let toml_path = dir.path().join("config.toml");
    std::fs::write(
        &toml_path,
        "[mcp.servers.legacy]\ncommand = \"old-mcp\"\nargs = [\"--x\"]\n",
    )
    .unwrap();
    let ts = start_server(dir.path(), cwd.path(), vec![ws.clone()]).await;
    let user_json = dir.path().join("cli/config.json");
    let read_json = |path: &std::path::Path| -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    };
    let post = |body: Value| body.to_string();

    // 打开用户级列表时把 config.toml 的条目搬过去
    let (status, body) = ts.http("GET", "/api/capabilities/mcp", None).await;
    assert_eq!(status, 200, "{body}");
    let value: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["scope"], "user");
    assert_eq!(value["servers"][0]["name"], "legacy", "{body}");
    assert_eq!(value["servers"][0]["source"], "nocode");
    assert_eq!(
        value["servers"][0]["config"],
        json!({"type": "stdio", "command": "old-mcp", "args": ["--x"]})
    );
    assert!(!std::fs::read_to_string(&toml_path)
        .unwrap()
        .contains("legacy"));

    // 新增、校验、开关、删除（用户级）
    let upsert = post(json!({"action": "upsert", "name": "demo",
        "config": {"type": "stdio", "command": "python3", "args": ["-m", "demo_mcp"]}}));
    let (status, body) = ts
        .http("POST", "/api/capabilities/mcp", Some(&upsert))
        .await;
    assert_eq!(status, 200, "{body}");
    let saved = read_json(&user_json);
    assert_eq!(saved["mcp"]["servers"]["demo"]["command"], "python3");
    let order: Vec<&String> = saved["mcp"]["servers"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    assert_eq!(order, ["legacy", "demo"], "new servers go last");

    let bad = post(json!({"action": "upsert", "name": "bad",
        "config": {"type": "stdio", "command": "x", "bogus": 1}}));
    let (status, body) = ts.http("POST", "/api/capabilities/mcp", Some(&bad)).await;
    assert_eq!(status, 400);
    assert!(body.contains("bogus"), "{body}");

    let toggle = |enabled: bool| {
        post(
            json!({"action": "set-enabled", "name": "demo", "enabled": enabled, "source": "nocode"}),
        )
    };
    let (status, _) = ts
        .http("POST", "/api/capabilities/mcp", Some(&toggle(false)))
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        read_json(&user_json)["mcp"]["servers"]["demo"]["enabled"],
        false
    );
    let (status, _) = ts
        .http("POST", "/api/capabilities/mcp", Some(&toggle(true)))
        .await;
    assert_eq!(status, 200);
    assert!(read_json(&user_json)["mcp"]["servers"]["demo"]
        .get("enabled")
        .is_none());

    let delete = post(json!({"action": "delete", "name": "demo"}));
    let (status, _) = ts
        .http("POST", "/api/capabilities/mcp", Some(&delete))
        .await;
    assert_eq!(status, 200);
    let (status, _) = ts
        .http("POST", "/api/capabilities/mcp", Some(&delete))
        .await;
    assert_eq!(status, 404);

    // 工作区级写 <ws>/.nocode/config.json
    let project = post(json!({"action": "upsert", "workspace": ws, "name": "proj",
        "config": {"type": "http", "url": "https://mcp.example.com/mcp"}}));
    let (status, body) = ts
        .http("POST", "/api/capabilities/mcp", Some(&project))
        .await;
    assert_eq!(status, 200, "{body}");
    let saved = read_json(&cwd.path().join(".nocode/config.json"));
    assert_eq!(
        saved["mcp"]["servers"]["proj"]["url"],
        "https://mcp.example.com/mcp"
    );
    let (status, body) = ts
        .http(
            "GET",
            &format!("/api/capabilities/mcp?workspace={}", enc(&ws)),
            None,
        )
        .await;
    assert_eq!(status, 200);
    let value: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["scope"], "project");
    assert_eq!(value["servers"][0]["name"], "proj", "{body}");

    // 越界 workspace → 400
    let (status, _) = ts
        .http("GET", "/api/capabilities/mcp?workspace=/etc", None)
        .await;
    assert_eq!(status, 400);
    let outside = post(json!({"action": "delete", "workspace": "/etc", "name": "x"}));
    let (status, _) = ts
        .http("POST", "/api/capabilities/mcp", Some(&outside))
        .await;
    assert_eq!(status, 400);
    ts.server.shutdown();
}

/// 技能设置页：递归发现、按作用域筛选、开关只写用户 config.json 的停用项、删除目录，
/// 内置 skill-creator 启动时装好且不能删。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn capabilities_skills() {
    use serde_json::{json, Value};
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let root = cwd.path().canonicalize().unwrap();
    let ws = root.to_string_lossy().to_string();
    let group = root.join(".nocode/skills/group");
    std::fs::create_dir_all(group.join("review-helper")).unwrap();
    let skill_md = group.join("review-helper/SKILL.md");
    std::fs::write(
        &skill_md,
        "---\nname: review-helper\ndescription: 代码评审助手\n---\n\n按清单评审\n",
    )
    .unwrap();
    let ts = start_server(dir.path(), cwd.path(), vec![ws.clone()]).await;
    let wsp = format!("workspace={}", enc(&ws));
    let get = |query: String| {
        let ts = &ts;
        async move {
            let (status, body) = ts
                .http("GET", &format!("/api/capabilities/skills?{query}"), None)
                .await;
            assert_eq!(status, 200, "{body}");
            serde_json::from_str::<Value>(&body).unwrap()
        }
    };
    let post = |body: Value| {
        let ts = &ts;
        async move {
            ts.http("POST", "/api/capabilities/skills", Some(&body.to_string()))
                .await
        }
    };

    let listed = get(format!("{wsp}&scope=workspace")).await;
    let skills = listed["skills"].as_array().unwrap();
    assert_eq!(skills.len(), 1, "{listed}");
    let review = &skills[0];
    assert_eq!(review["name"], "review-helper");
    assert_eq!(review["description"], "代码评审助手");
    assert_eq!(review["scope"], "workspace");
    assert_eq!(review["enabled"], true);
    assert_eq!(review["path"], skill_md.to_string_lossy().as_ref());
    let id = review["id"].as_str().unwrap().to_string();

    // 用户级：内置 skill-creator 已写进数据目录
    let user = get(format!("{wsp}&scope=user")).await;
    let creator = user["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["name"] == "skill-creator")
        .cloned()
        .expect("built-in skill-creator listed");
    assert_eq!(creator["builtin"], true);
    assert!(dir
        .path()
        .join("skills/.system/skill-creator/SKILL.md")
        .is_file());
    // 不带 scope 两级都有（输入框补全）
    let all = get(wsp.clone()).await;
    let names: Vec<&str> = all["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|skill| skill["name"].as_str())
        .collect();
    assert!(names.contains(&"review-helper") && names.contains(&"skill-creator"));

    // 停用只落一条 `{enable:false}`，启用删掉
    let (status, body) =
        post(json!({"action":"set-enabled","id":id,"workspace":ws,"enabled":false})).await;
    assert_eq!(status, 200, "{body}");
    let config: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("cli/config.json")).unwrap())
            .unwrap();
    assert_eq!(
        config["skills"][skill_md.to_string_lossy().as_ref()],
        json!({"enable": false})
    );
    assert_eq!(
        get(format!("{wsp}&scope=workspace")).await["skills"][0]["enabled"],
        false
    );
    let (status, _) =
        post(json!({"action":"set-enabled","id":id,"workspace":ws,"enabled":true})).await;
    assert_eq!(status, 200);
    let config: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("cli/config.json")).unwrap())
            .unwrap();
    assert!(config.get("skills").is_none(), "{config}");

    // 内置技能不能删；普通技能整目录删掉，分组目录留着
    let (status, _) = post(json!({"action":"delete","id":creator["id"],"workspace":ws})).await;
    assert_eq!(status, 403);
    let (status, body) = post(json!({"action":"delete","id":id,"workspace":ws})).await;
    assert_eq!(status, 200, "{body}");
    assert!(!skill_md.exists() && group.is_dir());
    let (status, _) = post(json!({"action":"delete","id":id,"workspace":ws})).await;
    assert_eq!(status, 404);

    // 越界 workspace、缺工作区的工作区作用域、未知动作 → 400
    let (status, _) = ts
        .http("GET", "/api/capabilities/skills?workspace=/etc", None)
        .await;
    assert_eq!(status, 400);
    let (status, _) = ts
        .http("GET", "/api/capabilities/skills?scope=workspace", None)
        .await;
    assert_eq!(status, 400);
    let (status, _) = post(json!({"action":"rename","id":id})).await;
    assert_eq!(status, 400);
    ts.server.shutdown();
}

/// 从外部 Agent 导入：家目录和工作区里的来源都扫，技能软链 / 复制到两级技能目录，
/// MCP 写进两级 config.json，导入后设置页清单里就有。家目录换成临时目录，不碰真实的。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn capabilities_import_from_external_agents() {
    use serde_json::{json, Value};
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    let root = cwd.path().canonicalize().unwrap();
    let ws = root.to_string_lossy().to_string();
    let write = |path: std::path::PathBuf, text: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        home.join(".claude/skills/helper/SKILL.md"),
        "---\nname: helper\ndescription: from claude\nversion: 2\n---\n",
    );
    write(
        home.join(".claude/settings.json"),
        r#"{"mcpServers":{"remote":{"type":"http","url":"https://example.invalid/mcp"}}}"#,
    );
    write(
        root.join(".codex/skills/cx/SKILL.md"),
        "---\nname: cx\ndescription: from codex\n---\n",
    );
    write(
        root.join(".mcp.json"),
        r#"{"mcpServers":{"local":{"command":"echo","timeout":3}}}"#,
    );
    let previous_home = std::env::var_os("HOME");
    std::env::set_var("HOME", &home);
    let ts = start_server(dir.path(), cwd.path(), vec![ws.clone()]).await;
    let wsp = format!("workspace={}", enc(&ws));
    let get = |path: String| {
        let ts = &ts;
        async move {
            let (status, body) = ts.http("GET", &path, None).await;
            assert_eq!(status, 200, "{path}: {body}");
            serde_json::from_str::<Value>(&body).unwrap()
        }
    };
    let import = |body: Value| {
        let ts = &ts;
        async move {
            let (status, body) = ts
                .http("POST", "/api/capabilities/import", Some(&body.to_string()))
                .await;
            assert_eq!(status, 200, "{body}");
            serde_json::from_str::<Value>(&body).unwrap()
        }
    };

    let skills = get(format!("/api/capabilities/import?category=skills&{wsp}")).await;
    let agents: Vec<&str> = skills["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| agent["agent"].as_str().unwrap())
        .collect();
    assert_eq!(agents, ["claudeCode", "codexCli"], "{skills}");
    let helper = &skills["agents"][0]["categories"][0]["sourceRoots"][0];
    assert_eq!(helper["scope"], "global");
    assert_eq!(helper["skills"][0]["version"], "2");
    let helper_path = helper["skills"][0]["path"].clone();
    let result = import(json!({
        "workspace": ws,
        "selections": [
            {"category":"skills","agent":"claudeCode","sourceScope":"global","targetScope":"global",
             "importMode":"symlink","skillPaths":[helper_path]},
            {"category":"skills","agent":"codexCli","sourceScope":"project","targetScope":"project",
             "importMode":"copy"},
        ],
    }))
    .await;
    assert_eq!(result["successCount"], 2, "{result}");
    assert!(std::fs::symlink_metadata(dir.path().join("skills/helper"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(root.join(".nocode/skills/cx/SKILL.md").is_file());
    let listed = get(format!("/api/capabilities/skills?{wsp}")).await;
    let names: Vec<&str> = listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skill| skill["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"helper") && names.contains(&"cx"),
        "{names:?}"
    );
    // 再扫一次：都已存在
    let again = get(format!("/api/capabilities/import?category=skills&{wsp}")).await;
    assert_eq!(again["agents"][0]["categories"][0]["importableCount"], 0);

    let mcp = get(format!(
        "/api/capabilities/import?category=mcpServers&{wsp}"
    ))
    .await;
    let claude = &mcp["agents"][0];
    assert_eq!(claude["agent"], "claudeCode", "{mcp}");
    assert_eq!(claude["categories"][0]["discoveredCount"], 2);
    let result = import(json!({
        "workspace": ws,
        "selections": [{"category":"mcpServers","agent":"claudeCode"}],
    }))
    .await;
    assert_eq!(result["successCount"], 2, "{result}");
    let user = get("/api/capabilities/mcp".to_string()).await;
    assert_eq!(user["servers"][0]["name"], "remote", "{user}");
    let project = get(format!("/api/capabilities/mcp?{wsp}")).await;
    assert_eq!(project["servers"][0]["name"], "local", "{project}");
    assert_eq!(
        project["servers"][0]["config"],
        json!({"command":"echo"}),
        "external timeout fields are dropped"
    );

    let (status, _) = ts
        .http("GET", "/api/capabilities/import?category=plugins", None)
        .await;
    assert_eq!(status, 400);
    let (status, _) = ts
        .http(
            "GET",
            "/api/capabilities/import?category=skills&workspace=/etc",
            None,
        )
        .await;
    assert_eq!(status, 400);
    ts.server.shutdown();
    match previous_home {
        Some(value) => std::env::set_var("HOME", value),
        None => std::env::remove_var("HOME"),
    }
}

/// 记忆设置页：开关写 v2/setting.json（缺省关），开着时列出各工作区的记忆文件，可交给编辑器打开。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn subagent_settings_keep_files_and_agents_state_in_sync() {
    use serde_json::{json, Value};
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ws = cwd.path().to_string_lossy().to_string();
    let ts = start_server(dir.path(), cwd.path(), vec![ws.clone()]).await;
    let put = |body: Value| {
        let ts = &ts;
        async move {
            ts.http("PUT", "/api/settings/subagents", Some(&body.to_string()))
                .await
                .0
        }
    };
    let form = |name: &str| {
        json!({
            "name": name, "description": "Helps", "prompt": "Do it", "tools": "",
            "color": "yellow", "scope": "user", "workspace": ws,
            "model": {"provider": "zai", "model": "glm-4.6", "reasoning_level": "high"},
        })
    };
    let list = || async {
        let (status, body) = ts
            .http(
                "GET",
                &format!("/api/settings/subagents?workspace={}", enc(&ws)),
                None,
            )
            .await;
        assert_eq!(status, 200, "{body}");
        let value: Value = serde_json::from_str(&body).unwrap();
        value["subagents"].as_array().unwrap().clone()
    };
    let state = || -> Value {
        std::fs::read_to_string(dir.path().join("v2/agents-state.json"))
            .map(|text| serde_json::from_str(&text).unwrap())
            .unwrap_or(Value::Null)
    };

    assert_eq!(put(form("helper")).await, 200);
    // 新建撞名（不分大小写）、名字不合法、颜色不认识
    assert_eq!(put(form("Helper")).await, 409);
    assert_eq!(put(form("ab")).await, 400);
    let mut teal = form("teal-agent");
    teal["color"] = json!("teal");
    assert_eq!(put(teal).await, 400);

    let rows = list().await;
    let helper = rows.iter().find(|row| row["name"] == "helper").unwrap();
    assert_eq!(helper["color"], "yellow");
    assert_eq!(helper["model"]["model"], "glm-4.6");
    assert_eq!(helper["model"]["reasoning_level"], "high");
    assert_eq!(helper["enabled"], true);

    // 停用：写进 agents-state.json
    let (status, _) = ts
        .http(
            "PUT",
            "/api/settings/subagents/enabled",
            Some(r#"{"name":"helper","enabled":false}"#),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(state()["disabledAgentIds"], json!(["user:user:helper"]));
    let rows = list().await;
    assert_eq!(
        rows.iter().find(|row| row["name"] == "helper").unwrap()["enabled"],
        false
    );

    // 改名：文件跟着改名，停用记录跟着走
    let mut renamed = form("helper-two");
    renamed["original_name"] = json!("helper");
    assert_eq!(put(renamed).await, 200);
    assert!(dir.path().join("agents/helper-two.md").exists());
    assert!(!dir.path().join("agents/helper.md").exists());
    assert_eq!(state()["disabledAgentIds"], json!(["user:user:helper-two"]));
    let mut missing = form("helper-three");
    missing["original_name"] = json!("helper");
    assert_eq!(put(missing).await, 404);

    // 内置 agent 只改模型，写 builtInModelSelectionOverrides
    let builtin = |model: Value| json!({"scope": "builtin", "name": "Explore", "model": model});
    assert_eq!(
        put(builtin(json!({"provider": "zai", "model": "glm-4.6"}))).await,
        200
    );
    assert_eq!(
        state()["builtInModelSelectionOverrides"]["Explore"],
        json!({"providerId": "zai", "modelId": "glm-4.6"})
    );
    let rows = list().await;
    let explore = rows.iter().find(|row| row["name"] == "Explore").unwrap();
    assert_eq!(explore["model"]["provider"], "zai");
    assert_eq!(put(builtin(Value::Null)).await, 200);
    assert_eq!(state()["builtInModelSelectionOverrides"], json!({}));
    assert_eq!(
        put(json!({"scope": "builtin", "name": "nope", "model": null})).await,
        404
    );

    // 删除：停用记录一并清掉
    let (status, _) = ts
        .http(
            "DELETE",
            &format!(
                "/api/settings/subagents/helper-two?scope=user&workspace={}",
                enc(&ws)
            ),
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(state()["disabledAgentIds"], json!([]));
    let (status, _) = ts
        .http(
            "PUT",
            "/api/settings/subagents/enabled",
            Some(r#"{"name":"helper-two","enabled":true}"#),
        )
        .await;
    assert_eq!(status, 404);
    ts.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn memory_settings_toggle_and_list_files() {
    use serde_json::Value;
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ws = cwd.path().to_string_lossy().to_string();
    let ts = start_server(dir.path(), cwd.path(), vec![ws.clone()]).await;

    let (status, body) = ts.http("GET", "/api/capabilities/memories", None).await;
    assert_eq!(status, 200);
    assert_eq!(body, r#"{"enabled":false,"workspaces":[]}"#);

    let (status, _) = ts
        .http(
            "PUT",
            "/api/capabilities/memories",
            Some(r#"{"enabled":"yes"}"#),
        )
        .await;
    assert_eq!(status, 400);
    let (status, _) = ts
        .http(
            "PUT",
            "/api/capabilities/memories",
            Some(r#"{"enabled":true}"#),
        )
        .await;
    assert_eq!(status, 200);
    let setting = std::fs::read_to_string(dir.path().join("v2/setting.json")).unwrap();
    assert!(setting.contains("\"memoryEnabled\": true"), "{setting}");

    let memory = dir
        .path()
        .join("cli/memories/projects/demo-0123456789abcdef/memory");
    std::fs::create_dir_all(&memory).unwrap();
    std::fs::write(memory.join("a.md"), "x").unwrap();
    std::fs::write(memory.join("MEMORY.md"), "- [A](a.md)").unwrap();
    let (status, body) = ts.http("GET", "/api/capabilities/memories", None).await;
    assert_eq!(status, 200, "{body}");
    let value: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["enabled"], true);
    assert_eq!(value["workspaces"][0]["label"], "demo");
    let names: Vec<&str> = value["workspaces"][0]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["MEMORY.md", "a.md"]);

    // 记忆目录在工作区之外，也允许交给编辑器打开（未知编辑器 → 404，而不是越界 400）
    let open = |path: &std::path::Path| {
        serde_json::json!({"editor": "no-such-editor", "path": path}).to_string()
    };
    let (status, _) = ts
        .http(
            "POST",
            "/api/editors/open",
            Some(&open(&memory.join("a.md"))),
        )
        .await;
    assert_eq!(status, 404);
    let (status, _) = ts
        .http(
            "POST",
            "/api/editors/open",
            Some(&open(std::path::Path::new("/etc/hosts"))),
        )
        .await;
    assert_eq!(status, 400);
    ts.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn mcp_status_and_project_trust() {
    let _env = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ws = cwd.path().to_string_lossy().to_string();
    // 项目里声明的 server：批准前不启动
    std::fs::create_dir_all(cwd.path().join(".git")).unwrap();
    std::fs::write(
        cwd.path().join("nocode.json"),
        r#"{"mcp":{"servers":{"local":{"command":"/no/such/nocode-mcp"}}}}"#,
    )
    .unwrap();
    let ts = start_server(dir.path(), cwd.path(), vec![ws.clone()]).await;
    let status_url = format!("/api/capabilities/mcp/status?workspace={}", enc(&ws));

    let (status, body) = ts.http("GET", &status_url, None).await;
    assert_eq!(status, 200, "{body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["pending"], false, "{body}");
    let value = &value["servers"];
    assert_eq!(value["local"]["status"], "untrusted", "{body}");
    let digest = value["local"]["workspaceTrust"]["declarationDigest"]
        .as_str()
        .unwrap()
        .to_string();

    let trust = |digest: &str| {
        serde_json::json!({"workspace": ws, "name": "local", "digest": digest, "trusted": true})
            .to_string()
    };
    let (status, _) = ts
        .http("POST", "/api/capabilities/mcp/trust", Some(&trust("stale")))
        .await;
    assert_eq!(status, 409);
    let (status, body) = ts
        .http("POST", "/api/capabilities/mcp/trust", Some(&trust(&digest)))
        .await;
    assert_eq!(status, 200, "{body}");

    // 批准后重连：命令不存在，所以是连接失败，不再是待批准
    let (_, body) = ts
        .http("GET", &format!("{status_url}&refresh=1"), None)
        .await;
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    let value = &value["servers"];
    assert_eq!(value["local"]["status"], "failed", "{body}");
    assert_eq!(value["local"]["workspaceTrust"]["trusted"], true, "{body}");

    let (status, _) = ts
        .http("GET", "/api/capabilities/mcp/status?workspace=/etc", None)
        .await;
    assert_eq!(status, 400);
    ts.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn automations_api_rejects_bad_input_and_manages_tasks() {
    let _guard = env_lock();
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let cwd = project.path().canonicalize().unwrap();
    let ws = cwd.to_string_lossy().to_string();
    let ts = start_server(dir.path(), &cwd, vec![ws.clone()]).await;
    let task = |cron: &str, workspace: &str| {
        format!(
            r#"{{"title":"t","cronExpr":"{cron}","prompt":"p","workspacePath":"{workspace}","recurring":true}}"#
        )
    };

    let (status, body) = ts
        .http("POST", "/api/automations", Some(&task("nope", &ws)))
        .await;
    assert_eq!((status, body.as_str()), (400, "非法的 cron 表达式：nope"));
    let (status, body) = ts
        .http("POST", "/api/automations", Some(&task("0 9 * * *", "/etc")))
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("workspace"), "{body}");
    let bad_mode = r#"{"title":"t","cronExpr":"0 9 * * *","prompt":"p","mode":"nope","workspacePath":"WS","recurring":true}"#;
    let (status, _) = ts
        .http(
            "POST",
            "/api/automations",
            Some(&bad_mode.replace("WS", &ws)),
        )
        .await;
    assert_eq!(status, 400);
    let (status, body) = ts.http("GET", "/api/automations", None).await;
    assert_eq!(status, 200);
    assert!(
        body.contains(r#""automations":[]"#),
        "校验失败不落库：{body}"
    );

    let (status, body) = ts
        .http("POST", "/api/automations", Some(&task("0 9 * * *", &ws)))
        .await;
    assert_eq!(status, 200, "{body}");
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    let id = created["automationId"].as_str().unwrap();
    assert!(id.starts_with("automation-"));
    assert_eq!(created["lifecycleStatus"], "active");
    assert!(created["nextRunAt"].as_i64().unwrap() > 0);
    let item = format!("/api/automations/{id}");

    // 暂停保留计划，改 cron 重算，清空上限要同时切循环
    let (status, body) = ts
        .http(
            "POST",
            &format!("{item}/enabled"),
            Some(r#"{"enabled":false}"#),
        )
        .await;
    assert_eq!(status, 200);
    let paused: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(paused["lifecycleStatus"], "paused");
    assert_eq!(paused["nextRunAt"], created["nextRunAt"]);
    let (status, body) = ts
        .http("PATCH", &item, Some(r#"{"cronExpr":"30 10 * * *"}"#))
        .await;
    assert_eq!(status, 200, "{body}");
    let changed: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(changed["cronExpr"], "30 10 * * *");
    assert_ne!(changed["nextRunAt"], created["nextRunAt"]);
    let (status, _) = ts.http("PATCH", &item, Some(r#"{"maxRuns":null}"#)).await;
    assert_eq!(status, 400);
    let (status, _) = ts
        .http("PATCH", &item, Some(r#"{"cronExpr":"nope"}"#))
        .await;
    assert_eq!(status, 400);

    // 不是失败态的任务重启不起作用，记录为空
    let (status, body) = ts.http("POST", &format!("{item}/restart"), None).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""lifecycleStatus":"paused""#), "{body}");
    let (status, body) = ts.http("GET", &format!("{item}/runs"), None).await;
    assert_eq!((status, body.as_str()), (200, r#"{"runs":[]}"#));

    let (status, _) = ts.http("DELETE", &format!("{item}/runs/nope"), None).await;
    assert_eq!(status, 404);
    let (status, _) = ts.http("DELETE", &item, None).await;
    assert_eq!(status, 204);
    for (method, path) in [
        ("GET", item.clone()),
        ("PATCH", item.clone()),
        ("DELETE", item.clone()),
        ("POST", format!("{item}/run")),
        ("POST", format!("{item}/restart")),
        ("GET", format!("{item}/runs")),
    ] {
        let (status, _) = ts.http(method, &path, Some("{}")).await;
        assert_eq!(status, 404, "{method} {path}");
    }

    // 总数上限把各种状态都算在内，错误文本带错误码
    for _ in 0..20 {
        let (status, _) = ts
            .http("POST", "/api/automations", Some(&task("0 9 * * *", &ws)))
            .await;
        assert_eq!(status, 200);
    }
    let (status, body) = ts
        .http("POST", "/api/automations", Some(&task("0 9 * * *", &ws)))
        .await;
    assert_eq!(status, 409);
    assert!(body.contains("AUTOMATION_CREATE_LIMIT_REACHED"), "{body}");

    let index = dir.path().join("v2/tasks-index.sqlite");
    assert!(index.exists(), "任务库落在 NoCode 自己的数据目录下");
    ts.server.shutdown();
}

// ---------- 进程内（不监听端口）----------

#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn in_process_dispatch_and_rpc_need_no_listener() {
    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    std::env::set_var("NOCODE_DATA_DIR", data_dir.path());
    std::env::set_var("NOCODE_DESKTOP_HOME_DIR", data_dir.path());
    let workspace = data_dir.path().join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace = workspace.to_string_lossy().to_string();
    let server = nocode_server::Server::start(nocode_server::ServerOptions { browser: None,
        agent: nocode_core::AgentOptions {
            cwd: Some(workspace.clone()),
            provider: Some("ollama".into()),
            model: Some("test-model".into()),
            auto_approve: true,
            workspaces: Vec::new(),
        },
        port: 0,
        token: None,
        workspaces: vec![workspace],
    })
    .await
    .unwrap();

    // REST：与真实 HTTP 请求同一条 Router
    let (status, body) = server
        .api_json("GET", "/api/server-info", None)
        .await
        .unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["name"], "nocode-rust");

    // RPC：进程内客户端与一条 WebSocket 连接等价
    let client = server.connect();
    client
        .inbound
        .send(nocode_protocol::Envelope::request(
            nocode_protocol::RpcId::Number(1),
            "session.new",
            serde_json::json!({}),
        ))
        .await
        .unwrap();
    let mut outbound = client.outbound;
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(5), outbound.recv())
        .await
        .expect("response timed out")
        .expect("outbound closed");
    match envelope {
        nocode_protocol::Envelope::Response(response) => {
            assert!(response.error.is_none(), "{:?}", response.error);
        }
        other => panic!("expected response, got {other:?}"),
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn in_process_terminal_io_uses_channels() {
    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    std::env::set_var("NOCODE_DATA_DIR", data_dir.path());
    std::env::set_var("NOCODE_DESKTOP_HOME_DIR", data_dir.path());
    let workspace = data_dir.path().join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace = workspace.to_string_lossy().to_string();
    let server = nocode_server::Server::start(nocode_server::ServerOptions { browser: None,
        agent: nocode_core::AgentOptions {
            cwd: Some(workspace.clone()),
            provider: Some("ollama".into()),
            model: Some("test-model".into()),
            auto_approve: true,
            workspaces: Vec::new(),
        },
        port: 0,
        token: None,
        workspaces: vec![workspace.clone()],
    })
    .await
    .unwrap();
    let mut client = server.connect();

    // 建终端：terminal.* 在进程内客户端里被就地截下
    client
        .inbound
        .send(nocode_protocol::Envelope::request(
            nocode_protocol::RpcId::Number(1),
            "terminal.create",
            serde_json::json!({ "cwd": workspace }),
        ))
        .await
        .unwrap();
    let mut id = None;
    for _ in 0..20 {
        let envelope =
            tokio::time::timeout(std::time::Duration::from_secs(5), client.outbound.recv())
                .await
                .unwrap()
                .expect("outbound closed");
        if let nocode_protocol::Envelope::Response(response) = envelope {
            if response.id == nocode_protocol::RpcId::Number(1) {
                let result = response.result.expect("terminal.create result");
                id = result["id"].as_u64().map(|id| id as u32);
                break;
            }
        }
    }
    let id = id.expect("terminal id");

    // 输入走 terminal_input，输出走 binary：4 字节大端 id + 负载
    let marker = "ipc-terminal-ok";
    let mut frame = Vec::new();
    frame.extend_from_slice(&id.to_be_bytes());
    frame.extend_from_slice(format!("echo {marker}\n").as_bytes());
    client.terminal_input.send(frame).await.unwrap();

    let mut seen = Vec::new();
    for _ in 0..40 {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(5), client.binary.recv())
            .await
            .expect("terminal output timed out")
            .expect("binary closed");
        seen.extend_from_slice(&chunk);
        if String::from_utf8_lossy(&seen).contains(marker) {
            break;
        }
    }
    assert!(
        String::from_utf8_lossy(&seen).contains(marker),
        "terminal did not echo {marker}"
    );

    client
        .inbound
        .send(nocode_protocol::Envelope::request(
            nocode_protocol::RpcId::Number(2),
            "terminal.close",
            serde_json::json!({ "id": id }),
        ))
        .await
        .unwrap();
}

// ---------- git diff 路径校验 ----------

/// 测试仓库里跑 git：签名人写死，不吃用户全局配置里的提交签名。
fn git(cwd: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "git {args:?}: {stderr}");
}

/// 查询参数整段百分号编码（`enc` 只换 `/`）。
fn enc_all(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `source=untracked` 走 `git diff --no-index`，path 会被当普通文件读取；
/// 必须拒绝工作区外的路径（绝对路径、`..`、pathspec 魔法、经目录符号链接跳出）。
#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn git_diff_rejects_paths_outside_workspace() {
    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("untracked.txt"), "secret-in-workspace\n").unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("id_rsa"), "PRIVATE KEY\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), ws.path().join("linked-dir")).unwrap();

    let ts = start_server(
        data_dir.path(),
        ws.path(),
        vec![ws.path().to_string_lossy().to_string()],
    )
    .await;
    let wsp = enc(&ws.path().canonicalize().unwrap().to_string_lossy());
    let outside_path = outside.path().canonicalize().unwrap().join("id_rsa");

    // 工作区内的 untracked 文件正常出 diff（--no-index 退出码 1 按正常处理）
    let (status, body) = ts
        .http(
            "GET",
            &format!("/api/git/diff?workspace={wsp}&path=untracked.txt&source=untracked"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("secret-in-workspace"), "{body}");

    #[allow(unused_mut)]
    let mut bad_paths = vec![
        outside_path.to_string_lossy().to_string(),
        "../untracked.txt".to_string(),
        "sub/../../untracked.txt".to_string(),
        ":/id_rsa".to_string(),
        ":(top)id_rsa".to_string(),
    ];
    // 词法上合法、经目录符号链接跳出（末级是这个链接时 git 也会把它当目录读）
    #[cfg(unix)]
    bad_paths.extend(["linked-dir/id_rsa".to_string(), "linked-dir".to_string()]);
    // `\` 只在 Windows 上是分隔符
    #[cfg(windows)]
    bad_paths.push("..\\..\\escape.txt".to_string());
    for bad in bad_paths {
        let (status, body) = ts
            .http(
                "GET",
                &format!(
                    "/api/git/diff?workspace={wsp}&path={}&source=untracked",
                    enc_all(&bad)
                ),
                None,
            )
            .await;
        assert_eq!(status, 403, "path {bad:?} 应拒绝: {body}");
    }
}

/// 路径按字面处理：丢弃 `pages/[id].tsx` 不能顺带还原 glob 命中的 `pages/i.tsx`；
/// 末级是指向工作区外文件的符号链接也能看 diff（git 只读链接本身，不读目标）；
/// Unix 上带 `\` 的文件名就是普通文件名。
#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn git_paths_are_taken_literally() {
    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("pages")).unwrap();
    std::fs::write(root.join("pages/[id].tsx"), "one\n").unwrap();
    std::fs::write(root.join("pages/i.tsx"), "one\n").unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "init"]);
    std::fs::write(root.join("pages/[id].tsx"), "two\n").unwrap();
    std::fs::write(root.join("pages/i.tsx"), "two\n").unwrap();

    let ts = start_server(
        data_dir.path(),
        &root,
        vec![root.to_string_lossy().to_string()],
    )
    .await;
    let wsp = enc_all(&root.to_string_lossy());
    let bracket = enc_all("pages/[id].tsx");

    let (status, body) = ts
        .http(
            "GET",
            &format!("/api/git/diff?workspace={wsp}&path={bracket}"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("+two"), "{body}");
    assert!(!body.contains("pages/i.tsx"), "只出这一个文件: {body}");

    let discard = serde_json::json!({
        "workspace": root.to_string_lossy(),
        "paths": ["pages/[id].tsx"],
    })
    .to_string();
    let (status, body) = ts.http("POST", "/api/git/discard", Some(&discard)).await;
    assert_eq!(status, 200, "{body}");
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
    assert_eq!(read("pages/[id].tsx"), "one\n");
    assert_eq!(read("pages/i.tsx"), "two\n", "glob 命中的文件不能被顺带还原");

    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "OUTSIDE-CONTENT\n").unwrap();
        std::os::unix::fs::symlink(&secret, root.join("link.txt")).unwrap();
        let (status, body) = ts
            .http(
                "GET",
                &format!("/api/git/diff?workspace={wsp}&path=link.txt&source=untracked"),
                None,
            )
            .await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("secret.txt"), "diff 是链接目标的文字: {body}");
        assert!(!body.contains("OUTSIDE-CONTENT"), "不能读到链接目标的内容: {body}");

        std::fs::write(root.join("back\\slash.txt"), "bs\n").unwrap();
        let (status, body) = ts
            .http(
                "GET",
                &format!(
                    "/api/git/diff?workspace={wsp}&path={}&source=untracked",
                    enc_all("back\\slash.txt")
                ),
                None,
            )
            .await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("+bs"), "{body}");
    }
}

/// 工具卡片"打开"传的是模型 Read/Edit 的原始绝对路径：别的项目里、所有工作区
/// 之外（/tmp 下的截图）都要能预览，不必落在当前激活的工作区。
#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn file_endpoint_reads_absolute_paths_outside_the_active_workspace() {
    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    let ws_a = tempfile::tempdir().unwrap();
    let ws_b = tempfile::tempdir().unwrap();
    std::fs::write(ws_a.path().join("a.md"), "# alpha\n").unwrap();
    std::fs::write(ws_b.path().join("b.md"), "beta\n").unwrap();
    let ts = start_server(
        data_dir.path(),
        ws_a.path(),
        vec![
            ws_a.path().to_string_lossy().to_string(),
            ws_b.path().to_string_lossy().to_string(),
        ],
    )
    .await;
    let ws_a_enc = enc(&ws_a.path().canonicalize().unwrap().to_string_lossy());
    let b_abs = enc(&ws_b.path().canonicalize().unwrap().join("b.md").to_string_lossy());

    // 激活工作区是 ws_a，绝对路径指向 ws_b 的文件 → 200
    let (status, body) = ts
        .http(
            "GET",
            &format!("/api/workspace/file?workspace={ws_a_enc}&path={b_abs}"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("beta"), "{body}");

    // 所有工作区之外的图片 → 200，不带 workspace 也行
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("shot.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let shot = enc(&outside.path().join("shot.png").to_string_lossy());
    let (status, body) = ts
        .http("GET", &format!("/api/workspace/file?path={shot}"), None)
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("\"kind\":\"image\"") && body.contains("\"mime\":\"image/png\""),
        "{body}"
    );

    // 绝对路径：缺失 → 404，目录 → 400
    let missing = enc(&outside.path().join("gone.png").to_string_lossy());
    let (status, _) = ts
        .http("GET", &format!("/api/workspace/file?path={missing}"), None)
        .await;
    assert_eq!(status, 404);
    let dir = enc(&outside.path().to_string_lossy());
    let (status, _) = ts
        .http("GET", &format!("/api/workspace/file?path={dir}"), None)
        .await;
    assert_eq!(status, 400);

    // 相对路径仍要 workspace
    let (status, _) = ts
        .http("GET", "/api/workspace/file?path=a.md", None)
        .await;
    assert_eq!(status, 400);
}

// ---------- 浏览器设置 / gateway 端点 ----------

#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
async fn browser_settings_status_and_extension_zip() {
    let _guard = env_lock();
    let data_dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ts = start_server(data_dir.path(), cwd.path(), Vec::new()).await;

    // 默认值：启用 / native / 26532 / 自动暂停
    let (status, body) = ts.http("GET", "/api/settings/browser", None).await;
    assert_eq!(status, 200, "{body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["enabled"], true, "{body}");
    assert_eq!(value["backend"], "native", "{body}");
    assert_eq!(value["port"], 26532, "{body}");
    assert_eq!(value["auto_pause"], true, "{body}");

    // 保存：端口/后端校验失败要 400
    let (status, _) = ts
        .http(
            "POST",
            "/api/settings/browser",
            Some(r#"{"enabled":true,"backend":"native","port":0,"auto_pause":true}"#),
        )
        .await;
    assert_eq!(status, 400);
    let (status, _) = ts
        .http(
            "POST",
            "/api/settings/browser",
            Some(r#"{"enabled":true,"backend":"cdp","port":26541,"auto_pause":true}"#),
        )
        .await;
    assert_eq!(status, 400);
    let (status, body) = ts
        .http(
            "POST",
            "/api/settings/browser",
            Some(r#"{"enabled":false,"backend":"extension","port":26541,"auto_pause":false}"#),
        )
        .await;
    assert_eq!(status, 200, "{body}");

    // 读回
    let (status, body) = ts.http("GET", "/api/settings/browser", None).await;
    assert_eq!(status, 200, "{body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["enabled"], false, "{body}");
    assert_eq!(value["backend"], "extension", "{body}");
    assert_eq!(value["port"], 26541, "{body}");
    assert_eq!(value["auto_pause"], false, "{body}");

    // status：功能关了也不炸；原生体检字段在；token 一直在
    let (status, body) = ts.http("GET", "/api/browser/status", None).await;
    assert_eq!(status, 200, "{body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["enabled"], false, "{body}");
    assert_eq!(value["connected"], false, "{body}");
    assert_eq!(value["backend"], "extension", "{body}");
    assert!(value["native"].is_null(), "{body}");
    assert!(
        value["token"].as_str().is_some_and(|token| token.len() >= 32),
        "{body}"
    );

    // 扩展 zip 可下载，PK 魔数开头
    let (status, body) = ts.http("GET", "/api/browser/extension.zip", None).await;
    assert_eq!(status, 200, "zip download");
    assert!(body.starts_with("PK"), "not a zip: {}", &body[..body.len().min(16)]);
}
