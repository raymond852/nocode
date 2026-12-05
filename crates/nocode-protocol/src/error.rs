use serde::{Deserialize, Serialize};
use serde_json::Value;

/// RPC 错误码（对齐 JSON-RPC 惯例，业务段从 -32000 起）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum ErrorCode {
    ParseError = -32700,
    InvalidRequest = -32600,
    MethodNotFound = -32601,
    InvalidParams = -32602,
    InternalError = -32603,
    /// 工具权限被拒绝。
    PermissionDenied = -32001,
    /// 会话不存在。
    SessionNotFound = -32002,
    /// Agent 忙碌（上一 turn 未结束）。
    AgentBusy = -32003,
}

impl From<ErrorCode> for i64 {
    fn from(code: ErrorCode) -> Self {
        code as i64
    }
}

/// JSON-RPC error object。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            data: None,
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InternalError, message)
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

/// 协议层错误。
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid json line: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("line too long ({len} bytes, max {max})")]
    LineTooLong { len: usize, max: usize },
    #[error("transport closed")]
    Closed,
}
