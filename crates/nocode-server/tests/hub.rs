//! 会话总线集成测试：真实 WebSocket + 本地假模型（127.0.0.1 上的 OpenAI 兼容 SSE）。
//!
//! 覆盖 session.subscribe 回放、并发会话、断线重连、权限 / 提问 / 计划审批、
//! 引导与队列、手动压缩、未读标记、终端复用、定时任务派发。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;

/// `NOCODE_DATA_DIR` 是进程级环境变量，测试间串行。
static ENV_LOCK: Mutex<()> = Mutex::new(());
const WAIT: Duration = Duration::from_secs(10);

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// 假模型的一次回复。
#[derive(Clone)]
enum Reply {
    Text(&'static str),
    /// 发出第一段文本后停住，直到 `release`。
    Held(&'static str),
    /// 调用 Bash 工具。
    Bash(&'static str),
    /// 调用 Write 工具：路径、内容。
    Write(String, &'static str),
    /// 调用任意工具：名字、入参。
    Tool(&'static str, Value),
    /// 等 `release` 之后再调用工具。
    HeldTool(&'static str, Value),
    /// 回一个 HTTP 错误。
    Fail(u16),
}

#[derive(Clone)]
struct Stub {
    port: u16,
    script: Arc<Mutex<VecDeque<Reply>>>,
    /// 子 agent 的请求走这份脚本（按子 agent 的 system 识别），缺省回 "ok"。
    child_script: Arc<Mutex<VecDeque<Reply>>>,
    release: Arc<Notify>,
    requests: Arc<AtomicUsize>,
    bodies: Arc<Mutex<Vec<Value>>>,
}

impl Stub {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stub = Self {
            port: listener.local_addr().unwrap().port(),
            script: Arc::default(),
            child_script: Arc::default(),
            release: Arc::default(),
            requests: Arc::default(),
            bodies: Arc::default(),
        };
        let serving = stub.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serving.clone().serve(socket));
            }
        });
        stub
    }

    fn push(&self, reply: Reply) {
        self.script.lock().unwrap().push_back(reply);
    }

    async fn serve(self, mut socket: TcpStream) {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let body_start = loop {
            let read = socket.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                return;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
        };
        let head = String::from_utf8_lossy(&buffer[..body_start]).to_lowercase();
        let length: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        while buffer.len() < body_start + length {
            let read = socket.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                return;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let body: Value = serde_json::from_slice(&buffer[body_start..]).unwrap_or(Value::Null);
        let tool_name = body["tools"]
            .as_array()
            .and_then(|tools| {
                tools.iter().find_map(|t| {
                    t["function"]["name"]
                        .as_str()
                        .filter(|n| n.eq_ignore_ascii_case("bash"))
                })
            })
            .unwrap_or("bash")
            .to_string();
        // 标题和记忆抽取是后台请求，时机不定，不占脚本也不计数
        let reply = if is_background_request(&body) {
            Reply::Text("ok")
        } else if body
            .to_string()
            .contains("Messages from the agent that launched you")
        {
            self.child_script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Reply::Text("ok"))
        } else {
            self.bodies.lock().unwrap().push(body);
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Reply::Text("ok"))
        };

        if let Reply::Fail(status) = reply {
            let body =
                json!({"error": {"message": "stub refused", "type": "invalid_request_error"}})
                    .to_string();
            let response = format!(
                "HTTP/1.1 {status} Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            return;
        }
        let head =
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
        let _ = socket.write_all(head.as_bytes()).await;
        let delta = |content: &str| json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": content}}]});
        let finish = |reason: &str| {
            json!({
                "choices": [{"index": 0, "delta": {}, "finish_reason": reason}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5},
            })
        };
        let reply_kind = if matches!(reply, Reply::HeldTool(..)) {
            ReplyKind::Held
        } else {
            ReplyKind::Now
        };
        let mut send = async |event: Value| {
            let _ = socket
                .write_all(format!("data: {event}\n\n").as_bytes())
                .await;
            let _ = socket.flush().await;
        };
        match reply {
            Reply::Text(text) => {
                send(delta(text)).await;
                send(finish("stop")).await;
            }
            Reply::Held(text) => {
                send(delta(text)).await;
                self.release.notified().await;
                send(delta(" done")).await;
                send(finish("stop")).await;
            }
            Reply::Bash(command) => {
                send(json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": tool_name, "arguments": json!({"command": command}).to_string()},
                }]}}]}))
                .await;
                send(finish("tool_calls")).await;
            }
            Reply::Tool(name, input) | Reply::HeldTool(name, input) => {
                if matches!(reply_kind, ReplyKind::Held) {
                    self.release.notified().await;
                }
                send(json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": name, "arguments": input.to_string()},
                }]}}]}))
                .await;
                send(finish("tool_calls")).await;
            }
            Reply::Fail(_) => unreachable!("answered above"),
            Reply::Write(path, content) => {
                let arguments = json!({"file_path": path, "content": content}).to_string();
                send(json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "Write", "arguments": arguments},
                }]}}]}))
                .await;
                send(finish("tool_calls")).await;
            }
        }
        let _ = socket.write_all(b"data: [DONE]\n\n").await;
    }
}

/// 工具调用是否等 `release`。
enum ReplyKind {
    Now,
    Held,
}

fn is_background_request(body: &Value) -> bool {
    let text = body.to_string();
    text.contains("Generate a concise title for this coding session")
        || text.contains("You are now acting as the memory extraction")
}

struct Client {
    ws: Socket,
    next_id: i64,
    notifications: VecDeque<Value>,
}

impl Client {
    async fn connect(port: u16) -> Self {
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws"))
            .await
            .unwrap();
        Self {
            ws,
            next_id: 0,
            notifications: VecDeque::new(),
        }
    }

