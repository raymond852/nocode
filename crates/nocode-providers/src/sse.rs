//! 最小 SSE 解析：把字节流切成 `data:` 事件载荷。
//!
//! 只处理必要的帧格式（`event:` 行透传给回调判断，`data:` 行给调用方），
//! 不引入额外依赖。

use futures::Stream;
use std::pin::Pin;
use std::task::{Context, Poll};

use crate::error::ProviderError;

/// 单条 SSE 事件：可选 event 名 + data 载荷（可能多行，保持原样）。
#[derive(Debug, Clone)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// 单帧缓冲上限：正常事件最大 KB 级；恶意/被劫持的网关可以发一条永不出现
/// 结尾空行的超长行，把无界缓冲吃穿内存。
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// 非流式响应（错误正文、整段 JSON）的读取上限。
const MAX_RESPONSE_BODY_BYTES: usize = 64 * 1024 * 1024;

/// 把字节流解析为 [`SseEvent`] 流。
pub struct SseStream<S> {
    inner: S,
    buffer: String,
    /// `buffer` 里这个字节位置之前已确认没有帧结尾：新数据来了只往后扫，
    /// 慢速滴流的大帧不会每来一片都从头扫一遍（平方级）。
    scanned: usize,
    /// 网络分片可能切在多字节字符中间，尾部不完整的字节留到下一片再解码。
    undecoded: Vec<u8>,
    done: bool,
    max_frame_bytes: usize,
}

impl<S> SseStream<S>
where
    S: Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Unpin,
{
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            buffer: String::new(),
            scanned: 0,
            undecoded: Vec::new(),
            done: false,
            max_frame_bytes: MAX_FRAME_BYTES,
        }
    }

    #[cfg(test)]
    fn with_max_frame_bytes(mut self, max: usize) -> Self {
        self.max_frame_bytes = max;
        self
    }

    /// 解码缓冲里能确定的字节：完整字符进 `buffer`，末尾半个字符继续留着；
    /// 真正非法的序列按 U+FFFD 替换，不让一个坏字节卡住整条流。
    fn decode(&mut self, flush: bool) {
        loop {
            match std::str::from_utf8(&self.undecoded) {
                Ok(text) => {
                    self.buffer.push_str(text);
                    self.undecoded.clear();
                    return;
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    self.buffer.push_str(
                        std::str::from_utf8(&self.undecoded[..valid]).unwrap_or_default(),
                    );
                    match e.error_len() {
                        Some(bad) => {
                            self.buffer.push(char::REPLACEMENT_CHARACTER);
                            self.undecoded.drain(..valid + bad);
                        }
                        None if flush => {
                            self.buffer.push(char::REPLACEMENT_CHARACTER);
                            self.undecoded.clear();
                            return;
                        }
                        None => {
                            self.undecoded.drain(..valid);
                            return;
                        }
                    }
                }
            }
        }
    }

    /// 从缓冲中取出一条完整事件（以空行分隔）。
    fn pop_event(&mut self) -> Option<SseEvent> {
        loop {
            // SSE 帧以空行结束；容忍 \r\n。
            let Some(idx) = find_frame_end(&self.buffer, self.scanned) else {
                // 结尾空行最长 3 字节（`\n\r\n`），末尾两字节等下一片再看
                self.scanned = self.buffer.len().saturating_sub(2);
                return None;
            };
            let frame = self.buffer[..idx.0].trim_end_matches('\r').to_string();
            self.buffer.drain(..idx.1);
            self.scanned = 0;
            if let Some(event) = parse_frame(&frame) {
                return Some(event);
            }
        }
    }

    /// 流结束时缓冲里可能还有一帧没等到结尾空行。
    fn pop_trailing_frame(&mut self) -> Option<SseEvent> {
        self.scanned = 0;
        let frame = std::mem::take(&mut self.buffer);
        parse_frame(&frame)
    }
}

fn parse_frame(frame: &str) -> Option<SseEvent> {
    let mut event = None;
    let mut data_lines: Vec<&str> = Vec::new();
    for line in frame.lines() {
        if let Some(rest) = line.strip_prefix("event:") {
            event = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
        // 注释/其他字段忽略
    }
    if data_lines.is_empty() {
        // HTTP 200 的非 SSE JSON（业务错误，或不理会 stream 的网关）整段算一帧
        let text = frame.trim();
        return (event.is_none() && text.starts_with('{')).then(|| SseEvent {
            event: None,
            data: text.to_string(),
        });
    }
    Some(SseEvent {
        event,
        data: data_lines.join("\n"),
    })
}

/// 从 `from` 起找帧结尾，返回 (帧内容结束下标, 帧结束符结束下标)。
fn find_frame_end(buffer: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = buffer.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            // 空行：\n\n 或 \r\n\r\n
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                return Some((i, i + 2));
            }
            if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                return Some((i, i + 3));
            }
        }
        i += 1;
    }
    None
}

