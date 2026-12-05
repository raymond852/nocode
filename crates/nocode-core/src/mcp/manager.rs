//! 一个运行实例看到的全部 MCP server（对齐原版的 session lease + 信任门）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use nocode_providers::config::{McpServerEntry, McpTransportKind};
use serde_json::Value;

use super::connection::{
    McpCallOptions, McpCallRequest, McpConnectionState, McpServerStatus, McpStatusMap,
    ServerConnection,
};
use super::descriptor::McpToolDescriptor;
use super::pool::{AcquireRequest, McpPool, McpPoolOptions};
use super::trust::{
    WorkspaceMcpTrust, WorkspaceMcpTrustReview, WORKSPACE_MCP_DECLARATION_CHANGED,
    WORKSPACE_MCP_PENDING_TRUST, WORKSPACE_MCP_TRUST_UNAVAILABLE,
};
use super::McpError;
use crate::config::{LoadedConfig, McpServerSource, NetworkConfig};

#[derive(Clone, Default)]
pub struct McpManagerOptions {
    /// 共享连接池；缺省自建一个。
    pub pool: Option<Arc<McpPool>>,
    pub working_directory: Option<PathBuf>,
    /// 工作区身份，缺省用工作目录。
    pub workspace_identity: Option<String>,
    pub network: NetworkConfig,
}

struct ConfiguredServer {
    config: McpServerEntry,
    source: Option<McpServerSource>,
}

struct Lease {
    key: String,
    connection: Arc<ServerConnection>,
}

pub struct McpManager {
    pool: Arc<McpPool>,
    lease_id: u64,
    working_directory: Option<PathBuf>,
    workspace_identity: Option<String>,
    network: NetworkConfig,
    trust: StdMutex<Option<WorkspaceMcpTrust>>,
    configured: StdMutex<BTreeMap<String, ConfiguredServer>>,
    /// 被信任门拦下的 server。
    blocked: StdMutex<BTreeMap<String, McpServerStatus>>,
    leased: StdMutex<BTreeMap<String, Lease>>,
    closed: AtomicBool,
}

fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// 无人完成浏览器授权时，会话启动只等这么久（原版同值），否则模型请求迟迟发不出去。
/// 授权地址由 `/mcp` 展示。
const SESSION_AUTHORIZATION_WAIT: Duration = Duration::from_secs(15);

fn transport_name(entry: &McpServerEntry) -> &'static str {
    entry.transport().map_or("stdio", McpTransportKind::as_str)
}

/// 工作区声明的状态总带审阅内容，已批准的才有地方撤销（对齐原版 `withReviews`）。
fn with_review(mut status: McpServerStatus, review: &WorkspaceMcpTrustReview) -> McpServerStatus {
    if !review.configured_enabled {
        status.status = McpConnectionState::Disabled;
        status.tool_count = 0;
    } else if !review.trusted {
        status.status = McpConnectionState::Untrusted;
        status.tool_count = 0;
    }
    status.workspace_trust = serde_json::to_value(review).ok();
    status
}

impl McpManager {
    pub fn new(options: McpManagerOptions) -> Arc<Self> {
        let pool = options
            .pool
            .unwrap_or_else(|| McpPool::new(McpPoolOptions::default()));
        Arc::new(Self {
            lease_id: pool.next_lease_id(),
            pool,
            working_directory: options.working_directory,
            workspace_identity: options.workspace_identity,
            network: options.network,
            trust: StdMutex::new(None),
            configured: StdMutex::new(BTreeMap::new()),
            blocked: StdMutex::new(BTreeMap::new()),
            leased: StdMutex::new(BTreeMap::new()),
            closed: AtomicBool::new(false),
        })
    }

    /// 按加载好的配置建立：来源决定是否过信任门。`features.mcp=false` 时没有任何 server。
    pub fn from_config(
        config: &LoadedConfig,
        working_directory: &Path,
        pool: Option<Arc<McpPool>>,
    ) -> Arc<Self> {
        let manager = Self::new(McpManagerOptions {
            pool,
            working_directory: Some(working_directory.to_path_buf()),
            workspace_identity: None,
            network: config.network.clone(),
        });
        manager.configure(config);
        manager
    }

