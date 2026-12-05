//! MCP 连接池（对齐原版 `adapters/src/mcp/pool.ts`）。
//!
//! 连接归池所有，运行实例持有租约。`session` 隔离的连接只属于一个租约；`workspace`
//! 隔离的无状态 server 在同一工作区内共享。最后一个租约释放后等待宽限期再关闭，
//! 这样切换模型重建 agent 不会重启 server。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, Weak};
use std::time::Duration;

use nocode_providers::config::McpServerEntry;
use tokio::task::JoinHandle;

use super::connection::{ConnectContext, DefaultLinkFactory, McpLinkFactory, ServerConnection};
use super::oauth::McpOAuthRuntime;
use crate::config::NetworkConfig;

const DEFAULT_IDLE_GRACE: Duration = Duration::from_millis(30_000);

#[derive(Clone, Default)]
pub struct McpPoolOptions {
    /// 缺省 30 秒；0 表示释放即关。
    pub idle_grace: Option<Duration>,
    pub oauth: Option<Arc<McpOAuthRuntime>>,
    pub factory: Option<Arc<dyn McpLinkFactory>>,
}

struct PoolEntry {
    connection: Arc<ServerConnection>,
    refs: HashSet<u64>,
    session_isolated: bool,
    close_timer: Option<JoinHandle<()>>,
}

pub struct McpPool {
    entries: StdMutex<HashMap<String, PoolEntry>>,
    idle_grace: Duration,
    closed: AtomicBool,
    lease_sequence: AtomicU64,
    oauth: Option<Arc<McpOAuthRuntime>>,
    factory: Arc<dyn McpLinkFactory>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpPoolStats {
    pub active_connections: usize,
    pub pending_close_connections: usize,
}

/// 一次 acquire 的条件。
pub struct AcquireRequest<'a> {
    pub server_name: &'a str,
    pub config: &'a McpServerEntry,
    pub lease_id: u64,
    pub working_directory: Option<&'a std::path::Path>,
    /// 工作区身份：`workspace` 隔离的共享范围。
    pub workspace_key: Option<&'a str>,
    pub network: &'a NetworkConfig,
}

impl McpPool {
    pub fn new(options: McpPoolOptions) -> Arc<Self> {
        Arc::new(Self {
            entries: StdMutex::new(HashMap::new()),
            idle_grace: options.idle_grace.unwrap_or(DEFAULT_IDLE_GRACE),
            closed: AtomicBool::new(false),
            lease_sequence: AtomicU64::new(0),
            oauth: options.oauth,
            factory: options
                .factory
                .unwrap_or_else(|| Arc::new(DefaultLinkFactory)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, PoolEntry>> {
        self.entries.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn next_lease_id(&self) -> u64 {
        self.lease_sequence.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 取得（或创建）连接并登记租约。返回 `(key, connection)`；连接由调用方推进到 connected。
    pub fn acquire(
        self: &Arc<Self>,
        request: &AcquireRequest<'_>,
    ) -> Result<(String, Arc<ServerConnection>), String> {
        if self.is_closed() {
            return Err("MCP connection pool is closed".to_string());
        }
        let key = connection_key(request);
        let mut entries = self.lock();
        if let Some(entry) = entries.get_mut(&key) {
            if let Some(timer) = entry.close_timer.take() {
                timer.abort();
            }
            entry.refs.insert(request.lease_id);
            return Ok((key, entry.connection.clone()));
        }
        let context = ConnectContext {
            working_directory: request.working_directory.map(std::path::Path::to_path_buf),
            network: request.network.clone(),
            oauth: self.oauth.clone(),
        };
        let connection = ServerConnection::new(
            request.server_name,
            request.config.clone(),
            context,
            self.factory.clone(),
        );
        entries.insert(
            key.clone(),
            PoolEntry {
                connection: connection.clone(),
                refs: HashSet::from([request.lease_id]),
                session_isolated: !is_workspace_isolated(request.config),
                close_timer: None,
            },
        );
        Ok((key, connection))
    }

    /// 释放租约。`immediate` 时会话隔离的连接立即关闭，否则走空闲宽限。
    pub async fn release(self: &Arc<Self>, key: &str, lease_id: u64, immediate: bool) {
        let closing = {
            let mut entries = self.lock();
            let Some(entry) = entries.get_mut(key) else {
                return;
            };
            if !entry.refs.remove(&lease_id) || !entry.refs.is_empty() {
                return;
            }
            if self.idle_grace.is_zero() || (immediate && entry.session_isolated) {
                entries.remove(key).map(|entry| entry.connection)
            } else {
                entry.close_timer = Some(self.schedule_close(key));
                None
            }
        };
        if let Some(connection) = closing {
            connection.close().await;
        }
    }

    /// 同步释放（Drop 路径）：不等待关闭完成。
    pub fn release_detached(self: &Arc<Self>, key: String, lease_id: u64) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let pool = self.clone();
            runtime.spawn(async move { pool.release(&key, lease_id, false).await });
        }
    }

    fn schedule_close(self: &Arc<Self>, key: &str) -> JoinHandle<()> {
        let pool: Weak<Self> = Arc::downgrade(self);
        let key = key.to_string();
        let grace = self.idle_grace;
        tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            let Some(pool) = pool.upgrade() else { return };
            let idle = {
                let mut entries = pool.lock();
                match entries.get(&key) {
                    Some(entry) if entry.refs.is_empty() => {
                        entries.remove(&key).map(|entry| entry.connection)
                    }
                    _ => None,
                }
            };
            if let Some(connection) = idle {
                connection.close().await;
            }
        })
    }

    /// 关闭全部连接；之后不再接受租约。
    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let pending: Vec<PoolEntry> = self.lock().drain().map(|(_, entry)| entry).collect();
        let mut closing = Vec::with_capacity(pending.len());
        for entry in pending {
            if let Some(timer) = entry.close_timer {
                timer.abort();
            }
            closing.push(async move { entry.connection.close().await });
        }
        futures::future::join_all(closing).await;
    }

    #[cfg(test)]
    pub fn stats(&self) -> McpPoolStats {
        let entries = self.lock();
        McpPoolStats {
            active_connections: entries.len(),
            pending_close_connections: entries.values().filter(|e| e.refs.is_empty()).count(),
        }
    }
}

fn is_workspace_isolated(config: &McpServerEntry) -> bool {
    config.isolation.as_deref() == Some("workspace")
}

/// 默认 session 隔离；只有明确声明 workspace 的无状态 server 才跨租约复用。
fn connection_key(request: &AcquireRequest<'_>) -> String {
    let scope = if is_workspace_isolated(request.config) {
        request.workspace_key.unwrap_or_default().to_string()
    } else {
        format!("lease:{}", request.lease_id)
    };
    // BTreeMap 字段让 Debug 输出稳定；key 只留在内存里
    format!("{}\0{scope}\0{:?}", request.server_name, request.config)
}

#[cfg(test)]
mod tests {
    use super::super::connection::test_support::*;
    use super::super::connection::McpConnectionState;
    use super::*;

