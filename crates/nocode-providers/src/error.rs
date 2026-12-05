//! 提供商错误与重试分类。

use std::error::Error as StdError;

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("http {status}: {body}")]
    Http { status: u16, body: String },
    /// 限流/服务端错误，可退避重试（仅发生在流开始前）。
    #[error("retryable http {status} after {attempt} attempt(s): {body}")]
    RetryableHttp {
        status: u16,
        attempt: u32,
        body: String,
        /// 最后一次响应建议的等待（Retry-After）。
        retry_after_ms: Option<u64>,
    },
    /// reqwest 的 Display 只写错误类别（"request or response body error"），原因在 source 链上。
    #[error("network error: {}", with_causes(.0))]
    Network(#[from] reqwest::Error),
    #[error("sse stream broken: {0}")]
    Stream(String),
    #[error("missing api key for provider `{0}` (add it in Settings → Models)")]
    MissingApiKey(String),
    #[error("unknown provider `{0}`")]
    UnknownProvider(String),
    #[error("invalid tool input json: {0}")]
    InvalidToolInput(String),
    #[error("invalid model option: {0}")]
    InvalidOption(String),
    /// 流中超过时限没有收到任何事件。
    #[error("Model stream stalled: no event received for {0}ms.")]
    StreamStalled(u64),
    /// 流正常结束，但 HTTP 200 里带了业务错误（SSE `error` / `response.failed`）。
    #[error("provider error: {message}")]
    Provider {
        code: Option<String>,
        message: String,
    },
}

/// 失败分类，决定回合怎么继续。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// 上下文超限：走反应式压缩。
    ContextExceeded,
    /// 瞬时故障：可退避重试或流恢复。
    Transient,
    /// 鉴权/请求错误：直接上报。
    Fatal,
}

/// 失败原因，字符串照原版契约 `ModelFailureReason`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureReason {
    Timeout,
    StreamIdleTimeout,
    RateLimited,
    ProviderOverloaded,
    ServerError,
    AuthFailed,
    ProviderNotConfigured,
    ContextExceeded,
    InvalidRequest,
    TlsError,
    ProxyError,
    NetworkError,
    Unknown,
}

impl FailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::StreamIdleTimeout => "stream_idle_timeout",
            Self::RateLimited => "rate_limited",
            Self::ProviderOverloaded => "provider_overloaded",
            Self::ServerError => "server_error",
            Self::AuthFailed => "auth_failed",
            Self::ProviderNotConfigured => "provider_not_configured",
            Self::ContextExceeded => "context_exceeded",
            Self::InvalidRequest => "invalid_request",
            Self::TlsError => "tls_error",
            Self::ProxyError => "proxy_error",
            Self::NetworkError => "network_error",
            Self::Unknown => "unknown",
        }
    }
}

/// 一次失败的分类结果，由 [`ProviderError::details`] 给出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailureDetails {
    pub kind: FailureKind,
    /// 对外的稳定错误码（事件与日志用）。
    pub code: &'static str,
    pub reason: FailureReason,
    /// provider 建议的等待；只有重试耗尽的 HTTP 失败带。
    pub retry_after_ms: Option<u64>,
    pub status_code: Option<u16>,
}

