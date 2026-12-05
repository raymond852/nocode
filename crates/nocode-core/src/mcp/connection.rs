//! 单个 MCP server 的连接生命周期（对齐原版 `adapters/src/mcp/index.ts`）。
//!
//! 状态机：connecting → connected → disconnected / failed。同一时刻只有一个建连任务，
//! 用代数（generation）作废过期的结果；调用前对已断开的连接重连一次。

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use nocode_protocol::Envelope;
use nocode_providers::config::{McpServerEntry, McpTransportKind};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::client::{
    McpClient, McpLink, NegotiatedServer, ProgressCallback, RequestOptions,
    LATEST_PROTOCOL_VERSION, PINNED_PROTOCOL_VERSION,
};
use super::descriptor::McpToolDescriptor;
use super::http::{self, HttpLinkOptions};
use super::oauth::{self, McpOAuthRuntime};
use super::stdio::StdioLink;
use super::{McpError, DEFAULT_MCP_TIMEOUT_MS, MCP_PING_TIMEOUT_MS};
use crate::config::NetworkConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectionState {
    Connecting,
    Connected,
    Disabled,
    Disconnected,
    Failed,
    Untrusted,
}

impl McpConnectionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Disabled => "disabled",
            Self::Disconnected => "disconnected",
            Self::Failed => "failed",
            Self::Untrusted => "untrusted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpFailureKind {
    ProcessStartFailed,
    NetworkUnreachable,
    ToolListFailed,
    ConnectionTimeout,
    ProtocolNegotiationFailed,
    OauthAuthorizationFailed,
    UnexpectedDisconnect,
    ConnectionFailed,
}

/// 等待浏览器授权时的状态附加信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpAuthorizationStatus {
    #[serde(rename = "type")]
    pub kind: String,
    pub authorization_url: String,
    pub started_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatus {
    pub status: McpConnectionState,
    pub transport: String,
    pub tool_count: usize,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<McpFailureKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_era: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<McpAuthorizationStatus>,
    /// 工作区声明的审阅内容；设置页凭它批准或撤销（[`super::McpManager::decide_trust`]）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_trust: Option<Value>,
    /// 失败前的 stderr 尾部（已脱敏）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_stderr: Option<String>,
}

impl McpServerStatus {
    pub fn new(state: McpConnectionState, transport: &str) -> Self {
        Self {
            status: state,
            transport: transport.to_string(),
            tool_count: 0,
            updated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            error: None,
            failure_kind: None,
            protocol_era: None,
            authorization: None,
            workspace_trust: None,
            recent_stderr: None,
        }
    }

    fn with_failure(mut self, error: String, kind: McpFailureKind) -> Self {
        self.error = Some(error);
        self.failure_kind = Some(kind);
        self
    }
}

const AUTHORIZATION_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// 建连依赖：工作目录决定 stdio 的 cwd，网络配置决定代理与 CA。
#[derive(Clone, Default)]
pub struct ConnectContext {
    pub working_directory: Option<PathBuf>,
    pub network: NetworkConfig,
    pub oauth: Option<Arc<McpOAuthRuntime>>,
}

/// 打开的连接：写端与入站帧。
pub struct OpenedLink {
    pub link: Arc<dyn McpLink>,
    pub incoming: mpsc::UnboundedReceiver<Envelope>,
}

/// 连接工厂；默认实现按配置选传输，测试注入内存连接。
#[async_trait::async_trait]
pub trait McpLinkFactory: Send + Sync {
    async fn open(
        &self,
        server: &str,
        entry: &McpServerEntry,
        context: &ConnectContext,
    ) -> Result<OpenedLink, McpError>;
}

pub struct DefaultLinkFactory;

#[async_trait::async_trait]
impl McpLinkFactory for DefaultLinkFactory {
    async fn open(
        &self,
        server: &str,
        entry: &McpServerEntry,
        context: &ConnectContext,
    ) -> Result<OpenedLink, McpError> {
        match entry.transport() {
            Some(McpTransportKind::Stdio) => {
                let (link, incoming) = StdioLink::spawn(
                    server,
                    entry,
                    context.working_directory.as_deref(),
                    &context.network,
                )?;
                Ok(OpenedLink { link, incoming })
            }
            Some(kind @ (McpTransportKind::Http | McpTransportKind::Sse)) => {
                let url = entry.url.clone().unwrap_or_default();
                let options = HttpLinkOptions {
                    server: server.to_string(),
                    url,
                    headers: entry.headers.clone(),
                    network: context.network.clone(),
                    auth: oauth::request_auth(
                        server,
                        entry,
                        context.oauth.as_ref(),
                        &context.network,
                    ),
                };
                let (link, incoming) = match kind {
                    McpTransportKind::Sse => http::open_sse(options).await?,
                    _ => http::open_streamable(options)?,
                };
                Ok(OpenedLink { link, incoming })
            }
            None => Err(McpError::Transport(format!(
                "MCP server {server} declares neither a command nor a url"
            ))),
        }
    }
}

