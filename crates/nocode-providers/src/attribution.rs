//! 模型请求的端点相关头。
//!
//! 原版的归因头（`HTTP-Referer` / `X-Title` / `User-Agent` / OpenRouter 分类头）
//! 与 Anthropic `metadata.user_id` 均已移除：请求不再携带任何 NoCode 标识。
//!
//! OpenCode Go（`https://opencode.ai/zen/go/v1`，含子域）要求每个请求带稳定的
//! `x-opencode-session`，值取当前会话 id 去掉内部前缀。host + path 组合精确
//! 匹配 Go 入口，普通 Zen（`/zen/v1`）或其他 OpenCode API 不发送。

const OPENCODE_ROOT_DOMAIN: &str = "opencode.ai";
const OPENCODE_GO_PATH: &str = "/zen/go/v1";
const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";
const SESSION_ID_INTERNAL_PREFIX: &str = "sess_";
const SESSION_ID_SUBAGENT_PREFIX: &str = "subagent_agent_";

/// base URL 是否为 OpenCode Go 入口（host 为 opencode.ai 或其子域，path
/// 忽略大小写与尾斜杠后为 `/zen/go/v1`）。
pub fn is_opencode_go_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let path = url.path().trim_end_matches('/').to_ascii_lowercase();
    (host == OPENCODE_ROOT_DOMAIN || host.ends_with(&format!(".{OPENCODE_ROOT_DOMAIN}")))
        && path == OPENCODE_GO_PATH
}

/// 会话 id → 归因头值：依次剥掉内部前缀（不暴露 `sess_` / `subagent_agent_`）。
fn normalize_session_id(raw: &str) -> String {
    let mut value = raw;
    for prefix in [SESSION_ID_INTERNAL_PREFIX, SESSION_ID_SUBAGENT_PREFIX] {
        if value.starts_with(prefix) && value.len() > prefix.len() {
            value = &value[prefix.len()..];
        }
    }
    if value.is_empty() {
        raw.to_string()
    } else {
        value.to_string()
    }
}

/// OpenCode Go 请求应附加的会话头；无会话 id、空值或非 Go 端点时为 None。
pub fn opencode_go_session_header(
    base_url: &str,
    session_id: Option<&str>,
) -> Option<(&'static str, String)> {
    if !is_opencode_go_base_url(base_url) {
        return None;
    }
    let raw = session_id?.trim();
    if raw.is_empty() {
        return None;
    }
    let value = normalize_session_id(raw);
    // 会话 id 可能来自磁盘上的文件名（session.load 可指定任意 id），
    // 非法头部值直接省略，避免 reqwest .header() 校验 panic。
    reqwest::header::HeaderValue::try_from(value.as_str()).ok()?;
    Some((OPENCODE_SESSION_HEADER, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_opencode_go_endpoint() {
        assert!(is_opencode_go_base_url("https://opencode.ai/zen/go/v1"));
        assert!(is_opencode_go_base_url("https://opencode.ai/zen/go/v1/"));
        assert!(is_opencode_go_base_url("https://API.opencode.ai/zen/go/v1"));
        assert!(is_opencode_go_base_url("https://go.opencode.ai/zen/go/v1"));
        // 普通 Zen / 其他 path / 其他域名都不算
        assert!(!is_opencode_go_base_url("https://opencode.ai/zen/v1"));
        assert!(!is_opencode_go_base_url("https://opencode.ai/zen/go/v2"));
        assert!(!is_opencode_go_base_url("https://example.com/zen/go/v1"));
        assert!(!is_opencode_go_base_url("not a url"));
    }

    #[test]
    fn session_header_uses_normalized_session_id() {
        let base = "https://opencode.ai/zen/go/v1/";
        assert_eq!(
            opencode_go_session_header(base, Some("sess_abc")),
            Some(("x-opencode-session", "abc".to_string()))
        );
        assert_eq!(
            opencode_go_session_header(base, Some("subagent_agent_x1")),
            Some(("x-opencode-session", "x1".to_string()))
        );
        assert_eq!(
            opencode_go_session_header(base, Some("20260101-120000-abcdef")),
            Some(("x-opencode-session", "20260101-120000-abcdef".to_string()))
        );
    }

    #[test]
    fn omits_header_when_not_applicable() {
        assert_eq!(
            opencode_go_session_header("https://opencode.ai/zen/v1", Some("sess_abc")),
            None
        );
        assert_eq!(
            opencode_go_session_header("https://opencode.ai/zen/go/v1", None),
            None
        );
        assert_eq!(
            opencode_go_session_header("https://opencode.ai/zen/go/v1", Some("   ")),
            None
        );
        // 非法头值（换行）不发送，避免 .header() panic
        assert_eq!(
            opencode_go_session_header("https://opencode.ai/zen/go/v1", Some("sess_a\r\nx")),
            None
        );
    }
}
