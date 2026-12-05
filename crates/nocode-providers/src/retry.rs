//! 模型请求重试：指数退避 + 抖动，遵守 `Retry-After`。
//!
//! 对应原 `adapters/src/model/{retry-policy,runner-retry}.ts`。只覆盖流开始
//! 之前的失败；流中断的恢复由 `nocode-core` 的 turn 循环负责。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::HeaderMap;
use reqwest::{RequestBuilder, Response};
use tokio::sync::mpsc::UnboundedSender;

use crate::error::{augment_hint, FailureKind, ProviderError};

const DEFAULT_MAX_RETRIES: u32 = 10;
const DEFAULT_BASE_DELAY_MS: u64 = 2_000;
const DEFAULT_BACKOFF_FACTOR: f64 = 2.0;
const DEFAULT_MAX_DELAY_MS: u64 = 60_000;
/// 超过 5 分钟的 Retry-After 视为异常值，回退到本地退避。
const MAX_REASONABLE_RETRY_AFTER_MS: u64 = 5 * 60_000;
const RETRY_AFTER_JITTER_RATIO: f64 = 0.2;
const RETRY_AFTER_JITTER_MAX_MS: f64 = 5_000.0;

/// 一次即将发生的重试，供界面显示“正在重试”。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryNotice {
    pub attempt: u32,
    pub max_attempts: u32,
    pub delay_ms: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetryPolicy {
    /// 含首次请求。
    pub max_attempts: u32,
    pub base_delay_ms: u64,
    pub backoff_factor: f64,
    pub max_delay_ms: u64,
    pub jitter: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_RETRIES + 1,
            base_delay_ms: DEFAULT_BASE_DELAY_MS,
            backoff_factor: DEFAULT_BACKOFF_FACTOR,
            max_delay_ms: DEFAULT_MAX_DELAY_MS,
            jitter: true,
        }
    }
}

impl RetryPolicy {
    /// 读取 `NOCODE_MODEL_RETRY_*`，非法值忽略。
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let mut policy = Self::default();
        let number = |key: &str| {
            lookup(key)?
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
        };
        if let Some(retries) = number("NOCODE_MODEL_RETRY_MAX_RETRIES").filter(|v| *v >= 0.0) {
            policy.max_attempts = retries as u32 + 1;
        }
        if let Some(delay) = number("NOCODE_MODEL_RETRY_BASE_DELAY_MS").filter(|v| *v >= 0.0) {
            policy.base_delay_ms = delay as u64;
        }
        if let Some(factor) = number("NOCODE_MODEL_RETRY_BACKOFF_FACTOR").filter(|v| *v > 0.0) {
            policy.backoff_factor = factor;
        }
        if let Some(delay) = number("NOCODE_MODEL_RETRY_MAX_DELAY_MS").filter(|v| *v >= 0.0) {
            policy.max_delay_ms = delay as u64;
        }
        policy
    }

    /// `attempt` 从 1 起。`random` 取值 [0, 1)，测试可固定。
    pub fn delay_ms(&self, attempt: u32, retry_after_ms: Option<u64>, random: f64) -> u64 {
        let exponent = attempt.saturating_sub(1).min(64) as i32;
        let uncapped = self.base_delay_ms as f64 * self.backoff_factor.powi(exponent);
        let capped = uncapped.min(self.max_delay_ms as f64);
        // provider 可能要求等几十秒到数分钟，不能被 60s 本地上限截断
        if let Some(after) = retry_after_ms {
            if after <= MAX_REASONABLE_RETRY_AFTER_MS || (after as f64) < uncapped {
                if !self.jitter {
                    return after;
                }
                // 抖动只往后加：同批被限流的请求不能同一毫秒再撞上限流
                let spread =
                    (after as f64 * RETRY_AFTER_JITTER_RATIO).min(RETRY_AFTER_JITTER_MAX_MS);
                return after + (random * spread).round() as u64;
            }
        }
        if !self.jitter || capped == 0.0 {
            return capped as u64;
        }
        (capped * (0.5 + random * 0.5)).round() as u64
    }
}

