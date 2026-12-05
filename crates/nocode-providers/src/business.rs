//! Provider 业务码：响应体里的业务失败 → 失败分类。
//!
//! 对应原 `adapters/src/model/failure-provider-business-codes.ts`、
//! `provider-finish-business-error.ts` 与 `model-execution.ts` 的
//! `readProviderBusinessFailureFromBody`。部分 provider 把限流、断连甚至超窗都放在
//! HTTP 200 或 SSE error 帧里，只看状态码会误判成空回复或可重试错误。
//!
//! 账号类业务码（1005、1006、3001、3006–3010）属于 Coding Plan，没有对应功能，不入表，
//! 走下面的通用分类。

use serde_json::Value;

use crate::error::{is_context_error_text, FailureKind, FailureReason, ProviderError};

/// NoCode 二次包装时的外层码，不是上游业务码。
const PROVIDER_BUSINESS_ERROR_WRAPPER_CODE: &str = "PROVIDER_BUSINESS_ERROR";
const BUSINESS_ERROR_MESSAGE: &str = "Provider returned a business error.";
const INTERNAL_NETWORK_MESSAGES: [&str; 3] = [
    "500 internal network error",
    "internal network error",
    "internal network failure",
];

/// 业务失败的分类结果：决定回合怎么继续、对外的稳定错误码，以及原版契约里的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusinessMapping {
    pub kind: FailureKind,
    pub code: &'static str,
    pub reason: FailureReason,
}

const fn transient(code: &'static str, reason: FailureReason) -> BusinessMapping {
    BusinessMapping {
        kind: FailureKind::Transient,
        code,
        reason,
    }
}

const fn fatal(code: &'static str, reason: FailureReason) -> BusinessMapping {
    BusinessMapping {
        kind: FailureKind::Fatal,
        code,
        reason,
    }
}

const SERVER_ERROR: BusinessMapping = transient("server_error", FailureReason::ServerError);
const NETWORK_ERROR: BusinessMapping = transient("network_error", FailureReason::NetworkError);
const TIMEOUT: BusinessMapping = transient("model_request_timeout", FailureReason::Timeout);
const RATE_LIMITED: BusinessMapping = transient("rate_limited", FailureReason::RateLimited);
const OVERLOADED: BusinessMapping =
    transient("provider_overloaded", FailureReason::ProviderOverloaded);
const CONTEXT_EXCEEDED: BusinessMapping = BusinessMapping {
    kind: FailureKind::ContextExceeded,
    code: "context_exceeded",
    reason: FailureReason::ContextExceeded,
};
/// 长期配额、套餐权限、公平使用限制：要用户充值或等额度重置，不能当普通 429 重试。
const QUOTA_EXHAUSTED: BusinessMapping = fatal("rate_limited", FailureReason::RateLimited);
const TERMINAL: BusinessMapping = fatal("provider_error", FailureReason::Unknown);
const AUTH_FAILED: BusinessMapping = fatal("auth_error", FailureReason::AuthFailed);
const INVALID_REQUEST: BusinessMapping = fatal("invalid_request", FailureReason::InvalidRequest);

/// 查业务码。
pub fn mapping(code: &str) -> Option<BusinessMapping> {
    Some(match code {
        "500" | "1120" | "1230" | "2007" => SERVER_ERROR,
        "1234" => NETWORK_ERROR,
        "1261" => CONTEXT_EXCEEDED,
        "1113" | "1309" | "1311" | "1008" | "1314" | "1315" => TERMINAL,
        "1302" | "1303" | "1305" | "3002" | "rate_limit_reached_error" | "rate_limit_error" => {
            RATE_LIMITED
        }
        "1304"
        | "1308"
        | "1310"
        | "1313"
        | "1316"
        | "1317"
        | "1318"
        | "1319"
        | "1320"
        | "1321"
        | "2056"
        | "20097"
        | "insufficient_quota"
        | "credit_balance_exhausted"
        | "organization_spend_limit_exceeded"
        | "project_spend_limit_exceeded"
        | "organization_usage_limit_exceeded"
        | "exceeded_current_quota_error" => QUOTA_EXHAUSTED,
        "1312" | "engine_overloaded_error" | "overloaded_error" => OVERLOADED,
        _ => return None,
    })
}

