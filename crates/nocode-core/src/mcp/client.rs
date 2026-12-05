//! MCP JSON-RPC 客户端：一个读循环按 id 分发响应。
//!
//! 所有调用共享一条连接：写入后在各自的 oneshot 上等，读循环负责把响应交给
//! 对应请求。这样慢调用不会挡住别的调用，也不会吞掉彼此的响应。服务器主动发来的
//! 请求也在读循环处理：`ping` 回空结果，未声明的能力回 -32601。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use nocode_protocol::{Envelope, ErrorCode, Notification, Request, Response, RpcError, RpcId};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{McpError, MCP_PING_TIMEOUT_MS};

/// 请求的协议版本，取 SDK 当前稳定版。
pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
/// `protocolVersion: "2026-07-28"` 固定值。
pub const PINNED_PROTOCOL_VERSION: &str = "2026-07-28";
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 6] = [
    PINNED_PROTOCOL_VERSION,
    LATEST_PROTOCOL_VERSION,
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

/// 服务器重复返回同一游标时的翻页上限。
const MAX_TOOL_LIST_PAGES: usize = 1000;

/// 连接层：只管收发帧。入站帧经 [`McpClient::start`] 的 `incoming` 通道进入读循环，
/// 通道关闭即连接断开。
#[async_trait::async_trait]
pub trait McpLink: Send + Sync {
    async fn send(&self, message: &Envelope) -> Result<(), McpError>;
    async fn close(&self);
    /// 协商完成后通知连接层（Streamable HTTP 要带 `MCP-Protocol-Version` 头）。
    fn set_protocol_version(&self, _version: &str) {}
    /// 最近的 stderr 尾部（已脱敏）；仅 stdio 有。
    fn recent_stderr(&self) -> Option<String> {
        None
    }
}

/// `notifications/progress` 的内容。
#[derive(Debug, Clone, PartialEq)]
pub struct McpProgress {
    pub progress: f64,
    pub total: Option<f64>,
    pub message: Option<String>,
}

pub type ProgressCallback = Arc<dyn Fn(McpProgress) + Send + Sync>;

/// 单次请求的等待策略。
#[derive(Clone)]
pub struct RequestOptions {
    pub timeout: Duration,
    /// 超时错误文本。
    pub timeout_message: String,
    pub cancel: Option<CancellationToken>,
    /// 取消时的错误文本。
    pub cancel_message: String,
    pub on_progress: Option<ProgressCallback>,
    /// 收到进度时重置超时（长任务只要还在汇报就不算超时）。
    pub reset_timeout_on_progress: bool,
}

impl RequestOptions {
    pub fn with_timeout(timeout: Duration, timeout_message: impl Into<String>) -> Self {
        Self {
            timeout,
            timeout_message: timeout_message.into(),
            cancel: None,
            cancel_message: "MCP request was cancelled".to_string(),
            on_progress: None,
            reset_timeout_on_progress: false,
        }
    }
}

struct PendingRequest {
    response: oneshot::Sender<Result<Value, McpError>>,
    progress: Option<mpsc::UnboundedSender<McpProgress>>,
}

struct Shared {
    server_name: String,
    link: Arc<dyn McpLink>,
    pending: StdMutex<HashMap<i64, PendingRequest>>,
    closed: AtomicBool,
    tools_stale: AtomicBool,
    closed_signal: CancellationToken,
}

impl Shared {
    fn lock_pending(&self) -> std::sync::MutexGuard<'_, HashMap<i64, PendingRequest>> {
        self.pending.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn complete(&self, response: Response) {
        let RpcId::Number(id) = response.id else {
            return; // 本端只发数字 id
        };
        let Some(pending) = self.lock_pending().remove(&id) else {
            return; // 超时后才到的响应
        };
        let result = match response.error {
            Some(error) => Err(McpError::Peer {
                code: error.code,
                message: error.message,
            }),
            None => Ok(response.result.unwrap_or(Value::Null)),
        };
        let _ = pending.response.send(result);
    }

    fn on_notification(&self, notification: Notification) {
        match notification.method.as_str() {
            "notifications/progress" => self.on_progress(&notification.params),
            "notifications/tools/list_changed" => {
                self.tools_stale.store(true, Ordering::SeqCst);
            }
            "notifications/message" => {
                let level = notification.params["level"]
                    .as_str()
                    .unwrap_or("info")
                    .to_string();
                let logger = notification.params["logger"].as_str().map(str::to_string);
                let data = notification
                    .params
                    .get("data")
                    .cloned()
                    .unwrap_or(Value::Null);
                tracing::debug!(server = %self.server_name, %level, ?logger, %data, "MCP server log");
            }
            _ => {}
        }
    }

    fn on_progress(&self, params: &Value) {
        let Some(token) = params.get("progressToken").and_then(Value::as_i64) else {
            return;
        };
        let Some(progress) = params.get("progress").and_then(Value::as_f64) else {
            return;
        };
        let update = McpProgress {
            progress,
            total: params.get("total").and_then(Value::as_f64),
            message: params
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string),
        };
        if let Some(sender) = self
            .lock_pending()
            .get(&token)
            .and_then(|pending| pending.progress.as_ref())
        {
            let _ = sender.send(update);
        }
    }

    fn fail_all_pending(&self, error: McpError) {
        let pending: Vec<PendingRequest> = self
            .lock_pending()
            .drain()
            .map(|(_, value)| value)
            .collect();
        for request in pending {
            let _ = request.response.send(Err(error.clone()));
        }
    }

    async fn on_request(self: &Arc<Self>, request: Request) {
        match request.method.as_str() {
            "ping" => {
                self.respond(Response::ok(request.id, json!({}))).await;
            }
            _ => {
                let error = RpcError::new(ErrorCode::MethodNotFound, "Method not found");
                self.respond(Response::err(request.id, error)).await;
            }
        }
    }

    async fn respond(&self, response: Response) {
        if let Err(e) = self.link.send(&Envelope::Response(response)).await {
            tracing::debug!(server = %self.server_name, "MCP response not sent: {e}");
        }
    }
}