struct ConnState {
    client: Option<Arc<McpClient>>,
    status: McpServerStatus,
    tools: Vec<McpToolDescriptor>,
    generation: u64,
    connect_cancel: Option<CancellationToken>,
}

pub struct ServerConnection {
    name: String,
    config: McpServerEntry,
    context: ConnectContext,
    factory: Arc<dyn McpLinkFactory>,
    state: StdMutex<ConnState>,
    /// 单飞：同一 server 同时只跑一个建连。
    connect_gate: tokio::sync::Mutex<()>,
}

/// 一次工具调用。
#[derive(Debug, Clone, Default)]
pub struct McpCallRequest {
    pub tool_name: String,
    pub arguments: Value,
    pub meta: Option<Value>,
}

#[derive(Clone, Default)]
pub struct McpCallOptions {
    /// 缺省用 server 配置的超时。
    pub timeout_ms: Option<u64>,
    pub cancel: Option<CancellationToken>,
    pub cancel_message: String,
    pub on_progress: Option<ProgressCallback>,
}

/// 只限制当前调用方，底层任务继续由连接自己持有。
async fn wait_within<T>(
    work: impl Future<Output = T>,
    deadline: Instant,
    timeout_message: &str,
    cancel: Option<&CancellationToken>,
    cancel_message: &str,
) -> Result<T, McpError> {
    let token = cancel.cloned().unwrap_or_default();
    tokio::select! {
        value = work => Ok(value),
        () = tokio::time::sleep_until(deadline) => {
            Err(McpError::Timeout(timeout_message.to_string()))
        }
        () = token.cancelled() => Err(McpError::Cancelled(cancel_message.to_string())),
    }
}

