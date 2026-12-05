//! 正文提取与模型提示。对应原 `webfetch-content.ts`、`webfetch-processing.ts`。

use std::sync::OnceLock;

use regex::{Captures, Regex, RegexBuilder};

pub const MAX_MODEL_INPUT_CHARS: usize = 100_000;

/// 可提取文本的 MIME。空 MIME 当文本处理。
pub fn is_text_like_mime(mime: &str) -> bool {
    mime.is_empty()
        || mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/javascript"
                | "application/x-javascript"
        )
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
}

pub fn extract_readable_content(body: &[u8], content_type: &str) -> Result<String, String> {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if !is_text_like_mime(&mime) {
        let shown = if mime.is_empty() {
            "unknown"
        } else {
            mime.as_str()
        };
        return Err(format!("Unsupported WebFetch content type: {shown}"));
    }
    let text = String::from_utf8_lossy(body);
    if mime == "text/html" || mime == "application/xhtml+xml" || content_type.contains("html") {
        return Ok(html_to_markdown(&text));
    }
    Ok(text.trim().to_string())
}

/// 送进副模型之前按 UTF-16 长度截断，返回内容与是否截断。
pub fn truncate_content_for_model(content: &str) -> (String, bool) {
    if content.encode_utf16().count() <= MAX_MODEL_INPUT_CHARS {
        return (content.to_string(), false);
    }
    const SUFFIX: &str = "\n\n[WebFetch content truncated before prompt processing]";
    let max_body = MAX_MODEL_INPUT_CHARS.saturating_sub(SUFFIX.encode_utf16().count());
    let mut units = 0;
    let mut end = content.len();
    for (index, c) in content.char_indices() {
        if units + c.len_utf16() > max_body {
            end = index;
            break;
        }
        units += c.len_utf16();
    }
    (format!("{}{SUFFIX}", &content[..end]), true)
}

/// 预先批准的文档站放宽引用限制，其余站点要遵守 125 字引用规则。
pub fn build_processing_prompt(content: &str, prompt: &str, preapproved_url: bool) -> String {
    let instruction = if preapproved_url {
        "Provide a concise response based on the content above. Include relevant details, code examples, and documentation excerpts as needed.".to_string()
    } else {
        [
            "Provide a concise response based only on the content above. In your response:",
            " - Enforce a strict 125-character maximum for quotes from any source document. Open Source Software is ok as long as we respect the license.",
            " - Use quotation marks for exact language from articles; any language outside of the quotation should never be word-for-word the same.",
            " - You are not a lawyer and never comment on the legality of your own prompts and responses.",
            " - Never produce or reproduce exact song lyrics.",
        ]
        .join("\n")
    };
    format!("\nWeb page content:\n---\n{content}\n---\n\n{prompt}\n\n{instruction}\n")
}

fn insensitive(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .dot_matches_new_line(true)
        .build()
        .expect("静态正则")
}

struct MarkdownRules {
    comment: Regex,
    script: Regex,
    style: Regex,
    noscript: Regex,
    headings: Vec<(Regex, String)>,
    link: Regex,
    item: Regex,
    line_break: Regex,
    block_close: Regex,
    tag: Regex,
    whitespace: Regex,
}

fn markdown_rules() -> &'static MarkdownRules {
    static RULES: OnceLock<MarkdownRules> = OnceLock::new();
    RULES.get_or_init(|| MarkdownRules {
        comment: Regex::new(r"(?s)<!--.*?-->").expect("静态正则"),
        script: insensitive(r"<script\b.*?</script>"),
        style: insensitive(r"<style\b.*?</style>"),
        noscript: insensitive(r"<noscript\b.*?</noscript>"),
        headings: (1..=6)
            .map(|level| {
                (
                    insensitive(&format!(r"<h{level}\b[^>]*>(.*?)</h{level}>")),
                    format!("\n{} ${{1}}\n", "#".repeat(level)),
                )
            })
            .collect(),
        link: insensitive(r#"<a\b[^>]*href=["']([^"']+)["'][^>]*>(.*?)</a>"#),
        item: insensitive(r"<li\b[^>]*>(.*?)</li>"),
        line_break: insensitive(r"<br\s*/?>"),
        block_close: insensitive(r"</(?:p|div|section|article|header|footer|tr|table|ul|ol)>"),
        tag: Regex::new(r"<[^>]+>").expect("静态正则"),
        whitespace: Regex::new(r"[ \t]+").expect("静态正则"),
    })
}

