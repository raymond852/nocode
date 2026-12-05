//! 远程传输：Streamable HTTP 与 legacy SSE，两者共用 [`McpLink`] 上层。
//!
//! Streamable HTTP：每条消息一次 POST，响应是 202、JSON 或 SSE 流；`initialized` 之后
//! 再开一条可选的 GET 流收服务器主动消息，405 表示 server 不提供。
//! Legacy SSE：先 GET 拿 `endpoint` 事件，之后消息 POST 到该地址，响应走 SSE 流。
//! 两者之间不做自动回退：传输类型以配置为准。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures::StreamExt;
use nocode_protocol::Envelope;
use nocode_providers::sse::{read_error_text, SseStream};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, NoProxy, Proxy, StatusCode, Url};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::client::McpLink;
use super::McpError;
use crate::config::NetworkConfig;

const SESSION_ID_HEADER: &str = "mcp-session-id";
const PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";
const WWW_AUTHENTICATE_HEADER: &str = "www-authenticate";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// 请求级凭据：每次发送前取一次，token 临期时由实现负责刷新。
#[async_trait::async_trait]
pub trait HttpAuth: Send + Sync {
    async fn bearer_token(&self) -> Result<Option<String>, McpError>;

    /// 服务器回了 401，`challenge` 是 `WWW-Authenticate`。返回 `true` 表示 token 已更新，
    /// 同一个请求重发一次；`false` 交给连接层走交互授权。
    async fn on_unauthorized(&self, _challenge: Option<&str>) -> Result<bool, McpError> {
        Ok(false)
    }
}

pub struct HttpLinkOptions {
    pub server: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub network: NetworkConfig,
    pub auth: Option<Arc<dyn HttpAuth>>,
}

type Opened = (Arc<dyn McpLink>, mpsc::UnboundedReceiver<Envelope>);

fn transport_error(error: impl std::fmt::Display) -> McpError {
    McpError::Transport(error.to_string())
}

/// 按网络配置构造 client：代理、不代理列表与额外 CA。不读 shell 的代理变量。
pub(crate) fn http_client(network: &NetworkConfig) -> Result<Client, McpError> {
    let mut builder = Client::builder()
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT);
    if let Some(proxy) = &network.http_proxy {
        let mut proxy = Proxy::all(proxy.0.as_str()).map_err(transport_error)?;
        if let Some(no_proxy) = &network.no_proxy {
            proxy = proxy.no_proxy(NoProxy::from_string(&no_proxy.0));
        }
        builder = builder.proxy(proxy);
    }
    if let Some(path) = &network.ca_cert_file {
        let pem = std::fs::read(&path.0)
            .map_err(|e| McpError::Transport(format!("read CA file {}: {e}", path.0)))?;
        let certificate = reqwest::Certificate::from_pem(&pem).map_err(transport_error)?;
        builder = builder.add_root_certificate(certificate);
    }
    builder.build().map_err(transport_error)
}

fn base_headers(headers: &BTreeMap<String, String>) -> Result<HeaderMap, McpError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| McpError::Transport(format!("invalid MCP header {name}: {e}")))?;
        let value = HeaderValue::from_str(value).map_err(|e| {
            McpError::Transport(format!("invalid MCP header value for {name}: {e}"))
        })?;
        map.insert(name, value);
    }
    Ok(map)
}

/// 两种传输共享的请求状态。
struct HttpCore {
    server: String,
    client: Client,
    headers: HeaderMap,
    auth: Option<Arc<dyn HttpAuth>>,
    /// 入站帧的发送端；取走后上层读循环看到通道关闭，按断线处理。
    incoming: StdMutex<Option<mpsc::UnboundedSender<Envelope>>>,
    closed: CancellationToken,
}

impl HttpCore {
    fn new(
        options: &HttpLinkOptions,
        incoming: mpsc::UnboundedSender<Envelope>,
    ) -> Result<Self, McpError> {
        Ok(Self {
            server: options.server.clone(),
            client: http_client(&options.network)?,
            headers: base_headers(&options.headers)?,
            auth: options.auth.clone(),
            incoming: StdMutex::new(Some(incoming)),
            closed: CancellationToken::new(),
        })
    }