    /// 换一份配置；不再声明的 server 在下一次 [`Self::connect_configured`] 释放。
    pub fn configure(&self, config: &LoadedConfig) {
        if !config.features.mcp {
            lock(&self.configured).clear();
            lock(&self.blocked).clear();
            return;
        }
        let working_directory = self.working_directory.clone().unwrap_or_default();
        let trust = WorkspaceMcpTrust::discover(
            config,
            &working_directory,
            self.workspace_identity.as_deref(),
        );
        *lock(&self.trust) = Some(trust);
        let mut configured = lock(&self.configured);
        configured.clear();
        for (name, entry) in &config.mcp.servers {
            configured.insert(
                name.clone(),
                ConfiguredServer {
                    config: entry.clone(),
                    source: config.mcp_sources.get(name).copied(),
                },
            );
        }
        lock(&self.blocked).retain(|name, _| configured.contains_key(name));
    }

    /// 无配置来源的声明（`config.toml`）：不经信任门。
    #[cfg(test)]
    pub fn configure_entries(&self, servers: &BTreeMap<String, McpServerEntry>) {
        let mut configured = lock(&self.configured);
        configured.clear();
        for (name, entry) in servers {
            configured.insert(
                name.clone(),
                ConfiguredServer {
                    config: entry.clone(),
                    source: Some(McpServerSource::User),
                },
            );
        }
    }

    /// 当前的信任视图（审阅与授权用）。
    pub fn trust(&self) -> Option<WorkspaceMcpTrust> {
        lock(&self.trust).clone()
    }

    /// 设置页的批准入口（对齐原版 `setWorkspaceMcpTrust`）。`config` 是现读的配置，
    /// `declaration_digest` 是用户看到的审阅摘要：声明变过就拒绝，批准的一定是看过的那份。
    /// 决定在下一次连接准入时生效。失败时返回原版的 reasonCode。
    pub fn decide_trust(
        &self,
        config: &LoadedConfig,
        name: &str,
        declaration_digest: &str,
        trusted: bool,
    ) -> Result<(), String> {
        self.configure(config);
        let unavailable = || WORKSPACE_MCP_TRUST_UNAVAILABLE.to_string();
        let trust = self.trust().ok_or_else(unavailable)?;
        trust
            .decide(name, declaration_digest, trusted)
            .map_err(|error| {
                if error == WORKSPACE_MCP_DECLARATION_CHANGED {
                    error
                } else {
                    unavailable()
                }
            })
    }

    pub fn server_names(&self) -> Vec<String> {
        lock(&self.configured).keys().cloned().collect()
    }

    fn blocked_status(&self, name: &str, config: &McpServerEntry) -> McpServerStatus {
        let state = if config.is_enabled() {
            McpConnectionState::Untrusted
        } else {
            McpConnectionState::Disabled
        };
        let mut status = McpServerStatus::new(state, transport_name(config));
        if let Some(trust) = lock(&self.trust).as_ref() {
            status.workspace_trust = trust
                .inspect()
                .get(name)
                .and_then(|review| serde_json::to_value(review).ok());
        }
        status
    }

    /// 准入判定；未通过时记录拦截状态。
    fn admit(&self, name: &str, config: &McpServerEntry, source: Option<McpServerSource>) -> bool {
        let allowed = config.is_enabled()
            && lock(&self.trust)
                .as_ref()
                .is_none_or(|trust| trust.allows(name, source));
        if allowed {
            lock(&self.blocked).remove(name);
        } else {
            let status = self.blocked_status(name, config);
            lock(&self.blocked).insert(name.to_string(), status);
        }
        allowed
    }

    /// 连接一个已配置的 server。未通过准入时返回拦截状态，不算错误。
    /// 连接一个 server。需要 OAuth 时一拿到授权地址就返回，授权在后台继续。
    pub async fn connect_server(&self, name: &str) -> Result<McpServerStatus, String> {
        self.connect_server_within(name, Duration::ZERO).await
    }