    async fn next_json(&mut self) -> Value {
        loop {
            let message = tokio::time::timeout(WAIT, self.ws.next())
                .await
                .expect("message within timeout")
                .expect("socket open")
                .expect("socket ok");
            match message {
                Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                Message::Binary(_) | Message::Ping(_) | Message::Pong(_) => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.ws
            .send(Message::text(request.to_string()))
            .await
            .unwrap();
        self.response(id).await
    }

    /// 发请求但不等响应（`turn.submit` 的响应在 turn 结束时才来）。
    async fn send(&mut self, method: &str, params: Value) -> i64 {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.ws
            .send(Message::text(request.to_string()))
            .await
            .unwrap();
        id
    }

    async fn response(&mut self, id: i64) -> Result<Value, Value> {
        loop {
            let value = self.next_json().await;
            if value.get("method").is_some() {
                self.notifications.push_back(value);
            } else if value["id"] == id {
                return match value.get("error") {
                    Some(error) if !error.is_null() => Err(error.clone()),
                    _ => Ok(value["result"].clone()),
                };
            }
        }
    }

    /// 等一条匹配的通知（先看已缓冲的）。
    async fn wait_for(&mut self, method: &str, matches: impl Fn(&Value) -> bool) -> Value {
        loop {
            let position = self
                .notifications
                .iter()
                .position(|n| n["method"] == method && matches(&n["params"]));
            if let Some(index) = position {
                return self.notifications.remove(index).unwrap()["params"].clone();
            }
            let value = self.next_json().await;
            if value.get("method").is_some() {
                self.notifications.push_back(value);
            }
        }
    }

    async fn new_session(&mut self) -> String {
        let result = self
            .call("session.new", json!({}))
            .await
            .expect("session.new");
        result["session_id"].as_str().unwrap().to_string()
    }
}

/// 工作区里的路径。
fn in_workspace(fx: &Fixture, name: &str) -> String {
    fx._home
        .path()
        .join("project")
        .join(name)
        .to_string_lossy()
        .to_string()
}

/// 转录里某个角色的消息文本，按顺序。
fn texts(snapshot: &Value, role: &str) -> Vec<String> {
    snapshot["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == role)
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .filter_map(|block| block["text"].as_str().map(str::to_string))
        .collect()
}

/// 跑完一轮，返回它的 turn.completed。
async fn run_turn(client: &mut Client, session: &str, text: &str) -> Value {
    client
        .call("turn.submit", json!({"text": text, "session_id": session}))
        .await
        .expect("turn.submit");
    let completed = client.wait_for("turn.completed", |_| true).await;
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;
    completed
}

struct Fixture {
    _home: tempfile::TempDir,
    stub: Stub,
    server: nocode_server::RunningServer,
    port: u16,
}

impl Fixture {
    async fn start(auto_approve: bool) -> Self {
        Self::start_with(auto_approve, |_, _| {}).await
    }

    /// `prepare` 在服务启动前写数据目录，参数是数据目录和工作区。
    async fn start_with(auto_approve: bool, prepare: impl FnOnce(&std::path::Path, &str)) -> Self {
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("NOCODE_DATA_DIR", home.path());
        // 任务库路径还会读家目录下的设置：测试不碰真实家目录
        std::env::set_var("NOCODE_DESKTOP_HOME_DIR", home.path());
        let stub = Stub::start().await;
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                "[default]\nprovider = \"stub\"\nmodel = \"stub-model\"\n\n\
                 [providers.stub]\nbase_url = \"http://127.0.0.1:{}/v1\"\napi_key = \"test\"\n\
                 model = \"stub-model\"\nkind = \"openai\"\n",
                stub.port
            ),
        )
        .unwrap();
        let workspace = home.path().join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let workspace = workspace.to_string_lossy().to_string();
        prepare(home.path(), &workspace);
        let server = launch(workspace, auto_approve).await;
        let port = server.addr.port();
        Self {
            _home: home,
            stub,
            server,
            port,
        }
    }

    /// 关掉服务，用同一个数据目录重启：会话只能从磁盘读回来。
    async fn restart(self, auto_approve: bool) -> Self {
        self.server.shutdown();
        let workspace = self._home.path().join("project");
        let server = launch(workspace.to_string_lossy().to_string(), auto_approve).await;
        Self {
            port: server.addr.port(),
            server,
            ..self
        }
    }

    async fn client(&self) -> Client {
        Client::connect(self.port).await
    }
}

async fn launch(workspace: String, auto_approve: bool) -> nocode_server::RunningServer {
    nocode_server::start(nocode_server::ServerOptions { browser: None,
        agent: nocode_core::AgentOptions {
            cwd: Some(workspace.clone()),
            provider: None,
            model: None,
            auto_approve,
            workspaces: Vec::new(),
        },
        port: 0,
        token: None,
        workspaces: vec![workspace],
    })
    .await
    .unwrap()
}

fn env_guard() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// 测试期间设上的环境变量，结束（包括 panic）时清掉。调用方先持有 `env_guard`。
struct ScopedEnv(Vec<&'static str>);

impl ScopedEnv {
    fn set(vars: &[(&'static str, &str)]) -> Self {
        for (key, value) in vars {
            std::env::set_var(key, value);
        }
        Self(vars.iter().map(|(key, _)| *key).collect())
    }
}

impl Drop for ScopedEnv {
    fn drop(&mut self) {
        for key in &self.0 {
            std::env::remove_var(key);
        }
    }
}

fn event_methods(result: &Value) -> Vec<String> {
    result["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["method"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn turn_survives_disconnect_and_reattach_replays_it() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Held("partial"));

    let mut first = fx.client().await;
    let session = first.new_session().await;
    first
        .send(
            "turn.submit",
            json!({"text": "hello", "session_id": session}),
        )
        .await;
    first.wait_for("message.delta", |_| true).await;
    drop(first);

    let mut second = fx.client().await;
    let snapshot = second
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    assert_eq!(snapshot["status"], "running");
    let methods = event_methods(&snapshot);
    assert!(methods.contains(&"user.message".to_string()), "{methods:?}");
    assert!(
        methods.contains(&"message.delta".to_string()),
        "{methods:?}"
    );
    assert_eq!(
        snapshot["messages"].as_array().unwrap().len(),
        0,
        "在飞内容不能算两次"
    );

    fx.stub.release.notify_one();
    let completed = second.wait_for("turn.completed", |_| true).await;
    assert_eq!(completed["session_id"].as_str(), Some(session.as_str()));

    second
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;
    let mut third = fx.client().await;
    let settled = third
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    assert_eq!(settled["status"], "idle");
    assert!(settled["events"].as_array().unwrap().is_empty());
    assert_eq!(settled["messages"].as_array().unwrap().len(), 2);
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn sessions_run_concurrently_and_the_index_reports_status() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Held("slow"));
    fx.stub.push(Reply::Text("fast"));

    let mut client = fx.client().await;
    let watched = client.call("sessions.watch", json!({})).await.unwrap();
    assert!(watched["sessions"].as_array().unwrap().is_empty());
    let slow = client.new_session().await;
    let fast = client.new_session().await;

    client
        .send("turn.submit", json!({"text": "a", "session_id": slow}))
        .await;
    client
        .wait_for("session.status", |p| {
            p["session_id"] == slow.as_str() && p["status"] == "running"
        })
        .await;
    client
        .wait_for("message.delta", |p| p["session_id"] == slow.as_str())
        .await;

    // 第一个会话还在跑，第二个照常完成
    let id = client
        .send("turn.submit", json!({"text": "b", "session_id": fast}))
        .await;
    client
        .wait_for("turn.completed", |p| p["session_id"] == fast.as_str())
        .await;
    let result = client.response(id).await.expect("turn result");
    assert_eq!(result["stop_reason"], "end_turn");

    let statuses = fx.server.hub.session_statuses();
    assert!(statuses
        .iter()
        .any(|(id, status)| *id == slow && status == "running"));

    // 新连接的索引快照能看到运行中的会话
    let mut other = fx.client().await;
    let watched = other.call("sessions.watch", json!({})).await.unwrap();
    let running: Vec<&str> = watched["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(running, vec![slow.as_str()]);

    fx.stub.release.notify_one();
    other
        .wait_for("session.status", |p| {
            p["session_id"] == slow.as_str() && p["status"] == "idle" && p["outcome"] == "completed"
        })
        .await;
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn permission_is_replayed_after_reconnect_and_any_client_can_answer() {
    let _env = env_guard();
    let fx = Fixture::start(false).await;
    fx.stub.push(Reply::Bash("touch marker && echo from-tool"));
    fx.stub.push(Reply::Text("finished"));

    let mut first = fx.client().await;
    let session = first.new_session().await;
    first
        .send("turn.submit", json!({"text": "run", "session_id": session}))
        .await;
    let asked = first.wait_for("permission.request", |_| true).await;
    let request_id = asked["request_id"].as_str().unwrap().to_string();
    assert_eq!(asked["kind"], "execute");
    let status = first
        .wait_for("session.status", |p| p["status"] == "waiting")
        .await;
    assert_eq!(status["session_id"].as_str(), Some(session.as_str()));
    drop(first);

    let mut second = fx.client().await;
    let snapshot = second
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();
    assert_eq!(snapshot["status"], "waiting");
    assert!(event_methods(&snapshot).contains(&"permission.request".to_string()));
    let started = snapshot["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["method"] == "tool.started")
        .expect("tool.started in replay");
    assert_eq!(
        started["params"]["input"]["command"],
        "touch marker && echo from-tool"
    );

    let wrong = second
        .call(
            "permission.response",
            json!({"request_id": "nope", "decision": "allow"}),
        )
        .await;
    assert!(wrong.is_err());
    // 类型不符的答复不会吃掉请求
    let mismatch = second
        .call(
            "plan.response",
            json!({"request_id": request_id, "decision": "approve"}),
        )
        .await;
    assert!(mismatch.is_err());

    second
        .call(
            "permission.response",
            json!({"request_id": request_id, "decision": "allow"}),
        )
        .await
        .expect("answered");
    let resolved = second.wait_for("request.resolved", |_| true).await;
    assert_eq!(resolved["outcome"], "answered");
    let finished = second.wait_for("tool.finished", |_| true).await;
    assert!(finished["output"].as_str().unwrap().contains("from-tool"));
    second.wait_for("turn.completed", |_| true).await;
    fx.server.shutdown();
}

/// 「始终允许此命令」记住的是前缀：卡片按建议规则列出它们；整串命令的建议不列。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn bash_asks_list_the_prefixes_always_allow_would_remember() {
    let _env = env_guard();
    let fx = Fixture::start(false).await;
    fx.stub.push(Reply::Bash(
        "make test V=1 && pnpm --dir web run lint --fix",
    ));
    fx.stub.push(Reply::Bash("echo hi > out.txt"));
    fx.stub.push(Reply::Text("ok"));
    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .send("turn.submit", json!({"text": "run", "session_id": session}))
        .await;
    let asked = client.wait_for("permission.request", |_| true).await;
    assert_eq!(
        asked["rule_prefixes"],
        json!(["make test", "pnpm run lint"])
    );
    client
        .call(
            "permission.response",
            json!({"request_id": asked["request_id"], "decision": "deny"}),
        )
        .await
        .unwrap();
    let asked = client.wait_for("permission.request", |_| true).await;
    assert!(asked.get("rule_prefixes").is_none(), "{asked}");
    client
        .call(
            "permission.response",
            json!({"request_id": asked["request_id"], "decision": "deny"}),
        )
        .await
        .unwrap();
    client.wait_for("turn.completed", |_| true).await;
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn denying_with_feedback_reaches_the_model() {
    let _env = env_guard();
    let fx = Fixture::start(false).await;
    fx.stub.push(Reply::Bash("rm -rf /tmp/nope"));
    fx.stub.push(Reply::Text("understood"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .send("turn.submit", json!({"text": "run", "session_id": session}))
        .await;
    let asked = client.wait_for("permission.request", |_| true).await;
    client
        .call(
            "permission.response",
            json!({"request_id": asked["request_id"], "decision": "deny", "feedback": "use a dry run"}),
        )
        .await
        .unwrap();
    client.wait_for("turn.completed", |_| true).await;
    let bodies = fx.stub.bodies.lock().unwrap();
    let last = bodies.last().unwrap().to_string();
    assert!(last.contains("use a dry run"), "{last}");
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn interrupt_cancels_a_waiting_permission_for_every_client() {
    let _env = env_guard();
    let fx = Fixture::start(false).await;
    fx.stub.push(Reply::Bash("touch marker"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .send("turn.submit", json!({"text": "run", "session_id": session}))
        .await;
    client.wait_for("permission.request", |_| true).await;
    client
        .call("interrupt", json!({"session_id": session}))
        .await
        .unwrap();
    let resolved = client.wait_for("request.resolved", |_| true).await;
    assert_eq!(resolved["outcome"], "cancelled");
    let completed = client.wait_for("turn.completed", |_| true).await;
    assert_eq!(completed["stop_reason"], "interrupted");
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn mid_turn_input_guides_or_queues_and_the_queue_drains() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Held("thinking"));
    fx.stub.push(Reply::Text("queued answer"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .send(
            "turn.submit",
            json!({"text": "first", "session_id": session}),
        )
        .await;
    client.wait_for("message.delta", |_| true).await;

    let queued = client
        .call(
            "turn.submit",
            json!({"text": "later", "session_id": session, "delivery": "queue"}),
        )
        .await
        .unwrap();
    assert_eq!(queued["delivery"], "queue");
    let state = client.wait_for("queue.updated", |_| true).await;
    assert_eq!(state["items"][0]["text"], "later");
    assert_eq!(state["items"][0]["queue_item_id"], queued["queue_item_id"]);

    let bogus = client
        .call(
            "queue.delete_item",
            json!({"session_id": session, "queue_item_id": "missing"}),
        )
        .await
        .unwrap();
    assert_eq!(bogus["ok"], false);

    fx.stub.release.notify_one();
    client.wait_for("turn.completed", |_| true).await;
    let replay = client
        .wait_for("user.message", |p| p["text"] == "later")
        .await;
    assert_eq!(replay["session_id"].as_str(), Some(session.as_str()));
    client.wait_for("turn.completed", |_| true).await;
    assert_eq!(fx.stub.requests.load(Ordering::SeqCst), 2);
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn interrupt_pauses_the_queue_until_resumed() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Held("thinking"));
    fx.stub.push(Reply::Text("after resume"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .send(
            "turn.submit",
            json!({"text": "first", "session_id": session}),
        )
        .await;
    client.wait_for("message.delta", |_| true).await;
    client
        .call(
            "turn.submit",
            json!({"text": "next", "session_id": session, "delivery": "queue"}),
        )
        .await
        .unwrap();
    client.wait_for("queue.updated", |_| true).await;

    client
        .call("interrupt", json!({"session_id": session}))
        .await
        .unwrap();
    let paused = client
        .wait_for("queue.updated", |p| p["pause_reason"] == "stopped")
        .await;
    assert_eq!(paused["items"].as_array().unwrap().len(), 1);

    client
        .call(
            "queue.set_auto_drain",
            json!({"session_id": session, "auto_drain": true}),
        )
        .await
        .unwrap();
    client
        .wait_for("user.message", |p| p["text"] == "next")
        .await;
    client
        .wait_for("turn.completed", |p| p["stop_reason"] == "end_turn")
        .await;
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn restarting_a_task_stops_its_turn_drops_the_queue_and_viewers_resubscribe() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Held("thinking"));
    fx.stub.push(Reply::Text("fresh"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .send(
            "turn.submit",
            json!({"text": "first", "session_id": session}),
        )
        .await;
    client.wait_for("message.delta", |_| true).await;
    client
        .call(
            "turn.submit",
            json!({"text": "later", "session_id": session, "delivery": "queue"}),
        )
        .await
        .unwrap();
    client.wait_for("queue.updated", |_| true).await;
    let mut other = fx.client().await;
    other
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();

    let restarted = client
        .call("session.restart", json!({"session_id": session}))
        .await
        .unwrap();
    assert_eq!(restarted["ok"], true);
    let interrupted = client.wait_for("turn.completed", |_| true).await;
    assert_eq!(interrupted["stop_reason"], "interrupted");
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;
    for viewer in [&mut client, &mut other] {
        viewer
            .wait_for("session.restarted", |p| p["session_id"] == session.as_str())
            .await;
    }

    // 新的运行时：空闲，排着的输入作废了，已经跑过的那句还在历史里
    let snapshot = other
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();
    assert_eq!(snapshot["status"], "idle");
    assert_eq!(snapshot["events"], json!([]));
    assert_eq!(snapshot["queue"]["items"].as_array().map_or(0, Vec::len), 0);
    let users = texts(&snapshot, "user");
    assert!(users.contains(&"first".to_string()), "{users:?}");
    assert!(!users.contains(&"later".to_string()), "{users:?}");

    let completed = run_turn(&mut client, &session, "again").await;
    assert_eq!(completed["stop_reason"], "end_turn");
    assert_eq!(fx.stub.requests.load(Ordering::SeqCst), 2);

    let missing = client
        .call("session.restart", json!({"session_id": "no-such-session"}))
        .await;
    assert!(missing.is_err());

    // 任务菜单的「复制任务路径」「复制日志路径」
    let paths = http_get(fx.port, &format!("/api/sessions/{session}/paths")).await;
    let file = paths["session_file"].as_str().unwrap();
    assert!(
        file.ends_with(&format!("sessions/{session}.jsonl")),
        "{file}"
    );
    assert!(std::path::Path::new(file).exists());
    let log = paths["log_file"].as_str().unwrap();
    assert!(log.contains("/logs/") && log.ends_with(".log"), "{log}");
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn start_now_interrupts_and_runs_the_new_input() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Held("thinking"));
    fx.stub.push(Reply::Text("second"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .send(
            "turn.submit",
            json!({"text": "first", "session_id": session}),
        )
        .await;
    client.wait_for("message.delta", |_| true).await;
    let id = client
        .send(
            "turn.submit",
            json!({"text": "now", "session_id": session, "delivery": "startNow"}),
        )
        .await;
    client
        .wait_for("user.message", |p| p["text"] == "now")
        .await;
    client
        .wait_for("turn.completed", |p| p["stop_reason"] == "end_turn")
        .await;
    let result = client.response(id).await.unwrap();
    assert_eq!(result["stop_reason"], "end_turn");
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn compact_waits_its_turn_while_busy_and_refuses_a_duplicate() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Held("thinking"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .send(
            "turn.submit",
            json!({"text": "first", "session_id": session}),
        )
        .await;
    client.wait_for("message.delta", |_| true).await;

    let queued = client
        .call(
            "session.compact",
            json!({"session_id": session, "instructions": "keep it short"}),
        )
        .await
        .expect("queued");
    assert_eq!(queued["status"], "queued");
    let state = client
        .wait_for("queue.updated", |p| p["items"][0]["kind"] == "compact")
        .await;
    assert_eq!(state["items"][0]["text"], "/compact keep it short");
    let duplicate = client
        .call("session.compact", json!({"session_id": session}))
        .await;
    assert_eq!(duplicate.unwrap_err()["code"], -32003);

    fx.stub.release.notify_one();
    let finished = client.wait_for("compaction.finished", |_| true).await;
    assert_eq!(finished["trigger"], "manual");
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;
    let last = fx.stub.bodies.lock().unwrap().last().unwrap().to_string();
    assert!(last.contains("keep it short"), "{last}");

    // 压缩跑完就解锁
    let again = client
        .call("session.compact", json!({"session_id": session}))
        .await;
    assert!(again.is_ok(), "{again:?}");
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn compact_runs_at_once_when_idle_and_reports_its_outcome() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;

    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .call(
            "turn.submit",
            json!({"text": "first", "session_id": session}),
        )
        .await
        .unwrap();
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;

    let result = client
        .call("session.compact", json!({"session_id": session}))
        .await
        .expect("compact");
    assert_eq!(result["status"], "completed");
    assert!(!result["message"].as_str().unwrap().is_empty());
    let finished = client.wait_for("compaction.finished", |_| true).await;
    assert_eq!(finished["trigger"], "manual");
    assert_eq!(finished["session_id"].as_str(), Some(session.as_str()));
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn the_snapshot_keeps_the_context_breakdown_until_history_changes() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;

    let mut client = fx.client().await;
    let session = client.new_session().await;
    run_turn(&mut client, &session, "hello").await;
    let usage = client.wait_for("usage.updated", |_| true).await;
    assert!(
        usage["breakdown"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "{usage}"
    );
    let snapshot = fx
        .client()
        .await
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    assert_eq!(snapshot["context_tokens"], usage["context_tokens"]);
    assert_eq!(snapshot["breakdown"], usage["breakdown"]);

    client
        .call("session.compact", json!({"session_id": session}))
        .await
        .expect("compact");
    let finished = client.wait_for("compaction.finished", |_| true).await;
    let compacted = fx
        .client()
        .await
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    assert_ne!(compacted["context_tokens"], usage["context_tokens"]);
    // 界面在压缩完成时拿 tokens_after 刷新占用，要和重新订阅看到的一致
    assert_eq!(compacted["context_tokens"], finished["tokens_after"]);
    assert!(compacted.get("breakdown").is_none(), "{compacted}");
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn the_context_breakdown_survives_a_restart() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;

    let mut client = fx.client().await;
    let session = client.new_session().await;
    run_turn(&mut client, &session, "hello").await;
    let usage = client.wait_for("usage.updated", |_| true).await;
    drop(client);

    let fx = fx.restart(true).await;
    let snapshot = fx
        .client()
        .await
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    assert_eq!(snapshot["context_tokens"], usage["context_tokens"]);
    assert!(
        snapshot["breakdown"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "{snapshot}"
    );
    assert_eq!(snapshot["breakdown"], usage["breakdown"]);
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn editing_the_last_input_replaces_the_turn_and_every_client_follows() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Text("first reply"));
    fx.stub.push(Reply::Text("second reply"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    let completed = run_turn(&mut client, &session, "first").await;
    let user_id = completed["user_message_id"].as_str().unwrap().to_string();
    assert!(completed["assistant_message_id"].is_string(), "{completed}");

    let mut watcher = fx.client().await;
    watcher
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");

    let result = client
        .call(
            "turn.edit",
            json!({"session_id": session, "target_message_id": user_id, "text": "edited"}),
        )
        .await
        .expect("turn.edit");
    assert_eq!(result["stop_reason"], "end_turn");

    watcher.wait_for("conversation.rewound", |_| true).await;
    let shown = watcher.wait_for("user.message", |_| true).await;
    assert_eq!(shown["text"], "edited");
    let during = watcher
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    assert!(
        !texts(&during, "user").contains(&"first".to_string()),
        "回放不能带回被截断的内容"
    );
    assert!(
        !event_methods(&during).contains(&"conversation.rewound".to_string()),
        "回放里再收到会反复重新订阅"
    );
    let replayed = event_methods(&during)
        .iter()
        .filter(|method| *method == "user.message")
        .count();
    assert_eq!(
        texts(&during, "user").len() + replayed,
        1,
        "新输入只能出现一次：{during}"
    );

    watcher
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;
    let settled = watcher
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    assert_eq!(texts(&settled, "user"), ["edited"]);
    assert_eq!(texts(&settled, "assistant"), ["second reply"]);
    let last = fx.stub.bodies.lock().unwrap().last().unwrap().to_string();
    assert!(
        last.contains("edited") && !last.contains("first reply"),
        "{last}"
    );
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn only_the_latest_input_can_be_edited() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;

    let mut client = fx.client().await;
    let session = client.new_session().await;
    let first = run_turn(&mut client, &session, "first").await;
    run_turn(&mut client, &session, "second").await;

    let error = client
        .call(
            "turn.edit",
            json!({
                "session_id": session,
                "target_message_id": first["user_message_id"],
                "text": "edited",
            }),
        )
        .await
        .unwrap_err();
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("guard.latestQueryEditOnly"),
        "{error}"
    );
    let unknown = client
        .call(
            "turn.edit",
            json!({
                "session_id": session,
                "target_message_id": first["user_message_id"],
                "text": "edited",
                "workspace_mode": "sideways",
            }),
        )
        .await
        .unwrap_err();
    assert!(
        unknown["message"]
            .as_str()
            .unwrap()
            .contains("workspace_mode"),
        "{unknown}"
    );
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn editing_with_files_stops_on_a_conflict_and_resets_them_otherwise() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    let path = in_workspace(&fx, "made.txt");
    fx.stub.push(Reply::Write(path.clone(), "from the turn\n"));
    fx.stub.push(Reply::Text("written"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    let completed = run_turn(&mut client, &session, "write it").await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "from the turn\n");
    let target = completed["user_message_id"].clone();

    std::fs::write(&path, "changed elsewhere\n").unwrap();
    let edit = json!({
        "session_id": session,
        "target_message_id": target,
        "text": "edited",
        "workspace_mode": "rewind",
    });
    let blocked = client
        .call("turn.edit", edit.clone())
        .await
        .expect("turn.edit");
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(blocked["reason_code"], "guard.workspaceRewindUnsafeFiles");
    assert_eq!(
        blocked["preview"]["unsafe_files"][0]["reason"],
        "external_modified"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "changed elsewhere\n"
    );
    let untouched = client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    assert_eq!(texts(&untouched, "user"), ["write it"]);

    std::fs::write(&path, "from the turn\n").unwrap();
    fx.stub.push(Reply::Text("again"));
    let result = client.call("turn.edit", edit).await.expect("turn.edit");
    assert_eq!(result["stop_reason"], "end_turn");
    assert!(
        !std::path::Path::new(&path).exists(),
        "这一轮新建的文件要跟着撤销"
    );
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn file_undo_covers_the_whole_turn_and_leaves_the_conversation_alone() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    let kept = in_workspace(&fx, "kept.txt");
    let made = in_workspace(&fx, "made.txt");
    fx.stub.push(Reply::Write(kept.clone(), "older\n"));
    fx.stub.push(Reply::Text("kept"));
    fx.stub.push(Reply::Write(made.clone(), "newer\n"));
    fx.stub.push(Reply::Text("made"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    run_turn(&mut client, &session, "keep this").await;
    let completed = run_turn(&mut client, &session, "make that").await;
    let params = json!({"session_id": session, "message_id": completed["assistant_message_id"]});

    let preview = client
        .call("file_rewind.preview", params.clone())
        .await
        .expect("preview");
    assert_eq!(preview["can_apply"], true);
    let safe = preview["safe_files"].as_array().unwrap();
    assert_eq!(safe.len(), 1, "{preview}");
    assert_eq!(safe[0]["path"].as_str(), Some(made.as_str()));

    let applied = client
        .call("file_rewind.apply", params)
        .await
        .expect("apply");
    assert_eq!(applied["applied"], true);
    assert!(!std::path::Path::new(&made).exists());
    assert!(std::path::Path::new(&kept).exists(), "上一轮的文件不动");
    let snapshot = client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    assert_eq!(texts(&snapshot, "user"), ["keep this", "make that"]);

    let missing = client
        .call(
            "file_rewind.preview",
            json!({"session_id": session, "message_id": "nope"}),
        )
        .await
        .unwrap_err();
    assert_eq!(missing["message"], "message not found: nope");
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn forking_opens_a_copy_up_to_the_reply() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Text("one"));
    fx.stub.push(Reply::Text("two"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    let first = run_turn(&mut client, &session, "first").await;
    run_turn(&mut client, &session, "second").await;

    let forked = client
        .call(
            "session.fork",
            json!({"session_id": session, "target_message_id": first["assistant_message_id"]}),
        )
        .await
        .expect("fork");
    let child = forked["session_id"].as_str().unwrap().to_string();
    assert_ne!(child, session);
    let snapshot = client
        .call("session.subscribe", json!({"session_id": child}))
        .await
        .expect("subscribe");
    assert_eq!(texts(&snapshot, "user"), ["first"]);
    assert_eq!(texts(&snapshot, "assistant"), ["one"]);
    // 复制来的历史后面是 fork 标记，点了回到父会话
    assert_eq!(
        snapshot["messages"].as_array().unwrap().last().unwrap()["type"],
        "fork"
    );
    assert_eq!(snapshot["parent_session_id"], session.as_str());
    let parent = client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    assert!(parent.get("parent_session_id").is_none());
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn side_chats_start_blank_stay_out_of_the_index_and_go_with_the_parent() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Text("parent answer"));
    fx.stub.push(Reply::Text("side answer"));
    fx.stub.push(Reply::Text("parent again"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    run_turn(&mut client, &session, "parent question").await;

    let created = client
        .call("session.side_chat", json!({"parent_session_id": session}))
        .await
        .expect("side chat");
    let child = created["session_id"].as_str().unwrap().to_string();
    let snapshot = client
        .call("session.subscribe", json!({"session_id": child}))
        .await
        .expect("subscribe");
    // 继承来的历史只给模型看
    assert!(snapshot["messages"].as_array().unwrap().is_empty());
    assert_eq!(snapshot["task_type"], "selection_side_chat");
    assert_eq!(snapshot["parent_session_id"], session.as_str());
    assert_eq!(snapshot["model"], "stub-model");

    let mut events = fx.server.hub.subscribe_events();
    run_turn(&mut client, &child, "side question").await;
    let request = fx
        .stub
        .bodies
        .lock()
        .unwrap()
        .iter()
        .rfind(|body| !is_background_request(body))
        .unwrap()
        .to_string();
    assert!(request.contains("parent question"), "{request}");
    assert!(
        request.contains("inherited from the parent task"),
        "{request}"
    );
    assert!(request.contains("side question"), "{request}");
    // 未读和桌面通知看总线事件：辅助对话的一轮不在里面
    run_turn(&mut client, &session, "parent again").await;
    loop {
        let event = tokio::time::timeout(WAIT, events.recv())
            .await
            .unwrap()
            .unwrap();
        if let nocode_server::HubEvent::TurnFinished { session_id, .. } = event {
            assert_eq!(session_id, session);
            break;
        }
        if let nocode_server::HubEvent::Status { session_id, .. } = event {
            assert_eq!(session_id, session);
        }
    }

    // 编辑、重试、分叉和目标命令都不行
    let reply = client
        .call(
            "turn.edit",
            json!({"session_id": child, "target_message_id": "x", "text": "y"}),
        )
        .await
        .unwrap_err();
    assert!(reply["message"]
        .as_str()
        .unwrap()
        .contains("selection_side_chat"));
    let reply = client
        .call(
            "session.fork",
            json!({"session_id": child, "target_message_id": "x"}),
        )
        .await
        .unwrap_err();
    assert!(reply["message"]
        .as_str()
        .unwrap()
        .contains("selection_side_chat"));
    let reply = client
        .call(
            "turn.submit",
            json!({"session_id": child, "text": "/goal ship it"}),
        )
        .await
        .unwrap_err();
    assert!(reply["message"]
        .as_str()
        .unwrap()
        .contains("selection_side_chat"));
    for text in ["/fork", "/rewind 1"] {
        let reply = client
            .call("slash.route", json!({"session_id": child, "text": text}))
            .await
            .unwrap_err();
        assert!(reply["message"]
            .as_str()
            .unwrap()
            .contains("selection_side_chat"));
    }
    let reply = client
        .call("session.side_chat", json!({"parent_session_id": child}))
        .await
        .unwrap_err();
    assert!(reply["message"]
        .as_str()
        .unwrap()
        .contains("selection_side_chat"));
    let list = http_get(fx.port, "/api/sessions").await;
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [session.as_str()]);
    let found = http_get(fx.port, "/api/sessions/search?q=question").await;
    let ids: Vec<&str> = found["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [session.as_str()]);

    let (status, _) = http_send(fx.port, "DELETE", &format!("/api/sessions/{session}"), None).await;
    assert_eq!(status, 200);
    let sessions = fx._home.path().join("sessions");
    assert!(!sessions.join(format!("{child}.jsonl")).exists());
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn slash_commands_route_on_the_server() {
    let _env = env_guard();
    let fx = Fixture::start_with(true, |_, workspace| {
        let commands = std::path::Path::new(workspace).join(".nocode/commands");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("hello.md"), "Say hello to $ARGUMENTS\n").unwrap();
    })
    .await;
    let mut client = fx.client().await;

    let route = async |client: &mut Client, session: Option<&str>, text: &str| {
        let params = json!({"session_id": session, "text": text});
        client
            .call("slash.route", params)
            .await
            .expect("slash.route")["action"]
            .clone()
    };

    let listed = client
        .call("slash.list", json!({}))
        .await
        .expect("slash.list");
    let names: Vec<_> = listed["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"compact".to_string()), "{names:?}");
    assert!(names.contains(&"hello".to_string()), "{names:?}");

    assert!(route(&mut client, None, "plain text").await.is_null());
    assert!(
        route(&mut client, None, "/goal ship it").await.is_null(),
        "/goal 走普通提交"
    );
    let expanded = route(&mut client, None, "/hello world").await;
    assert_eq!(expanded["kind"], "submit");
    assert!(
        expanded["prompt"]
            .as_str()
            .unwrap()
            .contains("Say hello to world"),
        "{expanded}"
    );
    assert_eq!(
        route(&mut client, None, "/compact keep tests").await["instructions"],
        "keep tests"
    );

    let session = client.new_session().await;
    let first = run_turn(&mut client, &session, "first").await;
    run_turn(&mut client, &session, "second").await;

    let status = route(&mut client, Some(&session), "/rewind").await;
    assert_eq!(status["kind"], "reply");
    let command = format!(
        "/rewind conversation {}",
        first["user_message_id"].as_str().unwrap()
    );
    let rewound = route(&mut client, Some(&session), &command).await;
    assert_eq!(rewound["kind"], "rewound", "{rewound}");
    client.wait_for("conversation.rewound", |_| true).await;
    let snapshot = client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    assert!(texts(&snapshot, "user").is_empty(), "{snapshot}");
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn the_snapshot_carries_the_goal_verifications_for_the_status_panel() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    let mut client = fx.client().await;
    let session = client.new_session().await;
    // 第一次校验不通过、给出下一步，第二次通过
    fx.stub.push(Reply::Text("working"));
    fx.stub.push(Reply::Text(
        r#"{"passed": false, "reason": "not yet", "nextAction": "Write the tests"}"#,
    ));
    fx.stub.push(Reply::Text("done"));
    fx.stub.push(Reply::Text(
        r#"{"passed": true, "reason": "ok", "nextAction": ""}"#,
    ));
    client
        .send(
            "turn.submit",
            json!({"text": "/goal ship it", "session_id": session}),
        )
        .await;
    let started = client
        .wait_for("goal.verification", |p| p["status"] == "started")
        .await;
    assert_eq!(started["goal_iteration"], 1, "{started}");
    assert!(started["anchor_message_id"].is_string(), "{started}");
    client
        .wait_for("goal.changed", |p| p["goal"]["status"] == "complete")
        .await;
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;

    let snapshot = client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    let target = snapshot["goal"]["targetID"].clone();
    let checks = snapshot["goal_verifications"]
        .as_array()
        .expect("verifications");
    assert_eq!(checks.len(), 2, "{snapshot}");
    assert!(checks.iter().all(|check| check["target_id"] == target));
    assert_eq!(checks[0]["goal_iteration"], 1);
    assert_eq!(checks[0]["status"], "completed");
    assert_eq!(checks[0]["passed"], false);
    assert_eq!(checks[0]["next_action"], "Write the tests");
    assert_eq!(checks[1]["goal_iteration"], 2);
    assert_eq!(checks[1]["passed"], true);
    // 锚点指向转录里的 assistant 消息：界面据此把之前的待办归到这一次迭代
    let assistant_ids: Vec<_> = snapshot["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "assistant")
        .filter_map(|message| message["meta"]["id"].as_str())
        .collect();
    for check in checks {
        let anchor = check["anchor_message_id"].as_str().expect("anchor");
        assert!(
            assistant_ids.contains(&anchor),
            "{anchor} not in {assistant_ids:?}"
        );
    }
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn pausing_and_resuming_a_goal_shows_no_user_rows() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    let mut client = fx.client().await;
    let session = client.new_session().await;
    fx.stub.push(Reply::Held("working"));
    fx.stub.push(Reply::Text("done"));
    fx.stub.push(Reply::Text(
        r#"{"passed": true, "reason": "ok", "nextAction": ""}"#,
    ));
    client
        .send(
            "turn.submit",
            json!({"text": "/goal ship it", "session_id": session}),
        )
        .await;
    client.wait_for("message.delta", |_| true).await;
    // 状态面板的暂停按钮：抢占在跑的一轮
    client
        .send(
            "turn.submit",
            json!({"text": "/goal pause", "session_id": session, "delivery": "startNow"}),
        )
        .await;
    client
        .wait_for("goal.changed", |p| p["goal"]["status"] == "paused")
        .await;
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;
    client
        .send(
            "turn.submit",
            json!({"text": "/goal resume", "session_id": session}),
        )
        .await;
    client
        .wait_for("goal.changed", |p| p["goal"]["status"] == "complete")
        .await;
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;

    let shown: Vec<_> = client
        .notifications
        .iter()
        .filter(|n| n["method"] == "user.message")
        .map(|n| n["params"]["text"].clone())
        .collect();
    assert_eq!(shown, vec![json!("/goal ship it")]);
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn question_and_plan_round_trip_through_the_hub() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    let mut client = fx.client().await;
    let session = client.new_session().await;

    let hub = fx.server.hub.clone();
    let asked_session = session.clone();
    let question = tokio::spawn(async move {
        hub.ask_question(
            &asked_session,
            vec![nocode_protocol::Question {
                question: "Which?".into(),
                header: "Pick".into(),
                options: vec![
                    nocode_protocol::QuestionOption {
                        label: "A".into(),
                        description: String::new(),
                        preview: None,
                    },
                    nocode_protocol::QuestionOption {
                        label: "B".into(),
                        description: String::new(),
                        preview: None,
                    },
                ],
                multi_select: false,
            }],
            None,
        )
        .await
    });
    let request = client.wait_for("question.request", |_| true).await;
    client
        .call(
            "question.response",
            json!({"request_id": request["request_id"], "answers": {"Which?": "B"}}),
        )
        .await
        .unwrap();
    let answer = question.await.unwrap().expect("answered");
    assert_eq!(answer.answers["Which?"], "B");

    let hub = fx.server.hub.clone();
    let asked_session = session.clone();
    let plan = tokio::spawn(async move {
        hub.ask_plan_approval(&asked_session, "# Plan".into(), None)
            .await
    });
    let request = client.wait_for("plan.request", |_| true).await;
    assert_eq!(request["plan"], "# Plan");
    client
        .call(
            "plan.response",
            json!({"request_id": request["request_id"], "decision": "approve", "mode": "edit"}),
        )
        .await
        .unwrap();
    assert_eq!(plan.await.unwrap().expect("answered").decision, "approve");
    let snapshot = client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();
    assert_eq!(snapshot["mode"], "edit", "批准时切到选择的模式");

    // 超时按未作答处理，其它端收起卡片
    let hub = fx.server.hub.clone();
    let timed = hub.ask_question(&session, Vec::new(), Some(10)).await;
    assert!(timed.is_none());
    let resolved = client
        .wait_for("request.resolved", |p| p["outcome"] == "cancelled")
        .await;
    assert!(resolved["request_id"].is_string());
    fx.server.shutdown();
}

fn one_option_question(text: &str) -> nocode_protocol::Question {
    nocode_protocol::Question {
        question: text.into(),
        header: "Pick".into(),
        options: vec![nocode_protocol::QuestionOption {
            label: "A".into(),
            description: String::new(),
            preview: None,
        }],
        multi_select: false,
    }
}

/// 发出一个提问，等它的 `question.request`，返回等待方和请求 id。
async fn ask_one(
    fx: &Fixture,
    client: &mut Client,
    session: &str,
    text: &'static str,
) -> (
    tokio::task::JoinHandle<Option<nocode_protocol::QuestionResponseParams>>,
    String,
) {
    let hub = fx.server.hub.clone();
    let session = session.to_string();
    let waiter = tokio::spawn(async move {
        hub.ask_question(&session, vec![one_option_question(text)], None)
            .await
    });
    let request = client
        .wait_for("question.request", |p| {
            p["questions"][0]["question"] == text
        })
        .await;
    (waiter, request["request_id"].as_str().unwrap().to_string())
}

/// 这个请求的下一条 `question.auto_resolution`。
async fn next_auto_resolution(client: &mut Client, request_id: &str) -> Value {
    client
        .wait_for("question.auto_resolution", |p| {
            p["request_id"] == request_id
        })
        .await["auto_resolution"]
        .clone()
}

/// 读到这一刻为止的消息，看有没有这个请求的 `question.auto_resolution`。
async fn has_auto_resolution(client: &mut Client, session: &str, request_id: &str) -> bool {
    client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();
    client.notifications.iter().any(|n| {
        n["method"] == "question.auto_resolution" && n["params"]["request_id"] == request_id
    })
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn unanswered_questions_continue_on_their_own_until_someone_interacts() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    let mut client = fx.client().await;
    let session = client.new_session().await;

    // 5 分钟缩成 300 毫秒：没人理就按空答案继续，其它端收起卡片
    let fast = ScopedEnv::set(&[("NOCODE_ASK_USER_QUESTION_CLOCK_SCALE", "1000")]);
    let (first, id) = ask_one(&fx, &mut client, &session, "First?").await;
    let countdown = next_auto_resolution(&mut client, &id).await;
    assert_eq!(countdown["state"], "countdown");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let deadline = countdown["deadline_at"].as_i64().unwrap();
    assert!(
        (now - 1_000..=now + 1_000).contains(&deadline),
        "{countdown}"
    );
    let answer = first.await.unwrap().expect("continued");
    assert!(answer.answers.is_empty() && !answer.dismissed, "{answer:?}");
    client
        .wait_for("request.resolved", |p| {
            p["request_id"] == id.as_str() && p["outcome"] == "answered"
        })
        .await;

    // 第一次操作就停表，之后一直等；重复的停表请求是空操作
    let (second, second_id) = ask_one(&fx, &mut client, &session, "Second?").await;
    assert_eq!(
        next_auto_resolution(&mut client, &second_id).await["state"],
        "countdown"
    );
    let snooze = json!({"request_id": second_id});
    let result = client
        .call("question.snooze", snooze.clone())
        .await
        .unwrap();
    assert_eq!(result["snoozed"], true);
    assert_eq!(
        next_auto_resolution(&mut client, &second_id).await,
        json!({"state": "snoozed"})
    );
    let again = client.call("question.snooze", snooze).await.unwrap();
    assert_eq!(again["snoozed"], false);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!second.is_finished(), "停了表就一直等");
    drop(fast);

    // 排在后面的提问不计时，前面的答完才轮到它
    let _slow = ScopedEnv::set(&[("NOCODE_ASK_USER_QUESTION_CLOCK_SCALE", "10")]);
    let (third, third_id) = ask_one(&fx, &mut client, &session, "Third?").await;
    assert!(!has_auto_resolution(&mut client, &session, &third_id).await);
    let early = client
        .call("question.snooze", json!({"request_id": third_id}))
        .await
        .unwrap();
    assert_eq!(early["snoozed"], false);
    client
        .call(
            "question.response",
            json!({"request_id": second_id, "answers": {"Second?": "A"}}),
        )
        .await
        .unwrap();
    assert_eq!(second.await.unwrap().unwrap().answers["Second?"], "A");
    assert_eq!(
        next_auto_resolution(&mut client, &third_id).await["state"],
        "countdown"
    );

    // 关掉设置：在计时的停表，之后的提问不计时；重新打开只管之后的提问
    let path = "/api/settings/question-auto-continue";
    let (status, saved) = http_send(fx.port, "POST", path, Some(&json!({"enabled": false}))).await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["snoozed"], 1);
    assert_eq!(
        next_auto_resolution(&mut client, &third_id).await["state"],
        "snoozed"
    );
    assert_eq!(
        http_send(fx.port, "GET", path, None).await.1["enabled"],
        false
    );
    let answer = |id: &str, text: &str| json!({"request_id": id, "answers": {text: "A"}});
    client
        .call("question.response", answer(&third_id, "Third?"))
        .await
        .unwrap();
    third.await.unwrap().unwrap();
    let (fourth, fourth_id) = ask_one(&fx, &mut client, &session, "Fourth?").await;
    assert!(!has_auto_resolution(&mut client, &session, &fourth_id).await);
    client
        .call("question.response", answer(&fourth_id, "Fourth?"))
        .await
        .unwrap();
    fourth.await.unwrap().unwrap();

    let (status, saved) = http_send(fx.port, "POST", path, Some(&json!({"enabled": true}))).await;
    assert_eq!((status, saved["snoozed"].clone()), (200, json!(0)));
    let (fifth, fifth_id) = ask_one(&fx, &mut client, &session, "Fifth?").await;
    assert_eq!(
        next_auto_resolution(&mut client, &fifth_id).await["state"],
        "countdown"
    );
    client
        .call("question.response", answer(&fifth_id, "Fifth?"))
        .await
        .unwrap();
    fifth.await.unwrap().unwrap();
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn unwatched_completion_marks_unread_and_status_merges_into_the_list() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Held("thinking"));

    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .send(
            "turn.submit",
            json!({"text": "first", "session_id": session}),
        )
        .await;
    client.wait_for("message.delta", |_| true).await;
    client
        .call("session.unsubscribe", json!({"session_id": session}))
        .await
        .unwrap();

    let list = http_get(fx.port, "/api/sessions").await;
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == session.as_str())
        .unwrap();
    assert_eq!(row["status"], "running");
    // 首轮落盘时 core 已写首句标题，列表直接用 title 而不是预览
    assert_eq!(row["title"], "first");

    let mut events = fx.server.hub.subscribe_events();
    fx.stub.release.notify_one();
    loop {
        let event = tokio::time::timeout(WAIT, events.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(event, nocode_server::HubEvent::TurnFinished { .. }) {
            break;
        }
    }
    // 标记在另一个任务里落盘
    for _ in 0..100 {
        let list = http_get(fx.port, "/api/sessions").await;
        let row = list
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == session.as_str())
            .unwrap()
            .clone();
        if row["unread"] == true {
            assert_eq!(row["status"], "idle");
            fx.server.shutdown();
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("session never became unread");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_failed_turn_is_on_disk_before_idle_and_its_error_row_survives_a_restart() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Fail(400));
    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .send("turn.submit", json!({"text": "go", "session_id": session}))
        .await;
    let failed = client.wait_for("turn.failed", |_| true).await;
    assert_eq!(failed["retryable"], false);
    let user_message_id = failed["user_message_id"].as_str().unwrap().to_string();
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;
    // 结局先落盘再广播：收到空闲时列表里已经有出错点
    let list = http_get(fx.port, "/api/sessions").await;
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == session.as_str())
        .unwrap()
        .clone();
    assert_eq!(row["last_outcome"], "error");

    let fx = fx.restart(true).await;
    let mut client = fx.client().await;
    let snapshot = client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();
    let messages = snapshot["messages"].as_array().unwrap();
    let marker = messages.last().unwrap();
    assert_eq!(marker["type"], "failed");
    assert_eq!(marker["code"], failed["code"]);
    assert_eq!(marker["error"], failed["error"]);
    assert_eq!(marker["user_message_id"], user_message_id.as_str());

    // 下一轮成功后结局跟着变，错误行仍留在原处
    run_turn(&mut client, &session, "again").await;
    let list = http_get(fx.port, "/api/sessions").await;
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == session.as_str())
        .unwrap()
        .clone();
    assert_eq!(row["last_outcome"], "completed");
    let snapshot = client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();
    let kinds: Vec<Value> = snapshot["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["type"].clone())
        .collect();
    assert_eq!(kinds.iter().filter(|k| *k == "failed").count(), 1);
    fx.server.shutdown();
}

/// 错误行上的「重试」照原版走编辑：失败这一轮做了一半的工作和错误行一起回退，原文重发一遍。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn retrying_a_failed_turn_reruns_its_input_without_the_partial_work() {
    let _env = env_guard();
    let _retry = ScopedEnv::set(&[
        ("NOCODE_MODEL_RETRY_MAX_RETRIES", "0"),
        ("NOCODE_MODEL_RETRY_BASE_DELAY_MS", "0"),
    ]);
    let fx = Fixture::start(true).await;
    fx.stub.push(Reply::Bash("echo partial"));
    fx.stub.push(Reply::Fail(503));
    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .send("turn.submit", json!({"text": "go", "session_id": session}))
        .await;
    let failed = client.wait_for("turn.failed", |_| true).await;
    assert_eq!(failed["retryable"], true);
    let target = failed["user_message_id"].as_str().unwrap().to_string();
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;

    fx.stub.push(Reply::Text("done"));
    client
        .call(
            "turn.edit",
            json!({
                "session_id": session,
                "target_message_id": target,
                "text": "go",
                "workspace_mode": "preserve",
            }),
        )
        .await
        .expect("turn.edit");
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;

    let snapshot = client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();
    let messages = snapshot["messages"].as_array().unwrap();
    // 工具调用、工具结果和失败标记都不在了，只剩重发的输入和新回复
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"][0]["text"], "go");
    assert_eq!(messages[1]["content"][0]["text"], "done");
    // 失败的那次请求里已经有工具调用；重发的历史里没有
    let bodies = fx.stub.bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 3);
    assert!(bodies[1].to_string().contains("echo partial"));
    let resent = bodies[2].to_string();
    assert!(!resent.contains("echo partial"), "{resent}");
    let list = http_get(fx.port, "/api/sessions").await;
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == session.as_str())
        .unwrap()
        .clone();
    assert_eq!(row["last_outcome"], "completed");
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn title_changes_reach_the_index_without_a_refresh() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    let mut watcher = fx.client().await;
    watcher.call("sessions.watch", json!({})).await.unwrap();
    let mut client = fx.client().await;
    let session = client.new_session().await;
    run_turn(&mut client, &session, "fix the login page").await;
    let first = watcher
        .wait_for("session.title_updated", |p| p["source"] == "first_input")
        .await;
    assert_eq!(first["session_id"], session.as_str());
    assert_eq!(first["title"], "fix the login page");
    let generated = watcher
        .wait_for("session.title_updated", |p| p["source"] == "generated")
        .await;
    assert_eq!(generated["previous_title"], "fix the login page");

    let (status, _) = http_send(
        fx.port,
        "PATCH",
        &format!("/api/sessions/{session}"),
        Some(&json!({"title": "Mine"})),
    )
    .await;
    assert_eq!(status, 200);
    let renamed = watcher
        .wait_for("session.title_updated", |p| p["source"] == "custom")
        .await;
    assert_eq!(renamed["title"], "Mine");
    assert_eq!(renamed["previous_title"], generated["title"]);

    // 清掉自定义标题回到生成的标题
    http_send(
        fx.port,
        "PATCH",
        &format!("/api/sessions/{session}"),
        Some(&json!({"title": ""})),
    )
    .await;
    let cleared = watcher
        .wait_for("session.title_updated", |p| p["previous_title"] == "Mine")
        .await;
    assert_eq!(cleared["title"], generated["title"]);
    assert_eq!(cleared["source"], "generated");

    // 先改名的会话：core 写的首句标题不再转给侧栏
    let other = client.new_session().await;
    http_send(
        fx.port,
        "PATCH",
        &format!("/api/sessions/{other}"),
        Some(&json!({"title": "Named first"})),
    )
    .await;
    watcher
        .wait_for("session.title_updated", |p| p["title"] == "Named first")
        .await;
    run_turn(&mut client, &other, "second task").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    // 一来一回把之前发出的通知都收进缓冲
    watcher.call("sessions.watch", json!({})).await.unwrap();
    let leaked = watcher.notifications.iter().any(|n| {
        n["method"] == "session.title_updated"
            && n["params"]["session_id"] == other.as_str()
            && n["params"]["source"] != "custom"
    });
    assert!(!leaked);
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn switching_the_model_reaches_every_subscriber() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    let mut first = fx.client().await;
    let session = first.new_session().await;
    let mut second = fx.client().await;
    second
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();
    first
        .call(
            "session.set_model",
            json!({"session_id": session, "provider": "stub", "model": "other-model"}),
        )
        .await
        .unwrap();
    let changed = second.wait_for("model.changed", |_| true).await;
    assert_eq!(changed["session_id"], session.as_str());
    assert_eq!(changed["provider"], "stub");
    assert_eq!(changed["model"], "other-model");
    assert!(changed.get("effort").is_none());
    // 下一轮按新模型发出：turn.started 带上它，前端据此画切换标记
    run_turn(&mut first, &session, "hi").await;
    let started = second.wait_for("turn.started", |_| true).await;
    assert_eq!(started["model"], "other-model");
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn long_bash_calls_stream_progress_and_replay_only_the_latest() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    fx.stub
        .push(Reply::Bash("echo started; sleep 3.6; echo done"));
    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .send("turn.submit", json!({"text": "go", "session_id": session}))
        .await;
    let first = client.wait_for("tool.progress", |_| true).await;
    assert_eq!(first["call_id"], "call_1");
    assert_eq!(first["output_tail"], "started\n");
    assert!(first["elapsed_ms"].as_u64().unwrap() >= 2_000);
    let second = client.wait_for("tool.progress", |_| true).await;
    assert!(second["elapsed_ms"].as_u64() > first["elapsed_ms"].as_u64());

    // 中途订阅：回放里每个调用只留最新一条进度
    let mut late = fx.client().await;
    let snapshot = late
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();
    let progress: Vec<&Value> = snapshot["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["method"] == "tool.progress")
        .collect();
    assert_eq!(progress.len(), 1);
    assert!(progress[0]["params"]["elapsed_ms"].as_u64() >= second["elapsed_ms"].as_u64());

    client.wait_for("tool.finished", |_| true).await;
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn requests_fail_cleanly() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    let mut client = fx.client().await;

    let no_session = client
        .call("turn.submit", json!({"text": "x"}))
        .await
        .unwrap_err();
    assert_eq!(no_session["message"], "no session; call session.new first");
    let traversal = client
        .call("session.subscribe", json!({"session_id": "../etc"}))
        .await
        .unwrap_err();
    assert_eq!(traversal["message"], "invalid session id");
    let missing = client
        .call(
            "session.subscribe",
            json!({"session_id": "no-such-session"}),
        )
        .await
        .unwrap_err();
    assert_eq!(missing["code"], -32002);
    let workspace = client
        .call("session.new", json!({"workspace": "/nonexistent/place"}))
        .await
        .unwrap_err();
    assert!(workspace["message"]
        .as_str()
        .unwrap()
        .starts_with("workspace not allowed"));
    let session = client.new_session().await;
    let empty = client
        .call("turn.submit", json!({"text": "  ", "session_id": session}))
        .await
        .unwrap_err();
    assert_eq!(empty["message"], "text required");
    let unknown = client.call("bogus", json!({})).await.unwrap_err();
    assert_eq!(unknown["message"], "unknown method `bogus`");
    let effort = client
        .call(
            "session.set_effort",
            json!({"session_id": session, "effort": "ludicrous"}),
        )
        .await;
    assert!(effort.is_err());
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn terminal_output_multiplexes_and_survives_reconnect() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    let mut client = fx.client().await;
    let created = client
        .call("terminal.create", json!({"cols": 80, "rows": 24}))
        .await
        .expect("terminal.create");
    let id = created["id"].as_u64().unwrap() as u32;

    let mut input = id.to_be_bytes().to_vec();
    input.extend_from_slice(b"echo nocode-$((40+2))\n");
    client.ws.send(Message::binary(input)).await.unwrap();

    read_terminal_output(&mut client.ws, id).await;
    drop(client);

    // 断开后重新附着：滚动缓冲里能看到之前的输出
    let mut again = fx.client().await;
    let listed = again.call("terminal.list", json!({})).await.unwrap();
    assert_eq!(listed["terminals"][0]["id"], id);
    again.send("terminal.attach", json!({"id": id})).await;
    read_terminal_output(&mut again.ws, id).await;
    let missing = again.call("terminal.attach", json!({"id": 9999})).await;
    assert!(missing.is_err());
    let outside = again.call("terminal.create", json!({"cwd": "/"})).await;
    assert!(outside.is_err(), "终端只能开在允许的工作区");
    again
        .call("terminal.close", json!({"id": id}))
        .await
        .unwrap();
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn terminal_settings_apply_to_new_terminals() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    let path = "/api/settings/terminal";
    let (status, initial) = http_send(fx.port, "GET", path, None).await;
    assert_eq!(status, 200);
    assert_eq!(
        initial,
        json!({"font_family": null, "inherit_system_profile": true})
    );

    // 不继承系统终端，字体只来自设置：结果和这台机器装了什么终端无关
    let body = json!({"font_family": "  Fira Code  ", "inherit_system_profile": false});
    let (status, saved) = http_send(fx.port, "POST", path, Some(&body)).await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(
        saved,
        json!({"font_family": "Fira Code", "inherit_system_profile": false})
    );
    let (status, _) = http_send(fx.port, "POST", path, Some(&json!({"font_family": 3}))).await;
    assert_eq!(status, 400);

    let mut client = fx.client().await;
    let created = client
        .call("terminal.create", json!({"cols": 80, "rows": 24}))
        .await
        .expect("terminal.create");
    let font = created["font_family"].as_str().unwrap();
    assert!(font.starts_with("Fira Code, ui-monospace, "), "{font}");
    assert!(created["theme"].is_null());
    let listed = client.call("terminal.list", json!({})).await.unwrap();
    assert_eq!(
        listed["terminals"][0]["font_family"],
        created["font_family"]
    );

    // 清空字体：之后开的终端用页面自己的字体，已经开着的不变
    let clear = json!({"font_family": null});
    let (_, cleared) = http_send(fx.port, "POST", path, Some(&clear)).await;
    assert_eq!(
        cleared,
        json!({"font_family": null, "inherit_system_profile": false})
    );
    let plain = client.call("terminal.create", json!({})).await.unwrap();
    assert!(plain["font_family"].is_null());
    let listed = client.call("terminal.list", json!({})).await.unwrap();
    assert_eq!(
        listed["terminals"][0]["font_family"],
        created["font_family"]
    );
    for id in [&created["id"], &plain["id"]] {
        client
            .call("terminal.close", json!({"id": id}))
            .await
            .unwrap();
    }

    // NOCODE_DATA_DIR 指定了数据目录：数据存储路径不能改
    let path = "/api/settings/data-dir";
    let (status, dir) = http_send(fx.port, "GET", path, None).await;
    assert_eq!(status, 200);
    assert_eq!(
        (&dir["env_override"], &dir["restart_required"]),
        (&json!(true), &json!(false))
    );
    let tmp = json!({"base_dir": std::env::temp_dir()});
    assert_eq!(http_send(fx.port, "POST", path, Some(&tmp)).await.0, 409);
    fx.server.shutdown();
}

/// 读终端帧直到看到命令的输出。
async fn read_terminal_output(ws: &mut Socket, id: u32) {
    let mut text = String::new();
    loop {
        let message = tokio::time::timeout(WAIT, ws.next())
            .await
            .expect("terminal output")
            .unwrap()
            .unwrap();
        if let Message::Binary(bytes) = message {
            assert_eq!(bytes[..4], id.to_be_bytes());
            text.push_str(&String::from_utf8_lossy(&bytes[4..]));
            if text.contains("nocode-42") {
                return;
            }
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// 服务启动前直接写任务库：`(id, nextRunAt)`。
fn seed_automations(home: &std::path::Path, workspace: &str, rows: &[(&str, i64)]) {
    let path = home.join("v2/tasks-index.sqlite");
    // 先让核心建表，再按原版的列写入
    drop(nocode_core::automation::store::AutomationStore::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    for (id, next_run_at) in rows {
        conn.execute(
            "INSERT INTO automations (automation_id, title, cron_expr, prompt, mode, model_selection,
                 workspace_key, workspace_path, next_run_at, created_at, updated_at)
             VALUES (?1, ?1, '0 9 * * *', ?2, 'yolo', ?3, ?4, ?4, ?5, 0, 0)",
            rusqlite::params![
                id,
                format!("prompt of {id}"),
                r#"{"providerId":"stub","modelId":"stub-model"}"#,
                workspace,
                next_run_at
            ],
        )
        .unwrap();
    }
}

async fn create_automation(fx: &Fixture, workspace: &str) -> String {
    let body = json!({
        "title": "nightly",
        "cronExpr": "0 9 * * *",
        "prompt": "automation prompt",
        "workspacePath": workspace,
        "recurring": true,
        "mode": "yolo",
        "modelSelection": {"providerId": "stub", "modelId": "stub-model"},
    });
    let (status, created) = http_send(fx.port, "POST", "/api/automations", Some(&body)).await;
    assert_eq!(status, 200, "{created}");
    created["automationId"].as_str().unwrap().to_string()
}

/// 等到某条运行记录满足条件。
async fn wait_for_run(port: u16, id: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (status, body) =
            http_send(port, "GET", &format!("/api/automations/{id}/runs"), None).await;
        assert_eq!(status, 200, "{body}");
        if let Some(run) = body["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|run| done(run))
        {
            return run.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "运行记录没有到达预期状态：{body}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn automation(port: u16, id: &str) -> Value {
    let (status, body) = http_send(port, "GET", &format!("/api/automations/{id}"), None).await;
    assert_eq!(status, 200, "{body}");
    body
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn run_now_starts_a_task_records_its_outcome_and_blocks_a_second_run() {
    let _env = env_guard();
    let fx = Fixture::start(false).await;
    let project = fx
        ._home
        .path()
        .join("project")
        .to_string_lossy()
        .to_string();
    let id = create_automation(&fx, &project).await;
    let scheduled = automation(fx.port, &id).await["nextRunAt"].clone();
    fx.stub.push(Reply::Held("working"));

    let run_path = format!("/api/automations/{id}/run");
    let (status, queued) = http_send(fx.port, "POST", &run_path, None).await;
    assert_eq!(status, 202, "{queued}");
    assert_eq!(queued["status"], "queued");

    // 派发后 turn 还在跑：记录是运行中，第二次被拒绝，没有任何客户端连着也不影响它
    let started = wait_for_run(fx.port, &id, |r| {
        r["outcome"] == "running" && r["sessionId"].is_string()
    })
    .await;
    assert_eq!(started["trigger"], "manual");
    let session = started["sessionId"].as_str().unwrap().to_string();
    let (status, body) = http_send(fx.port, "POST", &run_path, None).await;
    assert_eq!(status, 409);
    assert_eq!(body, "AUTOMATION_ALREADY_RUNNING");
    assert!(fx
        .server
        .hub
        .session_statuses()
        .iter()
        .any(|(running, status)| *running == session && status == "running"));

    fx.stub.release.notify_one();
    let finished = wait_for_run(fx.port, &id, |r| r["outcome"] == "succeeded").await;
    assert_eq!(finished["sessionId"], session.as_str());
    assert_eq!(finished["dispatchStatus"], "dispatched");

    let item = automation(fx.port, &id).await;
    assert_eq!(item["runCount"], 1);
    assert_eq!(item["nextRunAt"], scheduled, "手动运行不动计划");

    let bodies = fx.stub.bodies.lock().unwrap();
    let request = bodies.first().expect("模型收到请求").to_string();
    assert!(request.contains("automation prompt"), "{request}");
    assert_eq!(bodies[0]["model"], "stub-model");
    drop(bodies);
    let sessions = http_get(fx.port, "/api/sessions").await;
    assert!(
        sessions
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == session.as_str()),
        "{sessions}"
    );
    // 用户消息带着任务 id 落盘：重开会话也能看出由哪个任务发出
    let transcript = nocode_core::session::sessions_dir().join(format!("{session}.jsonl"));
    let messages = nocode_core::proto::read_transcript(&transcript, None);
    let prompt = messages
        .iter()
        .find(|m| m["role"] == "user")
        .expect("用户消息");
    assert_eq!(
        prompt["meta"]["data"]["automationId"],
        id.as_str(),
        "{prompt}"
    );

    // 认领在结局记下之后才释放：第二次运行很快就不再被挡
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (status, body) = http_send(fx.port, "POST", &run_path, None).await;
        if status == 202 {
            break;
        }
        assert_eq!(status, 409, "{body}");
        assert!(tokio::time::Instant::now() < deadline, "认领没有释放");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_task_that_cannot_start_is_recorded_as_failed_and_releases_its_claim() {
    let _env = env_guard();
    let fx = Fixture::start(true).await;
    let project = fx._home.path().join("project");
    let id = create_automation(&fx, &project.to_string_lossy()).await;
    std::fs::remove_dir_all(&project).unwrap();

    let run_path = format!("/api/automations/{id}/run");
    let (status, _) = http_send(fx.port, "POST", &run_path, None).await;
    assert_eq!(status, 202);
    let run = wait_for_run(fx.port, &id, |r| {
        r["dispatchStatus"] == "failed_to_dispatch"
    })
    .await;
    assert!(
        run["error"]
            .as_str()
            .is_some_and(|error| error.contains("workspace")),
        "{run}"
    );
    assert_eq!(run["outcome"], "failed");
    assert!(run.get("sessionId").is_none(), "没开出会话：{run}");

    let item = automation(fx.port, &id).await;
    assert_eq!(item["runCount"], 0);
    assert_eq!(fx.stub.requests.load(Ordering::SeqCst), 0);
    // 派发失败时就释放认领，可以马上再运行
    let (status, _) = http_send(fx.port, "POST", &run_path, None).await;
    assert_eq!(status, 202);
    fx.server.shutdown();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn the_scheduler_runs_due_tasks_at_startup_and_skips_missed_windows() {
    let _env = env_guard();
    let now = now_ms();
    let fx = Fixture::start_with(true, |home, workspace| {
        let rows = [
            ("due", now - 1_000),
            ("missed", now - 10 * 60_000),
            ("later", now + 3_600_000),
        ];
        seed_automations(home, workspace, &rows);
    })
    .await;

    let run = wait_for_run(fx.port, "due", |r| r["outcome"] == "succeeded").await;
    assert_eq!(run["trigger"], "schedule");
    assert_eq!(run["dispatchStatus"], "dispatched");
    let due = automation(fx.port, "due").await;
    assert_eq!(due["runCount"], 1);
    assert!(due["nextRunAt"].as_i64().unwrap() > now);
    assert_eq!(due["dispatchStatus"], "dispatched");

    let skipped = wait_for_run(fx.port, "missed", |r| r["dispatchStatus"] == "skipped").await;
    assert_eq!(skipped["error"], "computer_asleep_or_app_not_running");
    let missed = automation(fx.port, "missed").await;
    assert_eq!(missed["runCount"], 0, "错过的不补跑");
    assert!(missed["nextRunAt"].as_i64().unwrap() > now);

    let later = automation(fx.port, "later").await;
    assert_eq!(later["runCount"], 0);
    assert_eq!(fx.stub.requests.load(Ordering::SeqCst), 1);
    fx.server.shutdown();
}

/// 返回状态码和 JSON 正文；非 JSON 的错误文本放进 `Value::String`。
async fn http_send(port: u16, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    let mut socket = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let body = body.map(Value::to_string).unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    socket.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let (_, payload) = text.split_once("\r\n\r\n").unwrap_or(("", ""));
    let value =
        serde_json::from_str(payload).unwrap_or_else(|_| Value::String(payload.to_string()));
    (status, value)
}

async fn http_get(port: u16, path: &str) -> Value {
    let mut socket = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    socket.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw);
    let (_, body) = text.split_once("\r\n\r\n").unwrap();
    // 分块编码下取第一个 JSON 片段
    let start = body.find(['[', '{']).unwrap();
    let end = body.rfind([']', '}']).unwrap();
    serde_json::from_str(&body[start..=end]).unwrap()
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn subagent_transcripts_are_found_through_the_parent_session() {
    let _guard = env_guard();
    let fx = Fixture::start(true).await;
    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    fx.stub.push(Reply::Tool(
        "Agent",
        json!({"description": "dig", "prompt": "Dig deep"}),
    ));
    fx.stub.push(Reply::Text("relayed"));
    fx.stub
        .child_script
        .lock()
        .unwrap()
        .push_back(Reply::Text("child findings"));
    run_turn(&mut client, &session, "go").await;
    let task = client
        .wait_for("task.updated", |p| p["status"] == "completed")
        .await;
    let agent_id = task["task_id"].as_str().unwrap().to_string();
    let call_id = task["tool_use_id"].as_str().unwrap().to_string();

    let first_user = |messages: &Value| {
        messages
            .as_array()
            .and_then(|messages| messages.iter().find(|m| m["role"] == "user"))
            .and_then(|m| m["content"][0]["text"].as_str())
            .map(str::to_string)
    };
    for query in [
        format!("agent_id={agent_id}"),
        format!("tool_use_id={call_id}"),
    ] {
        let path = format!("/api/subagents/transcript?session_id={session}&{query}");
        let (status, messages) = http_send(fx.port, "GET", &path, None).await;
        assert_eq!(status, 200, "{path}: {messages}");
        assert_eq!(
            first_user(&messages).as_deref(),
            Some("Dig deep"),
            "{messages}"
        );
    }
    // 不是这个父会话的运行，或者缺参数，都拿不到
    let other = client.new_session().await;
    let path = format!("/api/subagents/transcript?session_id={other}&agent_id={agent_id}");
    assert_eq!(http_send(fx.port, "GET", &path, None).await.0, 404);
    let path = format!("/api/subagents/transcript?session_id={session}");
    assert_eq!(http_send(fx.port, "GET", &path, None).await.0, 400);
    fx.server.shutdown();
}

#[tokio::test]
async fn a_background_agent_reports_back_to_an_idle_session() {
    let _guard = env_guard();
    let fx = Fixture::start(true).await;
    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    let launch = json!({"description": "dig", "prompt": "Dig deep", "run_in_background": true});
    fx.stub.push(Reply::Tool("Agent", launch));
    fx.stub.push(Reply::Text("launched"));
    fx.stub
        .child_script
        .lock()
        .unwrap()
        .push_back(Reply::Held("child findings"));
    run_turn(&mut client, &session, "go").await;

    // 回执不算结束：子 agent 还在跑
    let running = client
        .wait_for("task.updated", |p| p["status"] == "running")
        .await;
    assert_eq!(running["task_type"], "local_agent");
    assert_eq!(running["background"], true);
    let task_id = running["task_id"].as_str().unwrap().to_string();
    let snapshot = client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();
    assert_eq!(snapshot["tasks"][0]["task_id"], task_id.as_str());
    assert_eq!(snapshot["tasks"][0]["status"], "running");

    fx.stub.push(Reply::Text("got the findings"));
    fx.stub.release.notify_one();
    let finished = client.wait_for("subagent.finished", |_| true).await;
    assert_eq!(finished["ok"], true);
    assert_eq!(finished["output"], "child findings done");
    client
        .wait_for("task.updated", |p| p["status"] == "completed")
        .await;

    // 空闲会话由通知开一轮：模型读到包装好的通知
    let completed = client.wait_for("turn.completed", |_| true).await;
    assert_eq!(completed["stop_reason"], "end_turn");
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;
    let bodies = fx.stub.bodies.lock().unwrap().clone();
    let last = bodies.last().unwrap().to_string();
    assert!(
        last.contains("[SYSTEM NOTIFICATION - NOT USER INPUT]"),
        "{last}"
    );
    assert!(
        last.contains(&format!("<task-id>{task_id}</task-id>")),
        "{last}"
    );
    assert!(
        last.contains("<result>child findings done</result>"),
        "{last}"
    );

    // 通知只给模型看：转录里没有这条用户消息
    let snapshot = client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();
    assert_eq!(texts(&snapshot, "user"), vec!["go".to_string()]);
    assert!(texts(&snapshot, "assistant")
        .iter()
        .any(|text| text == "got the findings"));
    assert_eq!(snapshot["tasks"][0]["status"], "completed");
}

#[tokio::test]
async fn background_tasks_can_be_stopped_from_the_ui() {
    let _guard = env_guard();
    let fx = Fixture::start(true).await;
    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    let launch = json!({"description": "spin", "prompt": "Spin", "run_in_background": true});
    fx.stub.push(Reply::Tool("Agent", launch));
    fx.stub.push(Reply::Text("launched"));
    fx.stub
        .child_script
        .lock()
        .unwrap()
        .push_back(Reply::Held("never"));
    run_turn(&mut client, &session, "go").await;
    let running = client
        .wait_for("task.updated", |p| p["status"] == "running")
        .await;
    let task_id = running["task_id"].as_str().unwrap().to_string();

    let error = client
        .call(
            "task.stop",
            json!({"session_id": session, "task_id": "agent_missing"}),
        )
        .await
        .unwrap_err();
    assert!(
        error["message"].as_str().unwrap().contains("unknown task"),
        "{error}"
    );
    fx.stub.push(Reply::Text("it was stopped"));
    client
        .call(
            "task.stop",
            json!({"session_id": session, "task_id": task_id}),
        )
        .await
        .expect("task.stop");
    let killed = client
        .wait_for("task.updated", |p| p["status"] == "killed")
        .await;
    assert_eq!(killed["task_id"], task_id.as_str());
    let finished = client.wait_for("subagent.finished", |_| true).await;
    assert_eq!(finished["ok"], false);
    client.wait_for("turn.completed", |_| true).await;
    let last = fx.stub.bodies.lock().unwrap().last().unwrap().to_string();
    assert!(last.contains("was stopped by user"), "{last}");
    fx.stub.release.notify_one();
}

#[tokio::test]
async fn background_bash_results_reach_the_model_through_the_same_registry() {
    let _guard = env_guard();
    let fx = Fixture::start(true).await;
    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    let command = json!({"command": "sleep 0.3; echo bg-done", "description": "slow echo", "run_in_background": true});
    fx.stub.push(Reply::Tool("Bash", command));
    fx.stub.push(Reply::Text("started it"));
    fx.stub.push(Reply::Text("saw it finish"));
    run_turn(&mut client, &session, "go").await;
    let done = client
        .wait_for("task.updated", |p| {
            p["task_type"] == "local_bash" && p["status"] == "completed"
        })
        .await;
    assert_eq!(done["description"], "slow echo");
    client.wait_for("turn.completed", |_| true).await;
    let last = fx.stub.bodies.lock().unwrap().last().unwrap().to_string();
    assert!(
        last.contains("Background command \\\"slow echo\\\" completed (exit code 0)"),
        "{last}"
    );
}

#[tokio::test]
async fn a_subagent_reply_opens_a_turn_in_the_idle_parent() {
    let _guard = env_guard();
    let fx = Fixture::start(true).await;
    let mut client = fx.client().await;
    let session = client.new_session().await;
    client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .expect("subscribe");
    let launch = json!({"description": "dig", "prompt": "Dig deep", "run_in_background": true});
    fx.stub.push(Reply::Tool("Agent", launch));
    fx.stub.push(Reply::Text("launched"));
    let reply = json!({"summary": "progress", "message": "halfway there"});
    fx.stub
        .child_script
        .lock()
        .unwrap()
        .push_back(Reply::HeldTool("RespondToCoordinator", reply));
    fx.stub
        .child_script
        .lock()
        .unwrap()
        .push_back(Reply::Text("child findings"));
    run_turn(&mut client, &session, "go").await;
    let running = client
        .wait_for("task.updated", |p| p["status"] == "running")
        .await;
    let task_id = running["task_id"].as_str().unwrap().to_string();

    // 父会话已空闲：回信开一轮，完成通知随后（或同一轮）送达
    fx.stub.push(Reply::Text("noted progress"));
    fx.stub.push(Reply::Text("got the findings"));
    fx.stub.release.notify_one();
    client
        .wait_for("task.updated", |p| p["status"] == "completed")
        .await;
    let delivered = |needle: &str| {
        let needle = needle.to_string();
        let bodies = fx.stub.bodies.clone();
        async move {
            for _ in 0..500 {
                if let Some(body) = bodies
                    .lock()
                    .unwrap()
                    .iter()
                    .map(Value::to_string)
                    .find(|b| b.contains(&needle))
                {
                    return body;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("never delivered: {needle}");
        }
    };
    let body = delivered("<summary>progress</summary>").await;
    assert!(
        body.contains(&format!("Another NoCode session sent a message:\\n<subagent-message>\\n<agent-id>{task_id}</agent-id>")),
        "{body}"
    );
    assert!(body.contains("<message>halfway there</message>"), "{body}");
    delivered("<result>child findings</result>").await;
    client
        .wait_for("session.status", |p| p["status"] == "idle")
        .await;

    // 父 agent 有 SendMessage，没有子 agent 专用的 RespondToCoordinator；回信不进转录
    let bodies = fx.stub.bodies.lock().unwrap().clone();
    let tools: Vec<&str> = bodies[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert!(tools.contains(&"SendMessage"), "{tools:?}");
    assert!(!tools.contains(&"RespondToCoordinator"), "{tools:?}");
    let snapshot = client
        .call("session.subscribe", json!({"session_id": session}))
        .await
        .unwrap();
    assert_eq!(texts(&snapshot, "user"), vec!["go".to_string()]);
}