/// 分类三元组：回合怎么继续、稳定错误码、原因。
type Class = (FailureKind, &'static str, FailureReason);

const TIMEOUT: Class = (
    FailureKind::Transient,
    "model_request_timeout",
    FailureReason::Timeout,
);
const CONTEXT_EXCEEDED: Class = (
    FailureKind::ContextExceeded,
    "context_exceeded",
    FailureReason::ContextExceeded,
);
/// hyper-util 的 CONNECT 隧道错误（类型不公开，只能认 Display 前缀）。
const TUNNEL_ERROR_PREFIX: &str = "tunnel error: ";
/// 分类最多往错误链下走几层（含自身）。
const MAX_CAUSE_DEPTH: usize = 8;

const CONTEXT_ERROR_CODES: &[&str] = &[
    "context_length_exceeded",
    "context_window_exceeded",
    "model_context_exceeded",
    "model_context_window_exceeded",
];

/// 与原版 `failure-classifier.ts` 一致的文本判据。
pub fn is_context_error_text(text: &str) -> bool {
    let lower = text.to_lowercase();
    CONTEXT_ERROR_CODES.iter().any(|c| lower.contains(c))
        || lower.contains("maximum context length")
        || lower.contains("prompt is too long")
        || (lower.contains("context") && lower.contains("exceed"))
}

/// 流里报错文案的瞬时故障判据，取第一个命中的原因。
const TRANSIENT_TEXT: &[(&str, FailureReason)] = &[
    ("stream idle", FailureReason::StreamIdleTimeout),
    ("stream stalled", FailureReason::StreamIdleTimeout),
    ("timeout", FailureReason::Timeout),
    ("timed out", FailureReason::Timeout),
    ("etimedout", FailureReason::Timeout),
    ("overloaded", FailureReason::ProviderOverloaded),
    ("rate_limit", FailureReason::RateLimited),
    ("server_error", FailureReason::ServerError),
    ("econnreset", FailureReason::NetworkError),
    ("epipe", FailureReason::NetworkError),
    ("connection reset", FailureReason::NetworkError),
    ("connection closed", FailureReason::NetworkError),
    ("unexpected eof", FailureReason::NetworkError),
];

/// 流帧和断流只有文案可看。
fn classify_text(text: &str) -> Class {
    if is_context_error_text(text) {
        return CONTEXT_EXCEEDED;
    }
    let lower = text.to_lowercase();
    match TRANSIENT_TEXT
        .iter()
        .find(|(needle, _)| lower.contains(needle))
    {
        Some((_, reason)) => (FailureKind::Transient, "stream_error", *reason),
        None => (FailureKind::Fatal, "provider_error", FailureReason::Unknown),
    }
}

/// 没有业务码的 HTTP 失败，顺序照原版 `classifyModelFailure`。
fn classify_status(status: u16, body: &str) -> Class {
    use FailureKind::{Fatal, Transient};
    match status {
        408 => TIMEOUT,
        429 => (Transient, "rate_limited", FailureReason::RateLimited),
        529 => (
            Transient,
            "provider_overloaded",
            FailureReason::ProviderOverloaded,
        ),
        401 | 403 => (Fatal, "auth_error", FailureReason::AuthFailed),
        400 | 413 | 422 if is_context_error_text(body) => CONTEXT_EXCEEDED,
        400 | 422 => (Fatal, "invalid_request", FailureReason::InvalidRequest),
        // 409、425 和 5xx 一样是服务端让重来（原版把 provider 标了可重试的记作 server_error）
        409 | 425 => (Transient, "server_error", FailureReason::ServerError),
        s if s >= 500 => (Transient, "server_error", FailureReason::ServerError),
        _ => (Fatal, "invalid_request", FailureReason::Unknown),
    }
}

/// 连接层失败。超时在前，和原版一样；TLS 和代理要顺着错误链看。
fn classify_network(error: &reqwest::Error) -> Class {
    if error.is_timeout() {
        return TIMEOUT;
    }
    classify_transport(error)
}

/// 链上有 `rustls::Error` 就是 TLS：证书不受信、过期、域名不符，重发也一样（原版不重试）。
/// 只认类型，不认 "certificate" 之类的文字。CONNECT 隧道失败就是代理出错，可以重试。
fn classify_transport(error: &(dyn StdError + 'static)) -> Class {
    if causes(error).any(|cause| cause.downcast_ref::<rustls::Error>().is_some()) {
        return (FailureKind::Fatal, "tls_error", FailureReason::TlsError);
    }
    if causes(error).any(|cause| cause.to_string().starts_with(TUNNEL_ERROR_PREFIX)) {
        return (
            FailureKind::Transient,
            "proxy_error",
            FailureReason::ProxyError,
        );
    }
    (
        FailureKind::Transient,
        "network_error",
        FailureReason::NetworkError,
    )
}

/// 错误链（含自身），最多 [`MAX_CAUSE_DEPTH`] 层。带 payload 的 `io::Error` 跟着 payload 往下走：
/// 它的 `source()` 会跳过 payload，而 TLS 握手失败的 `rustls::Error` 就是 payload。
fn causes<'a>(
    error: &'a (dyn StdError + 'static),
) -> impl Iterator<Item = &'a (dyn StdError + 'static)> {
    let mut next = Some(error);
    std::iter::from_fn(move || {
        let current = next?;
        next = match current
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
        {
            Some(payload) => Some(payload as &(dyn StdError + 'static)),
            None => current.source(),
        };
        Some(current)
    })
    .take(MAX_CAUSE_DEPTH)
}

/// 错误文本接上 source 链，和原版一样最多往下 6 层；上层文本里已有的原因不重复。
fn with_causes(error: &(dyn StdError + 'static)) -> String {
    let mut text = error.to_string();
    for cause in causes(error).skip(1).take(6) {
        let message = cause.to_string();
        if !text.contains(&message) {
            text.push_str(": ");
            text.push_str(&message);
        }
    }
    text
}

impl ProviderError {
    /// 响应体或流帧里的业务失败优先于状态码：429 的配额耗尽不能重试，400 的 1302 可以。
    fn business(&self) -> Option<crate::business::BusinessMapping> {
        match self {
            Self::Http { status, body } | Self::RetryableHttp { status, body, .. } => {
                crate::business::classify_http(*status, body)
            }
            Self::Provider { code, message } => {
                crate::business::classify_provider(code.as_deref(), message)
            }
            _ => None,
        }
    }

    /// 唯一的分类入口，顺序照原版 `classifyModelFailure`：业务失败优先，
    /// 其次是流停顿、网络错误链、状态码和流里的文案。
    pub fn details(&self) -> FailureDetails {
        let (kind, code, reason) = self.classify();
        let (status_code, retry_after_ms) = match self {
            Self::Http { status, .. } => (Some(*status), None),
            Self::RetryableHttp {
                status,
                retry_after_ms,
                ..
            } => (Some(*status), *retry_after_ms),
            _ => (None, None),
        };
        FailureDetails {
            kind,
            code,
            reason,
            retry_after_ms,
            status_code,
        }
    }

    fn classify(&self) -> Class {
        if let Some(mapping) = self.business() {
            return (mapping.kind, mapping.code, mapping.reason);
        }
        match self {
            Self::Http { status, body } | Self::RetryableHttp { status, body, .. } => {
                classify_status(*status, body)
            }
            Self::Network(error) => classify_network(error),
            Self::StreamStalled(_) => (
                FailureKind::Transient,
                "stream_stalled",
                FailureReason::StreamIdleTimeout,
            ),
            Self::Stream(message) => classify_text(message),
            Self::Provider { code, message } => classify_text(&format!(
                "{} {message}",
                code.as_deref().unwrap_or_default()
            )),
            Self::MissingApiKey(_) => (
                FailureKind::Fatal,
                "missing_api_key",
                FailureReason::ProviderNotConfigured,
            ),
            Self::UnknownProvider(_) => (
                FailureKind::Fatal,
                "unknown_provider",
                FailureReason::ProviderNotConfigured,
            ),
            Self::InvalidToolInput(_) | Self::InvalidOption(_) => (
                FailureKind::Fatal,
                "invalid_request",
                FailureReason::InvalidRequest,
            ),
        }
    }

    pub fn kind(&self) -> FailureKind {
        self.details().kind
    }

    /// Anthropic 拒绝回放的思考块签名（换模型或内容被改动）。只匹配确认过的窄文案，
    /// 避免把别的 invalid_request 当成可以改写历史重试。
    pub fn is_thinking_signature_rejection(&self) -> bool {
        let Self::Http { status: 400, body } = self else {
            return false;
        };
        // 实际文案是 "Invalid `signature` in `thinking` block"，反引号不影响判定
        let message = body.to_lowercase().replace('`', "");
        if message.contains("signature in thinking block") {
            return true;
        }
        let names_thinking_block =
            message.contains("thinking block") || message.contains("redacted_thinking");
        let names_signature_failure =
            message.contains("cannot be modified") || message.contains("invalid signature");
        names_thinking_block && names_signature_failure
    }

    /// 对外的稳定错误码（事件与日志用）。
    pub fn code(&self) -> &'static str {
        self.details().code
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_context_errors_from_status_and_text() {
        let e = ProviderError::Http {
            status: 400,
            body: "This model's maximum context length is 8192 tokens".into(),
        };
        assert_eq!(e.kind(), FailureKind::ContextExceeded);
        let e = ProviderError::Http {
            status: 400,
            body: r#"{"error":{"code":"context_length_exceeded"}}"#.into(),
        };
        assert_eq!(e.kind(), FailureKind::ContextExceeded);
        let e = ProviderError::Http {
            status: 400,
            body: "prompt is too long: 250000 tokens > 200000 maximum".into(),
        };
        assert_eq!(e.kind(), FailureKind::ContextExceeded);
    }

    #[test]
    fn auth_and_bad_request_are_fatal() {
        for status in [401, 403, 400, 404, 422] {
            let e = ProviderError::Http {
                status,
                body: "nope".into(),
            };
            assert_eq!(e.kind(), FailureKind::Fatal, "status {status}");
        }
    }

    #[test]
    fn server_and_rate_limit_are_transient() {
        for status in [408, 429, 500, 502, 503, 529] {
            let e = ProviderError::RetryableHttp {
                status,
                attempt: 11,
                body: String::new(),
                retry_after_ms: None,
            };
            assert_eq!(e.kind(), FailureKind::Transient, "status {status}");
        }
        assert_eq!(
            ProviderError::StreamStalled(600_000).kind(),
            FailureKind::Transient
        );
        assert_eq!(
            ProviderError::Stream("connection reset by peer".into()).kind(),
            FailureKind::Transient
        );
    }

    #[test]
    fn business_codes_decide_over_the_status() {
        let quota = ProviderError::Http {
            status: 429,
            body: r#"{"error":{"code":"insufficient_quota","message":"no money"}}"#.into(),
        };
        assert_eq!(quota.kind(), FailureKind::Fatal);
        assert_eq!(quota.code(), "rate_limited");

        let busy = ProviderError::Http {
            status: 400,
            body: r#"{"code":1302,"msg":"busy"}"#.into(),
        };
        assert_eq!(busy.kind(), FailureKind::Transient);
        assert_eq!(busy.code(), "rate_limited");

        let overflow = ProviderError::Provider {
            code: Some("1261".into()),
            message: "x".into(),
        };
        assert_eq!(overflow.kind(), FailureKind::ContextExceeded);
        assert_eq!(overflow.code(), "context_exceeded");

        let network = ProviderError::Provider {
            code: Some("1234".into()),
            message: "x".into(),
        };
        assert_eq!(network.kind(), FailureKind::Transient);
        assert_eq!(network.code(), "network_error");
    }

    #[test]
    fn provider_errors_without_a_signal_keep_the_text_rules() {
        let text = ProviderError::Provider {
            code: None,
            message: "stream idle".into(),
        };
        assert_eq!(text.kind(), FailureKind::Transient);
        assert_eq!(text.code(), "stream_error");
        let fatal = ProviderError::Provider {
            code: Some("nope".into()),
            message: "bad".into(),
        };
        assert_eq!(fatal.kind(), FailureKind::Fatal);
        assert_eq!(fatal.code(), "provider_error");
    }

    #[test]
    fn stream_stall_message_matches_original() {
        assert_eq!(
            ProviderError::StreamStalled(600000).to_string(),
            "Model stream stalled: no event received for 600000ms."
        );
    }

    /// 原版 `classifyModelFailure` 的状态码分支：529 是可重试的过载，不是普通服务端错误。
    #[test]
    fn status_codes_map_to_reasons() {
        use FailureKind::*;
        use FailureReason as R;
        let cases = [
            (408, Transient, "model_request_timeout", R::Timeout),
            (429, Transient, "rate_limited", R::RateLimited),
            (529, Transient, "provider_overloaded", R::ProviderOverloaded),
            (503, Transient, "server_error", R::ServerError),
            (409, Transient, "server_error", R::ServerError),
            (401, Fatal, "auth_error", R::AuthFailed),
            (403, Fatal, "auth_error", R::AuthFailed),
            (400, Fatal, "invalid_request", R::InvalidRequest),
            (422, Fatal, "invalid_request", R::InvalidRequest),
            (404, Fatal, "invalid_request", R::Unknown),
        ];
        for (status, kind, code, reason) in cases {
            let details = ProviderError::Http {
                status,
                body: "nope".into(),
            }
            .details();
            assert_eq!(
                (details.kind, details.code, details.reason),
                (kind, code, reason),
                "status {status}"
            );
            assert_eq!(details.status_code, Some(status));
            assert_eq!(details.retry_after_ms, None);
        }
        let exhausted = ProviderError::RetryableHttp {
            status: 529,
            attempt: 11,
            body: String::new(),
            retry_after_ms: Some(41_000),
        }
        .details();
        assert_eq!(exhausted.reason, R::ProviderOverloaded);
        assert_eq!(
            (exhausted.status_code, exhausted.retry_after_ms),
            (Some(529), Some(41_000))
        );
        let context = ProviderError::Http {
            status: 413,
            body: "prompt is too long".into(),
        }
        .details();
        assert_eq!(
            (context.kind, context.reason),
            (ContextExceeded, R::ContextExceeded)
        );
        // 业务码照样带出原因
        let quota = ProviderError::Http {
            status: 429,
            body: r#"{"error":{"code":"insufficient_quota","message":"no money"}}"#.into(),
        }
        .details();
        assert_eq!((quota.kind, quota.reason), (Fatal, R::RateLimited));
    }

    #[test]
    fn stream_text_names_its_reason() {
        let reason = |text: &str| ProviderError::Stream(text.into()).details().reason;
        assert_eq!(
            reason("connection reset by peer"),
            FailureReason::NetworkError
        );
        assert_eq!(
            reason("stream idle timeout"),
            FailureReason::StreamIdleTimeout
        );
        assert_eq!(reason("upstream timed out"), FailureReason::Timeout);
        assert_eq!(
            reason("engine overloaded"),
            FailureReason::ProviderOverloaded
        );
        assert_eq!(reason("bad frame"), FailureReason::Unknown);
        assert_eq!(
            ProviderError::StreamStalled(1).details().reason,
            FailureReason::StreamIdleTimeout
        );
        assert_eq!(
            ProviderError::MissingApiKey("x".into()).details().reason,
            FailureReason::ProviderNotConfigured
        );
    }

    /// 测试用的一层错误：Display 是自己的文字，source 指向下一层。
    #[derive(Debug)]
    struct Layer(&'static str, Option<Box<dyn StdError + Send + Sync>>);

    impl std::fmt::Display for Layer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl StdError for Layer {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            self.1.as_deref().map(|e| e as &(dyn StdError + 'static))
        }
    }

    fn layer(text: &'static str, inner: impl StdError + Send + Sync + 'static) -> Layer {
        Layer(text, Some(Box::new(inner)))
    }

    /// reqwest 握手失败的形状：连接错误 → io::Error → payload 才是 rustls::Error。
    #[test]
    fn tls_is_found_through_io_error_payloads() {
        let tls = rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);
        let io = std::io::Error::new(std::io::ErrorKind::InvalidData, tls);
        let error = layer("error sending request", layer("client error (Connect)", io));
        assert_eq!(
            classify_transport(&error),
            (FailureKind::Fatal, "tls_error", FailureReason::TlsError)
        );
        assert_eq!(
            with_causes(&error),
            "error sending request: client error (Connect): invalid peer certificate: UnknownIssuer"
        );
    }

    #[test]
    fn tunnel_errors_are_proxy_errors() {
        let error = layer(
            "error sending request",
            Layer("tunnel error: proxy authorization required", None),
        );
        assert_eq!(
            classify_transport(&error),
            (
                FailureKind::Transient,
                "proxy_error",
                FailureReason::ProxyError
            )
        );
    }

    /// 原版 `failure-classifier.test.ts`：只有证书相关的文字不算 TLS 失败。
    #[test]
    fn certificate_prose_is_not_a_tls_failure() {
        for text in [
            "certificate setup is incomplete",
            "self-signed certificate in certificate chain",
        ] {
            let error = layer("error sending request", Layer(text, None));
            assert_eq!(
                classify_transport(&error).2,
                FailureReason::NetworkError,
                "{text}"
            );
        }
    }

    #[test]
    fn cause_walk_is_bounded() {
        let mut error = Layer("bottom", None);
        for _ in 0..20 {
            error = layer("layer", error);
        }
        assert_eq!(causes(&error).count(), MAX_CAUSE_DEPTH);
    }
}

/// 按错误正文追加可执行的提示（当前覆盖要求自定义会话头的网关，如
/// OpenCode Zen 的 `x-opencode-session`）。
pub(crate) fn augment_hint(body: &str) -> String {
    let lower = body.to_lowercase();
    if lower.contains("opencode-session") || lower.contains("missingsessionid") {
        format!(
            "{body}\n（提示：OpenCode Go 端点 https://opencode.ai/zen/go/v1 会自动携带该头；\
             其它网关请在设置「自定义请求头」或 config.toml [providers.X.headers] 配置 \
             `x-opencode-session = \"任意稳定会话标识\"`）"
        )
    } else {
        body.to_string()
    }
}
