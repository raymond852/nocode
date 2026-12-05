//! WebFetch：抓取公开 URL、转成 Markdown、用副模型回答 prompt。对应原 `handlers/webfetch*.ts`。
//!
//! 重定向手动处理：只跟随同主机（模 `www.`）的跳转，跨主机的把地址返回给模型重新发起，
//! 否则权限审批按域名的边界就形同虚设。

mod cache;
mod content;
mod guard;
mod preapproved;

use std::time::Duration;

use async_trait::async_trait;
use nocode_providers::network::web_client_builder;
use nocode_providers::NetworkConfig;
use reqwest::header::{HeaderMap, ACCEPT, CONTENT_TYPE, LOCATION, RETRY_AFTER, USER_AGENT};
use serde_json::{json, Value};
use url::Url;

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};
use crate::required_str;
use crate::traits::{PermissionKind, Tool};

pub use cache::{CachedContent, FetchCache};
pub use content::{
    build_processing_prompt, extract_readable_content, html_to_markdown,
    truncate_content_for_model, MAX_MODEL_INPUT_CHARS,
};
pub use guard::{
    assert_literal_egress, is_permitted_redirect, normalize_webfetch_url, redact_url_credentials,
    resolve_public_egress,
};
pub use preapproved::is_preapproved_url;

const DEFAULT_WEBFETCH_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_WEBFETCH_RESPONSE_BYTES: usize = 10 * 1024 * 1024;
const MAX_WEBFETCH_MODEL_BYTES: usize = 100_000;
const MAX_REDIRECTS: usize = 10;
const MAX_PROCESSING_OUTPUT_TOKENS: u32 = 4096;
const WEBFETCH_USER_AGENT: &str = "nocode/0.1";

const WEBFETCH_DESCRIPTION: &str = "Fetches a URL, converts the page to markdown, and answers `prompt` against it using a small fast model.\n\n- Fails on authenticated/private URLs \u{2014} use an authenticated MCP tool or `gh` for those instead.\n- Fails on localhost and other hostnames without a dot; for a local server, use curl via Bash.\n- HTTP is upgraded to HTTPS. Cross-host redirects are returned to you rather than followed; call again with the redirect URL.\n- Responses are cached for 15 minutes per URL.";

pub struct WebFetchTool;

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "WebFetch"
    }

    fn timeout(&self) -> Option<Duration> {
        Some(DEFAULT_WEBFETCH_TIMEOUT)
    }

    fn description(&self) -> &str {
        WEBFETCH_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "format": "uri", "description": "The URL to fetch content from"},
                "prompt": {"type": "string", "description": "The prompt to run on the fetched content"}
            },
            "required": ["url", "prompt"]
        })
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::Execute
    }

    /// 预先批准的文档站免审批。
    fn permission_for(&self, input: &Value) -> PermissionKind {
        match input.get("url").and_then(Value::as_str) {
            Some(url) if is_preapproved_url(url) => PermissionKind::ReadOnly,
            _ => PermissionKind::Execute,
        }
    }

    fn concurrency_safe(&self, _input: &Value) -> bool {
        true
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::artifact(MAX_WEBFETCH_MODEL_BYTES, MAX_WEBFETCH_MODEL_BYTES)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let (url, prompt) = match (required_str(input, "url"), required_str(input, "prompt")) {
            (Ok(url), Ok(prompt)) => (url, prompt),
            (Err(e), _) | (_, Err(e)) => return ToolOutcome::err(e),
        };
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                ToolOutcome::err("WebFetch was cancelled before the page could be processed")
            }
            outcome = run(&url, &prompt, ctx) => match outcome {
                Ok(result) => ToolOutcome::ok(result),
                Err(message) => ToolOutcome::err(message),
            },
        }
    }
}