impl ServerConnection {
    pub fn new(
        name: &str,
        config: McpServerEntry,
        context: ConnectContext,
        factory: Arc<dyn McpLinkFactory>,
    ) -> Arc<Self> {
        let transport = transport_name(&config);
        Arc::new(Self {
            name: name.to_string(),
            state: StdMutex::new(ConnState {
                client: None,
                status: McpServerStatus::new(McpConnectionState::Disconnected, transport),
                tools: Vec::new(),
                generation: 0,
                connect_cancel: None,
            }),
            config,
            context,
            factory,
            connect_gate: tokio::sync::Mutex::new(()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, ConnState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn timeout_ms(&self) -> u64 {
        self.config.timeout_ms.unwrap_or(DEFAULT_MCP_TIMEOUT_MS)
    }

    fn create_status(&self, state: McpConnectionState) -> McpServerStatus {
        McpServerStatus::new(state, transport_name(&self.config))
    }

    pub fn status(&self) -> McpServerStatus {
        self.lock().status.clone()
    }

    pub fn tools(&self) -> Vec<McpToolDescriptor> {
        self.lock().tools.clone()
    }

    fn current_client(&self) -> Option<Arc<McpClient>> {
        let state = self.lock();
        match state.status.status {
            McpConnectionState::Connected => state.client.clone(),
            _ => None,
        }
    }

    /// 建立（或重建）连接。失败写进状态，不向外抛。
    pub async fn connect(self: &Arc<Self>) -> McpServerStatus {
        let _gate = self.connect_gate.lock().await;
        self.connect_locked().await
    }

    /// 等建连结束；服务器在等 OAuth 授权时最多等 `authorization_wait`。授权事务有自己的
    /// 寿命（5 分钟），调用方不用等完：它在后台继续，完成后状态自己变成 connected。
    pub async fn settle_connected(
        self: &Arc<Self>,
        authorization_wait: Duration,
    ) -> McpServerStatus {
        let this = self.clone();
        let mut connecting = tokio::spawn(async move { this.ensure_connected().await });
        let started = Instant::now();
        loop {
            tokio::select! {
                result = &mut connecting => return result.unwrap_or_else(|_| self.status()),
                () = tokio::time::sleep(AUTHORIZATION_POLL_INTERVAL) => {
                    let status = self.status();
                    if status.authorization.is_some() && started.elapsed() >= authorization_wait {
                        return status;
                    }
                }
            }
        }
    }

    /// 已连接或正在连接时不打扰；其余状态重新建连。
    pub async fn ensure_connected(self: &Arc<Self>) -> McpServerStatus {
        let _gate = self.connect_gate.lock().await;
        let status = self.status();
        match status.status {
            McpConnectionState::Connected | McpConnectionState::Disabled => status,
            _ => self.connect_locked().await,
        }
    }

    async fn connect_locked(self: &Arc<Self>) -> McpServerStatus {
        self.close_client().await;
        if !self.config.is_enabled() {
            let status = self.create_status(McpConnectionState::Disabled);
            let mut state = self.lock();
            state.status = status.clone();
            state.tools.clear();
            return status;
        }

        let cancel = CancellationToken::new();
        let generation = {
            let mut state = self.lock();
            state.generation += 1;
            state.status = self.create_status(McpConnectionState::Connecting);
            state.tools.clear();
            state.connect_cancel = Some(cancel.clone());
            state.generation
        };
        let opened = self.open_with_authorization(&cancel).await;
        let settled = self.settle_connect(generation, opened);
        if let Some(client) = settled.superseded {
            client.close().await;
        }
        if let Some(client) = settled.live {
            self.watch_close(client, generation);
        }
        settled.status
    }

    /// 把建连结果落进状态；期间被断开或换代时结果作废，由调用方关闭。
    fn settle_connect(
        &self,
        generation: u64,
        opened: Result<ConnectedServer, ConnectFailure>,
    ) -> SettledConnect {
        let mut state = self.lock();
        if state.generation != generation {
            return SettledConnect {
                status: state.status.clone(),
                superseded: opened.ok().map(|connected| connected.client),
                live: None,
            };
        }
        state.connect_cancel = None;
        match opened {
            Ok(connected) => {
                let mut status = self.create_status(McpConnectionState::Connected);
                status.tool_count = connected.tools.len();
                status.protocol_era = Some(protocol_era(&connected.negotiated).to_string());
                state.status = status.clone();
                state.tools = connected.tools;
                state.client = Some(connected.client.clone());
                SettledConnect {
                    status,
                    superseded: None,
                    live: Some(connected.client),
                }
            }
            Err(failure) => {
                let status = self.create_status(McpConnectionState::Failed).with_failure(
                    failure.error.to_string(),
                    classify_failure(&failure.error, failure.stage_kind),
                );
                let status = McpServerStatus {
                    recent_stderr: failure.stderr.clone(),
                    ..status
                };
                state.status = status.clone();
                state.tools.clear();
                tracing::warn!(
                    server = %self.name,
                    error = %failure.error,
                    stderr = failure.stderr.as_deref().unwrap_or(""),
                    "MCP server connection failed"
                );
                SettledConnect {
                    status,
                    superseded: None,
                    live: None,
                }
            }
        }
    }

    /// 服务器要求授权时走一次 OAuth，再重试一次握手。
    async fn open_with_authorization(
        self: &Arc<Self>,
        cancel: &CancellationToken,
    ) -> Result<ConnectedServer, ConnectFailure> {
        let first = self.open_connection(cancel).await;
        let failure = match first {
            Ok(connected) => return Ok(connected),
            Err(failure) => failure,
        };
        let McpError::Unauthorized {
            www_authenticate, ..
        } = &failure.error
        else {
            return Err(failure);
        };
        let Some(runtime) = oauth::runtime_for(&self.config, self.context.oauth.as_ref()) else {
            return Err(failure);
        };
        let this = self.clone();
        let on_pending = move |url: String| {
            let mut state = this.lock();
            state.status.authorization = Some(McpAuthorizationStatus {
                kind: "oauth_authorization_code".to_string(),
                authorization_url: url,
                started_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            });
        };
        let authorized = tokio::select! {
            result = runtime.authorize(&self.name, &self.config, &self.context.network, www_authenticate.as_deref(), &on_pending) => result,
            () = cancel.cancelled() => Err(McpError::Cancelled("MCP connection closed".to_string())),
        };
        if let Err(error) = authorized {
            return Err(ConnectFailure {
                error,
                stage_kind: McpFailureKind::OauthAuthorizationFailed,
                stderr: None,
            });
        }
        self.lock().status.authorization = None;
        self.open_connection(cancel).await
    }

    async fn open_connection(
        &self,
        cancel: &CancellationToken,
    ) -> Result<ConnectedServer, ConnectFailure> {
        let timeout_ms = self.timeout_ms();
        let timeout = Duration::from_millis(timeout_ms);
        let mut stage_kind = match self.config.transport() {
            Some(McpTransportKind::Stdio) | None => McpFailureKind::ProcessStartFailed,
            Some(_) => McpFailureKind::NetworkUnreachable,
        };
        let connect_message = format!(
            "MCP server {} connection timed out after {timeout_ms}ms",
            self.name
        );
        let opened = tokio::select! {
            result = tokio::time::timeout(timeout, self.factory.open(&self.name, &self.config, &self.context)) => {
                match result {
                    Ok(opened) => opened,
                    Err(_) => Err(McpError::Timeout(connect_message.clone())),
                }
            }
            () = cancel.cancelled() => Err(McpError::Cancelled("MCP connection closed".to_string())),
        };
        let opened = opened.map_err(|error| ConnectFailure {
            error,
            stage_kind,
            stderr: None,
        })?;

        let client = Arc::new(McpClient::start(&self.name, opened.link, opened.incoming));
        let mut options = RequestOptions::with_timeout(timeout, connect_message);
        options.cancel = Some(cancel.clone());
        options.cancel_message = "MCP connection closed".to_string();
        let negotiated = match client
            .initialize(requested_version(&self.config), options)
            .await
        {
            Ok(negotiated) => negotiated,
            Err(error) => return Err(self.abort_open(client, error, stage_kind).await),
        };

        stage_kind = McpFailureKind::ToolListFailed;
        let mut options = RequestOptions::with_timeout(
            timeout,
            format!(
                "MCP server {} tool listing timed out after {timeout_ms}ms",
                self.name
            ),
        );
        options.cancel = Some(cancel.clone());
        options.cancel_message = "MCP connection closed".to_string();
        let listed = match client.list_tools(options).await {
            Ok(listed) => listed,
            Err(error) => return Err(self.abort_open(client, error, stage_kind).await),
        };
        let tools = self.normalize_tools(&listed);
        Ok(ConnectedServer {
            client,
            tools,
            negotiated,
        })
    }

    async fn abort_open(
        &self,
        client: Arc<McpClient>,
        error: McpError,
        stage_kind: McpFailureKind,
    ) -> ConnectFailure {
        let stderr = client.recent_stderr();
        client.close().await;
        ConnectFailure {
            error,
            stage_kind,
            stderr,
        }
    }

    fn normalize_tools(&self, listed: &[Value]) -> Vec<McpToolDescriptor> {
        listed
            .iter()
            .map(|tool| {
                McpToolDescriptor::normalize(
                    &self.name,
                    tool,
                    self.config.timeout_ms,
                    self.config.always_load == Some(true),
                )
            })
            .collect()
    }

    /// 意外断开时把状态显式化，后续调用才有机会重连。
    fn watch_close(self: &Arc<Self>, client: Arc<McpClient>, generation: u64) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            client.closed().await;
            let Some(this) = weak.upgrade() else { return };
            let stderr = client.recent_stderr();
            let mut state = this.lock();
            if state.generation != generation {
                return;
            }
            let same_client = state
                .client
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, &client));
            if !same_client {
                return;
            }
            state.generation += 1;
            let mut status = this
                .create_status(McpConnectionState::Disconnected)
                .with_failure(
                    McpError::Closed.to_string(),
                    McpFailureKind::UnexpectedDisconnect,
                );
            status.tool_count = state.tools.len();
            status.recent_stderr = stderr.clone();
            state.status = status;
            drop(state);
            tracing::warn!(
                server = %this.name,
                stderr = stderr.as_deref().unwrap_or(""),
                "MCP server connection lost"
            );
        });
    }

    async fn close_client(&self) {
        let client = self.lock().client.take();
        if let Some(client) = client {
            client.close().await;
        }
    }

    /// 主动断开；进行中的建连被作废。
    pub async fn disconnect(&self) -> McpServerStatus {
        let client = {
            let mut state = self.lock();
            state.generation += 1;
            if let Some(token) = state.connect_cancel.take() {
                token.cancel();
            }
            state.tools.clear();
            state.status = self.create_status(McpConnectionState::Disconnected);
            state.client.take()
        };
        if let Some(client) = client {
            client.close().await;
        }
        self.status()
    }

    /// 探活；对端回错误也算活着。超时后标记断开，下一次调用会重连。
    pub async fn ping(&self, timeout: Option<Duration>) -> bool {
        let (client, generation) = {
            let state = self.lock();
            match (&state.client, state.status.status) {
                (Some(client), McpConnectionState::Connected) => (client.clone(), state.generation),
                _ => return false,
            }
        };
        let requested = timeout.unwrap_or(Duration::from_millis(MCP_PING_TIMEOUT_MS));
        let budget = requested.min(Duration::from_millis(self.timeout_ms()));
        if client.ping(Some(budget)).await {
            return true;
        }
        let mut state = self.lock();
        if state.generation == generation {
            state.status = self
                .create_status(McpConnectionState::Disconnected)
                .with_failure(
                    "MCP server did not answer ping".to_string(),
                    McpFailureKind::UnexpectedDisconnect,
                );
        }
        false
    }

    /// `tools/list_changed` 之后重拉工具表；失败保留旧表，下次再试。
    pub async fn refresh_tools(&self) {
        let Some(client) = self.current_client().filter(|client| client.tools_stale()) else {
            return;
        };
        let timeout_ms = self.timeout_ms();
        let options = RequestOptions::with_timeout(
            Duration::from_millis(timeout_ms),
            format!(
                "MCP server {} tool listing timed out after {timeout_ms}ms",
                self.name
            ),
        );
        match client.list_tools(options).await {
            Ok(listed) => {
                let tools = self.normalize_tools(&listed);
                let mut state = self.lock();
                state.status.tool_count = tools.len();
                state.tools = tools;
            }
            Err(error) => {
                tracing::warn!(server = %self.name, %error, "MCP tool list refresh failed");
            }
        }
    }

    pub async fn call_tool(
        self: &Arc<Self>,
        request: McpCallRequest,
        options: McpCallOptions,
    ) -> Result<Value, McpError> {
        let timeout_ms = options.timeout_ms.unwrap_or(self.timeout_ms());
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let timeout_message = format!(
            "MCP tool {}/{} timed out after {timeout_ms}ms",
            self.name, request.tool_name
        );
        let client = self
            .resolve_connected(deadline, &timeout_message, &options)
            .await?;
        let first = self
            .call_on_client(&client, &request, deadline, &timeout_message, &options)
            .await;
        match first {
            Err(error @ McpError::Unauthorized { .. }) => {
                self.recover_authorization(error, &request, deadline, &timeout_message, &options)
                    .await
            }
            // 只有确定没发出去的请求才能重试：其余错误可能已经产生副作用
            Err(McpError::NotConnected) => {
                let this = self.clone();
                let reconnect = tokio::spawn(async move { this.reconnect_for_call().await });
                wait_within(
                    reconnect,
                    deadline,
                    &timeout_message,
                    options.cancel.as_ref(),
                    &options.cancel_message,
                )
                .await?
                .map_err(|_| McpError::NotConnected)?;
                let Some(revived) = self.current_client() else {
                    return Err(McpError::NotConnected);
                };
                self.call_on_client(&revived, &request, deadline, &timeout_message, &options)
                    .await
            }
            other => other,
        }
    }

    /// 运行期 token 过期或被撤销时，复用建连期的授权流程，成功后重放这次调用。
    async fn recover_authorization(
        self: &Arc<Self>,
        error: McpError,
        request: &McpCallRequest,
        deadline: Instant,
        timeout_message: &str,
        options: &McpCallOptions,
    ) -> Result<Value, McpError> {
        if oauth::runtime_for(&self.config, self.context.oauth.as_ref()).is_none() {
            return Err(error);
        }
        let this = self.clone();
        let reconnect = tokio::spawn(async move { this.connect().await });
        wait_within(
            reconnect,
            deadline,
            timeout_message,
            options.cancel.as_ref(),
            &options.cancel_message,
        )
        .await?
        .map_err(|_| error.clone())?;
        let Some(revived) = self.current_client() else {
            return Err(error);
        };
        self.call_on_client(&revived, request, deadline, timeout_message, options)
            .await
    }

    async fn reconnect_for_call(self: &Arc<Self>) {
        let _gate = self.connect_gate.lock().await;
        let stale = {
            let state = self.lock();
            state.status.status == McpConnectionState::Disconnected
                || state
                    .client
                    .as_ref()
                    .is_some_and(|client| client.is_closed())
        };
        if stale {
            self.connect_locked().await;
        }
    }

    async fn resolve_connected(
        self: &Arc<Self>,
        deadline: Instant,
        timeout_message: &str,
        options: &McpCallOptions,
    ) -> Result<Arc<McpClient>, McpError> {
        // 等共享的建连任务：底层任务不受调用方超时影响
        let cancel = options.cancel.as_ref();
        wait_within(
            self.connect_gate.lock(),
            deadline,
            timeout_message,
            cancel,
            &options.cancel_message,
        )
        .await
        .map(drop)?;
        if self.status().status == McpConnectionState::Disconnected {
            let this = self.clone();
            let reconnect = tokio::spawn(async move { this.reconnect_for_call().await });
            wait_within(
                reconnect,
                deadline,
                timeout_message,
                cancel,
                &options.cancel_message,
            )
            .await?
            .map_err(|e| McpError::Transport(e.to_string()))?;
        }
        self.current_client().ok_or_else(|| {
            McpError::Transport(format!("MCP server is not connected: {}", self.name))
        })
    }

    async fn call_on_client(
        &self,
        client: &McpClient,
        request: &McpCallRequest,
        deadline: Instant,
        timeout_message: &str,
        options: &McpCallOptions,
    ) -> Result<Value, McpError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(McpError::Timeout(timeout_message.to_string()));
        }
        let mut request_options = RequestOptions::with_timeout(remaining, timeout_message);
        request_options.cancel = options.cancel.clone();
        request_options.cancel_message = options.cancel_message.clone();
        request_options.on_progress = options.on_progress.clone();
        // 长任务只要持续上报就不会被超时打断；总时长由工具级 `_meta.timeoutMs` 约束
        request_options.reset_timeout_on_progress = true;
        client
            .call_tool(
                &request.tool_name,
                request.arguments.clone(),
                request.meta.clone(),
                request_options,
            )
            .await
    }

    pub async fn close(&self) {
        self.disconnect().await;
    }
}

