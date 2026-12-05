//! 进程内 IPC 桥：页面用 Tauri invoke/event 走与 WebSocket 相同的协议。
//!
//! `/ws` 的三类流量一一对应：
//! - JSON-RPC 请求 → `desktop_rpc_send`；响应与通知 → `nocode:rpc` 事件
//! - 终端输入 → `desktop_terminal_input`；输出 → `nocode:terminal` 事件
//! - `/api/*` → `desktop_http`（进程内 axum Router，不经过监听端口）

use std::sync::Arc;

use base64::Engine;
use nocode_protocol::Envelope;
use nocode_server::Server;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};

/// 出站 JSON-RPC 信封（响应 + 通知），负载与 WebSocket 文本帧相同。
pub const RPC_EVENT: &str = "nocode:rpc";
/// 终端输出：`{ id, data }`，`data` 是 base64。
pub const TERMINAL_EVENT: &str = "nocode:terminal";

/// 一条进程内总线连接。
pub struct Bridge {
    inbound: tokio::sync::mpsc::Sender<Envelope>,
    terminal_input: tokio::sync::mpsc::Sender<Vec<u8>>,
}

/// 把总线的一条进程内连接接到 Tauri 事件上。
pub fn start(app: &AppHandle, server: &Arc<Server>) -> Bridge {
    let client = server.connect();
    let inbound = client.inbound;
    let terminal_input = client.terminal_input;
    let mut outbound = client.outbound;
    let mut binary = client.binary;
    let app = app.clone();

    tauri::async_runtime::spawn(async move {
        let (mut outbound_open, mut binary_open) = (true, true);
        while outbound_open || binary_open {
            tokio::select! {
                envelope = outbound.recv(), if outbound_open => match envelope {
                    Some(envelope) => {
                        if matches!(&envelope, Envelope::Response(_)) {
                            tracing::debug!("[bridge] rpc response");
                        }
                        match serde_json::to_value(&envelope) {
                            Ok(payload) => {
                                let _ = app.emit(RPC_EVENT, payload);
                            }
                            Err(error) => tracing::warn!("[bridge] encode envelope: {error}"),
                        }
                    }
                    None => outbound_open = false,
                },
                frame = binary.recv(), if binary_open => match frame {
                    Some(frame) => {
                        if frame.len() < 4 {
                            continue;
                        }
                        let id = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]);
                        let payload = serde_json::json!({
                            "id": id,
                            "data": base64::engine::general_purpose::STANDARD.encode(&frame[4..]),
                        });
                        let _ = app.emit(TERMINAL_EVENT, payload);
                    }
                    None => binary_open = false,
                },
            }
        }
        tracing::debug!("[bridge] in-process client closed");
    });

    Bridge {
        inbound,
        terminal_input,
    }
}

/// 页面的 JSON-RPC 请求（对应 WS 文本帧）。
#[tauri::command]
pub async fn desktop_rpc_send(
    bridge: State<'_, Bridge>,
    envelope: serde_json::Value,
) -> Result<(), String> {
    if let Some(method) = envelope.get("method").and_then(|method| method.as_str()) {
        tracing::debug!("[bridge] rpc {method}");
    }
    let envelope: Envelope =
        serde_json::from_value(envelope).map_err(|error| format!("bad envelope: {error}"))?;
    bridge
        .inbound
        .send(envelope)
        .await
        .map_err(|_| "rpc bridge closed".to_string())
}

/// 终端键入（对应 WS 二进制帧：4 字节大端 id + 负载）。
#[tauri::command]
pub async fn desktop_terminal_input(
    bridge: State<'_, Bridge>,
    frame: String,
) -> Result<(), String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(frame)
        .map_err(|error| format!("bad terminal frame: {error}"))?;
    bridge
        .terminal_input
        .send(bytes)
        .await
        .map_err(|_| "terminal bridge closed".to_string())
}

#[derive(Deserialize)]
pub struct HttpRequest {
    method: String,
    path: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
    /// base64 编码的请求体；空体为空串。
    #[serde(default)]
    body: String,
}

#[derive(Serialize)]
pub struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    /// UTF-8 正文；二进制时为 base64。
    body: String,
    base64: bool,
}

/// 页面的 `fetch('/api/…')`（对应原来的 HTTP 请求）。
#[tauri::command]
pub async fn desktop_http(
    server: State<'_, Arc<Server>>,
    request: HttpRequest,
) -> Result<HttpResponse, String> {
    tracing::debug!("[bridge] http {} {}", request.method, request.path);
    let body = base64::engine::general_purpose::STANDARD
        .decode(request.body)
        .map_err(|error| format!("bad request body: {error}"))?;
    let result = server
        .http_request(&request.method, &request.path, request.headers, body)
        .await
        .map_err(|error| error.to_string())?;
    let (body, base64) = match String::from_utf8(result.body) {
        Ok(text) => (text, false),
        Err(error) => (
            base64::engine::general_purpose::STANDARD.encode(error.as_bytes()),
            true,
        ),
    };
    Ok(HttpResponse {
        status: result.status,
        headers: result.headers,
        body,
        base64,
    })
}