async fn run(raw_url: &str, prompt: &str, ctx: &ToolContext) -> Result<String, String> {
    let normalized = normalize_webfetch_url(raw_url)?;
    let cached = ctx.fetch_cache.get(raw_url);
    let fetched = match cached {
        Some(content) => content,
        None => match fetch_and_extract(normalized, &ctx.network).await? {
            Fetched::Content(content) => {
                ctx.fetch_cache.put(raw_url, content.clone());
                content
            }
            Fetched::Redirect(redirect) => return Ok(format_redirect(prompt, &redirect)),
            Fetched::HttpError(error) => return Ok(format_http_error(&error)),
        },
    };
    process_fetched_content(raw_url, prompt, &fetched, ctx).await
}

/// 文档站自己给的 Markdown 不必再过模型；其余都交给副模型按 prompt 提取。
async fn process_fetched_content(
    raw_url: &str,
    prompt: &str,
    fetched: &CachedContent,
    ctx: &ToolContext,
) -> Result<String, String> {
    let preapproved = is_preapproved_url(raw_url);
    if preapproved
        && fetched
            .content_type
            .to_lowercase()
            .contains("text/markdown")
        && fetched.content.encode_utf16().count() < MAX_MODEL_INPUT_CHARS
    {
        return Ok(fetched.content.clone());
    }
    let Some(model) = &ctx.secondary else {
        return Err("Model is not configured for WebFetch prompt processing".to_string());
    };
    let (content, _) = truncate_content_for_model(&fetched.content);
    let text = model
        .generate_text(
            &build_processing_prompt(&content, prompt, preapproved),
            MAX_PROCESSING_OUTPUT_TOKENS,
        )
        .await?;
    let text = text.trim();
    Ok(if text.is_empty() {
        "WebFetch completed, but the extraction model returned no text.".to_string()
    } else {
        text.to_string()
    })
}

struct RedirectContent {
    original_url: String,
    redirect_url: String,
    status: u16,
    status_text: String,
}

struct HttpErrorContent {
    retry_after: Option<String>,
    status: u16,
    status_text: String,
}

enum Fetched {
    Content(CachedContent),
    Redirect(RedirectContent),
    HttpError(HttpErrorContent),
}

fn format_redirect(prompt: &str, redirect: &RedirectContent) -> String {
    [
        "REDIRECT DETECTED: The URL redirects to a different host.".to_string(),
        String::new(),
        format!("Original URL: {}", redirect.original_url),
        format!("Redirect URL: {}", redirect.redirect_url),
        format!("Status: {} {}", redirect.status, redirect.status_text),
        String::new(),
        "To complete your request, I need to fetch content from the redirected URL. Please use WebFetch again with these parameters:".to_string(),
        format!("- url: \"{}\"", redirect.redirect_url),
        format!("- prompt: \"{prompt}\""),
    ]
    .join("\n")
}

fn format_http_error(error: &HttpErrorContent) -> String {
    let retry_after = error
        .retry_after
        .as_ref()
        .map(|value| format!("\nRetry-After: {value}"))
        .unwrap_or_default();
    format!(
        "The server returned HTTP {} {}.{retry_after}\n\nThe response body was not retrieved. If this URL requires authentication, use an authenticated tool (e.g. `gh` for GitHub, or an MCP-provided fetch tool) instead of WebFetch.",
        error.status, error.status_text
    )
}

fn status_text(status: reqwest::StatusCode) -> String {
    status
        .canonical_reason()
        .unwrap_or("Unknown Status")
        .to_string()
}

