//! WebSearch：经副模型调用 provider 原生搜索。对应原 `handlers/websearch*.ts`。
//!
//! 只有当前模型支持原生搜索时才有意义：[`crate::tools_for_model`] 不把它放进这类模型的
//! 目录；执行时再查一次，防住经别名或历史调用绕过目录的情况。

use std::collections::HashSet;
use std::sync::OnceLock;

use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Value};

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};
use crate::required_str;
use crate::secondary::{WebSearchRequest, WebSearchSource};
use crate::traits::{normalize_semantic_number, PermissionKind, Tool, UnknownKeys};

pub(crate) const WEB_SEARCH_TOOL_NAME: &str = "WebSearch";
const DEFAULT_MAX_USES: u32 = 8;
const MAX_SOURCE_LINKS: usize = 20;
const WEBSEARCH_DESCRIPTION: &str = "Search the web. Returns result blocks with titles and URLs. US-only.\n\n- The current month is (provided in the conversation below) \u{2014} use this when searching for recent information.\n- `allowed_domains` / `blocked_domains` filter results.\n- After answering from results, end with a \"Sources:\" list of the URLs you used as markdown links.";

pub struct WebSearchTool;

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        WEB_SEARCH_TOOL_NAME
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(60))
    }

    fn aliases(&self) -> &[&str] {
        &["web_search"]
    }

    fn description(&self) -> &str {
        WEBSEARCH_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "minLength": 2, "description": "The search query to use"},
                "allowed_domains": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Only include search results from these domains"
                },
                "blocked_domains": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Never include search results from these domains"
                }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    /// 原版是 `.strict()`：多余的参数报给模型。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Reject
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn normalize_input(&self, mut input: Value) -> Value {
        normalize_semantic_number(&mut input, "maxUses");
        input
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::truncate(10_000, 20_000)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let query = match required_str(input, "query") {
            Ok(query) => query,
            Err(e) => return ToolOutcome::err(e),
        };
        let request = match build_request(query, input) {
            Ok(request) => request,
            Err(message) => {
                return ToolOutcome::failure(format!("InputValidationError: WebSearch: {message}"))
            }
        };
        let Some(model) = &ctx.secondary else {
            return ToolOutcome::err("Model is required for WebSearch");
        };
        if !model.supports_web_search() {
            return ToolOutcome::err("Current model does not support native WebSearch");
        }
        let query = request.query.clone();
        let response = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return ToolOutcome::err("WebSearch was cancelled"),
            response = model.web_search(request) => response,
        };
        match response {
            Ok(response) => {
                let summary = response.summary.trim();
                let mut sources = response.sources.clone();
                sources.extend(extract_sources_from_summary(summary));
                ToolOutcome::ok(format_model_content(
                    &query,
                    summary,
                    &dedupe_sources(sources),
                ))
            }
            Err(message) => ToolOutcome::err(message),
        }
    }
}