/// 响应体里读到的业务失败。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BusinessFailure {
    pub code: Option<String>,
    pub message: Option<String>,
}

fn code_value(value: &Value) -> Option<String> {
    let text = match value {
        Value::Number(number) => number
            .as_i64()
            .map(|n| n.to_string())
            .or_else(|| number.as_f64().map(|n| (n.trunc() as i64).to_string()))?,
        Value::String(text) => text.trim().to_string(),
        _ => return None,
    };
    (!text.is_empty() && !text.eq_ignore_ascii_case(PROVIDER_BUSINESS_ERROR_WRAPPER_CODE))
        .then_some(text)
}

/// 二次包装后的外层 code 是包装类型，真实上游码在 providerCode，所以 code 排在后面。
fn read_code(body: &Value) -> Option<String> {
    let error = &body["error"];
    [
        &body["providerCode"],
        &error["providerCode"],
        &body["error_code"],
        &error["error_code"],
        &body["code"],
        &error["code"],
    ]
    .into_iter()
    .find_map(code_value)
}

fn message_value(value: &Value) -> Option<String> {
    let collapsed = value
        .as_str()?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!collapsed.is_empty()).then_some(collapsed)
}

fn read_message(body: &Value) -> Option<String> {
    let error = &body["error"];
    [
        &body["msg"],
        &body["message"],
        &error["msg"],
        &error["message"],
        error,
    ]
    .into_iter()
    .find_map(message_value)
}

fn is_non_zero_code(code: &str) -> bool {
    code.parse::<f64>()
        .map_or(true, |number| !number.is_finite() || number != 0.0)
}

/// `success: false` 或非零业务码算失败；普通响应里常见的 `code: 0` 不算。
pub fn read_failure(body: &Value) -> Option<BusinessFailure> {
    if !body.is_object() {
        return None;
    }
    let code = read_code(body);
    let failed_by_code = code.as_deref().is_some_and(is_non_zero_code);
    if body["success"] != Value::Bool(false) && !failed_by_code {
        return None;
    }
    Some(BusinessFailure {
        code,
        message: read_message(body),
    })
}

/// OpenAI 兼容 schema 的 code 比 type 更具体：type 可能统一成 insufficient_quota，
/// 而 code 才区分余额或组织/项目上限。只取表里有的，未知码继续走通用分类。
fn mapped_error_code(body: &Value) -> Option<String> {
    let error = if body["error"].is_object() {
        &body["error"]
    } else {
        body
    };
    [&error["code"], &error["type"]]
        .into_iter()
        .filter_map(code_value)
        .find(|code| mapping(code).is_some())
}

/// BigModel/Z.AI 的 SSE error 有时只有 `[1302][...][request_id]` 文案。只解析这个强格式
/// 前缀，避免把普通限流文案误判成业务码。
fn bracketed_code(message: &str) -> Option<String> {
    let rest = message.trim().strip_prefix('[')?;
    let digits = rest.get(..4)?;
    (digits.bytes().all(|b| b.is_ascii_digit()) && rest[4..].starts_with("]["))
        .then(|| digits.to_string())
}

fn is_network_code(code: &str) -> bool {
    matches!(
        code.to_ascii_uppercase().as_str(),
        "ECONNRESET"
            | "ECONNREFUSED"
            | "EAI_AGAIN"
            | "ENOTFOUND"
            | "ENETUNREACH"
            | "EHOSTUNREACH"
            | "UND_ERR_SOCKET"
            | "UND_ERR_CONNECT_TIMEOUT"
            | "NETWORK_ERROR"
            | "NETWORK_ERROR_RETRYABLE"
    )
}

