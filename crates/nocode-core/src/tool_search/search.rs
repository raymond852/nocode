//! ToolSearch 的搜索算法（对齐原版 `core/tool/search/search.ts`）。
//! 查询不做正则解析：`|`、`.*` 都按字面量处理；hint/description 只做词边界包含。

use nocode_tools::DeferredToolSpec;
use regex::Regex;

use crate::mcp::sanitize_part;

struct Tokens {
    /// MCP 的 server / 原始工具名；普通工具是完整名字的小写形式。
    coarse: Vec<String>,
    parts: Vec<String>,
    full: String,
    mcp: bool,
}

fn split_camel(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    let mut previous_lower = false;
    for c in name.chars() {
        if c.is_ascii_uppercase() && previous_lower {
            out.push(' ');
        }
        previous_lower = c.is_ascii_lowercase();
        out.push(c);
    }
    out
}

fn tokenize(tool: &DeferredToolSpec) -> Tokens {
    if let (Some(server), Some(tool_name)) = (&tool.server, &tool.tool) {
        let coarse = vec![server.to_lowercase(), tool_name.to_lowercase()];
        let parts: Vec<String> = coarse
            .iter()
            .flat_map(|value| {
                value
                    .split(|c: char| c.is_whitespace() || c == '_' || c == '.')
                    .filter(|part| !part.is_empty())
                    .map(str::to_string)
            })
            .collect();
        let full = parts.join(" ");
        Tokens {
            coarse,
            parts,
            full,
            mcp: true,
        }
    } else {
        let normalized = split_camel(&tool.name).replace('_', " ").to_lowercase();
        let parts: Vec<String> = normalized.split_whitespace().map(str::to_string).collect();
        Tokens {
            full: parts.join(" "),
            coarse: vec![tool.name.to_lowercase()],
            parts,
            mcp: false,
        }
    }
}

fn resolve_name<'a>(name: &str, catalog: &'a [DeferredToolSpec]) -> Option<&'a str> {
    catalog
        .iter()
        .find(|tool| tool.name == name)
        .map(|tool| tool.name.as_str())
}

fn word_pattern(term: &str) -> Option<Regex> {
    Regex::new(&format!(r"\b{}\b", regex::escape(term))).ok()
}

