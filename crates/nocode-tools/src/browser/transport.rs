//! 扩展连接的传输抽象：manager 不依赖具体 WebSocket 实现。

use async_trait::async_trait;

/// 一条已建立的扩展连接：收发 JSON 文本消息。
/// server 端用 axum 的 ws 实现，测试用内存通道实现。
#[async_trait]
pub trait BrowserTransport: Send + Sync {
    /// 发送一条 JSON 文本消息；失败即连接断开。
    async fn send(&self, message: String) -> Result<(), String>;
    /// 收一条 JSON 文本消息；返回 `None` 表示连接已关闭。
    async fn recv(&self) -> Option<String>;
}