fn is_timeout_code(code: &str) -> bool {
    matches!(
        code.to_ascii_uppercase().as_str(),
        "ETIMEDOUT"
            | "ETIMEOUT"
            | "UND_ERR_CONNECT_TIMEOUT"
            | "UND_ERR_HEADERS_TIMEOUT"
            | "UND_ERR_BODY_TIMEOUT"
    )
}

fn is_internal_network_failure(error_type: Option<&str>, message: &str) -> bool {
    error_type.is_some_and(|t| t.trim().eq_ignore_ascii_case("api_error"))
        && INTERNAL_NETWORK_MESSAGES.contains(&message.trim().to_lowercase().as_str())
}

/// 业务码是合法 HTTP 状态码时当状态码用。
fn status_from_code(code: Option<&str>) -> Option<u16> {
    code?
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|status| (100..=599).contains(status))
}

/// 没有映射的业务失败；顺序与原 `classifyProviderBusinessFailure` 一致。
fn classify_unmapped(
    code: Option<&str>,
    message: &str,
    status: Option<u16>,
    error_type: Option<&str>,
) -> BusinessMapping {
    let text = format!("{} {message}", code.unwrap_or_default());
    if is_context_error_text(&text) {
        return CONTEXT_EXCEEDED;
    }
    if status == Some(408) || code.is_some_and(is_timeout_code) {
        return TIMEOUT;
    }
    match status {
        Some(401 | 403) => return AUTH_FAILED,
        Some(404 | 400 | 422) => return INVALID_REQUEST,
        Some(429) => return RATE_LIMITED,
        _ => {}
    }
    if code.is_some_and(is_network_code) || is_internal_network_failure(error_type, message) {
        return NETWORK_ERROR;
    }
    if status.is_some_and(|status| status >= 500) {
        return SERVER_ERROR;
    }
    TERMINAL
}

fn classify(
    code: Option<&str>,
    message: &str,
    status: Option<u16>,
    error_type: Option<&str>,
) -> BusinessMapping {
    code.and_then(mapping)
        .or_else(|| bracketed_code(message).as_deref().and_then(mapping))
        .unwrap_or_else(|| classify_unmapped(code, message, status, error_type))
}

/// 非 2xx 响应体。不是业务失败时返回 None，由状态码决定。
pub fn classify_http(status: u16, body: &str) -> Option<BusinessMapping> {
    let parsed: Value = serde_json::from_str(body.trim()).ok()?;
    if let Some(failure) = read_failure(&parsed) {
        let message = failure.message.unwrap_or_default();
        let error_type = parsed["error"]["type"].as_str();
        return Some(classify(
            failure.code.as_deref(),
            &message,
            Some(status),
            error_type,
        ));
    }
    if let Some(code) = mapped_error_code(&parsed) {
        return mapping(&code);
    }
    let message = read_message(&parsed).unwrap_or_default();
    let error_type = parsed["error"]["type"].as_str();
    is_internal_network_failure(error_type, &message).then_some(NETWORK_ERROR)
}

/// 流里的失败（`ProviderError::Provider`）。没有业务信号时返回 None，继续按文案判定，
/// 否则普通限流文案会被误判成终止错误。
pub fn classify_provider(code: Option<&str>, message: &str) -> Option<BusinessMapping> {
    let status = status_from_code(code);
    let signal = code
        .and_then(mapping)
        .or_else(|| bracketed_code(message).as_deref().and_then(mapping));
    if signal.is_some() {
        return signal;
    }
    let classified = classify_unmapped(code, message, status, code);
    (classified != TERMINAL)
        .then_some(classified)
        .filter(|_| code.is_some())
}

/// 这次非 2xx 响应值不值得重试。
pub(crate) fn is_http_retryable(status: u16, body: &str) -> bool {
    classify_http(status, body).map_or_else(
        || crate::retry::is_retryable_status(status),
        |mapping| mapping.kind == FailureKind::Transient,
    )
}