/// 非流式响应的帧：JSON 整体算一帧。部分 OpenAI 兼容端点在非流式请求里仍回 SSE
/// `data:` 帧（原版在这里报 Invalid JSON response），按 SSE 解析即可。
pub(crate) async fn response_frames(
    response: reqwest::Response,
) -> Result<Pin<Box<dyn Stream<Item = Result<SseEvent, ProviderError>> + Send>>, ProviderError> {
    let (bytes, over) = read_body_capped(response, MAX_RESPONSE_BODY_BYTES).await?;
    if over {
        return Err(ProviderError::Stream(
            "response body exceeds size limit".into(),
        ));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if text.trim_start().starts_with('{') {
        let frame = SseEvent {
            event: None,
            data: text,
        };
        return Ok(Box::pin(futures::stream::iter([Ok(frame)])));
    }
    let bytes = bytes::Bytes::from(text);
    Ok(Box::pin(SseStream::new(futures::stream::iter([Ok(bytes)]))))
}

/// 限长读取响应体：超过 `max` 时只保留前 `max` 字节并停止拉流。
/// 恶意网关可借超大 body 吃穿内存，错误正文与非流式 JSON 都不该无界缓冲。
pub async fn read_body_capped(
    mut response: reqwest::Response,
    max: usize,
) -> Result<(Vec<u8>, bool), reqwest::Error> {
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let remaining = max.saturating_sub(buf.len());
        if chunk.len() > remaining {
            buf.extend_from_slice(&chunk[..remaining]);
            return Ok((buf, true));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((buf, false))
}

/// 错误正文的读取上限：只用来报错和判断能否重试，全文不会展示给用户。
pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// 限长读取错误正文，超出部分截掉并标注；读取失败返回空串。
pub async fn read_error_text(response: reqwest::Response) -> String {
    match read_body_capped(response, MAX_ERROR_BODY_BYTES).await {
        Ok((bytes, over)) => {
            let mut body = String::from_utf8_lossy(&bytes).into_owned();
            if over {
                body.push_str("\n…[truncated]");
            }
            body
        }
        Err(_) => String::new(),
    }
}

impl<S> Stream for SseStream<S>
where
    S: Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Unpin,
{
    type Item = Result<SseEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Some(ev) = self.pop_event() {
                return Poll::Ready(Some(Ok(ev)));
            }
            if self.done {
                return Poll::Ready(None);
            }
            match Pin::new(&mut self.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    self.undecoded.extend_from_slice(&bytes);
                    self.decode(false);
                    // 600s 的 StreamStalled 只防“完全无事件”，这里防慢速滴流的
                    // 无界帧：超限直接报错终止，等下一帧也等不到了
                    if self.buffer.len() + self.undecoded.len() > self.max_frame_bytes {
                        return Poll::Ready(Some(Err(ProviderError::Stream(
                            "sse frame exceeds size limit".into(),
                        ))));
                    }
                }
                // 连接重置、分块没收完、读超时都是传输层断开，按网络错误走流恢复
                Poll::Ready(Some(Err(e))) => {
                    return Poll::Ready(Some(Err(ProviderError::Network(e))));
                }
                Poll::Ready(None) => {
                    self.done = true;
                    self.decode(true);
                    // 流结束时若还有残留帧则先吐出
                    if let Some(ev) = self.pop_event().or_else(|| self.pop_trailing_frame()) {
                        return Poll::Ready(Some(Ok(ev)));
                    }
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;

    fn stream_from(
        chunks: Vec<&'static str>,
    ) -> impl Stream<Item = Result<bytes::Bytes, reqwest::Error>> {
        stream::iter(
            chunks
                .into_iter()
                .map(|c| Ok(bytes::Bytes::from_static(c.as_bytes()))),
        )
    }

    fn collect<S>(mut s: S) -> Vec<SseEvent>
    where
        S: Stream<Item = Result<SseEvent, ProviderError>> + Unpin,
    {
        futures::executor::block_on(async {
            let mut out = Vec::new();
            use futures::StreamExt;
            while let Some(item) = s.next().await {
                out.push(item.unwrap());
            }
            out
        })
    }

    #[test]
    fn multibyte_char_split_across_chunks_survives() {
        let frame = "data: 中文\n\n".as_bytes();
        // 切在「中」的第二个字节之后
        let cut = "data: ".len() + 2;
        let chunks = vec![
            Ok(bytes::Bytes::copy_from_slice(&frame[..cut])),
            Ok(bytes::Bytes::copy_from_slice(&frame[cut..])),
        ];
        let events = collect(SseStream::new(stream::iter(chunks)));
        assert_eq!(events[0].data, "中文");
    }

    #[test]
    fn invalid_bytes_become_replacement_chars() {
        let chunks = vec![Ok(bytes::Bytes::from_static(b"data: a\xffb\n\n"))];
        let events = collect(SseStream::new(stream::iter(chunks)));
        assert_eq!(events[0].data, "a\u{fffd}b");
    }

    #[test]
    fn final_frame_without_blank_line_is_flushed() {
        let events = collect(SseStream::new(stream_from(vec!["data: tail\n"])));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "tail");
    }

    #[test]
    fn parses_basic_frames() {
        let s = SseStream::new(stream_from(vec![
            "event: message_start\ndata: {\"a\":1}\n\nevent: text\ndata: {\"b\":2}\n\n",
        ]));
        let events = collect(s);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event.as_deref(), Some("message_start"));
        assert_eq!(events[0].data, "{\"a\":1}");
        assert_eq!(events[1].data, "{\"b\":2}");
    }

    #[test]
    fn handles_crlf_and_split_chunks() {
        let s = SseStream::new(stream_from(vec![
            "data: {\"x\":",
            "1}\r\n\r\ndata: [DONE]\r\n\r",
            "\n",
        ]));
        let events = collect(s);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "{\"x\":1}");
        assert_eq!(events[1].data, "[DONE]");
    }

    #[test]
    fn multi_line_data_joined() {
        let s = SseStream::new(stream_from(vec!["data: l1\ndata: l2\n\n"]));
        let events = collect(s);
        assert_eq!(events[0].data, "l1\nl2");
    }

    #[test]
    fn bare_json_bodies_become_a_frame() {
        let events = collect(SseStream::new(stream_from(vec![
            "{\"success\":false,",
            "\"msg\":\"x\"}",
        ])));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, None);
        assert_eq!(events[0].data, "{\"success\":false,\"msg\":\"x\"}");
        assert!(collect(SseStream::new(stream_from(vec!["<html>oops</html>"]))).is_empty());
    }

    #[test]
    fn skips_event_only_frames() {
        let s = SseStream::new(stream_from(vec!["event: ping\n\n: comment\ndata: ok\n\n"]));
        let events = collect(s);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "ok");
    }

    /// 无结尾空行的超长帧：缓冲到上限就报错，不再无界增长。
    #[test]
    fn oversized_frame_errors_instead_of_growing_forever() {
        use futures::StreamExt;
        let mut s = SseStream::new(stream_from(vec![
            "data: xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "yyyyyyyyyyyyyyyyyyyy",
        ]))
        .with_max_frame_bytes(64)
        .map(|item| item.expect_err("应报帧超限"));
        let error = futures::executor::block_on(s.next()).unwrap();
        assert!(error.to_string().contains("exceeds size limit"), "{error}");
    }

    /// 一字节一片地喂：续扫的起点不能跳过跨片的帧结尾（`\n\n`、`\r\n\r\n`）。
    #[test]
    fn frame_ends_split_byte_by_byte_are_found() {
        let text: &'static str = "data: a\r\n\r\ndata: b\n\ndata: 汉\r\n\r\n";
        let chunks = text
            .char_indices()
            .map(|(i, c)| &text[i..i + c.len_utf8()])
            .collect();
        let events = collect(SseStream::new(stream_from(chunks)));
        let data: Vec<&str> = events.iter().map(|e| e.data.as_str()).collect();
        assert_eq!(data, ["a", "b", "汉"]);
    }

    /// 分片把帧切在中间时，只要总量没超限就照常解析。
    #[test]
    fn frame_limit_tolerates_normal_splits() {
        let s = SseStream::new(stream_from(vec!["data: {\"a\":", "1}\n\ndata: ok\n\n"]))
            .with_max_frame_bytes(64);
        let events = collect(s);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "{\"a\":1}");
    }

    /// 真实连接在响应体中途断开：要能流恢复，报错里要有底层原因，
    /// 不能只剩 reqwest 的 "request or response body error"。
    #[tokio::test]
    async fn connection_dropped_mid_body_is_a_transient_network_error() {
        use futures::StreamExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = listener.accept().await.unwrap();
            // 读完请求头再应答，免得没读的字节让关闭变成 RST
            let mut raw = Vec::new();
            let mut chunk = [0u8; 1024];
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                raw.extend_from_slice(&chunk[..n]);
            }
            // 发完一块就关连接，不发结尾的 0 长度块
            let frame = "data: {\"a\":1}\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{frame}\r\n",
                frame.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
        });

        let response = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap();
        let items: Vec<_> = SseStream::new(response.bytes_stream()).collect().await;
        let Some(Err(error)) = items.last() else {
            panic!("{items:?}");
        };
        assert_eq!(error.kind(), crate::error::FailureKind::Transient);
        let ProviderError::Network(inner) = error else {
            panic!("{error:?}");
        };
        let cause = std::error::Error::source(inner)
            .expect("reqwest 的底层原因")
            .to_string();
        assert!(error.to_string().contains(&cause), "{error}");
    }
}