struct ConnectedServer {
    client: Arc<McpClient>,
    tools: Vec<McpToolDescriptor>,
    negotiated: NegotiatedServer,
}

struct SettledConnect {
    status: McpServerStatus,
    superseded: Option<Arc<McpClient>>,
    live: Option<Arc<McpClient>>,
}

struct ConnectFailure {
    error: McpError,
    /// 失败阶段对应的兜底分类。
    stage_kind: McpFailureKind,
    stderr: Option<String>,
}

fn transport_name(entry: &McpServerEntry) -> &'static str {
    entry.transport().map_or("stdio", McpTransportKind::as_str)
}

fn requested_version(entry: &McpServerEntry) -> &'static str {
    if entry.protocol_version.as_deref() == Some(PINNED_PROTOCOL_VERSION) {
        PINNED_PROTOCOL_VERSION
    } else {
        LATEST_PROTOCOL_VERSION
    }
}

fn protocol_era(negotiated: &NegotiatedServer) -> &'static str {
    if negotiated.protocol_version == PINNED_PROTOCOL_VERSION {
        "modern"
    } else {
        "legacy"
    }
}

fn classify_failure(error: &McpError, stage_kind: McpFailureKind) -> McpFailureKind {
    match error {
        McpError::Negotiation(_) => McpFailureKind::ProtocolNegotiationFailed,
        McpError::Authorization(_) | McpError::Unauthorized { .. } => {
            McpFailureKind::OauthAuthorizationFailed
        }
        McpError::Timeout(_) if stage_kind != McpFailureKind::ToolListFailed => {
            McpFailureKind::ConnectionTimeout
        }
        _ => stage_kind,
    }
}

