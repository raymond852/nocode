//! WebSocket 接入：一条连接就是总线的一个客户端，另外复用终端的二进制帧。
//!
//! 文本帧 = JSON-RPC，`terminal.*`、`workspace.watch` / `workspace.unwatch` 在这里截下，
//! 其余交给 [`nocode_core::proto::SessionHub`]；
//! 二进制帧 = 4 字节大端终端 id + 负载。

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};
use nocode_protocol::Envelope;
use tokio::sync::mpsc;

use crate::terminal::TerminalClient;
use crate::workspace_watch::WatchClient;
use crate::{authorized, AppState};

/// 单帧上限：提交的图片走 base64（对齐附件上限 10MB × 上限张数，取整）。
const MAX_WS_MESSAGE: usize = 128 * 1024 * 1024;
/// 关闭时等写任务冲刷的上限。
const WRITER_DRAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// 拒绝跨站请求：浏览器不对 WS 做同源限制，而这条连接能驱动 agent 和终端；
/// HTTP 侧同样复用它防 DNS rebinding。非浏览器客户端不带 Origin，放行。
///
/// 未配置 token 时还要求 Host 是本机，防 DNS rebinding——此时 Origin 与 Host
/// 相同，同源 GET 甚至不带 Origin，只有 Host（攻击者域名）看得出来。进程内桥
/// 不带 Host，放行。
pub(crate) fn origin_allowed(headers: &HeaderMap, token_required: bool) -> bool {
    let header_text = |name| {
        headers
            .get(name)
            .and_then(|v: &header::HeaderValue| v.to_str().ok())
    };
    let host = header_text(header::HOST);
    if !token_required && host.is_some_and(|host| !is_loopback_host(host)) {
        return false;
    }
    let Some(origin) = header_text(header::ORIGIN) else {
        return true;
    };
    let Some(host) = host else {
        return false;
    };
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    authority.eq_ignore_ascii_case(host)
}

/// 去掉端口后是本机：`127.0.0.1`、`localhost`、`[::1]`，带不带端口都行。
fn is_loopback_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map_or(rest, |(name, _)| name),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    };
    name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1" || name == "::1"
}

pub(crate) async fn ws_upgrade(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    if !origin_allowed(&headers, state.token.is_some()) {
        return (StatusCode::FORBIDDEN, "cross-origin websocket rejected").into_response();
    }
    if !authorized(&state, &headers, q.get("token").map(|s| s.as_str())) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    ws.max_message_size(MAX_WS_MESSAGE)
        .on_upgrade(move |socket| ws_loop(state, socket))
}

async fn ws_loop(state: AppState, socket: WebSocket) {
    let (ws_tx, ws_rx) = socket.split();
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Envelope>(256);
    let (inbound_tx, inbound_rx) = mpsc::channel::<Envelope>(64);
    let (binary_tx, mut binary_rx) = mpsc::channel::<Vec<u8>>(256);

    // 写任务：两路都停才算结束
    let mut writer = tokio::spawn(async move {
        let mut sink = ws_tx;
        let (mut text_open, mut binary_open) = (true, true);
        while text_open || binary_open {
            let frame = tokio::select! {
                env = outbound_rx.recv(), if text_open => match env {
                    Some(env) => match serde_json::to_string(&env) {
                        Ok(line) => Message::Text(line.into()),
                        Err(_) => continue,
                    },
                    None => {
                        text_open = false;
                        continue;
                    }
                },
                bytes = binary_rx.recv(), if binary_open => match bytes {
                    Some(bytes) => Message::Binary(bytes.into()),
                    None => {
                        binary_open = false;
                        continue;
                    }
                },
            };
            if sink.send(frame).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    // 读任务：ws → inbound（断连即关闭 inbound）
    let terminals = TerminalClient::new(state.clone(), outbound_tx.clone(), binary_tx);
    // 断开或者被中止时随读任务一起 drop，放掉这条连接开的监听
    let watches = WatchClient::new(state.clone(), outbound_tx.clone());
    let reader = tokio::spawn(async move {
        let mut stream = ws_rx;
        while let Some(Ok(msg)) = stream.next().await {
            let text = match msg {
                Message::Text(t) => t,
                Message::Binary(bytes) => {
                    terminals.write_frame(&bytes);
                    continue;
                }
                Message::Close(_) => break,
                _ => continue,
            };
            let env: Envelope = match serde_json::from_str(&text) {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("bad ws envelope: {e}");
                    continue;
                }
            };
            let Some(env) = terminals.intercept(env).await else {
                continue;
            };
            let Some(env) = watches.intercept(env).await else {
                continue;
            };
            if inbound_tx.send(env).await.is_err() {
                break;
            }
        }
        terminals.detach();
        // drop(inbound_tx) 触发 serve_client 收尾
    });

    state.hub.serve_client(outbound_tx, inbound_rx).await;
    reader.abort();
    // reader 退出后 outbound 的克隆都已释放，写任务冲刷完自行结束
    if tokio::time::timeout(WRITER_DRAIN, &mut writer)
        .await
        .is_err()
    {
        writer.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(origin: Option<&str>, host: &str) -> HeaderMap {
        let mut map = HeaderMap::new();
        map.insert(header::HOST, host.parse().unwrap());
        if let Some(origin) = origin {
            map.insert(header::ORIGIN, origin.parse().unwrap());
        }
        map
    }

    #[test]
    fn same_origin_and_non_browser_clients_are_allowed() {
        assert!(origin_allowed(&headers(None, "127.0.0.1:3000"), false));
        assert!(origin_allowed(
            &headers(Some("http://127.0.0.1:3000"), "127.0.0.1:3000"),
            false
        ));
        assert!(origin_allowed(
            &headers(Some("http://localhost:3000"), "localhost:3000"),
            false
        ));
        for host in ["[::1]", "[::1]:3000", "localhost", "LOCALHOST:1"] {
            assert!(origin_allowed(&headers(None, host), false), "{host}");
        }
        // 进程内桥：既没有 Origin 也没有 Host
        assert!(origin_allowed(&HeaderMap::new(), false));
    }

    #[test]
    fn cross_site_and_rebinding_origins_are_rejected() {
        assert!(!origin_allowed(
            &headers(Some("https://evil.example"), "127.0.0.1:3000"),
            false
        ));
        // DNS rebinding：Origin 与 Host 一致，但不是本机
        assert!(!origin_allowed(
            &headers(Some("http://evil.example:3000"), "evil.example:3000"),
            false
        ));
        // DNS rebinding 下的同源 GET 不带 Origin，只能看 Host
        assert!(!origin_allowed(&headers(None, "evil.example:3000"), false));
        assert!(!origin_allowed(&headers(None, "127.0.0.1.evil.example"), false));
        // 配了 token 时反向代理的域名可用，鉴权另行把关
        assert!(origin_allowed(&headers(None, "nocode.internal"), true));
        assert!(origin_allowed(
            &headers(Some("https://nocode.internal"), "nocode.internal"),
            true
        ));
    }
}