/// 流帧（或 HTTP 200 的 JSON）里的失败。`event` 是 SSE 事件名：`error` 帧没有业务码也算失败。
pub(crate) fn stream_failure(body: &Value, event: Option<&str>) -> Option<ProviderError> {
    let failure = read_failure(body).or_else(|| {
        let error_frame = event.is_some_and(|e| e.eq_ignore_ascii_case("error"))
            || body["error"].is_object()
            || body["error"].is_string();
        error_frame.then(|| BusinessFailure {
            code: read_code(body),
            message: read_message(body),
        })
    })?;
    let code = mapped_error_code(body)
        .or(failure.code)
        .or_else(|| code_value(&body["error"]["type"]));
    Some(ProviderError::Provider {
        code,
        message: failure
            .message
            .unwrap_or_else(|| BUSINESS_ERROR_MESSAGE.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn known_codes_keep_their_retry_semantics() {
        assert_eq!(mapping("1234"), Some(NETWORK_ERROR));
        assert_eq!(mapping("1261"), Some(CONTEXT_EXCEEDED));
        assert_eq!(mapping("1302").unwrap().kind, FailureKind::Transient);
        assert_eq!(mapping("1304").unwrap().kind, FailureKind::Fatal);
        assert_eq!(mapping("insufficient_quota").unwrap().code, "rate_limited");
        assert_eq!(
            mapping("overloaded_error").unwrap().kind,
            FailureKind::Transient
        );
        assert_eq!(mapping("1008").unwrap().kind, FailureKind::Fatal);
    }

    #[test]
    fn account_only_codes_are_not_mapped() {
        for code in [
            "1005", "1006", "3001", "3006", "3007", "3008", "3009", "3010",
        ] {
            assert_eq!(mapping(code), None, "{code}");
        }
    }

    #[test]
    fn success_false_and_non_zero_codes_are_failures() {
        let failure = read_failure(&json!({"success": false, "msg": " 余额\n不足 "})).unwrap();
        assert_eq!(failure.code, None);
        assert_eq!(failure.message.as_deref(), Some("余额 不足"));

        let failure = read_failure(&json!({"code": 1302, "message": "busy"})).unwrap();
        assert_eq!(failure.code.as_deref(), Some("1302"));

        let nested = read_failure(&json!({"error": {"code": "1234", "message": "x"}})).unwrap();
        assert_eq!(nested.code.as_deref(), Some("1234"));

        assert_eq!(read_failure(&json!({"code": 0, "msg": "success"})), None);
        assert_eq!(read_failure(&json!({"code": "0"})), None);
        assert_eq!(read_failure(&json!({"choices": []})), None);
        assert_eq!(read_failure(&json!([1])), None);
    }

    #[test]
    fn the_wrapper_code_is_not_a_business_code() {
        let failure = read_failure(&json!({
            "code": "PROVIDER_BUSINESS_ERROR",
            "providerCode": 1261,
        }))
        .unwrap();
        assert_eq!(failure.code.as_deref(), Some("1261"));
        assert_eq!(
            read_failure(&json!({"code": "provider_business_error"})),
            None
        );
    }

    #[test]
    fn http_bodies_override_the_status_code() {
        let terminal = classify_http(
            429,
            r#"{"error":{"code":"insufficient_quota","message":"x"}}"#,
        );
        assert_eq!(terminal.unwrap().kind, FailureKind::Fatal);

        let retry = classify_http(400, r#"{"code":1302,"msg":"busy"}"#);
        assert_eq!(retry.unwrap().kind, FailureKind::Transient);

        let overloaded = classify_http(
            529,
            r#"{"type":"error","error":{"type":"overloaded_error"}}"#,
        );
        assert_eq!(overloaded, Some(OVERLOADED));

        let by_type = classify_http(429, r#"{"error":{"type":"insufficient_quota"}}"#);
        assert_eq!(by_type.unwrap().kind, FailureKind::Fatal);

        // 非零 code 已经算业务失败，按 code 分类，不再回头看 type
        let by_code = classify_http(429, r#"{"error":{"code":"x","type":"insufficient_quota"}}"#);
        assert_eq!(by_code, Some(RATE_LIMITED));
    }

    #[test]
    fn unmapped_failures_fall_back_on_the_status() {
        let classified = |status, body| classify_http(status, body).unwrap();
        assert_eq!(classified(401, r#"{"code":"bad_key"}"#), AUTH_FAILED);
        assert_eq!(classified(404, r#"{"code":"no_model"}"#), INVALID_REQUEST);
        assert_eq!(classified(422, r#"{"code":"nope"}"#), INVALID_REQUEST);
        assert_eq!(classified(429, r#"{"code":"slow_down"}"#), RATE_LIMITED);
        assert_eq!(classified(408, r#"{"code":"late"}"#), TIMEOUT);
        assert_eq!(classified(503, r#"{"code":"maintenance"}"#), SERVER_ERROR);
        assert_eq!(classified(418, r#"{"code":"teapot"}"#), TERMINAL);
        assert_eq!(
            classified(400, r#"{"code":"context_length_exceeded"}"#),
            CONTEXT_EXCEEDED
        );
        assert_eq!(classify_http(500, "not json"), None);
        assert_eq!(classify_http(500, r#"{"error":{"message":"boom"}}"#), None);
    }

    #[test]
    fn internal_network_messages_are_retryable() {
        let body = r#"{"error":{"type":"api_error","message":"Internal Network Failure"}}"#;
        assert_eq!(classify_http(500, body), Some(NETWORK_ERROR));
        assert_eq!(
            classify_provider(Some("api_error"), "500 Internal Network Error"),
            Some(NETWORK_ERROR)
        );
        assert_eq!(classify_provider(Some("api_error"), "boom"), None);
    }

    #[test]
    fn bracketed_messages_carry_the_code() {
        assert_eq!(
            bracketed_code("[1302][rate limited][abc]").as_deref(),
            Some("1302")
        );
        assert_eq!(bracketed_code("[1302] rate limited"), None);
        assert_eq!(bracketed_code("rate limited [1302][x]"), None);
        assert_eq!(bracketed_code("[13][x]"), None);
        assert_eq!(bracketed_code("[中文字符][x]"), None);
        assert_eq!(
            classify_provider(None, "[1302][slow down][id]"),
            Some(RATE_LIMITED)
        );
        assert_eq!(
            classify_provider(Some("whatever"), "[1261][too long]"),
            Some(CONTEXT_EXCEEDED)
        );
    }

    #[test]
    fn stream_failures_without_a_signal_fall_through() {
        assert_eq!(classify_provider(None, "rate limited, try later"), None);
        assert_eq!(classify_provider(Some("weird"), "no idea"), None);
        assert_eq!(
            classify_provider(Some("ECONNRESET"), "reset"),
            Some(NETWORK_ERROR)
        );
        assert_eq!(
            classify_provider(Some("network_error"), "x"),
            Some(NETWORK_ERROR)
        );
        assert_eq!(
            classify_provider(Some("UND_ERR_BODY_TIMEOUT"), "x"),
            Some(TIMEOUT)
        );
        assert_eq!(classify_provider(Some("429"), "x"), Some(RATE_LIMITED));
        assert_eq!(classify_provider(Some("503"), "x"), Some(SERVER_ERROR));
    }

    #[test]
    fn stream_frames_report_failures() {
        let frame = json!({"success": false, "msg": "nope"});
        let error = stream_failure(&frame, None).unwrap();
        assert_eq!(error.to_string(), "provider error: nope");

        let frame = json!({"error": {"type": "overloaded_error", "message": "busy"}});
        match stream_failure(&frame, None).unwrap() {
            ProviderError::Provider { code, message } => {
                assert_eq!(code.as_deref(), Some("overloaded_error"));
                assert_eq!(message, "busy");
            }
            other => panic!("unexpected: {other:?}"),
        }

        let bare = stream_failure(&json!({"detail": "x"}), Some("ERROR")).unwrap();
        assert_eq!(
            bare.to_string(),
            format!("provider error: {BUSINESS_ERROR_MESSAGE}")
        );

        assert!(stream_failure(&json!({"choices": []}), None).is_none());
        assert!(stream_failure(&json!({"error": null}), None).is_none());
    }
}