/// 无外部依赖的 [0, 1) 伪随机：退避抖动不需要密码学强度。
pub fn jitter_random() -> f64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    f64::from(nanos % 1_000_000) / 1_000_000.0
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

/// provider 建议的等待毫秒数，照原版 `parseRetryAfterMs`。`x-should-retry` 是 false 时
/// Retry-After 只算诊断信息、不驱动等待（照常退避重试，不是放弃）。`retry-after-ms` 优先，
/// 其次 `retry-after` 的秒数或 HTTP 日期（离 `now` 还有多久）；负数和已过的时刻记 0。
pub fn parse_retry_after(headers: &HeaderMap, now: SystemTime) -> Option<u64> {
    let should_retry = header(headers, "x-should-retry").map(|v| v.trim().to_ascii_lowercase());
    if matches!(should_retry.as_deref(), Some("false" | "0")) {
        return None;
    }
    if let Some(ms) = header(headers, "retry-after-ms").and_then(finite_number) {
        return Some(non_negative_ms(ms));
    }
    let value = header(headers, "retry-after")?.trim();
    if let Some(secs) = finite_number(value) {
        return Some(non_negative_ms(secs * 1000.0));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(at.duration_since(now).map_or(0, |wait| {
        u64::try_from(wait.as_millis()).unwrap_or(u64::MAX)
    }))
}

fn finite_number(value: &str) -> Option<f64> {
    value.trim().parse::<f64>().ok().filter(|n| n.is_finite())
}

fn non_negative_ms(ms: f64) -> u64 {
    ms.round().max(0.0) as u64
}

pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 429) || status >= 500
}

/// 只有连接层故障值得重试；构造请求之类的错误重发也不会好。
fn is_retryable_network(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_timeout() || error.is_request() || error.is_body()
}

