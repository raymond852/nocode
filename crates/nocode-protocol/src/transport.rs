//! 传输层 trait 与管道实现（换行分隔 JSON，帧 = 单行 UTF-8 JSON）。

use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

use crate::error::ProtocolError;
use crate::message::Envelope;

/// 单行上限：64 MiB（工具输出可能很大）。
const MAX_LINE_BYTES: usize = 64 * 1024 * 1024;

#[async_trait::async_trait]
pub trait Transport: Send + Sync {
    async fn read(&self) -> Result<Envelope, ProtocolError>;
    async fn write(&self, envelope: &Envelope) -> Result<(), ProtocolError>;
}

/// stdio 传输：从 `R` 逐行读，向 `W` 按行写。
pub struct StdioTransport<R, W> {
    reader: Mutex<BufReader<R>>,
    writer: Arc<Mutex<W>>,
}

impl<R, W> StdioTransport<R, W>
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
    W: AsyncWrite + Unpin + Send + Sync + 'static,
{
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader: Mutex::new(BufReader::new(reader)),
            writer: Arc::new(Mutex::new(writer)),
        }
    }
}

#[async_trait::async_trait]
impl<R, W> Transport for StdioTransport<R, W>
where
    R: AsyncRead + Unpin + Send + Sync + 'static,
    W: AsyncWrite + Unpin + Send + Sync + 'static,
{
    async fn read(&self) -> Result<Envelope, ProtocolError> {
        let mut reader = self.reader.lock().await;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await?;
            if n == 0 {
                return Err(ProtocolError::Closed);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue; // 跳过空行
            }
            if line.len() > MAX_LINE_BYTES {
                return Err(ProtocolError::LineTooLong {
                    len: line.len(),
                    max: MAX_LINE_BYTES,
                });
            }
            let env: Envelope = serde_json::from_str(trimmed)?;
            return Ok(env);
        }
    }

    async fn write(&self, envelope: &Envelope) -> Result<(), ProtocolError> {
        let mut line = serde_json::to_string(envelope)?;
        line.push('\n');
        let mut writer = self.writer.lock().await;
        writer.write_all(line.as_bytes()).await?;
        writer.flush().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{Response, RpcId};
    use serde_json::json;

    #[tokio::test]
    async fn roundtrip_over_memory_pipe() {
        // duplex 两侧互为对端：a 写入的能从 b 读到，反之亦然。
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (a_read, a_write) = tokio::io::split(a);
        let (b_read, b_write) = tokio::io::split(b);
        let client = StdioTransport::new(a_read, a_write);
        let server = StdioTransport::new(b_read, b_write);

        let env = Envelope::Response(Response::ok(RpcId::Number(7), json!({"ok": true})));
        client.write(&env).await.unwrap();
        let got = server.read().await.unwrap();
        assert_eq!(got, env);

        let env2 = Envelope::notification("message.delta", json!({"text": "x"}));
        server.write(&env2).await.unwrap();
        let got2 = client.read().await.unwrap();
        assert_eq!(got2, env2);
    }

    #[tokio::test]
    async fn skips_blank_lines() {
        let input = b"\n\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"m\",\"params\":{}}\n";
        let transport = StdioTransport::new(&input[..], tokio::io::sink());
        let env = transport.read().await.unwrap();
        assert!(matches!(env, Envelope::Request(r) if r.method == "m"));
    }

    #[tokio::test]
    async fn closed_on_eof() {
        let input: &[u8] = b"";
        let transport = StdioTransport::new(input, tokio::io::sink());
        let err = transport.read().await.unwrap_err();
        assert!(matches!(err, ProtocolError::Closed));
    }
}