fn string_list(input: &Value, key: &str) -> Vec<String> {
    input
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn build_request(query: String, input: &Value) -> Result<WebSearchRequest, String> {
    if query.chars().count() < 2 {
        return Err("query must contain at least 2 character(s)".to_string());
    }
    let allowed_domains = string_list(input, "allowed_domains");
    let blocked_domains = string_list(input, "blocked_domains");
    if !allowed_domains.is_empty() && !blocked_domains.is_empty() {
        return Err("allowed_domains and blocked_domains cannot both be specified".to_string());
    }
    let max_uses = match input.get("maxUses").and_then(Value::as_u64) {
        None => DEFAULT_MAX_USES,
        Some(value @ 1..=8) => value as u32,
        Some(_) => return Err("maxUses must be between 1 and 8".to_string()),
    };
    Ok(WebSearchRequest {
        query,
        allowed_domains,
        blocked_domains,
        max_uses,
    })
}

/// 流式回复里引用有时只出现在 Markdown 正文，补抽一遍。图片链接不算来源。
fn extract_sources_from_summary(summary: &str) -> Vec<WebSearchSource> {
    static LINK: OnceLock<Regex> = OnceLock::new();
    let link =
        LINK.get_or_init(|| Regex::new(r"\[([^\]\n]+)\]\((https?://[^\s)]+)\)").expect("静态正则"));
    link.captures_iter(summary)
        .filter_map(|captures| {
            let whole = captures.get(0)?;
            if summary[..whole.start()].ends_with('!') {
                return None;
            }
            let title = captures[1].trim();
            Some(WebSearchSource {
                url: captures[2].trim().to_string(),
                title: (!title.is_empty()).then(|| title.to_string()),
            })
        })
        .collect()
}

fn dedupe_sources(sources: Vec<WebSearchSource>) -> Vec<WebSearchSource> {
    let mut seen = HashSet::new();
    sources
        .into_iter()
        .filter(|source| seen.insert(source.url.to_lowercase()))
        .collect()
}

fn format_model_content(query: &str, summary: &str, sources: &[WebSearchSource]) -> String {
    let mut lines = vec![
        format!("Web search results for query: \"{query}\""),
        String::new(),
    ];
    if !summary.is_empty() {
        lines.extend(["Summary:".to_string(), summary.to_string(), String::new()]);
    }
    lines.push("Links:".to_string());
    if sources.is_empty() {
        lines.push("- No links found.".to_string());
    }
    for source in sources.iter().take(MAX_SOURCE_LINKS) {
        lines.push(format!(
            "- [{}]({})",
            source.title.as_deref().unwrap_or(&source.url),
            source.url
        ));
    }
    lines.extend([
        String::new(),
        "REMINDER: You MUST include the sources above in your response to the user using markdown hyperlinks.".to_string(),
    ]);
    lines.join("\n").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secondary::{SecondaryModel, WebSearchResponse};
    use std::sync::{Arc, Mutex};

    struct Search {
        supported: bool,
        requests: Mutex<Vec<WebSearchRequest>>,
        response: WebSearchResponse,
    }

    #[async_trait]
    impl SecondaryModel for Search {
        async fn generate_text(&self, _prompt: &str, _max: u32) -> Result<String, String> {
            Err("unused".to_string())
        }
        fn supports_web_search(&self) -> bool {
            self.supported
        }
        async fn web_search(&self, request: WebSearchRequest) -> Result<WebSearchResponse, String> {
            self.requests.lock().unwrap().push(request);
            Ok(self.response.clone())
        }
    }

    fn ctx(supported: bool, response: WebSearchResponse) -> (ToolContext, Arc<Search>) {
        let search = Arc::new(Search {
            supported,
            requests: Mutex::default(),
            response,
        });
        (
            ToolContext::new(std::env::temp_dir()).with_secondary(search.clone()),
            search,
        )
    }

    fn source(url: &str, title: Option<&str>) -> WebSearchSource {
        WebSearchSource {
            url: url.to_string(),
            title: title.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn results_are_formatted_with_a_sources_reminder() {
        let (ctx, search) = ctx(
            true,
            WebSearchResponse {
                summary: "Rust is fast. See [the book](https://doc.rust-lang.org/book/)."
                    .to_string(),
                sources: vec![
                    source("https://rust-lang.org", Some("Rust")),
                    source("https://RUST-lang.org", None),
                ],
            },
        );
        let out = WebSearchTool
            .execute(&json!({"query": "rust speed"}), &ctx)
            .await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            out.output,
            "Web search results for query: \"rust speed\"\n\nSummary:\nRust is fast. See [the book](https://doc.rust-lang.org/book/).\n\nLinks:\n- [Rust](https://rust-lang.org)\n- [the book](https://doc.rust-lang.org/book/)\n\nREMINDER: You MUST include the sources above in your response to the user using markdown hyperlinks."
        );
        assert_eq!(search.requests.lock().unwrap()[0].max_uses, 8);
    }

    #[tokio::test]
    async fn no_links_says_so() {
        let (ctx, _) = ctx(true, WebSearchResponse::default());
        let out = WebSearchTool.execute(&json!({"query": "rust"}), &ctx).await;
        assert!(
            out.output.contains("Links:\n- No links found."),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn links_are_capped() {
        let sources = (0..30)
            .map(|i| source(&format!("https://a.com/{i}"), None))
            .collect();
        let (ctx, _) = ctx(
            true,
            WebSearchResponse {
                summary: String::new(),
                sources,
            },
        );
        let out = WebSearchTool.execute(&json!({"query": "rust"}), &ctx).await;
        assert_eq!(out.output.matches("- [").count(), MAX_SOURCE_LINKS);
    }

    #[tokio::test]
    async fn unsupported_models_and_missing_models_are_reported() {
        let (unsupported, _) = ctx(false, WebSearchResponse::default());
        assert_eq!(
            WebSearchTool
                .execute(&json!({"query": "rust"}), &unsupported)
                .await
                .output,
            "Current model does not support native WebSearch"
        );
        let none = ToolContext::new(std::env::temp_dir());
        assert_eq!(
            WebSearchTool
                .execute(&json!({"query": "rust"}), &none)
                .await
                .output,
            "Model is required for WebSearch"
        );
    }

    #[test]
    fn inputs_are_validated() {
        let build = |query: &str, input: Value| build_request(query.to_string(), &input);
        assert!(build("x", json!({})).is_err());
        assert_eq!(
            build(
                "rust",
                json!({"allowed_domains": ["a"], "blocked_domains": ["b"]})
            )
            .unwrap_err(),
            "allowed_domains and blocked_domains cannot both be specified"
        );
        assert!(build("rust", json!({"maxUses": 9})).is_err());
        assert_eq!(build("rust", json!({"maxUses": 3})).unwrap().max_uses, 3);
    }

    #[test]
    fn image_links_are_not_sources() {
        let found =
            extract_sources_from_summary("![pic](https://a.com/i.png) [doc](https://a.com/d)");
        assert_eq!(found, vec![source("https://a.com/d", Some("doc"))]);
    }
}