    /// 同 [`Self::connect_server`]，但愿意为 OAuth 授权多等 `authorization_wait`。
    pub async fn connect_server_within(
        &self,
        name: &str,
        authorization_wait: Duration,
    ) -> Result<McpServerStatus, String> {
        let (config, source) = {
            let configured = lock(&self.configured);
            let server = configured
                .get(name)
                .ok_or_else(|| format!("MCP server is not configured: {name}"))?;
            (server.config.clone(), server.source)
        };
        if !self.admit(name, &config, source) {
            self.release(name, false).await;
            return Ok(lock(&self.blocked)[name].clone());
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err("MCP session lease is closed".to_string());
        }
        let workspace_key = self.workspace_identity.clone().or_else(|| {
            self.working_directory
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
        });
        let (key, connection) = self.pool.acquire(&AcquireRequest {
            server_name: name,
            config: &config,
            lease_id: self.lease_id,
            working_directory: self.working_directory.as_deref(),
            workspace_key: workspace_key.as_deref(),
            network: &self.network,
        })?;
        let previous = lock(&self.leased).insert(
            name.to_string(),
            Lease {
                key: key.clone(),
                connection: connection.clone(),
            },
        );
        if let Some(previous) = previous.filter(|lease| lease.key != key) {
            self.pool.release(&previous.key, self.lease_id, false).await;
        }
        Ok(connection.settle_connected(authorization_wait).await)
    }

    /// 并发连接全部配置的 server，一个慢 server 不拖累其它。
    pub async fn connect_configured(&self) -> McpStatusMap {
        let names = self.server_names();
        let dropped: Vec<String> = lock(&self.leased)
            .keys()
            .filter(|name| !names.contains(name))
            .cloned()
            .collect();
        for name in dropped {
            self.release(&name, false).await;
        }
        let results = futures::future::join_all(
            names
                .iter()
                .map(|name| self.connect_server_within(name, SESSION_AUTHORIZATION_WAIT)),
        )
        .await;
        for (name, result) in names.iter().zip(results) {
            if let Err(error) = result {
                tracing::warn!(server = %name, %error, "MCP server connect failed");
            }
        }
        self.status()
    }

    async fn release(&self, name: &str, immediate: bool) {
        let lease = lock(&self.leased).remove(name);
        if let Some(lease) = lease {
            self.pool
                .release(&lease.key, self.lease_id, immediate)
                .await;
        }
    }

    /// 断开：释放本实例的租约。没有连接时返回 `None`。
    pub async fn disconnect_server(&self, name: &str) -> Option<McpServerStatus> {
        let lease = lock(&self.leased).remove(name)?;
        let mut status = lease.connection.status();
        self.pool.release(&lease.key, self.lease_id, false).await;
        status.status = McpConnectionState::Disconnected;
        status.tool_count = 0;
        status.updated_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        Some(status)
    }

    pub fn status(&self) -> McpStatusMap {
        // 审阅内容每次现读信任文件，放在拿锁之前
        let reviews = self
            .trust()
            .map(|trust| trust.inspect())
            .unwrap_or_default();
        let configured = lock(&self.configured);
        let blocked = lock(&self.blocked);
        let leased = lock(&self.leased);
        configured
            .iter()
            .map(|(name, server)| {
                let status = if let Some(status) = blocked.get(name) {
                    status.clone()
                } else if let Some(lease) = leased.get(name) {
                    lease.connection.status()
                } else {
                    McpServerStatus::new(
                        McpConnectionState::Disconnected,
                        transport_name(&server.config),
                    )
                };
                let status = match reviews.get(name) {
                    Some(review) if server.source == Some(McpServerSource::Project) => {
                        with_review(status, review)
                    }
                    _ => status,
                };
                (name.clone(), status)
            })
            .collect()
    }