/// 搜索延迟工具，返回注册名。结果按分数降序、稳定排序。
pub fn search_tools(query: &str, catalog: &[DeferredToolSpec], max_results: usize) -> Vec<String> {
    let max_results = max_results.max(1);
    let lower = query.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("select:") {
        let values = &query[query.len() - rest.len()..];
        let mut out: Vec<String> = Vec::new();
        for value in values.split(',') {
            let name = value.trim();
            let exact = resolve_name(name, catalog);
            if let Some(name) = exact {
                if !out.iter().any(|existing| existing == name) {
                    out.push(name.to_string());
                }
                continue;
            }
            for tool in catalog {
                let raw_match = tool
                    .tool
                    .as_deref()
                    .is_some_and(|tool_name| tool_name == name || sanitize_part(tool_name) == name);
                if raw_match && !out.iter().any(|existing| existing == &tool.name) {
                    out.push(tool.name.clone());
                }
            }
        }
        return out;
    }

    let text = query.to_lowercase();
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    if let Some(exact) = catalog
        .iter()
        .find(|tool| tool.name.to_lowercase() == text)
        .map(|tool| tool.name.clone())
    {
        return vec![exact];
    }
    if let Some(prefix) = text.strip_prefix("mcp__").filter(|rest| !rest.is_empty()) {
        let prefix = format!("mcp__{prefix}");
        let names: Vec<String> = catalog
            .iter()
            .filter(|tool| tool.name.to_lowercase().starts_with(&prefix))
            .take(max_results)
            .map(|tool| tool.name.clone())
            .collect();
        if !names.is_empty() {
            return names;
        }
    }

    let terms: Vec<&str> = text
        .split_whitespace()
        .filter(|term| !term.is_empty())
        .collect();
    let required: Vec<&str> = terms
        .iter()
        .filter(|term| term.starts_with('+') && term.len() > 1)
        .map(|term| &term[1..])
        .collect();
    let keywords: Vec<&str> = if required.is_empty() {
        terms.clone()
    } else {
        required
            .iter()
            .copied()
            .chain(
                terms
                    .iter()
                    .copied()
                    .filter(|term| !(term.starts_with('+') && term.len() > 1)),
            )
            .collect()
    };
    let patterns: Vec<(String, Option<Regex>)> = keywords
        .iter()
        .map(|term| (term.to_string(), word_pattern(term)))
        .collect();
    let pattern_of = |term: &str| {
        patterns
            .iter()
            .find(|(candidate, _)| candidate == term)
            .and_then(|(_, pattern)| pattern.as_ref())
    };

    let mut scored: Vec<(String, i32)> = catalog
        .iter()
        .map(|tool| {
            let tokens = tokenize(tool);
            let description = tool.description.to_lowercase();
            let hint = tool
                .search_hint
                .as_deref()
                .unwrap_or_default()
                .to_lowercase();
            let matches_required = required.iter().all(|term| {
                tokens.parts.iter().any(|part| part.contains(term))
                    || tokens.coarse.iter().any(|part| part.contains(term))
                    || pattern_of(term).is_some_and(|pattern| {
                        pattern.is_match(&description) || pattern.is_match(&hint)
                    })
            });
            if !matches_required {
                return (tool.name.clone(), 0);
            }
            let mut score = 0;
            for term in &keywords {
                let term = *term;
                if tokens.parts.iter().any(|part| part == term) {
                    score += if tokens.mcp { 12 } else { 10 };
                } else if tokens.parts.iter().any(|part| part.contains(term)) {
                    score += if tokens.mcp { 6 } else { 5 };
                }
                if tokens.coarse.iter().any(|part| part == term) {
                    score += if tokens.mcp { 12 } else { 10 };
                } else if tokens.coarse.iter().any(|part| part.contains(term)) {
                    score += if tokens.mcp { 4 } else { 3 };
                }
                if tokens.full.contains(term) && score == 0 {
                    score += 3;
                }
                if let Some(pattern) = pattern_of(term) {
                    if !hint.is_empty() && pattern.is_match(&hint) {
                        score += 4;
                    }
                    if pattern.is_match(&description) {
                        score += 2;
                    }
                }
            }
            (tool.name.clone(), score)
        })
        .filter(|(_, score)| *score > 0)
        .collect();
    scored.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
    scored
        .into_iter()
        .take(max_results)
        .map(|(name, _)| name)
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn mcp(name: &str, tool: &str, description: &str, hint: Option<&str>) -> DeferredToolSpec {
        DeferredToolSpec {
            name: format!("mcp__{name}__{tool}"),
            description: description.to_string(),
            input_schema: json!({"type": "object"}),
            server: Some(name.to_string()),
            tool: Some(tool.to_string()),
            search_hint: hint.map(str::to_string),
            always_load: false,
        }
    }

    fn plain(name: &str, description: &str) -> DeferredToolSpec {
        DeferredToolSpec {
            name: name.to_string(),
            description: description.to_string(),
            input_schema: json!({"type": "object"}),
            server: None,
            tool: None,
            search_hint: None,
            always_load: false,
        }
    }

    #[test]
    fn direct_selection_takes_precedence_and_keeps_order() {
        let catalog = vec![
            mcp("github", "create_issue", "Create an issue", None),
            mcp("github", "list_issues", "List issues", None),
        ];
        assert_eq!(
            search_tools("select:mcp__github__list_issues,create_issue", &catalog, 5),
            ["mcp__github__list_issues", "mcp__github__create_issue"]
        );
    }

    #[test]
    fn exact_and_mcp_prefix_match() {
        let catalog = vec![
            mcp("github", "create_issue", "Create an issue", None),
            mcp("linear", "create_issue", "Create an issue", None),
        ];
        assert_eq!(
            search_tools("mcp__github__create_issue", &catalog, 5),
            ["mcp__github__create_issue"]
        );
        assert_eq!(
            search_tools("mcp__github", &catalog, 5),
            ["mcp__github__create_issue"]
        );
    }

    #[test]
    fn keywords_rank_name_matches_above_description() {
        let catalog = vec![
            plain("Deployer", "Ship a service"),
            plain("Reader", "Read files and deploy notes"),
        ];
        assert_eq!(search_tools("deploy", &catalog, 5), ["Deployer", "Reader"]);
    }

    #[test]
    fn required_terms_filter_results() {
        let catalog = vec![
            mcp(
                "github",
                "create_issue",
                "Create an issue",
                Some("track work"),
            ),
            mcp("github", "list_issues", "List issues", None),
        ];
        assert_eq!(
            search_tools("+list issues", &catalog, 5),
            ["mcp__github__list_issues"]
        );
    }

    #[test]
    fn max_results_truncates_and_empty_query_matches_nothing() {
        let catalog = vec![
            mcp("github", "create_issue", "Create an issue", None),
            mcp("github", "list_issues", "List issues", None),
        ];
        assert_eq!(search_tools("issue", &catalog, 1).len(), 1);
        assert!(search_tools("", &catalog, 5).is_empty());
        assert!(search_tools("nothing-here", &catalog, 5).is_empty());
    }
}
