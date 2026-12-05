//! NoCode Protocol — JSON-RPC 风格信封、方法与载荷，外加换行分隔 JSON 的管道传输
//! （MCP stdio server 用）。
//!
//! 对应原 TypeScript 版 `packages/shared/src/nocode-protocol/index.ts` 的
//! request/notification/response 三元组，重写版定为 v1。

mod error;
mod message;
mod methods;
mod transport;

pub use error::{ErrorCode, ProtocolError, RpcError};
pub use message::{Envelope, Notification, Request, Response, RpcId, ENVELOPE_PROTOCOL};
pub use methods::*;
pub use transport::{StdioTransport, Transport};

/// 协议版本（`/api/server-info` 报给页面）。
pub const PROTOCOL_VERSION: u32 = 1;