    fn pool(idle_grace: Duration) -> (Arc<McpPool>, Arc<MockFactory>) {
        let factory = MockFactory::new(Arc::new(default_reply));
        let pool = McpPool::new(McpPoolOptions {
            idle_grace: Some(idle_grace),
            factory: Some(factory.clone()),
            ..Default::default()
        });
        (pool, factory)
    }

    fn request<'a>(
        config: &'a McpServerEntry,
        lease_id: u64,
        network: &'a NetworkConfig,
    ) -> AcquireRequest<'a> {
        AcquireRequest {
            server_name: "srv",
            config,
            lease_id,
            working_directory: None,
            workspace_key: Some("/w"),
            network,
        }
    }

    #[tokio::test]
    async fn session_isolation_gives_each_lease_its_own_connection() {
        let (pool, _) = pool(Duration::from_secs(30));
        let network = NetworkConfig::default();
        let config = stdio_entry();
        let (a, _) = pool.acquire(&request(&config, 1, &network)).unwrap();
        let (b, _) = pool.acquire(&request(&config, 2, &network)).unwrap();
        assert_ne!(a, b);
        assert_eq!(pool.stats().active_connections, 2);
        pool.close().await;
    }

    #[tokio::test]
    async fn workspace_isolation_shares_within_a_workspace() {
        let (pool, _) = pool(Duration::from_secs(30));
        let network = NetworkConfig::default();
        let config = McpServerEntry {
            isolation: Some("workspace".to_string()),
            ..stdio_entry()
        };
        let (a, conn_a) = pool.acquire(&request(&config, 1, &network)).unwrap();
        let (b, conn_b) = pool.acquire(&request(&config, 2, &network)).unwrap();
        assert_eq!(a, b);
        assert!(Arc::ptr_eq(&conn_a, &conn_b));

        let other = AcquireRequest {
            workspace_key: Some("/other"),
            ..request(&config, 3, &network)
        };
        let (c, _) = pool.acquire(&other).unwrap();
        assert_ne!(a, c);

        // 配置变了不能复用旧连接
        let changed = McpServerEntry {
            timeout_ms: Some(1),
            ..config.clone()
        };
        let (d, _) = pool.acquire(&request(&changed, 4, &network)).unwrap();
        assert_ne!(a, d);
        pool.close().await;
    }

    #[tokio::test]
    async fn idle_connection_closes_after_the_grace_period_unless_reacquired() {
        let (pool, _) = pool(Duration::from_millis(30));
        let network = NetworkConfig::default();
        let config = McpServerEntry {
            isolation: Some("workspace".to_string()),
            ..stdio_entry()
        };
        let (key, connection) = pool.acquire(&request(&config, 1, &network)).unwrap();
        connection.connect().await;
        pool.release(&key, 1, false).await;
        assert_eq!(
            pool.stats(),
            McpPoolStats {
                active_connections: 1,
                pending_close_connections: 1
            }
        );

        // 宽限期内重新取得：取消关闭
        let (_, same) = pool.acquire(&request(&config, 2, &network)).unwrap();
        assert!(Arc::ptr_eq(&same, &connection));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(connection.status().status, McpConnectionState::Connected);

        pool.release(&key, 2, false).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(pool.stats().active_connections, 0);
        assert_eq!(connection.status().status, McpConnectionState::Disconnected);
    }

    #[tokio::test]
    async fn immediate_release_closes_session_connections_at_once() {
        let (pool, _) = pool(Duration::from_secs(30));
        let network = NetworkConfig::default();
        let config = stdio_entry();
        let (key, connection) = pool.acquire(&request(&config, 1, &network)).unwrap();
        connection.connect().await;
        pool.release(&key, 1, true).await;
        assert_eq!(pool.stats().active_connections, 0);
        assert_eq!(connection.status().status, McpConnectionState::Disconnected);
    }

    #[tokio::test]
    async fn closed_pool_refuses_new_leases() {
        let (pool, _) = pool(Duration::from_secs(30));
        pool.close().await;
        let network = NetworkConfig::default();
        let config = stdio_entry();
        assert_eq!(
            pool.acquire(&request(&config, 1, &network))
                .err()
                .as_deref(),
            Some("MCP connection pool is closed")
        );
    }
}
