//! 静态资源（内嵌 `web/`）：按内容算 ETag，取代手工递增的 `?v=`，SPA 回退到 index.html。

use std::collections::HashMap;
use std::sync::OnceLock;

use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use include_dir::{include_dir, Dir};

static WEB_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/web");

/// FNV-1a：只用来判断内容是否变化，不防篡改。
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn etag_of(path: &str, contents: &[u8]) -> String {
    static TAGS: OnceLock<std::sync::Mutex<HashMap<String, String>>> = OnceLock::new();
    let tags = TAGS.get_or_init(Default::default);
    let mut tags = tags.lock().unwrap_or_else(|p| p.into_inner());
    tags.entry(path.to_string())
        .or_insert_with(|| format!("\"{:016x}\"", fnv1a(contents)))
        .clone()
}

/// 静态文件，SPA fallback 到 index.html。
pub(crate) async fn static_files(uri: axum::http::Uri, headers: HeaderMap) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    let Some(file) = WEB_DIR.get_file(path) else {
        return match WEB_DIR.get_file("index.html") {
            Some(index) => {
                Html(String::from_utf8_lossy(index.contents()).to_string()).into_response()
            }
            None => (StatusCode::NOT_FOUND, "web ui missing").into_response(),
        };
    };
    let etag = etag_of(path, file.contents());
    let not_modified = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == etag);
    if not_modified {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
    }
    (
        [
            (header::CONTENT_TYPE, mime_of(path).to_string()),
            (header::CACHE_CONTROL, "no-cache".to_string()),
            (header::ETAG, etag),
        ],
        file.contents().to_vec(),
    )
        .into_response()
}

pub(crate) fn mime_of(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("json" | "map") => "application/json",
        Some("wasm") => "application/wasm",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("mp3") => "audio/mpeg",
        Some("md" | "txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_scripts_get_a_javascript_mime() {
        assert!(mime_of("vendor/preact.mjs").starts_with("text/javascript"));
        assert!(mime_of("src/main.js").starts_with("text/javascript"));
        assert_eq!(mime_of("x.wasm"), "application/wasm");
        assert_eq!(mime_of("x.woff2"), "font/woff2");
        assert_eq!(mime_of("assets/pop.mp3"), "audio/mpeg");
        assert_eq!(mime_of("x.unknown"), "application/octet-stream");
    }

    #[test]
    fn etag_follows_content() {
        assert_ne!(fnv1a(b"a"), fnv1a(b"b"));
        assert_eq!(fnv1a(b"a"), fnv1a(b"a"));
    }

    #[tokio::test]
    async fn conditional_request_gets_304_and_unknown_path_falls_back() {
        let uri: axum::http::Uri = "/index.html".parse().unwrap();
        let first = static_files(uri.clone(), HeaderMap::new()).await;
        assert_eq!(first.status(), StatusCode::OK);
        let etag = first.headers().get(header::ETAG).unwrap().clone();

        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, etag);
        let second = static_files(uri, headers).await;
        assert_eq!(second.status(), StatusCode::NOT_MODIFIED);

        let spa = static_files("/some/route".parse().unwrap(), HeaderMap::new()).await;
        assert_eq!(spa.status(), StatusCode::OK);
    }
}