    async fn request_headers(&self) -> Result<HeaderMap, McpError> {
        let mut headers = self.headers.clone();
        if let Some(auth) = &self.auth {
            if let Some(token) = auth.bearer_token().await? {
                let value = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|e| McpError::Authorization(e.to_string()))?;
                headers.insert(AUTHORIZATION, value);
            }
        }
        Ok(headers)
    }

    /// 发一次请求；401 时让凭据层补救，成功就带新 token 重发一次。
    async fn send_authorized<F, Fut>(&self, send: F) -> Result<reqwest::Response, McpError>
    where
        F: Fn(HeaderMap) -> Fut,
        Fut: std::future::Future<Output = Result<reqwest::Response, McpError>>,
    {
        let response = send(self.request_headers().await?).await?;
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        let Some(auth) = &self.auth else {
            return Ok(response);
        };
        let challenge = challenge_of(&response);
        if !auth.on_unauthorized(challenge.as_deref()).await? {
            return Ok(response);
        }
        send(self.request_headers().await?).await
    }

    fn deliver(&self, message: Envelope) {
        let incoming = self.incoming.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(sender) = incoming.as_ref() {
            let _ = sender.send(message);
        }
    }

    fn hang_up(&self) {
        self.incoming
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
    }

    /// 解析一段 JSON：单条消息或批量数组。解析失败只记日志。
    fn deliver_text(&self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if text.starts_with('[') {
            match serde_json::from_str::<Vec<Envelope>>(text) {
                Ok(messages) => messages.into_iter().for_each(|m| self.deliver(m)),
                Err(e) => tracing::warn!(server = %self.server, "MCP HTTP batch ignored: {e}"),
            }
            return;
        }
        match serde_json::from_str::<Envelope>(text) {
            Ok(message) => self.deliver(message),
            Err(e) => tracing::warn!(server = %self.server, "MCP HTTP message ignored: {e}"),
        }
    }

    /// 消费 SSE 响应直到结束或连接关闭，返回事件按序交给回调。
    async fn pump_events(
        &self,
        response: reqwest::Response,
        mut on_event: impl FnMut(&Self, Option<&str>, &str),
    ) {
        let mut stream = SseStream::new(Box::pin(response.bytes_stream()));
        loop {
            let event = tokio::select! {
                event = stream.next() => event,
                () = self.closed.cancelled() => None,
            };
            match event {
                Some(Ok(event)) => on_event(self, event.event.as_deref(), &event.data),
                Some(Err(e)) => {
                    tracing::debug!(server = %self.server, "MCP SSE stream ended: {e}");
                    return;
                }
                None => return,
            }
        }
    }
}