pub fn html_to_markdown(html: &str) -> String {
    let rules = markdown_rules();
    let mut content = html.to_string();
    for pattern in [&rules.comment, &rules.script, &rules.style, &rules.noscript] {
        content = pattern.replace_all(&content, "").into_owned();
    }
    for (pattern, replacement) in &rules.headings {
        content = pattern
            .replace_all(&content, replacement.as_str())
            .into_owned();
    }
    content = rules
        .link
        .replace_all(&content, "[${2}](${1})")
        .into_owned();
    content = rules.item.replace_all(&content, "\n- ${1}").into_owned();
    content = rules.line_break.replace_all(&content, "\n").into_owned();
    content = rules.block_close.replace_all(&content, "\n").into_owned();
    content = rules.tag.replace_all(&content, "").into_owned();

    let decoded = decode_html_entities(&content);
    let lines: Vec<String> = decoded
        .split('\n')
        .map(|line| rules.whitespace.replace_all(line, " ").trim().to_string())
        .collect();
    // 连续空行压成一行
    let kept: Vec<&str> = lines
        .iter()
        .enumerate()
        .filter(|(index, line)| !line.is_empty() || *index == 0 || !lines[index - 1].is_empty())
        .map(|(_, line)| line.as_str())
        .collect();
    kept.join("\n").trim().to_string()
}

fn decode_html_entities(value: &str) -> String {
    static HEX: OnceLock<Regex> = OnceLock::new();
    static DECIMAL: OnceLock<Regex> = OnceLock::new();
    let code_point = |digits: &str, radix: u32| {
        u32::from_str_radix(digits, radix)
            .ok()
            .and_then(char::from_u32)
            .map(String::from)
    };
    let decoded = value
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    let decoded = HEX
        .get_or_init(|| insensitive(r"&#x([0-9a-f]+);"))
        .replace_all(&decoded, |caps: &Captures| {
            code_point(&caps[1], 16).unwrap_or_else(|| caps[0].to_string())
        });
    DECIMAL
        .get_or_init(|| Regex::new(r"&#(\d+);").expect("静态正则"))
        .replace_all(&decoded, |caps: &Captures| {
            code_point(&caps[1], 10).unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_becomes_light_markdown() {
        let html = r#"<html><head><style>p{}</style><script>alert(1)</script></head>
<body><h1>Title</h1><!-- note --><p>Hello <a href="https://a.b/c">link</a> &amp; more</p>
<ul><li>one</li><li>two</li></ul><noscript>x</noscript>line<br/>break</body></html>"#;
        assert_eq!(
            html_to_markdown(html),
            "# Title\nHello [link](https://a.b/c) & more\n\n- one\n- two\nline\nbreak"
        );
    }

    #[test]
    fn numeric_entities_decode() {
        assert_eq!(decode_html_entities("&#x41;&#66;&#39;"), "AB'");
        // 超出范围的码点保持原样，不能崩
        assert_eq!(decode_html_entities("&#x110000;"), "&#x110000;");
    }

    #[test]
    fn only_text_like_types_are_extracted() {
        assert_eq!(
            extract_readable_content(b" x ", "text/plain; charset=utf-8").unwrap(),
            "x"
        );
        assert_eq!(
            extract_readable_content(b"{}", "application/vnd.api+json").unwrap(),
            "{}"
        );
        assert_eq!(extract_readable_content(b"x", "").unwrap(), "x");
        assert_eq!(
            extract_readable_content(b"<b>x</b>", "text/html").unwrap(),
            "x"
        );
        assert_eq!(
            extract_readable_content(b"%PDF", "application/pdf").unwrap_err(),
            "Unsupported WebFetch content type: application/pdf"
        );
    }

    #[test]
    fn long_content_is_cut_with_a_notice() {
        let (kept, truncated) = truncate_content_for_model(&"x".repeat(100_000));
        assert!(!truncated);
        assert_eq!(kept.len(), 100_000);
        let (kept, truncated) = truncate_content_for_model(&"x".repeat(100_001));
        assert!(truncated);
        assert_eq!(kept.chars().count(), MAX_MODEL_INPUT_CHARS);
        assert!(kept.ends_with("[WebFetch content truncated before prompt processing]"));
    }

    #[test]
    fn prompt_carries_the_quote_rule_unless_preapproved() {
        let strict = build_processing_prompt("body", "what?", false);
        assert!(strict.contains("strict 125-character maximum"));
        assert!(strict.starts_with("\nWeb page content:\n---\nbody\n---\n\nwhat?\n\n"));
        let relaxed = build_processing_prompt("body", "what?", true);
        assert!(!relaxed.contains("125-character"));
        assert!(relaxed.contains("documentation excerpts"));
    }
}