fn header(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// 只有 1~6 位数字的 Retry-After 才是可信的秒数。
fn sanitize_retry_after(value: Option<String>) -> Option<String> {
    value.filter(|v| (1..=6).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_digit()))
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

enum RedirectStep {
    Follow(Url),
    Terminal(Fetched),
}

/// 判定一次 3xx 的去向。
fn classify_redirect(
    status: reqwest::StatusCode,
    headers: &HeaderMap,
    current: &Url,
) -> Result<RedirectStep, String> {
    let http_error = || {
        RedirectStep::Terminal(Fetched::HttpError(HttpErrorContent {
            retry_after: sanitize_retry_after(header(headers, RETRY_AFTER)),
            status: status.as_u16(),
            status_text: status_text(status),
        }))
    };
    let Some(location) = header(headers, LOCATION).filter(|l| !l.trim().is_empty()) else {
        return Ok(http_error());
    };
    let next = current
        .join(&location)
        .map_err(|_| format!("Redirect Location is not a valid URL: {location}"))?;
    if is_permitted_redirect(current, &next) {
        return Ok(RedirectStep::Follow(next));
    }
    Ok(RedirectStep::Terminal(Fetched::Redirect(RedirectContent {
        original_url: current.to_string(),
        redirect_url: redact_url_credentials(&next),
        status: status.as_u16(),
        status_text: status_text(status),
    })))
}

fn build_client(
    network: &NetworkConfig,
    pinned: Option<(&str, &[std::net::SocketAddr])>,
) -> Result<reqwest::Client, String> {
    let mut builder = web_client_builder(network)?
        .redirect(reqwest::redirect::Policy::none())
        .timeout(DEFAULT_WEBFETCH_TIMEOUT);
    if let Some((host, addresses)) = pinned {
        // 把刚校验过的地址钉住，避免 reqwest 再次解析时被 DNS 换掉
        builder = builder.resolve_to_addrs(host, addresses);
    }
    builder
        .build()
        .map_err(|e| format!("WebFetch request failed: {e}"))
}

/// 底层错误常只有一句笼统的 "error sending request"，把最底层的原因也带上。
fn format_request_error(error: &reqwest::Error) -> String {
    let mut message = error.to_string();
    let mut source = std::error::Error::source(error);
    let mut deepest = None;
    while let Some(cause) = source {
        deepest = Some(cause.to_string());
        source = cause.source();
    }
    if let Some(cause) = deepest.filter(|cause| !message.contains(cause.as_str())) {
        message = format!("{message}: {cause}");
    }
    message
}

/// 读响应体，超过 10MiB 立即中止。
async fn read_limited_body(mut response: reqwest::Response) -> Result<Vec<u8>, String> {
    if let Some(len) = response
        .content_length()
        .filter(|len| *len > MAX_WEBFETCH_RESPONSE_BYTES as u64)
    {
        return Err(format!(
            "HTTP response is too large: content-length={len}, max={MAX_WEBFETCH_RESPONSE_BYTES}"
        ));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format_request_error(&e))?
    {
        if body.len() + chunk.len() > MAX_WEBFETCH_RESPONSE_BYTES {
            return Err(format!(
                "HTTP response is too large: bytes>{MAX_WEBFETCH_RESPONSE_BYTES}"
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn fetch_and_extract(url: Url, network: &NetworkConfig) -> Result<Fetched, String> {
    let mut current = url;
    let mut response = None;
    for _ in 0..=MAX_REDIRECTS {
        // 每次真实 GET 之前都拦一次，代理设置不能绕过这道边界
        assert_literal_egress(&current)?;
        let addresses = resolve_public_egress(&current).await?;
        // 域名才需要钉住；IP 字面量由 reqwest 直接连接
        let domain = match current.host() {
            Some(url::Host::Domain(domain)) => domain.to_string(),
            _ => String::new(),
        };
        let client = if domain.is_empty() {
            build_client(network, None)?
        } else {
            build_client(network, Some((&domain, &addresses)))?
        };
        let reply = client
            .get(current.clone())
            .header(USER_AGENT, WEBFETCH_USER_AGENT)
            .header(ACCEPT, "text/markdown, text/html, */*")
            .send()
            .await
            .map_err(|e| format_request_error(&e))?;
        if !is_redirect_status(reply.status().as_u16()) {
            response = Some(reply);
            break;
        }
        match classify_redirect(reply.status(), reply.headers(), &current)? {
            RedirectStep::Terminal(terminal) => return Ok(terminal),
            RedirectStep::Follow(next) => current = next,
        }
    }
    let Some(response) = response else {
        return Err("WebFetch exceeded the safe redirect limit".to_string());
    };

    let status = response.status();
    if header(
        response.headers(),
        reqwest::header::HeaderName::from_static("x-proxy-error"),
    )
    .as_deref()
        == Some("blocked-by-allowlist")
    {
        let domain = current.host_str().unwrap_or_default();
        return Err(json!({
            "error_type": "EGRESS_BLOCKED",
            "domain": domain,
            "message": format!("Access to {domain} is blocked by the network egress proxy."),
        })
        .to_string());
    }
    if !status.is_success() {
        return Ok(Fetched::HttpError(HttpErrorContent {
            retry_after: sanitize_retry_after(header(response.headers(), RETRY_AFTER)),
            status: status.as_u16(),
            status_text: status_text(status),
        }));
    }

    let content_type = header(response.headers(), CONTENT_TYPE).unwrap_or_default();
    let body = read_limited_body(response).await?;
    let content = extract_readable_content(&body, &content_type)?;
    Ok(Fetched::Content(CachedContent {
        bytes: body.len(),
        content,
        content_type,
        final_url: current.to_string(),
        status: status.as_u16(),
        status_text: status_text(status),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secondary::SecondaryModel;
    use std::sync::{Arc, Mutex};

    struct RecordingModel {
        prompts: Mutex<Vec<String>>,
        reply: String,
    }

    #[async_trait]
    impl SecondaryModel for RecordingModel {
        async fn generate_text(&self, prompt: &str, _max: u32) -> Result<String, String> {
            self.prompts.lock().unwrap().push(prompt.to_string());
            Ok(self.reply.clone())
        }
    }

    fn cached(content: &str, content_type: &str) -> CachedContent {
        CachedContent {
            bytes: content.len(),
            content: content.to_string(),
            content_type: content_type.to_string(),
            final_url: "https://example.com/".to_string(),
            status: 200,
            status_text: "OK".to_string(),
        }
    }

    fn model(reply: &str) -> Arc<RecordingModel> {
        Arc::new(RecordingModel {
            prompts: Mutex::default(),
            reply: reply.to_string(),
        })
    }

    #[tokio::test]
    async fn a_cached_page_is_answered_without_network() {
        let recording = model(" the answer ");
        let ctx = ToolContext::new(std::env::temp_dir()).with_secondary(recording.clone());
        ctx.fetch_cache
            .put("https://example.com/", cached("page body", "text/html"));
        let out = WebFetchTool
            .execute(
                &json!({"url": "https://example.com/", "prompt": "what?"}),
                &ctx,
            )
            .await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(out.output, "the answer");
        let prompts = recording.prompts.lock().unwrap();
        assert!(prompts[0].contains("page body"));
        assert!(prompts[0].contains("125-character"));
    }

    #[tokio::test]
    async fn preapproved_markdown_skips_the_model() {
        let recording = model("unused");
        let ctx = ToolContext::new(std::env::temp_dir()).with_secondary(recording.clone());
        ctx.fetch_cache.put(
            "https://react.dev/learn",
            cached("# Docs", "text/markdown; charset=utf-8"),
        );
        let out = WebFetchTool
            .execute(
                &json!({"url": "https://react.dev/learn", "prompt": "what?"}),
                &ctx,
            )
            .await;
        assert_eq!(out.output, "# Docs");
        assert!(recording.prompts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_empty_model_reply_gets_the_fallback() {
        let ctx = ToolContext::new(std::env::temp_dir()).with_secondary(model("   "));
        ctx.fetch_cache
            .put("https://example.com/", cached("x", "text/plain"));
        let out = WebFetchTool
            .execute(&json!({"url": "https://example.com/", "prompt": "q"}), &ctx)
            .await;
        assert_eq!(
            out.output,
            "WebFetch completed, but the extraction model returned no text."
        );
    }

    #[tokio::test]
    async fn no_secondary_model_is_a_clear_error() {
        let ctx = ToolContext::new(std::env::temp_dir());
        ctx.fetch_cache
            .put("https://example.com/", cached("x", "text/plain"));
        let out = WebFetchTool
            .execute(&json!({"url": "https://example.com/", "prompt": "q"}), &ctx)
            .await;
        assert!(!out.ok);
        assert_eq!(
            out.output,
            "Model is not configured for WebFetch prompt processing"
        );
    }

    #[tokio::test]
    async fn rejected_urls_never_reach_the_network() {
        let ctx = ToolContext::new(std::env::temp_dir());
        for (url, message) in [
            ("https://localhost/", "WebFetch requires a public hostname"),
            (
                "https://u:p@example.com/",
                "WebFetch URLs must not include credentials",
            ),
            (
                "https://127.0.0.1/",
                "WebFetch cannot access private or local IP addresses",
            ),
        ] {
            let out = WebFetchTool
                .execute(&json!({"url": url, "prompt": "q"}), &ctx)
                .await;
            assert_eq!(out.output, message, "{url}");
        }
    }

    #[test]
    fn preapproved_urls_need_no_approval() {
        assert_eq!(
            WebFetchTool.permission_for(&json!({"url": "https://doc.rust-lang.org/std/"})),
            PermissionKind::ReadOnly
        );
        assert_eq!(
            WebFetchTool.permission_for(&json!({"url": "https://example.com/"})),
            PermissionKind::Execute
        );
    }

    #[test]
    fn terminal_texts_match_the_original() {
        let redirect = RedirectContent {
            original_url: "https://a.com/".to_string(),
            redirect_url: "https://b.com/x".to_string(),
            status: 302,
            status_text: "Found".to_string(),
        };
        assert_eq!(
            format_redirect("why", &redirect),
            "REDIRECT DETECTED: The URL redirects to a different host.\n\nOriginal URL: https://a.com/\nRedirect URL: https://b.com/x\nStatus: 302 Found\n\nTo complete your request, I need to fetch content from the redirected URL. Please use WebFetch again with these parameters:\n- url: \"https://b.com/x\"\n- prompt: \"why\""
        );
        let error = HttpErrorContent {
            retry_after: Some("30".into()),
            status: 429,
            status_text: "Too Many Requests".into(),
        };
        assert!(format_http_error(&error).starts_with("The server returned HTTP 429 Too Many Requests.\nRetry-After: 30\n\nThe response body was not retrieved."));
    }

    #[test]
    fn retry_after_must_be_a_short_number() {
        assert_eq!(sanitize_retry_after(Some("120".into())), Some("120".into()));
        assert_eq!(sanitize_retry_after(Some("1234567".into())), None);
        assert_eq!(sanitize_retry_after(Some("Wed, 21 Oct".into())), None);
    }

    #[test]
    fn redirects_are_classified_by_host() {
        let current = Url::parse("https://example.com/a").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(LOCATION, "/b".parse().unwrap());
        match classify_redirect(reqwest::StatusCode::FOUND, &headers, &current).unwrap() {
            RedirectStep::Follow(next) => assert_eq!(next.as_str(), "https://example.com/b"),
            RedirectStep::Terminal(_) => panic!("same host must be followed"),
        }
        headers.insert(LOCATION, "https://other.com/x".parse().unwrap());
        assert!(matches!(
            classify_redirect(reqwest::StatusCode::FOUND, &headers, &current).unwrap(),
            RedirectStep::Terminal(Fetched::Redirect(_))
        ));
        headers.remove(LOCATION);
        assert!(matches!(
            classify_redirect(reqwest::StatusCode::FOUND, &headers, &current).unwrap(),
            RedirectStep::Terminal(Fetched::HttpError(_))
        ));
    }
}