fn challenge_of(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(WWW_AUTHENTICATE_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

async fn unauthorized(response: reqwest::Response) -> McpError {
    let www_authenticate = challenge_of(&response);
    let status = response.status();
    let body = read_error_text(response).await;
    McpError::Unauthorized {
        message: format!(
            "Error POSTing to endpoint (HTTP {}): {body}",
            status.as_u16()
        ),
        www_authenticate,
    }
}

/// 401，或者带 `insufficient_scope` 的 403（scope 不够时要重新授权）。
fn is_auth_failure(response: &reqwest::Response) -> bool {
    match response.status() {
        StatusCode::UNAUTHORIZED => true,
        StatusCode::FORBIDDEN => {
            challenge_of(response).is_some_and(|challenge| challenge.contains("insufficient_scope"))
        }
        _ => false,
    }
}

/// Streamable HTTP 连接。
struct StreamableLink {
    core: Arc<HttpCore>,
    url: Url,
    session_id: StdMutex<Option<String>>,
    protocol_version: StdMutex<Option<String>>,
}

pub fn open_streamable(options: HttpLinkOptions) -> Result<Opened, McpError> {
    let url = Url::parse(&options.url)
        .map_err(|e| McpError::Transport(format!("invalid MCP url {}: {e}", options.url)))?;
    let (tx, rx) = mpsc::unbounded_channel();
    let core = Arc::new(HttpCore::new(&options, tx)?);
    let link: Arc<dyn McpLink> = Arc::new(StreamableHandle(Arc::new(StreamableLink {
        core,
        url,
        session_id: StdMutex::new(None),
        protocol_version: StdMutex::new(None),
    })));
    Ok((link, rx))
}

impl StreamableLink {
    fn add_session_headers(&self, headers: &mut HeaderMap) {
        let session = self.session_id.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(value) = session
            .as_deref()
            .and_then(|v| HeaderValue::from_str(v).ok())
        {
            headers.insert(SESSION_ID_HEADER, value);
        }
        drop(session);
        let version = self
            .protocol_version
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(value) = version
            .as_deref()
            .and_then(|v| HeaderValue::from_str(v).ok())
        {
            headers.insert(PROTOCOL_VERSION_HEADER, value);
        }
    }

    fn remember_session(&self, response: &reqwest::Response) {
        if let Some(value) = response
            .headers()
            .get(SESSION_ID_HEADER)
            .and_then(|value| value.to_str().ok())
        {
            *self.session_id.lock().unwrap_or_else(|p| p.into_inner()) = Some(value.to_string());
        }
    }

    /// 服务器主动消息流；不支持时静默结束。
    fn start_standalone_stream(self: &Arc<Self>) {
        let this = self.clone();
        tokio::spawn(async move {
            let Ok(mut headers) = this.core.request_headers().await else {
                return;
            };
            this.add_session_headers(&mut headers);
            headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
            let request = this
                .core
                .client
                .get(this.url.clone())
                .headers(headers)
                .send();
            let response = tokio::select! {
                response = request => response,
                () = this.core.closed.cancelled() => return,
            };
            match response {
                Ok(response) if response.status().is_success() => {
                    this.core
                        .pump_events(response, |core, _, data| core.deliver_text(data))
                        .await;
                }
                Ok(response) if response.status() == StatusCode::METHOD_NOT_ALLOWED => {}
                Ok(response) => {
                    tracing::debug!(
                        server = %this.core.server,
                        status = response.status().as_u16(),
                        "MCP GET stream unavailable"
                    );
                }
                Err(e) => tracing::debug!(server = %this.core.server, "MCP GET stream failed: {e}"),
            }
        });
    }
}

/// `Arc<Self>` 才能在 202 后派生 GET 任务；trait 对象经这层转发。
struct StreamableHandle(Arc<StreamableLink>);

#[async_trait::async_trait]
impl McpLink for StreamableLink {
    async fn send(&self, message: &Envelope) -> Result<(), McpError> {
        let response = self
            .core
            .send_authorized(|mut headers| {
                self.add_session_headers(&mut headers);
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                headers.insert(
                    ACCEPT,
                    HeaderValue::from_static("application/json, text/event-stream"),
                );
                let request = self
                    .core
                    .client
                    .post(self.url.clone())
                    .headers(headers)
                    .json(message);
                async move { request.send().await.map_err(transport_error) }
            })
            .await?;
        self.remember_session(&response);
        if is_auth_failure(&response) {
            return Err(unauthorized(response).await);
        }
        let status = response.status();
        if !status.is_success() {
            let body = read_error_text(response).await;
            return Err(McpError::Transport(format!(
                "Error POSTing to endpoint (HTTP {}): {body}",
                status.as_u16()
            )));
        }
        if status == StatusCode::ACCEPTED {
            return Ok(());
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if content_type.contains("text/event-stream") {
            let core = self.core.clone();
            tokio::spawn(async move {
                core.pump_events(response, |core, _, data| core.deliver_text(data))
                    .await;
            });
            return Ok(());
        }
        if matches!(message, Envelope::Request(_)) {
            if !content_type.contains("application/json") {
                return Err(McpError::Transport(format!(
                    "Unexpected content type: {content_type}"
                )));
            }
            // 响应体限长：恶意服务器的超大 JSON 同样能吃穿内存
            const MAX_JSON_BODY: usize = 64 * 1024 * 1024;
            let (bytes, over) = nocode_providers::sse::read_body_capped(response, MAX_JSON_BODY)
                .await
                .map_err(transport_error)?;
            if over {
                return Err(McpError::Transport(
                    "MCP response body exceeds size limit".into(),
                ));
            }
            self.core
                .deliver_text(&String::from_utf8_lossy(&bytes));
        }
        Ok(())
    }

    async fn close(&self) {
        self.core.closed.cancel();
    }

    fn set_protocol_version(&self, version: &str) {
        *self
            .protocol_version
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(version.to_string());
    }
}

#[async_trait::async_trait]
impl McpLink for StreamableHandle {
    async fn send(&self, message: &Envelope) -> Result<(), McpError> {
        self.0.send(message).await?;
        if matches!(message, Envelope::Notification(n) if n.method == "notifications/initialized") {
            self.0.start_standalone_stream();
        }
        Ok(())
    }

    async fn close(&self) {
        self.0.close().await;
    }

    fn set_protocol_version(&self, version: &str) {
        self.0.set_protocol_version(version);
    }
}

/// legacy SSE 连接。
struct SseLink {
    core: Arc<HttpCore>,
    endpoint: Url,
}

fn same_origin(left: &Url, right: &Url) -> bool {
    left.origin() == right.origin()
}

/// 建立 GET 流并等 `endpoint` 事件，等待时长由调用方的连接超时约束。
pub async fn open_sse(options: HttpLinkOptions) -> Result<Opened, McpError> {
    let url = Url::parse(&options.url)
        .map_err(|e| McpError::Transport(format!("invalid MCP url {}: {e}", options.url)))?;
    let (tx, rx) = mpsc::unbounded_channel();
    let core = Arc::new(HttpCore::new(&options, tx)?);
    let response = core
        .send_authorized(|mut headers| {
            headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
            let request = core.client.get(url.clone()).headers(headers);
            async move {
                request
                    .send()
                    .await
                    .map_err(|e| McpError::Transport(format!("SSE error: {e}")))
            }
        })
        .await?;
    if is_auth_failure(&response) {
        return Err(unauthorized(response).await);
    }
    let status = response.status();
    if !status.is_success() {
        return Err(McpError::Transport(format!(
            "SSE error: Non-200 status code ({})",
            status.as_u16()
        )));
    }

    let (endpoint_tx, endpoint_rx) = oneshot::channel::<Result<Url, McpError>>();
    let reader_core = core.clone();
    let base = url.clone();
    tokio::spawn(async move {
        let mut endpoint_tx = Some(endpoint_tx);
        reader_core
            .pump_events(response, move |core, event, data| match event {
                Some("endpoint") => {
                    let Some(sender) = endpoint_tx.take() else {
                        return;
                    };
                    let resolved = base
                        .join(data.trim())
                        .map_err(|e| McpError::Transport(format!("SSE error: {e}")))
                        .and_then(|endpoint| {
                            if same_origin(&endpoint, &base) {
                                Ok(endpoint)
                            } else {
                                Err(McpError::Transport(format!(
                                    "Endpoint origin does not match connection origin: {}",
                                    endpoint.origin().ascii_serialization()
                                )))
                            }
                        });
                    let _ = sender.send(resolved);
                }
                None | Some("message") => core.deliver_text(data),
                Some(_) => {}
            })
            .await;
        // 旧 SSE 的响应全走这条流，流结束即断线
        reader_core.hang_up();
    });

    let endpoint = endpoint_rx.await.map_err(|_| {
        McpError::Transport("SSE error: stream closed before endpoint".to_string())
    })??;
    let link: Arc<dyn McpLink> = Arc::new(SseLink { core, endpoint });
    Ok((link, rx))
}

#[async_trait::async_trait]
impl McpLink for SseLink {
    async fn send(&self, message: &Envelope) -> Result<(), McpError> {
        let response = self
            .core
            .send_authorized(|mut headers| {
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                let request = self
                    .core
                    .client
                    .post(self.endpoint.clone())
                    .headers(headers)
                    .json(message);
                async move { request.send().await.map_err(transport_error) }
            })
            .await?;
        if is_auth_failure(&response) {
            return Err(unauthorized(response).await);
        }
        let status = response.status();
        if !status.is_success() {
            let body = read_error_text(response).await;
            return Err(McpError::Transport(format!(
                "Error POSTing to endpoint (HTTP {}): {body}",
                status.as_u16()
            )));
        }
        Ok(())
    }

    async fn close(&self) {
        self.core.closed.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    use super::super::client::{McpClient, RequestOptions};
    use super::*;

    struct Received {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl Received {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }
    }

    async fn read_request(stream: &mut BufReader<TcpStream>) -> Option<Received> {
        let mut line = String::new();
        if stream.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        let mut headers = Vec::new();
        let mut length = 0usize;
        loop {
            let mut header = String::new();
            stream.read_line(&mut header).await.ok()?;
            let header = header.trim();
            if header.is_empty() {
                break;
            }
            let (key, value) = header.split_once(':')?;
            if key.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().ok()?;
            }
            headers.push((key.to_string(), value.trim().to_string()));
        }
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).await.ok()?;
        Some(Received {
            method,
            path,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }

    type Route = Arc<dyn Fn(&Received) -> String + Send + Sync>;

    /// 本机回环上的最小 HTTP 服务；随测试结束中止。
    async fn serve(route: Route) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let route = route.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    while let Some(request) = read_request(&mut stream).await {
                        let response = route(&request);
                        if stream
                            .get_mut()
                            .write_all(response.as_bytes())
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        (url, task)
    }

    fn json_response(body: &Value, extra: &str) -> String {
        let body = body.to_string();
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra}\r\n{body}",
            body.len()
        )
    }

    fn sse_response(events: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{events}",
            events.len()
        )
    }

    fn accepted() -> String {
        "HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\r\n".to_string()
    }

    fn status(code: &str, extra: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {code}\r\ncontent-length: {}\r\n{extra}\r\n{body}",
            body.len()
        )
    }

    fn rpc_id(request: &Received) -> Value {
        serde_json::from_str::<Value>(&request.body).unwrap()["id"].clone()
    }

    fn rpc_method(request: &Received) -> String {
        serde_json::from_str::<Value>(&request.body).unwrap()["method"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    fn options_for(url: String) -> HttpLinkOptions {
        HttpLinkOptions {
            server: "remote".to_string(),
            url,
            headers: BTreeMap::from([("X-Team".to_string(), "core".to_string())]),
            network: NetworkConfig::default(),
            auth: None,
        }
    }

    fn timeout() -> RequestOptions {
        RequestOptions::with_timeout(Duration::from_secs(5), "timed out")
    }

    fn initialize_result(id: &Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "result": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "serverInfo": {"name": "remote", "version": "1"},
        }})
    }

    #[tokio::test]
    async fn streamable_http_handles_json_sse_and_session_headers() {
        let seen = Arc::new(StdMutex::new(Vec::<(
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        )>::new()));
        let log = seen.clone();
        let gets = Arc::new(AtomicUsize::new(0));
        let get_count = gets.clone();
        let route: Route = Arc::new(move |request| {
            if request.method == "GET" {
                get_count.fetch_add(1, Ordering::SeqCst);
                return status("405 Method Not Allowed", "", "");
            }
            let method = rpc_method(request);
            log.lock().unwrap().push((
                method.clone(),
                request.header("mcp-session-id").map(str::to_string),
                request.header("mcp-protocol-version").map(str::to_string),
                request.header("x-team").map(str::to_string),
            ));
            assert_eq!(
                request.header("accept"),
                Some("application/json, text/event-stream")
            );
            match method.as_str() {
                "initialize" => json_response(
                    &initialize_result(&rpc_id(request)),
                    "mcp-session-id: s-1\r\n",
                ),
                "notifications/initialized" => accepted(),
                "tools/list" => {
                    let body = json!({"jsonrpc": "2.0", "id": rpc_id(request), "result": {"tools": [{"name": "a"}]}});
                    sse_response(&format!("event: message\ndata: {body}\n\n"))
                }
                _ => status("500 Internal Server Error", "", "boom"),
            }
        });
        let (url, server) = serve(route).await;
        let (link, incoming) = open_streamable(options_for(format!("{url}/mcp"))).unwrap();
        let client = McpClient::start("remote", link, incoming);
        client.initialize("2025-11-25", timeout()).await.unwrap();
        let tools = client.list_tools(timeout()).await.unwrap();
        assert_eq!(tools[0]["name"], "a");
        let error = client
            .request("other", json!({}), timeout())
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Error POSTing to endpoint (HTTP 500): boom"
        );

        tokio::time::timeout(Duration::from_secs(2), async {
            while gets.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("standalone stream is attempted after initialized");

        let seen = seen.lock().unwrap();
        assert_eq!(
            seen[0],
            (
                "initialize".to_string(),
                None,
                None,
                Some("core".to_string())
            )
        );
        assert_eq!(seen[1].1.as_deref(), Some("s-1"));
        assert_eq!(seen[1].2.as_deref(), Some("2025-06-18"));
        assert_eq!(seen[2].0, "tools/list");
        client.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn unauthorized_carries_the_challenge() {
        let route: Route = Arc::new(|_| {
            status(
                "401 Unauthorized",
                "www-authenticate: Bearer resource_metadata=\"x\"\r\n",
                "no",
            )
        });
        let (url, server) = serve(route).await;
        let (link, incoming) = open_streamable(options_for(url)).unwrap();
        let client = McpClient::start("remote", link, incoming);
        let error = client
            .initialize("2025-11-25", timeout())
            .await
            .unwrap_err();
        match error {
            McpError::Unauthorized {
                www_authenticate, ..
            } => {
                assert_eq!(
                    www_authenticate.as_deref(),
                    Some("Bearer resource_metadata=\"x\"")
                );
            }
            other => panic!("unexpected {other}"),
        }
        server.abort();
    }

    struct FixedToken;

    #[async_trait::async_trait]
    impl HttpAuth for FixedToken {
        async fn bearer_token(&self) -> Result<Option<String>, McpError> {
            Ok(Some("tok".to_string()))
        }
    }

    #[tokio::test]
    async fn bearer_token_is_attached_to_each_request() {
        let auth_header = Arc::new(StdMutex::new(None));
        let capture = auth_header.clone();
        let route: Route = Arc::new(move |request| {
            *capture.lock().unwrap() = request.header("authorization").map(str::to_string);
            json_response(&initialize_result(&rpc_id(request)), "")
        });
        let (url, server) = serve(route).await;
        let mut options = options_for(url);
        options.auth = Some(Arc::new(FixedToken));
        let (link, incoming) = open_streamable(options).unwrap();
        let client = McpClient::start("remote", link, incoming);
        let _ = client
            .request("initialize", json!({}), timeout())
            .await
            .unwrap();
        assert_eq!(auth_header.lock().unwrap().as_deref(), Some("Bearer tok"));
        server.abort();
    }

    #[tokio::test]
    async fn legacy_sse_resolves_the_endpoint_and_reads_responses_from_the_stream() {
        let posts = Arc::new(StdMutex::new(Vec::<String>::new()));
        let log = posts.clone();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel::<String>();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/sse", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // 第一条连接是 GET 流；之后的连接都是 POST
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let request = read_request(&mut stream).await.unwrap();
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, "/sse");
            assert_eq!(request.header("accept"), Some("text/event-stream"));
            let mut sse = stream.into_inner();
            sse.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\nevent: endpoint\ndata: /messages?session=1\n\n")
                .await
                .unwrap();
            let events = tokio::spawn(async move {
                while let Some(event) = events_rx.recv().await {
                    if sse.write_all(event.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                while let Some(request) = read_request(&mut stream).await {
                    assert_eq!(request.path, "/messages?session=1");
                    let method = rpc_method(&request);
                    log.lock().unwrap().push(method.clone());
                    if method == "initialize" {
                        let body = initialize_result(&rpc_id(&request));
                        events_tx
                            .send(format!("event: message\ndata: {body}\n\n"))
                            .unwrap();
                    }
                    stream
                        .get_mut()
                        .write_all(accepted().as_bytes())
                        .await
                        .unwrap();
                }
                if events.is_finished() {
                    return;
                }
            }
        });
        let (link, incoming) = open_sse(options_for(url)).await.unwrap();
        let client = McpClient::start("remote", link, incoming);
        let negotiated = client.initialize("2025-11-25", timeout()).await.unwrap();
        assert_eq!(negotiated.protocol_version, "2025-06-18");
        assert_eq!(
            *posts.lock().unwrap(),
            vec!["initialize", "notifications/initialized"]
        );
        client.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn legacy_sse_stream_end_disconnects_the_client() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/sse", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            read_request(&mut stream).await.unwrap();
            let mut sse = stream.into_inner();
            sse.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\nevent: endpoint\ndata: /messages\n\n")
                .await
                .unwrap();
        });
        let (link, incoming) = open_sse(options_for(url)).await.unwrap();
        let client = McpClient::start("remote", link, incoming);
        tokio::time::timeout(Duration::from_secs(2), client.closed())
            .await
            .unwrap();
        assert!(client.is_closed());
        server.abort();
    }

    #[tokio::test]
    async fn legacy_sse_rejects_a_cross_origin_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/sse", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            read_request(&mut stream).await.unwrap();
            let mut sse = stream.into_inner();
            sse.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\nevent: endpoint\ndata: http://evil.test/x\n\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let error = open_sse(options_for(url)).await.err().unwrap();
        assert_eq!(
            error.to_string(),
            "Endpoint origin does not match connection origin: http://evil.test"
        );
        server.abort();
    }

    #[test]
    fn invalid_headers_fail_early() {
        let mut options = options_for("http://x".to_string());
        options
            .headers
            .insert("bad header".to_string(), "v".to_string());
        assert!(open_streamable(options).is_err());
    }
}
