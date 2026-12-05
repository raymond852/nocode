//! 浏览器 gateway：Chrome 扩展回连的 WebSocket 服务、配对 token 与扩展分发。
//!
//! 扩展 ↔ server 的独立通道：固定本机端口（`[browser] port`）+ `?token=` 配对。
//! CDP 指令经这条 WS 由 [`BrowserManager`] 转交扩展的 `chrome.debugger`。

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures::{SinkExt, StreamExt};
use include_dir::{include_dir, Dir};
use serde_json::json;

use nocode_core::config::BrowserConfig;
use nocode_tools::browser::{BrowserManager, BrowserOptions, BrowserTransport};

/// 扩展目录整体打进二进制，`/api/browser/extension.zip` 按需打包。
static EXTENSION_FILES: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/browser-extension");

/// 从 `config.toml` 读 `[browser]`（没写就用默认：启用、26532、自动暂停）。
pub fn browser_settings() -> BrowserConfig {
    nocode_core::config::browser_config()
}

/// 按配置建 manager：禁用时 `None`（宿主不下发浏览器工具、不开 gateway）。
pub fn manager_from_config() -> Option<Arc<BrowserManager>> {
    let config = browser_settings();
    if !config.enabled {
        return None;
    }
    Some(BrowserManager::new(BrowserOptions {
        auto_pause: config.auto_pause,
        backend: config.backend,
    }))
}

/// gateway 端口（配置值；实际绑定失败时扩展连不上，设置页 status 会显示）。
pub fn gateway_port() -> u16 {
    browser_settings().port
}

/// 配对 token：`data_dir/browser/token`，首次生成，之后复用。
pub fn gateway_token() -> String {
    let path = nocode_providers::config::data_dir()
        .join("browser")
        .join("token");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let token = text.trim();
        if token.len() >= 16 {
            return token.to_string();
        }
    }
    let token = new_token();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(&path, &token).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
    token
}

/// 重新生成配对 token（扩展侧要重新配对才连得回来）。
pub fn rotate_gateway_token() -> String {
    let path = nocode_providers::config::data_dir()
        .join("browser")
        .join("token");
    let _ = std::fs::remove_file(&path);
    gateway_token()
}

fn new_token() -> String {
    let a = uuid::Uuid::new_v4().simple().to_string();
    let b = uuid::Uuid::new_v4().simple().to_string();
    format!("{a}{b}")
}

/// 启动扩展回连的 WS 服务（本机回环）。绑定失败只告警：设置页能看到未连接。
pub fn spawn_gateway(manager: Arc<BrowserManager>, port: u16) {
    let deps = Arc::new(GatewayDeps {
        manager,
        token: gateway_token(),
    });
    let app = Router::new()
        .route("/browser", get(extension_ws_upgrade))
        .with_state(deps);
    tokio::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!("browser gateway: cannot bind 127.0.0.1:{port}: {error}");
                return;
            }
        };
        tracing::info!("browser gateway listening on 127.0.0.1:{port}");
        if let Err(error) = axum::serve(listener, app).await {
            tracing::warn!("browser gateway stopped: {error}");
        }
    });
}

#[derive(Clone)]
struct GatewayDeps {
    manager: Arc<BrowserManager>,
    token: String,
}

/// 扩展连接：`?token=` 配对（token 与主服务的鉴权 token 无关）。
async fn extension_ws_upgrade(
    State(deps): State<Arc<GatewayDeps>>,
    Query(q): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(token) = q.get("token") else {
        return (StatusCode::UNAUTHORIZED, "token required").into_response();
    };
    if !crate::constant_eq(token, &deps.token) {
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    ws.on_upgrade(move |socket| extension_connected(deps.manager.clone(), socket))
}

async fn extension_connected(manager: Arc<BrowserManager>, socket: WebSocket) {
    let (sink, stream) = socket.split();
    let transport = AxumTransport {
        sink: tokio::sync::Mutex::new(sink),
        stream: tokio::sync::Mutex::new(stream),
    };
    manager.attach_client(Box::new(transport)).await;
    // attach_client 的读任务在断开时自己清理状态
}

/// axum WebSocket 的传输适配：send 走 sink，recv 走 stream。
struct AxumTransport {
    sink: tokio::sync::Mutex<futures::stream::SplitSink<WebSocket, Message>>,
    stream: tokio::sync::Mutex<futures::stream::SplitStream<WebSocket>>,
}

#[async_trait::async_trait]
impl BrowserTransport for AxumTransport {
    async fn send(&self, message: String) -> Result<(), String> {
        let mut sink = self.sink.lock().await;
        sink.send(Message::Text(message.into()))
            .await
            .map_err(|error| error.to_string())
    }

    async fn recv(&self) -> Option<String> {
        let mut stream = self.stream.lock().await;
        loop {
            match stream.next().await? {
                Ok(Message::Text(text)) => return Some(text.to_string()),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    }
}

// ---------- 主路由的端点（走 auth_middleware） ----------

/// 设置页轮询：配置 + 实时状态 + 配对 token（设置页本身已鉴权）。
/// 原生路线额外带环境体检（Chrome/辅助功能/屏幕录制/AppleScript JS 开关）。
pub(crate) async fn status(State(state): State<crate::AppState>) -> Response {
    let config = browser_settings();
    let live = state.browser.as_ref().map(|manager| manager.status());
    let native = if config.backend == nocode_tools::browser::BrowserBackend::Native {
        Some(
            nocode_tools::browser::native_status_checks(
                live.as_ref().and_then(|s| s.tab.as_ref()),
            )
            .await,
        )
    } else {
        None
    };
    let body = json!({
        "enabled": config.enabled && state.browser.is_some(),
        "backend": config.backend,
        "port": config.port,
        "auto_pause": config.auto_pause,
        "connected": live.as_ref().is_some_and(|s| s.connected),
        "paused": live.as_ref().is_some_and(|s| s.paused),
        "active_session": live.as_ref().and_then(|s| s.active_session.clone()),
        "tab": live.as_ref().and_then(|s| s.tab.as_ref()).map(|tab| {
            json!({"tab_id": tab.tab_id, "url": tab.url, "title": tab.title})
        }),
        "native": native,
        "token": gateway_token(),
    });
    ([(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    )], body.to_string())
        .into_response()
}

/// 重新生成配对 token。
pub(crate) async fn token_rotate() -> Response {
    let body = json!({"ok": true, "token": rotate_gateway_token()});
    ([(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    )], body.to_string())
        .into_response()
}

/// 扩展打包下载（设置页「下载扩展」）。
pub(crate) async fn extension_zip() -> Response {
    match build_extension_zip() {
        Ok(bytes) => (
            [
                (
                    header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static("application/zip"),
                ),
                (
                    header::CONTENT_DISPOSITION,
                    axum::http::HeaderValue::from_static(
                        "attachment; filename=\"nocode-browser-extension.zip\"",
                    ),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
    }
}

fn build_extension_zip() -> Result<Vec<u8>, String> {
    let buffer = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(buffer);
    let options = zip::write::SimpleFileOptions::default();
    let mut files = 0usize;
    for file in EXTENSION_FILES.files() {
        writer
            .start_file(file.path().to_string_lossy(), options)
            .map_err(|e| format!("zip: {e}"))?;
        writer
            .write_all(file.contents())
            .map_err(|e| format!("zip: {e}"))?;
        files += 1;
    }
    if files == 0 {
        return Err("extension files are missing from the build".to_string());
    }
    writer
        .finish()
        .map(|cursor| cursor.into_inner())
        .map_err(|e| format!("zip: {e}"))
}