async fn run_reader(shared: Arc<Shared>, mut incoming: mpsc::UnboundedReceiver<Envelope>) {
    loop {
        let message = tokio::select! {
            message = incoming.recv() => message,
            () = shared.closed_signal.cancelled() => None,
        };
        let Some(message) = message else { break };
        match message {
            Envelope::Response(response) => shared.complete(response),
            Envelope::Request(request) => shared.on_request(request).await,
            Envelope::Notification(notification) => shared.on_notification(notification),
        }
    }
    shared.closed.store(true, Ordering::SeqCst);
    shared.closed_signal.cancel();
    shared.fail_all_pending(McpError::Closed);
}

/// `initialize` 协商结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedServer {
    pub protocol_version: String,
    pub server_name: Option<String>,
    pub server_version: Option<String>,
    pub instructions: Option<String>,
}

/// 一条已建立（或正在建立）的 MCP 连接。
pub struct McpClient {
    shared: Arc<Shared>,
    next_id: AtomicI64,
}

impl McpClient {
    /// 在给定连接上启动读循环。`incoming` 关闭视为断线。
    pub fn start(
        server_name: &str,
        link: Arc<dyn McpLink>,
        incoming: mpsc::UnboundedReceiver<Envelope>,
    ) -> Self {
        let shared = Arc::new(Shared {
            server_name: server_name.to_string(),
            link,
            pending: StdMutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            tools_stale: AtomicBool::new(false),
            closed_signal: CancellationToken::new(),
        });
        tokio::spawn(run_reader(shared.clone(), incoming));
        Self {
            shared,
            next_id: AtomicI64::new(1),
        }
    }