    fn leased_connections(&self) -> Vec<Arc<ServerConnection>> {
        let blocked = lock(&self.blocked);
        lock(&self.leased)
            .iter()
            .filter(|(name, _)| !blocked.contains_key(*name))
            .map(|(_, lease)| lease.connection.clone())
            .collect()
    }

    /// 全部工具；收到 `tools/list_changed` 的 server 在这里重拉。
    /// 运行时只在回合开始前调用，回合内工具表不变。
    pub async fn list_tools(&self) -> Vec<McpToolDescriptor> {
        let connections = self.leased_connections();
        futures::future::join_all(connections.iter().map(|c| c.refresh_tools())).await;
        connections.iter().flat_map(|c| c.tools()).collect()
    }

    /// 服务设置页刷新：连接已死时原地重连。
    pub async fn revalidate_server(&self, name: &str) -> Option<McpServerStatus> {
        let connection = lock(&self.leased)
            .get(name)
            .map(|lease| lease.connection.clone())?;
        let status = connection.status();
        match status.status {
            McpConnectionState::Connecting
            | McpConnectionState::Disabled
            | McpConnectionState::Untrusted => return Some(status),
            McpConnectionState::Connected if connection.ping(None).await => {
                return Some(connection.status());
            }
            _ => {}
        }
        Some(connection.connect().await)
    }

    pub async fn call_tool(
        &self,
        server: &str,
        request: McpCallRequest,
        options: McpCallOptions,
    ) -> Result<Value, McpError> {
        if !lock(&self.configured).contains_key(server) || lock(&self.blocked).contains_key(server)
        {
            return Err(McpError::Trust(WORKSPACE_MCP_PENDING_TRUST.to_string()));
        }
        let connection = lock(&self.leased)
            .get(server)
            .map(|lease| lease.connection.clone())
            .ok_or_else(|| {
                McpError::Transport(format!(
                    "MCP server is not leased by this session: {server}"
                ))
            })?;
        connection.call_tool(request, options).await
    }