/// 发送请求直到成功或重试耗尽。`build` 每次重建请求（`RequestBuilder` 不可复用）。
pub async fn send_with_retry(
    policy: &RetryPolicy,
    status: Option<&UnboundedSender<RetryNotice>>,
    build: impl Fn() -> RequestBuilder,
) -> Result<Response, ProviderError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let (reason, retry_after) = match build().send().await {
            Ok(resp) if resp.status().is_success() => return Ok(resp),
            Ok(resp) => {
                let code = resp.status().as_u16();
                let retry_after = parse_retry_after(resp.headers(), SystemTime::now());
                // 错误正文限长读取：恶意网关可借超大 body 吃穿内存
                let body = augment_hint(&crate::sse::read_error_text(resp).await);
                if !crate::business::is_http_retryable(code, &body) {
                    return Err(ProviderError::Http { status: code, body });
                }
                if attempt >= policy.max_attempts {
                    return Err(ProviderError::RetryableHttp {
                        status: code,
                        attempt,
                        body,
                        retry_after_ms: retry_after,
                    });
                }
                (format!("http {code}"), retry_after)
            }
            Err(error) => {
                let reason = format!("network: {error}");
                let retryable = is_retryable_network(&error);
                let error = ProviderError::Network(error);
                // TLS 校验失败这类连接错误重发也不会好（原版不重试）
                let transient = error.kind() == FailureKind::Transient;
                if !retryable || !transient || attempt >= policy.max_attempts {
                    return Err(error);
                }
                (reason, None)
            }
        };
        let delay_ms = policy.delay_ms(attempt, retry_after, jitter_random());
        tracing::warn!(attempt, delay_ms, %reason, "model request failed, retrying");
        if let Some(sink) = status {
            let _ = sink.send(RetryNotice {
                attempt,
                max_attempts: policy.max_attempts,
                delay_ms,
                reason,
            });
        }
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderName, HeaderValue};

    fn no_jitter() -> RetryPolicy {
        RetryPolicy {
            jitter: false,
            ..Default::default()
        }
    }

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        map
    }

    #[test]
    fn exponential_backoff_is_capped() {
        let policy = no_jitter();
        assert_eq!(policy.delay_ms(1, None, 0.0), 2_000);
        assert_eq!(policy.delay_ms(2, None, 0.0), 4_000);
        assert_eq!(policy.delay_ms(5, None, 0.0), 32_000);
        assert_eq!(policy.delay_ms(6, None, 0.0), 60_000);
        assert_eq!(policy.delay_ms(50, None, 0.0), 60_000);
    }

    #[test]
    fn jitter_stays_within_half_to_full() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.delay_ms(1, None, 0.0), 1_000);
        assert_eq!(policy.delay_ms(1, None, 1.0), 2_000);
    }

    #[test]
    fn retry_after_exceeds_local_cap_but_not_five_minutes() {
        let policy = no_jitter();
        assert_eq!(policy.delay_ms(1, Some(120_000), 0.0), 120_000);
        // 超过 5 分钟且大于退避值：视为异常，回到本地退避
        assert_eq!(policy.delay_ms(1, Some(600_000), 0.0), 2_000);
    }

    #[test]
    fn retry_after_jitter_only_delays() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.delay_ms(1, Some(10_000), 0.0), 10_000);
        assert_eq!(policy.delay_ms(1, Some(10_000), 1.0), 12_000);
        // 抖动不超过 5 秒
        assert_eq!(policy.delay_ms(1, Some(100_000), 1.0), 105_000);
    }

    #[test]
    fn env_overrides_and_ignores_invalid() {
        let policy = RetryPolicy::from_lookup(|key| match key {
            "NOCODE_MODEL_RETRY_MAX_RETRIES" => Some("2".into()),
            "NOCODE_MODEL_RETRY_BASE_DELAY_MS" => Some("0".into()),
            "NOCODE_MODEL_RETRY_BACKOFF_FACTOR" => Some("-1".into()),
            "NOCODE_MODEL_RETRY_MAX_DELAY_MS" => Some("nope".into()),
            _ => None,
        });
        assert_eq!(policy.max_attempts, 3);
        assert_eq!(policy.base_delay_ms, 0);
        assert_eq!(policy.backoff_factor, DEFAULT_BACKOFF_FACTOR);
        assert_eq!(policy.max_delay_ms, DEFAULT_MAX_DELAY_MS);
    }

    fn http_date(text: &str) -> SystemTime {
        httpdate::parse_http_date(text).unwrap()
    }

    #[test]
    fn retry_after_header_parsing() {
        let now = http_date("Wed, 21 Oct 2026 07:28:00 GMT");
        let parse =
            |pairs: &[(&'static str, &'static str)]| parse_retry_after(&headers(pairs), now);
        assert_eq!(parse(&[("retry-after", "3")]), Some(3_000));
        assert_eq!(parse(&[("retry-after", "1.5")]), Some(1_500));
        assert_eq!(
            parse(&[("retry-after-ms", "250"), ("retry-after", "9")]),
            Some(250)
        );
        // 四舍五入；负数记 0
        assert_eq!(parse(&[("retry-after-ms", "1.6")]), Some(2));
        assert_eq!(parse(&[("retry-after-ms", "-5")]), Some(0));
        assert_eq!(parse(&[("retry-after", "-1")]), Some(0));
        assert_eq!(parse(&[("retry-after", "0.0004")]), Some(0));
        // retry-after-ms 不是数时看 retry-after
        assert_eq!(
            parse(&[("retry-after-ms", "soon"), ("retry-after", "2")]),
            Some(2_000)
        );
        // HTTP 日期：离 now 还有多久，已过的记 0
        assert_eq!(
            parse(&[("retry-after", "Wed, 21 Oct 2026 07:28:41 GMT")]),
            Some(41_000)
        );
        assert_eq!(
            parse(&[("retry-after", "Wed, 21 Oct 2026 07:27:00 GMT")]),
            Some(0)
        );
        assert_eq!(parse(&[("retry-after", "soon")]), None);
        assert_eq!(parse(&[]), None);
    }

    #[test]
    fn status_classification() {
        for status in [408, 409, 429, 500, 502, 503, 529] {
            assert!(is_retryable_status(status), "{status}");
        }
        for status in [400, 401, 403, 404, 422] {
            assert!(!is_retryable_status(status), "{status}");
        }
    }

    #[test]
    fn x_should_retry_false_drops_retry_after() {
        let now = SystemTime::now();
        for value in ["false", "0", "FALSE"] {
            let map = headers(&[("x-should-retry", value), ("retry-after", "41")]);
            assert_eq!(parse_retry_after(&map, now), None, "{value}");
        }
        assert_eq!(
            parse_retry_after(
                &headers(&[("x-should-retry", "true"), ("retry-after", "41")]),
                now
            ),
            Some(41_000)
        );
    }

    /// 起一个按序返回状态码的本地 HTTP 服务。
    async fn scripted_server(responses: Vec<&'static str>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for response in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(response.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        format!("http://127.0.0.1:{port}/")
    }

    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
    const RATE_LIMITED: &str =
        "HTTP/1.1 429 Too Many Requests\r\nretry-after-ms: 1\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    const BAD_REQUEST: &str =
        "HTTP/1.1 400 Bad Request\r\ncontent-length: 3\r\nconnection: close\r\n\r\nbad";
    const SHOULD_NOT_RETRY: &str = "HTTP/1.1 429 Too Many Requests\r\nx-should-retry: false\r\nretry-after: 41\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

    fn fast_policy() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 3,
            base_delay_ms: 1,
            jitter: false,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn retries_then_succeeds_and_reports() {
        let url = scripted_server(vec![RATE_LIMITED, OK]).await;
        let client = reqwest::Client::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let resp = send_with_retry(&fast_policy(), Some(&tx), || client.get(&url))
            .await
            .unwrap();
        assert_eq!(resp.text().await.unwrap(), "ok");
        let notice = rx.try_recv().unwrap();
        assert_eq!(
            (notice.attempt, notice.max_attempts, notice.delay_ms),
            (1, 3, 1)
        );
        assert_eq!(notice.reason, "http 429");
    }

    /// 原版：`x-should-retry: false` 只让 Retry-After 失效，照常按本地退避重试。
    #[tokio::test]
    async fn x_should_retry_false_still_retries_with_local_backoff() {
        let url = scripted_server(vec![SHOULD_NOT_RETRY, OK]).await;
        let client = reqwest::Client::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let resp = send_with_retry(&fast_policy(), Some(&tx), || client.get(&url))
            .await
            .unwrap();
        assert_eq!(resp.text().await.unwrap(), "ok");
        let notice = rx.try_recv().unwrap();
        assert_eq!((notice.attempt, notice.delay_ms), (1, 1));
    }

    #[tokio::test]
    async fn non_retryable_status_fails_immediately() {
        let url = scripted_server(vec![BAD_REQUEST]).await;
        let client = reqwest::Client::new();
        let err = send_with_retry(&fast_policy(), None, || client.get(&url))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::Http { status: 400, .. }),
            "{err}"
        );
    }

    #[tokio::test]
    async fn gives_up_after_max_attempts() {
        let url = scripted_server(vec![RATE_LIMITED, RATE_LIMITED, RATE_LIMITED]).await;
        let client = reqwest::Client::new();
        let err = send_with_retry(&fast_policy(), None, || client.get(&url))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ProviderError::RetryableHttp {
                    status: 429,
                    attempt: 3,
                    retry_after_ms: Some(1),
                    ..
                }
            ),
            "{err}"
        );
    }
}