    pub fn server_name(&self) -> &str {
        &self.shared.server_name
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    /// 连接断开时完成。
    pub async fn closed(&self) {
        self.shared.closed_signal.cancelled().await;
    }

    pub fn recent_stderr(&self) -> Option<String> {
        self.shared.link.recent_stderr()
    }

    /// `tools/list_changed` 之后为真，下一次 [`Self::list_tools`] 清除。
    pub fn tools_stale(&self) -> bool {
        self.shared.tools_stale.load(Ordering::SeqCst)
    }

    /// 发一个请求并等待同 id 响应。
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        options: RequestOptions,
    ) -> Result<Value, McpError> {
        if self.is_closed() {
            return Err(McpError::NotConnected);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (response_tx, mut response_rx) = oneshot::channel();
        let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
        let tracks_progress = options.on_progress.is_some();
        let params = if tracks_progress {
            with_progress_token(params, id)
        } else {
            params
        };
        self.shared.lock_pending().insert(
            id,
            PendingRequest {
                response: response_tx,
                progress: tracks_progress.then_some(progress_tx),
            },
        );
        if self.is_closed() {
            // 断线清理可能发生在上面的检查和登记之间
            self.shared.lock_pending().remove(&id);
            return Err(McpError::NotConnected);
        }

        let envelope = Envelope::request(RpcId::Number(id), method, params);
        // 发送也算在预算内：HTTP 的 send 要等响应头
        let send = self.shared.link.send(&envelope);
        tokio::pin!(send);
        let mut sent = false;

        let cancel = options.cancel.clone().unwrap_or_default();
        let deadline = tokio::time::sleep(options.timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                biased;
                result = &mut response_rx => {
                    // 响应前到达的进度不能丢
                    while let Ok(update) = progress_rx.try_recv() {
                        if let Some(callback) = &options.on_progress {
                            callback(update);
                        }
                    }
                    return result.unwrap_or(Err(McpError::Closed));
                }
                result = &mut send, if !sent => {
                    sent = true;
                    if let Err(error) = result {
                        self.shared.lock_pending().remove(&id);
                        return Err(error);
                    }
                }
                () = cancel.cancelled() => {
                    self.abandon(id, "cancelled").await;
                    return Err(McpError::Cancelled(options.cancel_message));
                }
                Some(update) = progress_rx.recv() => {
                    if options.reset_timeout_on_progress {
                        deadline
                            .as_mut()
                            .reset(tokio::time::Instant::now() + options.timeout);
                    }
                    if let Some(callback) = &options.on_progress {
                        callback(update);
                    }
                }
                () = &mut deadline => {
                    self.abandon(id, "timed out").await;
                    return Err(McpError::Timeout(options.timeout_message));
                }
            }
        }
    }

    /// 放弃一个请求：撤掉等待项并告知服务器，迟到的响应会被丢弃。
    async fn abandon(&self, id: i64, reason: &str) {
        self.shared.lock_pending().remove(&id);
        let cancelled = Envelope::notification(
            "notifications/cancelled",
            json!({"requestId": id, "reason": reason}),
        );
        let _ = self.shared.link.send(&cancelled).await;
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        self.shared
            .link
            .send(&Envelope::notification(method, params))
            .await
    }