    /// 关闭本实例的租约；session 隔离的连接立即关闭。
    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let leases: Vec<Lease> = std::mem::take(&mut *lock(&self.leased))
            .into_values()
            .collect();
        futures::future::join_all(
            leases
                .iter()
                .map(|lease| self.pool.release(&lease.key, self.lease_id, true)),
        )
        .await;
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        let leases = std::mem::take(&mut *lock(&self.leased));
        for lease in leases.into_values() {
            self.pool.release_detached(lease.key, self.lease_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use nocode_tools::{Tool, ToolContext};
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::super::adapter::{select_tools, McpToolAdapter};
    use super::super::connection::test_support::*;
    use super::super::pool::McpPoolOptions;
    use super::*;
    use crate::config::{load, ConfigLoadOptions};

    fn pool_with(handler: Handler) -> (Arc<McpPool>, Arc<MockFactory>) {
        let factory = MockFactory::new(handler);
        let pool = McpPool::new(McpPoolOptions {
            idle_grace: Some(Duration::from_secs(30)),
            factory: Some(factory.clone()),
            ..Default::default()
        });
        (pool, factory)
    }

    fn entries() -> BTreeMap<String, McpServerEntry> {
        BTreeMap::from([
            ("a".to_string(), stdio_entry()),
            (
                "off".to_string(),
                McpServerEntry {
                    enabled: Some(false),
                    ..stdio_entry()
                },
            ),
        ])
    }

    fn manager(pool: Arc<McpPool>) -> Arc<McpManager> {
        let manager = McpManager::new(McpManagerOptions {
            pool: Some(pool),
            ..Default::default()
        });
        manager.configure_entries(&entries());
        manager
    }

    #[tokio::test]
    async fn connects_all_and_reports_statuses_sorted() {
        let (pool, factory) = pool_with(Arc::new(default_reply));
        let manager = manager(pool);
        let statuses = manager.connect_configured().await;
        assert_eq!(statuses["a"].status, McpConnectionState::Connected);
        assert_eq!(statuses["off"].status, McpConnectionState::Disabled);
        assert_eq!(factory.open_count(), 1);
        let tools = manager.list_tools().await;
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "mcp__a__echo");
    }

    #[tokio::test]
    async fn disconnect_releases_and_calls_fail_until_reconnected() {
        let (pool, _) = pool_with(Arc::new(default_reply));
        let manager = manager(pool);
        manager.connect_configured().await;
        let status = manager.disconnect_server("a").await.unwrap();
        assert_eq!(status.status, McpConnectionState::Disconnected);
        assert_eq!(status.tool_count, 0);
        assert!(manager.disconnect_server("a").await.is_none());
        assert_eq!(
            manager.status()["a"].status,
            McpConnectionState::Disconnected
        );

        let request = McpCallRequest {
            tool_name: "echo".to_string(),
            ..Default::default()
        };
        let error = manager
            .call_tool("a", request.clone(), McpCallOptions::default())
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "MCP server is not leased by this session: a"
        );

        // 宽限期内重连复用同一连接
        let status = manager.connect_server("a").await.unwrap();
        assert_eq!(status.status, McpConnectionState::Connected);
        manager
            .call_tool("a", request, McpCallOptions::default())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn unknown_servers_are_rejected() {
        let (pool, _) = pool_with(Arc::new(default_reply));
        let manager = manager(pool);
        assert_eq!(
            manager.connect_server("nope").await.unwrap_err(),
            "MCP server is not configured: nope"
        );
        let error = manager
            .call_tool("nope", McpCallRequest::default(), McpCallOptions::default())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), WORKSPACE_MCP_PENDING_TRUST);
    }

    #[tokio::test]
    async fn untrusted_workspace_servers_stay_blocked_until_granted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cwd = root.join("p");
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        std::fs::write(
            cwd.join("nocode.json"),
            r#"{"mcp":{"servers":{"local":{"command":"x"}}}}"#,
        )
        .unwrap();
        let user = root.join("user.json");
        std::fs::write(
            &user,
            json!({"storage": {"dir": root.join("s").to_string_lossy()}}).to_string(),
        )
        .unwrap();
        let config = load(&ConfigLoadOptions {
            working_directory: Some(cwd.clone()),
            user_config_path: Some(user),
            env: Some(BTreeMap::new()),
            ..Default::default()
        });
        let (pool, factory) = pool_with(Arc::new(default_reply));
        let manager = McpManager::from_config(&config, &cwd, Some(pool));

        let statuses = manager.connect_configured().await;
        assert_eq!(statuses["local"].status, McpConnectionState::Untrusted);
        assert!(statuses["local"].workspace_trust.is_some());
        assert_eq!(factory.open_count(), 0, "no process before the grant");
        assert!(manager.list_tools().await.is_empty());
        let error = manager
            .call_tool(
                "local",
                McpCallRequest::default(),
                McpCallOptions::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "workspace_mcp_pending_trust");

        let trust = manager.trust().unwrap();
        let digest = trust.inspect()["local"].declaration_digest.clone();
        trust.decide("local", &digest, true).unwrap();
        assert_eq!(
            manager.connect_server("local").await.unwrap().status,
            McpConnectionState::Connected
        );
        assert_eq!(manager.list_tools().await.len(), 1);
    }

    /// 工作区声明一个 server 的配置；存储根在临时目录里，碰不到真实信任文件。
    fn workspace_config(root: &Path, cwd: &Path, command: &str) -> LoadedConfig {
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        std::fs::write(
            cwd.join("nocode.json"),
            json!({"mcp": {"servers": {"local": {"command": command}}}}).to_string(),
        )
        .unwrap();
        let user = root.join("user.json");
        std::fs::write(
            &user,
            json!({"storage": {"dir": root.join("s").to_string_lossy()}}).to_string(),
        )
        .unwrap();
        load(&ConfigLoadOptions {
            working_directory: Some(cwd.to_path_buf()),
            user_config_path: Some(user),
            env: Some(BTreeMap::new()),
            ..Default::default()
        })
    }

    fn reviewed_digest(status: &McpServerStatus) -> String {
        status.workspace_trust.as_ref().unwrap()["declarationDigest"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn a_trust_decision_binds_to_the_reviewed_declaration() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cwd = root.join("p");
        let config = workspace_config(&root, &cwd, "x");
        let (pool, factory) = pool_with(Arc::new(default_reply));
        let manager = McpManager::from_config(&config, &cwd, Some(pool));
        let statuses = manager.connect_configured().await;
        let reviewed = reviewed_digest(&statuses["local"]);

        // 用户看完审阅内容后声明被改了：批准不能落到新声明上
        let changed = workspace_config(&root, &cwd, "y");
        assert_eq!(
            manager
                .decide_trust(&changed, "local", &reviewed, true)
                .unwrap_err(),
            WORKSPACE_MCP_DECLARATION_CHANGED
        );
        assert_eq!(
            manager.connect_server("local").await.unwrap().status,
            McpConnectionState::Untrusted
        );
        assert_eq!(factory.open_count(), 0, "没批准就没有进程");

        let digest = reviewed_digest(&manager.status()["local"]);
        assert_ne!(digest, reviewed);
        manager
            .decide_trust(&changed, "local", &digest, true)
            .unwrap();
        assert_eq!(
            manager.connect_server("local").await.unwrap().status,
            McpConnectionState::Connected
        );

        // 已批准的声明也要带审阅内容，设置页才有地方撤销
        let trusted = manager.status();
        assert_eq!(trusted["local"].status, McpConnectionState::Connected);
        assert_eq!(
            trusted["local"].workspace_trust.as_ref().unwrap()["trusted"],
            json!(true)
        );

        // 撤销立刻反映在状态上，下一次连接准入时才断开
        manager
            .decide_trust(&changed, "local", &digest, false)
            .unwrap();
        assert_eq!(
            manager.status()["local"].status,
            McpConnectionState::Untrusted
        );
        assert_eq!(manager.status()["local"].tool_count, 0);
        assert_eq!(
            manager.connect_server("local").await.unwrap().status,
            McpConnectionState::Untrusted
        );
        assert!(manager.list_tools().await.is_empty());
    }

    #[tokio::test]
    async fn a_trust_store_failure_reports_the_original_reason_code() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cwd = root.join("p");
        let config = workspace_config(&root, &cwd, "x");
        let (pool, _) = pool_with(Arc::new(default_reply));
        let manager = McpManager::from_config(&config, &cwd, Some(pool));
        let digest = reviewed_digest(&manager.status()["local"]);

        // 存储根是个文件：信任文件写不进去
        std::fs::write(root.join("s"), "not a directory").unwrap();
        assert_eq!(
            manager
                .decide_trust(&config, "local", &digest, true)
                .unwrap_err(),
            WORKSPACE_MCP_TRUST_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn a_user_server_shadowing_a_workspace_name_needs_no_review() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cwd = root.join("p");
        workspace_config(&root, &cwd, "x");
        let user = root.join("user.json");
        std::fs::write(
            &user,
            json!({
                "storage": {"dir": root.join("s").to_string_lossy()},
                "mcp": {"servers": {"local": {"command": "mine"}}},
            })
            .to_string(),
        )
        .unwrap();
        let config = load(&ConfigLoadOptions {
            working_directory: Some(cwd.clone()),
            user_config_path: Some(user),
            env: Some(BTreeMap::new()),
            ..Default::default()
        });
        let (pool, _) = pool_with(Arc::new(default_reply));
        let manager = McpManager::from_config(&config, &cwd, Some(pool));

        let statuses = manager.connect_configured().await;
        assert_eq!(statuses["local"].status, McpConnectionState::Connected);
        assert!(statuses["local"].workspace_trust.is_none());
    }

    #[tokio::test]
    async fn features_mcp_false_configures_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let user = root.join("user.json");
        std::fs::write(
            &user,
            r#"{"features":{"mcp":false},"mcp":{"servers":{"a":{"command":"x"}}}}"#,
        )
        .unwrap();
        let config = load(&ConfigLoadOptions {
            working_directory: Some(root.clone()),
            user_config_path: Some(user),
            env: Some(BTreeMap::new()),
            ..Default::default()
        });
        let manager = McpManager::from_config(&config, &root, None);
        assert!(manager.server_names().is_empty());
    }

    #[tokio::test]
    async fn adapter_runs_tools_and_applies_semantics() {
        let handler: Handler = Arc::new(|request| match request.method.as_str() {
            "tools/list" => Reply::Result(json!({"tools": [
                {"name": "read", "annotations": {"readOnlyHint": true}, "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}}},
                {"name": "drop", "annotations": {"destructiveHint": true}},
                {"name": "plain"},
            ]})),
            "tools/call" => match request.params["name"].as_str() {
                Some("drop") => Reply::Result(
                    json!({"content": [{"type": "text", "text": "no"}], "isError": true}),
                ),
                _ => {
                    assert_eq!(request.params["_meta"]["session_id"], "sess-1");
                    assert_eq!(
                        request.params["_meta"]["com.nocode/request-context"]["runtime_scope"],
                        "main"
                    );
                    Reply::Result(json!({"content": [
                        {"type": "text", "text": "ok"},
                        {"type": "image", "data": "QUJD", "mimeType": "image/png"},
                    ]}))
                }
            },
            _ => default_reply(request),
        });
        let (pool, _) = pool_with(handler);
        let manager = manager(pool);
        manager.connect_configured().await;
        let tools = select_tools(manager.list_tools().await, None, &[]);
        let adapters: Vec<McpToolAdapter> = tools
            .into_iter()
            .map(|tool| McpToolAdapter::new(manager.clone(), tool))
            .collect();
        let by_name = |name: &str| {
            adapters
                .iter()
                .find(|a| a.name() == format!("mcp__a__{name}"))
                .unwrap()
        };

        let ctx = ToolContext::with_workspace("/w", "/w")
            .for_turn(CancellationToken::new(), Some("sess-1".to_string()));
        let read = by_name("read");
        assert_eq!(read.name(), "mcp__a__read");
        assert_eq!(read.input_schema()["properties"]["q"]["type"], "string");
        assert!(read.concurrency_safe(&json!({})));
        assert_eq!(read.permission(), nocode_tools::PermissionKind::Execute);
        let outcome = read.execute(&json!({"q": "x"}), &ctx).await;
        assert!(outcome.ok);
        assert_eq!(outcome.output, "ok");
        assert_eq!(outcome.images.len(), 1);

        let drop_tool = by_name("drop");
        assert!(!drop_tool.concurrency_safe(&json!({})));
        let outcome = drop_tool.execute(&json!({}), &ctx).await;
        assert!(!outcome.ok);
        assert_eq!(outcome.output, "MCP tool returned an error:\nno");
    }

    #[tokio::test]
    async fn cancelled_turn_stops_the_call_with_the_original_text() {
        let handler: Handler = Arc::new(|request| match request.method.as_str() {
            "tools/call" => Reply::Silence,
            _ => default_reply(request),
        });
        let (pool, factory) = pool_with(handler);
        let manager = manager(pool);
        manager.connect_configured().await;
        let tool = manager.list_tools().await.remove(0);
        let adapter = McpToolAdapter::new(manager.clone(), tool);
        let cancel = CancellationToken::new();
        let ctx = ToolContext::with_workspace("/w", "/w").for_turn(cancel.clone(), None);
        let run = tokio::spawn(async move { adapter.execute(&json!({}), &ctx).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .unwrap()
            .unwrap();
        assert!(!outcome.ok);
        assert_eq!(outcome.output, "MCP tool mcp__a__echo was cancelled");
        tokio::time::sleep(Duration::from_millis(20)).await;
        let sent = factory.links.lock().unwrap()[0]
            .sent
            .lock()
            .unwrap()
            .clone();
        assert!(sent.iter().any(|message| matches!(
            message,
            nocode_protocol::Envelope::Notification(n) if n.method == "notifications/cancelled"
        )));
    }
}
