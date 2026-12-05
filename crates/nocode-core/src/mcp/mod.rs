//! MCP（Model Context Protocol）客户端。
//!
//! 分层对齐原版 `adapters/src/mcp`：
//! - [`client`]：JSON-RPC 请求层，读循环按 id 分发
//! - [`stdio`] / [`http`]：连接层（stdio、Streamable HTTP、legacy SSE）
//! - [`connection`]：单个 server 的生命周期与状态
//! - [`pool`]：连接按隔离级别共享，空闲宽限后关闭
//! - [`manager`]：一个运行实例看到的全部 server，含工作区信任门
//! - [`adapter`]：把 MCP 工具投影成注册表 `Tool`
//!
//! 配置来自 `config.toml` `[mcp.servers.<name>]` 与 JSON 配置（见 [`crate::config`]）。

pub mod adapter;
pub mod client;
pub mod connection;
pub mod descriptor;
pub mod http;
pub mod manager;
pub mod oauth;
pub mod pool;
pub mod process_tree;
pub mod result;
pub mod stdio;
pub mod trust;

pub use adapter::{exposed_tool_name, sanitize_part, select_tools, McpToolAdapter};
pub use client::{McpClient, McpLink, McpProgress, RequestOptions};
pub use connection::{
    McpCallOptions, McpCallRequest, McpConnectionState, McpFailureKind, McpServerStatus,
    McpStatusMap,
};
pub use descriptor::{McpToolAnnotations, McpToolDescriptor};
pub use manager::{McpManager, McpManagerOptions};
pub use nocode_providers::config::{McpConfig, McpServerEntry};
pub use oauth::McpOAuthRuntime;
pub use pool::{McpPool, McpPoolOptions};

pub const TOOL_PREFIX: &str = "mcp__";
/// 单次连接、工具列表与工具调用的默认预算。
pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 30_000;
pub const MCP_PING_TIMEOUT_MS: u64 = 5_000;

/// MCP 层的错误；`Display` 文本会直接进入状态与工具结果。
#[derive(Debug, Clone, thiserror::Error)]
pub enum McpError {
    /// 对端回了 JSON-RPC 错误：连接本身是好的。
    #[error("MCP error {code}: {message}")]
    Peer { code: i64, message: String },
    #[error("MCP server connection closed unexpectedly")]
    Closed,
    /// 连接在发送前就已断开：请求没到达 server，可以重连重试。
    #[error("Not connected")]
    NotConnected,
    #[error("{0}")]
    Cancelled(String),
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    Negotiation(String),
    #[error("{0}")]
    Transport(String),
    #[error("{0}")]
    Spawn(String),
    /// 需要（或未能完成）OAuth 授权。
    #[error("{0}")]
    Authorization(String),
    /// 服务器回 401：`www_authenticate` 带资源元数据与 scope 线索。
    #[error("{message}")]
    Unauthorized {
        message: String,
        www_authenticate: Option<String>,
    },
    /// 工作区 MCP 信任门拦下的调用。
    #[error("{0}")]
    Trust(String),
}