    /// `initialize` 握手：版本不受支持按协商失败处理，成功后发 `notifications/initialized`。
    pub async fn initialize(
        &self,
        requested_version: &str,
        options: RequestOptions,
    ) -> Result<NegotiatedServer, McpError> {
        // 只宣告实现了的能力：elicitation 没接，不宣告
        let capabilities = json!({});
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": requested_version,
                    "capabilities": capabilities,
                    "clientInfo": {"name": "mcp-client", "version": env!("CARGO_PKG_VERSION")},
                }),
                options,
            )
            .await?;
        let protocol_version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                McpError::Negotiation(format!(
                    "MCP server {} initialize result has no protocolVersion",
                    self.server_name()
                ))
            })?;
        if !SUPPORTED_PROTOCOL_VERSIONS.contains(&protocol_version) {
            return Err(McpError::Negotiation(format!(
                "Server's protocol version is not supported: {protocol_version}"
            )));
        }
        if requested_version == PINNED_PROTOCOL_VERSION
            && protocol_version != PINNED_PROTOCOL_VERSION
        {
            return Err(McpError::Negotiation(format!(
                "Server's protocol version is not supported: {protocol_version}"
            )));
        }
        self.shared.link.set_protocol_version(protocol_version);
        let negotiated = NegotiatedServer {
            protocol_version: protocol_version.to_string(),
            server_name: result["serverInfo"]["name"].as_str().map(str::to_string),
            server_version: result["serverInfo"]["version"].as_str().map(str::to_string),
            instructions: result["instructions"].as_str().map(str::to_string),
        };
        self.notify("notifications/initialized", json!({})).await?;
        Ok(negotiated)
    }

    /// 取全部工具（跟随 `nextCursor`），返回 server 的原始条目。
    pub async fn list_tools(&self, options: RequestOptions) -> Result<Vec<Value>, McpError> {
        // 先清标记：翻页期间到达的 list_changed 留给下一次
        self.shared.tools_stale.store(false, Ordering::SeqCst);
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen: HashSet<String> = HashSet::new();
        for _ in 0..MAX_TOOL_LIST_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let page = match self.request("tools/list", params, options.clone()).await {
                Ok(page) => page,
                Err(error) => {
                    self.shared.tools_stale.store(true, Ordering::SeqCst);
                    return Err(error);
                }
            };
            if let Some(items) = page.get("tools").and_then(Value::as_array) {
                tools.extend(items.iter().cloned());
            }
            match page.get("nextCursor").and_then(Value::as_str) {
                Some(next) if !next.is_empty() && seen.insert(next.to_string()) => {
                    cursor = Some(next.to_string());
                }
                _ => return Ok(tools),
            }
        }
        Ok(tools)
    }

    /// `tools/call`。
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        meta: Option<Value>,
        options: RequestOptions,
    ) -> Result<Value, McpError> {
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let mut params = json!({"name": name, "arguments": arguments});
        if let Some(meta) = meta {
            params["_meta"] = meta;
        }
        self.request("tools/call", params, options).await
    }

    /// 探活：对端回错误也算活着，只有传输失败才算断开。
    pub async fn ping(&self, timeout: Option<Duration>) -> bool {
        let timeout = timeout.unwrap_or(Duration::from_millis(MCP_PING_TIMEOUT_MS));
        let options = RequestOptions::with_timeout(timeout, "MCP server did not answer ping");
        match self.request("ping", json!({}), options).await {
            Ok(_) | Err(McpError::Peer { .. }) => true,
            Err(_) => false,
        }
    }

    pub async fn close(&self) {
        self.shared.link.close().await;
        self.shared.closed.store(true, Ordering::SeqCst);
        self.shared.closed_signal.cancel();
        self.shared.fail_all_pending(McpError::Closed);
    }
}