/// `{name: status}` 排序后的视图。
pub type McpStatusMap = BTreeMap<String, McpServerStatus>;

#[cfg(test)]
pub(crate) mod test_support {
    //! 内存 MCP server：帧走完整的 JSON 序列化，等同真实连接的 serde 路径。

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;

    use nocode_protocol::{Envelope, ErrorCode, Request, Response, RpcError};
    use serde_json::{json, Value};
    use tokio::sync::mpsc;

    use super::*;

    pub type Handler = Arc<dyn Fn(&Request) -> Reply + Send + Sync>;

    pub enum Reply {
        Result(Value),
        Error(ErrorCode, &'static str),
        /// 不回应。
        Silence,
        /// 回应前先写这些帧（通知、对端请求等）。
        After(Vec<Envelope>, Box<Reply>),
        /// 断开连接。
        Hangup,
    }

    pub fn wire(envelope: &Envelope) -> Envelope {
        let line = serde_json::to_string(envelope).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    pub fn default_reply(request: &Request) -> Reply {
        match request.method.as_str() {
            "initialize" => Reply::Result(json!({
                "protocolVersion": request.params["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock", "version": "0.0.1"},
                "instructions": "use wisely",
            })),
            "tools/list" => Reply::Result(json!({"tools": [{
                "name": "echo",
                "description": "Echo input",
                "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}},
            }]})),
            "tools/call" => Reply::Result(json!({
                "content": [{"type": "text", "text": format!("echo: {}", request.params["arguments"]["msg"].as_str().unwrap_or(""))}],
            })),
            "ping" => Reply::Result(json!({})),
            _ => Reply::Error(ErrorCode::MethodNotFound, "Method not found"),
        }
    }

    /// 内存连接：`sent` 收集发往 server 的帧。
    pub struct MockLink {
        outbound: mpsc::UnboundedSender<Envelope>,
        pub sent: Arc<StdMutex<Vec<Envelope>>>,
        closed: CancellationToken,
    }

    #[async_trait::async_trait]
    impl McpLink for MockLink {
        async fn send(&self, message: &Envelope) -> Result<(), McpError> {
            if self.closed.is_cancelled() {
                return Err(McpError::Transport("closed".to_string()));
            }
            let message = wire(message);
            self.sent.lock().unwrap().push(message.clone());
            let _ = self.outbound.send(message);
            Ok(())
        }

        async fn close(&self) {
            self.closed.cancel();
        }

        fn recent_stderr(&self) -> Option<String> {
            Some("mock stderr".to_string())
        }
    }

    /// 启动内存 server，返回连接与入站接收端。
    pub fn spawn_mock(handler: Handler) -> (Arc<MockLink>, mpsc::UnboundedReceiver<Envelope>) {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Envelope>();
        let (in_tx, in_rx) = mpsc::unbounded_channel::<Envelope>();
        let closed = CancellationToken::new();
        let link = Arc::new(MockLink {
            outbound: out_tx,
            sent: Arc::new(StdMutex::new(Vec::new())),
            closed: closed.clone(),
        });
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    message = out_rx.recv() => message,
                    () = closed.cancelled() => None,
                };
                let Some(message) = message else { return };
                let Envelope::Request(request) = message else {
                    continue;
                };
                let mut reply = handler(&request);
                loop {
                    match reply {
                        Reply::After(frames, next) => {
                            for frame in frames {
                                let _ = in_tx.send(wire(&frame));
                            }
                            reply = *next;
                        }
                        Reply::Result(result) => {
                            let response =
                                Envelope::Response(Response::ok(request.id.clone(), result));
                            let _ = in_tx.send(wire(&response));
                            break;
                        }
                        Reply::Error(code, message) => {
                            let response = Envelope::Response(Response::err(
                                request.id.clone(),
                                RpcError::new(code, message),
                            ));
                            let _ = in_tx.send(wire(&response));
                            break;
                        }
                        Reply::Silence => break,
                        Reply::Hangup => return,
                    }
                }
            }
        });
        (link, in_rx)
    }

    /// 每次 open 都起一个新的内存 server，并记录次数。
    pub struct MockFactory {
        pub handler: Handler,
        pub opens: AtomicUsize,
        pub links: StdMutex<Vec<Arc<MockLink>>>,
    }

    impl MockFactory {
        pub fn new(handler: Handler) -> Arc<Self> {
            Arc::new(Self {
                handler,
                opens: AtomicUsize::new(0),
                links: StdMutex::new(Vec::new()),
            })
        }

        pub fn open_count(&self) -> usize {
            self.opens.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl McpLinkFactory for MockFactory {
        async fn open(
            &self,
            _server: &str,
            _entry: &McpServerEntry,
            _context: &ConnectContext,
        ) -> Result<OpenedLink, McpError> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            let (link, incoming) = spawn_mock(self.handler.clone());
            self.links.lock().unwrap().push(link.clone());
            Ok(OpenedLink { link, incoming })
        }
    }

    pub fn stdio_entry() -> McpServerEntry {
        McpServerEntry {
            command: "mock".to_string(),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use nocode_protocol::ErrorCode;
    use serde_json::json;

    use super::test_support::*;
    use super::*;

    fn connection(
        handler: Handler,
        entry: McpServerEntry,
    ) -> (Arc<ServerConnection>, Arc<MockFactory>) {
        let factory = MockFactory::new(handler);
        let conn = ServerConnection::new("srv", entry, ConnectContext::default(), factory.clone());
        (conn, factory)
    }

    fn call(tool: &str) -> McpCallRequest {
        McpCallRequest {
            tool_name: tool.to_string(),
            arguments: json!({"msg": "hi"}),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn connects_and_decodes_tools_through_the_wire_format() {
        let (conn, _) = connection(Arc::new(default_reply), stdio_entry());
        let status = conn.connect().await;
        assert_eq!(status.status, McpConnectionState::Connected);
        assert_eq!(status.tool_count, 1);
        assert_eq!(status.protocol_era.as_deref(), Some("legacy"));
        let tools = conn.tools();
        assert_eq!(tools[0].name, "mcp__srv__echo");
        // 真实 serde 路径：schema 经过 Envelope 编解码后仍然完整
        assert_eq!(tools[0].input_schema["properties"]["msg"]["type"], "string");

        let result = conn
            .call_tool(call("echo"), McpCallOptions::default())
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], "echo: hi");
    }

    #[tokio::test]
    async fn disabled_servers_never_open_a_link() {
        let entry = McpServerEntry {
            enabled: Some(false),
            ..stdio_entry()
        };
        let (conn, factory) = connection(Arc::new(default_reply), entry);
        assert_eq!(conn.connect().await.status, McpConnectionState::Disabled);
        assert_eq!(factory.open_count(), 0);
    }

    #[tokio::test]
    async fn initialize_timeout_is_classified_and_uses_the_original_text() {
        let handler: Handler = Arc::new(|_| Reply::Silence);
        let entry = McpServerEntry {
            timeout_ms: Some(20),
            ..stdio_entry()
        };
        let (conn, _) = connection(handler, entry);
        let status = conn.connect().await;
        assert_eq!(status.status, McpConnectionState::Failed);
        assert_eq!(status.failure_kind, Some(McpFailureKind::ConnectionTimeout));
        assert_eq!(
            status.error.as_deref(),
            Some("MCP server srv connection timed out after 20ms")
        );
        assert_eq!(status.recent_stderr.as_deref(), Some("mock stderr"));
    }

    #[tokio::test]
    async fn tool_list_failure_keeps_its_kind_even_on_timeout() {
        let handler: Handler = Arc::new(|request| match request.method.as_str() {
            "tools/list" => Reply::Silence,
            _ => default_reply(request),
        });
        let entry = McpServerEntry {
            timeout_ms: Some(20),
            ..stdio_entry()
        };
        let (conn, _) = connection(handler, entry);
        let status = conn.connect().await;
        assert_eq!(status.failure_kind, Some(McpFailureKind::ToolListFailed));
        assert_eq!(
            status.error.as_deref(),
            Some("MCP server srv tool listing timed out after 20ms")
        );
    }

    #[tokio::test]
    async fn unsupported_protocol_version_is_a_negotiation_failure() {
        let handler: Handler = Arc::new(|request| match request.method.as_str() {
            "initialize" => {
                Reply::Result(json!({"protocolVersion": "1999-01-01", "capabilities": {}}))
            }
            _ => default_reply(request),
        });
        let (conn, _) = connection(handler, stdio_entry());
        let status = conn.connect().await;
        assert_eq!(
            status.failure_kind,
            Some(McpFailureKind::ProtocolNegotiationFailed)
        );
    }

    #[tokio::test]
    async fn pinned_version_requires_the_same_answer() {
        let entry = McpServerEntry {
            protocol_version: Some("2026-07-28".to_string()),
            ..stdio_entry()
        };
        let (conn, _) = connection(Arc::new(default_reply), entry.clone());
        let status = conn.connect().await;
        assert_eq!(status.status, McpConnectionState::Connected);
        assert_eq!(status.protocol_era.as_deref(), Some("modern"));

        let downgrade: Handler = Arc::new(|request| match request.method.as_str() {
            "initialize" => {
                Reply::Result(json!({"protocolVersion": "2025-06-18", "capabilities": {}}))
            }
            _ => default_reply(request),
        });
        let (conn, _) = connection(downgrade, entry);
        assert_eq!(
            conn.connect().await.failure_kind,
            Some(McpFailureKind::ProtocolNegotiationFailed)
        );
    }

    #[tokio::test]
    async fn unexpected_disconnect_is_reported_and_the_next_call_reconnects() {
        let hung_up = Arc::new(AtomicBool::new(false));
        let flag = hung_up.clone();
        let handler: Handler = Arc::new(move |request| match request.method.as_str() {
            "ping" if !flag.swap(true, Ordering::SeqCst) => Reply::Hangup,
            _ => default_reply(request),
        });
        let (conn, factory) = connection(handler, stdio_entry());
        conn.connect().await;

        // server 退出：通道关闭后状态变为 disconnected
        let link = factory.links.lock().unwrap()[0].clone();
        link.close().await;
        drop(link);
        factory.links.lock().unwrap().clear();
        tokio::time::timeout(Duration::from_secs(2), async {
            while conn.status().status != McpConnectionState::Disconnected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let status = conn.status();
        assert_eq!(
            status.failure_kind,
            Some(McpFailureKind::UnexpectedDisconnect)
        );
        assert_eq!(
            status.error.as_deref(),
            Some("MCP server connection closed unexpectedly")
        );
        assert_eq!(status.recent_stderr.as_deref(), Some("mock stderr"));

        let result = conn
            .call_tool(call("echo"), McpCallOptions::default())
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], "echo: hi");
        assert_eq!(factory.open_count(), 2);
        assert_eq!(conn.status().status, McpConnectionState::Connected);
    }

    #[tokio::test]
    async fn in_flight_call_is_not_replayed_after_the_connection_dies() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let handler: Handler = Arc::new(move |request| match request.method.as_str() {
            "tools/call" => {
                counter.fetch_add(1, Ordering::SeqCst);
                Reply::Silence
            }
            _ => default_reply(request),
        });
        let (conn, factory) = connection(handler, stdio_entry());
        conn.connect().await;
        let caller = conn.clone();
        let task = tokio::spawn(async move {
            caller
                .call_tool(call("echo"), McpCallOptions::default())
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        factory.links.lock().unwrap()[0].close().await;
        factory.links.lock().unwrap().clear();
        let error = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(matches!(error, McpError::Closed), "{error}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a call that may have run is not retried"
        );
    }

    #[tokio::test]
    async fn tool_timeout_names_the_server_and_tool() {
        let handler: Handler = Arc::new(|request| match request.method.as_str() {
            "tools/call" => Reply::Silence,
            _ => default_reply(request),
        });
        let (conn, _) = connection(handler, stdio_entry());
        conn.connect().await;
        let options = McpCallOptions {
            timeout_ms: Some(20),
            ..Default::default()
        };
        let error = conn.call_tool(call("echo"), options).await.unwrap_err();
        assert_eq!(error.to_string(), "MCP tool srv/echo timed out after 20ms");
        assert!(matches!(error, McpError::Timeout(_)));
    }

    #[tokio::test]
    async fn ping_treats_peer_errors_as_alive_and_silence_as_dead() {
        let handler: Handler = Arc::new(|request| match request.method.as_str() {
            "ping" => Reply::Error(ErrorCode::MethodNotFound, "Method not found"),
            _ => default_reply(request),
        });
        let (conn, _) = connection(handler, stdio_entry());
        conn.connect().await;
        assert!(conn.ping(None).await);

        let handler: Handler = Arc::new(|request| match request.method.as_str() {
            "ping" => Reply::Silence,
            _ => default_reply(request),
        });
        let (conn, _) = connection(handler, stdio_entry());
        conn.connect().await;
        assert!(!conn.ping(Some(Duration::from_millis(20))).await);
        let status = conn.status();
        assert_eq!(status.status, McpConnectionState::Disconnected);
        assert_eq!(
            status.error.as_deref(),
            Some("MCP server did not answer ping")
        );
    }

    #[tokio::test]
    async fn stale_tool_list_is_refetched_after_list_changed() {
        let changed = Arc::new(AtomicBool::new(false));
        let flag = changed.clone();
        let handler: Handler = Arc::new(move |request| match request.method.as_str() {
            "tools/list" if flag.load(Ordering::SeqCst) => {
                Reply::Result(json!({"tools": [{"name": "one"}, {"name": "two"}]}))
            }
            "tools/call" => {
                flag.store(true, Ordering::SeqCst);
                Reply::After(
                    vec![Envelope::notification(
                        "notifications/tools/list_changed",
                        json!({}),
                    )],
                    Box::new(Reply::Result(json!({"content": []}))),
                )
            }
            _ => default_reply(request),
        });
        let (conn, _) = connection(handler, stdio_entry());
        conn.connect().await;
        assert_eq!(conn.tools().len(), 1);
        conn.call_tool(call("echo"), McpCallOptions::default())
            .await
            .unwrap();
        conn.refresh_tools().await;
        assert_eq!(conn.tools().len(), 2);
        assert_eq!(conn.status().tool_count, 2);
    }

    #[tokio::test]
    async fn explicit_disconnect_does_not_auto_reconnect_while_connecting() {
        let handler: Handler = Arc::new(|_| Reply::Silence);
        let (conn, _) = connection(handler, stdio_entry());
        let connecting = conn.clone();
        let task = tokio::spawn(async move { connecting.connect().await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while conn.status().status != McpConnectionState::Connecting {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        conn.disconnect().await;
        let status = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.status, McpConnectionState::Disconnected);
    }
}