fn with_progress_token(params: Value, token: i64) -> Value {
    let mut params = if params.is_object() {
        params
    } else {
        json!({})
    };
    let meta = params
        .as_object_mut()
        .map(|map| map.entry("_meta").or_insert_with(|| json!({})));
    if let Some(meta) = meta.and_then(Value::as_object_mut) {
        meta.insert("progressToken".to_string(), json!(token));
    }
    params
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::super::connection::test_support::wire;
    use super::*;

    /// 只记录发出的帧；回什么、何时回由测试决定。
    #[derive(Default)]
    struct ManualLink {
        sent: StdMutex<Vec<Envelope>>,
    }

    #[async_trait]
    impl McpLink for ManualLink {
        async fn send(&self, message: &Envelope) -> Result<(), McpError> {
            self.sent.lock().unwrap().push(wire(message));
            Ok(())
        }

        async fn close(&self) {}
    }

    impl ManualLink {
        fn frames(&self) -> Vec<Envelope> {
            self.sent.lock().unwrap().clone()
        }

        fn requests(&self) -> Vec<Request> {
            self.frames()
                .into_iter()
                .filter_map(|frame| match frame {
                    Envelope::Request(request) => Some(request),
                    _ => None,
                })
                .collect()
        }

        fn responses(&self) -> Vec<Response> {
            self.frames()
                .into_iter()
                .filter_map(|frame| match frame {
                    Envelope::Response(response) => Some(response),
                    _ => None,
                })
                .collect()
        }

        fn notifications(&self) -> Vec<Notification> {
            self.frames()
                .into_iter()
                .filter_map(|frame| match frame {
                    Envelope::Notification(notification) => Some(notification),
                    _ => None,
                })
                .collect()
        }

        async fn wait_for(&self, ready: impl Fn(&Self) -> bool) {
            for _ in 0..400 {
                if ready(self) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("timed out waiting for frames: {:?}", self.frames());
        }
    }

    struct Harness {
        link: Arc<ManualLink>,
        server: mpsc::UnboundedSender<Envelope>,
        client: Arc<McpClient>,
    }

    fn harness() -> Harness {
        let link = Arc::new(ManualLink::default());
        let (server, incoming) = mpsc::unbounded_channel();
        let client = McpClient::start("mock", link.clone(), incoming);
        Harness {
            link,
            server,
            client: Arc::new(client),
        }
    }

    fn options() -> RequestOptions {
        RequestOptions::with_timeout(Duration::from_secs(5), "timed out")
    }

    impl Harness {
        fn reply(&self, id: &RpcId, result: Value) {
            let frame = Envelope::Response(Response::ok(id.clone(), result));
            self.server.send(wire(&frame)).unwrap();
        }

        fn push(&self, frame: Envelope) {
            self.server.send(wire(&frame)).unwrap();
        }

        fn spawn_request(
            &self,
            method: &str,
            options: RequestOptions,
        ) -> tokio::task::JoinHandle<Result<Value, McpError>> {
            let client = self.client.clone();
            let method = method.to_string();
            tokio::spawn(async move { client.request(&method, json!({}), options).await })
        }
    }

    #[tokio::test]
    async fn responses_reach_their_callers_out_of_order() {
        let h = harness();
        let slow = h.spawn_request("slow", options());
        let fast = h.spawn_request("fast", options());
        h.link.wait_for(|link| link.requests().len() == 2).await;
        let requests = h.link.requests();
        let id_of = |method: &str| {
            requests
                .iter()
                .find(|r| r.method == method)
                .unwrap()
                .id
                .clone()
        };

        h.reply(&id_of("fast"), json!("fast result"));
        assert_eq!(fast.await.unwrap().unwrap(), json!("fast result"));
        assert!(
            !slow.is_finished(),
            "a fast reply must not satisfy the slow call"
        );

        h.reply(&id_of("slow"), json!("slow result"));
        assert_eq!(slow.await.unwrap().unwrap(), json!("slow result"));
    }

    #[tokio::test]
    async fn timeout_cancels_on_the_wire_and_the_late_reply_is_dropped() {
        let h = harness();
        let quick = RequestOptions::with_timeout(Duration::from_millis(30), "MCP tool x timed out");
        let error = h
            .client
            .request("slow", json!({}), quick)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "MCP tool x timed out");

        let cancelled = h.link.notifications();
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].method, "notifications/cancelled");
        assert_eq!(cancelled[0].params["requestId"], 1);
        assert_eq!(cancelled[0].params["reason"], "timed out");

        // 迟到的响应不能错配给下一个请求
        let next = h.spawn_request("next", options());
        h.link.wait_for(|link| link.requests().len() == 2).await;
        h.reply(&RpcId::Number(1), json!("late"));
        h.reply(&RpcId::Number(2), json!("on time"));
        assert_eq!(next.await.unwrap().unwrap(), json!("on time"));
    }

    #[tokio::test]
    async fn caller_cancellation_uses_its_message_and_tells_the_server() {
        let h = harness();
        let cancel = CancellationToken::new();
        let mut request_options = options();
        request_options.cancel = Some(cancel.clone());
        request_options.cancel_message = "MCP tool x was cancelled".to_string();
        let call = h.spawn_request("slow", request_options);
        h.link.wait_for(|link| link.requests().len() == 1).await;
        cancel.cancel();
        let error = call.await.unwrap().unwrap_err();
        assert!(matches!(&error, McpError::Cancelled(_)));
        assert_eq!(error.to_string(), "MCP tool x was cancelled");
        assert_eq!(h.link.notifications()[0].params["reason"], "cancelled");
    }

    #[tokio::test]
    async fn server_ping_is_answered_with_an_empty_result() {
        let h = harness();
        h.push(Envelope::request(RpcId::Number(77), "ping", json!({})));
        h.link.wait_for(|link| !link.responses().is_empty()).await;
        let response = &h.link.responses()[0];
        assert_eq!(response.id, RpcId::Number(77));
        assert_eq!(response.result, Some(json!({})));
        assert!(response.error.is_none());
    }

    #[tokio::test]
    async fn unknown_server_requests_get_method_not_found() {
        let h = harness();
        h.push(Envelope::request(
            RpcId::String("a".to_string()),
            "roots/list",
            json!({}),
        ));
        // 没有宣告 elicitation 能力，同样回 -32601
        h.push(Envelope::request(
            RpcId::Number(2),
            "elicitation/create",
            json!({"message": "?"}),
        ));
        h.link.wait_for(|link| link.responses().len() == 2).await;
        for response in h.link.responses() {
            let error = response.error.expect("error reply");
            assert_eq!(error.code, -32601);
            assert_eq!(error.message, "Method not found");
        }
    }

    #[tokio::test]
    async fn peer_errors_keep_code_and_text_and_count_as_alive_for_ping() {
        let h = harness();
        let call = h.spawn_request("nope", options());
        let client = h.client.clone();
        let ping = tokio::spawn(async move { client.ping(Some(Duration::from_secs(5))).await });
        h.link.wait_for(|link| link.requests().len() == 2).await;
        for request in h.link.requests() {
            let error = RpcError::new(ErrorCode::MethodNotFound, "Method not found");
            h.push(Envelope::Response(Response::err(request.id, error)));
        }
        let error = call.await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), "MCP error -32601: Method not found");
        assert!(ping.await.unwrap());
    }

    #[tokio::test]
    async fn ping_without_an_answer_is_a_failure() {
        let h = harness();
        assert!(!h.client.ping(Some(Duration::from_millis(20))).await);
    }

    #[tokio::test]
    async fn listing_follows_next_cursor_across_pages() {
        let h = harness();
        let client = h.client.clone();
        let listing = tokio::spawn(async move { client.list_tools(options()).await });
        h.link.wait_for(|link| link.requests().len() == 1).await;
        let first = h.link.requests()[0].clone();
        assert_eq!(first.method, "tools/list");
        assert!(first.params.get("cursor").is_none());
        h.reply(
            &first.id,
            json!({"tools": [{"name": "a"}], "nextCursor": "page-2"}),
        );

        h.link.wait_for(|link| link.requests().len() == 2).await;
        let second = h.link.requests()[1].clone();
        assert_eq!(second.params["cursor"], "page-2");
        h.reply(&second.id, json!({"tools": [{"name": "b"}]}));

        let tools = listing.await.unwrap().unwrap();
        let names: Vec<_> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[tokio::test]
    async fn a_repeated_cursor_ends_the_listing() {
        let h = harness();
        let client = h.client.clone();
        let listing = tokio::spawn(async move { client.list_tools(options()).await });
        for page in 0..2 {
            h.link.wait_for(|link| link.requests().len() > page).await;
            let id = h.link.requests()[page].id.clone();
            h.reply(
                &id,
                json!({"tools": [{"name": format!("t{page}")}], "nextCursor": "same"}),
            );
        }
        assert_eq!(listing.await.unwrap().unwrap().len(), 2);
        assert_eq!(h.link.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_failed_listing_stays_stale() {
        let h = harness();
        h.push(Envelope::notification(
            "notifications/tools/list_changed",
            json!({}),
        ));
        for _ in 0..200 {
            if h.client.tools_stale() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(h.client.tools_stale());

        let quick = RequestOptions::with_timeout(Duration::from_millis(20), "timed out");
        assert!(h.client.list_tools(quick).await.is_err());
        assert!(h.client.tools_stale());
    }

    fn progress_frame(token: i64, progress: u32) -> Envelope {
        Envelope::notification(
            "notifications/progress",
            json!({"progressToken": token, "progress": progress, "total": 10, "message": "working"}),
        )
    }

    #[tokio::test]
    async fn progress_keeps_a_long_call_alive_when_resetting_is_on() {
        let h = harness();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let mut request_options =
            RequestOptions::with_timeout(Duration::from_millis(120), "timed out");
        request_options.reset_timeout_on_progress = true;
        let sink = seen.clone();
        request_options.on_progress = Some(Arc::new(move |update| {
            sink.lock().unwrap().push(update);
        }));
        let call = h.spawn_request("long", request_options);
        h.link.wait_for(|link| link.requests().len() == 1).await;
        let request = h.link.requests()[0].clone();
        assert_eq!(request.params["_meta"]["progressToken"], 1);

        // 总时长超过超时，靠进度续命
        for step in 0..4 {
            tokio::time::sleep(Duration::from_millis(60)).await;
            h.push(progress_frame(1, step));
        }
        h.reply(&request.id, json!("done"));
        assert_eq!(call.await.unwrap().unwrap(), json!("done"));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert_eq!(
            seen[3],
            McpProgress {
                progress: 3.0,
                total: Some(10.0),
                message: Some("working".to_string()),
            }
        );
    }

    #[tokio::test]
    async fn progress_does_not_extend_the_deadline_by_default() {
        let h = harness();
        let mut request_options =
            RequestOptions::with_timeout(Duration::from_millis(80), "timed out");
        request_options.on_progress = Some(Arc::new(|_| {}));
        let call = h.spawn_request("long", request_options);
        h.link.wait_for(|link| link.requests().len() == 1).await;
        for step in 0..3 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            h.push(progress_frame(1, step));
        }
        let error = call.await.unwrap().unwrap_err();
        assert!(matches!(error, McpError::Timeout(_)));
    }

    #[tokio::test]
    async fn dropping_the_connection_fails_in_flight_calls_and_later_requests() {
        let h = harness();
        let call = h.spawn_request("slow", options());
        h.link.wait_for(|link| link.requests().len() == 1).await;
        let Harness { server, client, .. } = h;
        drop(server);
        let error = call.await.unwrap().unwrap_err();
        assert_eq!(
            error.to_string(),
            "MCP server connection closed unexpectedly"
        );
        client.closed().await;
        assert!(client.is_closed());
        let error = client
            .request("after", json!({}), options())
            .await
            .unwrap_err();
        assert!(matches!(error, McpError::NotConnected));
    }

    #[tokio::test]
    async fn initialize_rejects_versions_outside_the_supported_list() {
        let h = harness();
        let client = h.client.clone();
        let init = tokio::spawn(async move { client.initialize("2025-11-25", options()).await });
        h.link.wait_for(|link| link.requests().len() == 1).await;
        let id = h.link.requests()[0].id.clone();
        h.reply(&id, json!({"protocolVersion": "1999-01-01"}));
        let error = init.await.unwrap().unwrap_err();
        assert_eq!(
            error.to_string(),
            "Server's protocol version is not supported: 1999-01-01"
        );
        assert!(
            h.link.notifications().is_empty(),
            "no initialized after failure"
        );
    }
}
