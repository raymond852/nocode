//! Edit 的匹配策略。对应原 `tool/edit-matchers.ts`。
//!
//! 精确匹配优先，失败后依次尝试：引号归一、去掉 Read 行号前缀、反斜杠转义还原、
//! `\uXXXX` 还原，以及三个宽松策略（逐行 trim、整块缩进、首尾锚点）。`replace_all`
//! 跳过宽松策略：批量替换不能建立在模糊匹配上。

use std::collections::HashSet;

const BLOCK_ANCHOR_MIN_SIMILARITY: f64 = 0.8;
const LEFT_SINGLE_CURLY_QUOTE: char = '\u{2018}';
const RIGHT_SINGLE_CURLY_QUOTE: char = '\u{2019}';
const LEFT_DOUBLE_CURLY_QUOTE: char = '\u{201c}';
const RIGHT_DOUBLE_CURLY_QUOTE: char = '\u{201d}';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchStrategy {
    Exact,
    QuoteNormalized,
    LineNumberPrefixStripped,
    EscapeNormalized,
    UnicodeEscapeNormalized,
    LineTrimmed,
    IndentationFlexible,
    BlockAnchor,
}

impl MatchStrategy {
    fn is_broad(self) -> bool {
        matches!(
            self,
            Self::LineTrimmed | Self::IndentationFlexible | Self::BlockAnchor
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditMatch {
    Matched {
        actual: String,
        strategy: MatchStrategy,
        candidate_count: usize,
    },
    Ambiguous {
        candidate_count: usize,
    },
    NotFound,
}

/// 在 `content` 里定位 `search`。候选里出现不同文本时算歧义。
pub fn find_edit_match(content: &str, search: &str, replace_all: bool) -> EditMatch {
    let strategies = [
        MatchStrategy::Exact,
        MatchStrategy::QuoteNormalized,
        MatchStrategy::LineNumberPrefixStripped,
        MatchStrategy::EscapeNormalized,
        MatchStrategy::UnicodeEscapeNormalized,
        MatchStrategy::LineTrimmed,
        MatchStrategy::IndentationFlexible,
        MatchStrategy::BlockAnchor,
    ];
    for strategy in strategies {
        if replace_all && strategy.is_broad() {
            continue;
        }
        let candidates = collect_candidates(strategy, content, search);
        if candidates.is_empty() {
            continue;
        }
        return to_match(strategy, candidates);
    }
    EditMatch::NotFound
}

/// 转义归一策略命中时，new_string 也按同样规则还原。
pub fn normalize_replacement_for_match(strategy: MatchStrategy, new_string: &str) -> String {
    if strategy == MatchStrategy::EscapeNormalized {
        unescape_visible_characters(new_string)
    } else {
        new_string.to_string()
    }
}

/// 文件里是弯引号、模型写的是直引号时，把替换文本里的直引号恢复成弯引号。
pub fn preserve_quote_style(old_string: &str, actual_old: &str, new_string: &str) -> String {
    if old_string == actual_old {
        return new_string.to_string();
    }
    let mut result = new_string.to_string();
    if actual_old.contains(LEFT_DOUBLE_CURLY_QUOTE) || actual_old.contains(RIGHT_DOUBLE_CURLY_QUOTE)
    {
        result = apply_curly_double_quotes(&result);
    }
    if actual_old.contains(LEFT_SINGLE_CURLY_QUOTE) || actual_old.contains(RIGHT_SINGLE_CURLY_QUOTE)
    {
        result = apply_curly_single_quotes(&result);
    }
    result
}

fn collect_candidates(strategy: MatchStrategy, content: &str, search: &str) -> Vec<String> {
    match strategy {
        MatchStrategy::Exact => substring_candidates(content, search),
        MatchStrategy::QuoteNormalized => quote_normalized_candidates(content, search),
        MatchStrategy::LineNumberPrefixStripped => match strip_read_line_number_prefixes(search) {
            Some(stripped) if stripped != search => substring_candidates(content, &stripped),
            _ => Vec::new(),
        },
        MatchStrategy::EscapeNormalized => {
            transformed_candidates(content, search, unescape_visible_characters)
        }
        MatchStrategy::UnicodeEscapeNormalized => {
            transformed_candidates(content, search, unescape_unicode_characters)
        }
        MatchStrategy::LineTrimmed => line_trimmed_candidates(content, search),
        MatchStrategy::IndentationFlexible => indentation_flexible_candidates(content, search),
        MatchStrategy::BlockAnchor => block_anchor_candidates(content, search),
    }
}

fn to_match(strategy: MatchStrategy, candidates: Vec<String>) -> EditMatch {
    let unique: HashSet<&String> = candidates.iter().collect();
    if unique.len() != 1 {
        return EditMatch::Ambiguous {
            candidate_count: candidates.len(),
        };
    }
    EditMatch::Matched {
        candidate_count: candidates.len(),
        actual: candidates.into_iter().next().unwrap_or_default(),
        strategy,
    }
}

fn substring_candidates(content: &str, search: &str) -> Vec<String> {
    if search.is_empty() {
        return Vec::new();
    }
    content
        .match_indices(search)
        .map(|(_, m)| m.to_string())
        .collect()
}

fn transformed_candidates(
    content: &str,
    search: &str,
    transform: fn(&str) -> String,
) -> Vec<String> {
    let transformed = transform(search);
    if transformed == search {
        return Vec::new();
    }
    substring_candidates(content, &transformed)
}

/// 引号归一的匹配：比较用归一后的字符，取值取文件里原样的片段。
fn quote_normalized_candidates(content: &str, search: &str) -> Vec<String> {
    let content_chars: Vec<char> = content.chars().collect();
    let normalized_content: Vec<char> =
        content_chars.iter().copied().map(normalize_quote).collect();
    let normalized_search: Vec<char> = search.chars().map(normalize_quote).collect();
    if normalized_search.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    let mut position = 0;
    while position + normalized_search.len() <= normalized_content.len() {
        if normalized_content[position..position + normalized_search.len()] == normalized_search[..]
        {
            candidates.push(
                content_chars[position..position + normalized_search.len()]
                    .iter()
                    .collect(),
            );
            position += normalized_search.len();
        } else {
            position += 1;
        }
    }
    candidates
}

fn normalize_quote(c: char) -> char {
    match c {
        LEFT_SINGLE_CURLY_QUOTE | RIGHT_SINGLE_CURLY_QUOTE => '\'',
        LEFT_DOUBLE_CURLY_QUOTE | RIGHT_DOUBLE_CURLY_QUOTE => '"',
        other => other,
    }
}

/// 模型把 Read 的 `N<TAB>` 行号前缀带进 old_string 时去掉；必须每行都有前缀。
pub fn strip_read_line_number_prefixes(search: &str) -> Option<String> {
    search
        .split('\n')
        .map(strip_line_number_prefix)
        .collect::<Option<Vec<_>>>()
        .map(|lines| lines.join("\n"))
}

fn strip_line_number_prefix(line: &str) -> Option<&str> {
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let rest = &line[digits..];
    rest.strip_prefix(": ").or_else(|| rest.strip_prefix('\t'))
}

fn unescape_visible_characters(search: &str) -> String {
    let mut out = String::with_capacity(search.len());
    let mut chars = search.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('n') => {
                chars.next();
                out.push('\n');
            }
            Some('t') => {
                chars.next();
                out.push('\t');
            }
            Some('r') => {
                chars.next();
                out.push('\r');
            }
            Some(token @ ('"' | '\'' | '`' | '\\' | '$')) => {
                chars.next();
                out.push(token);
            }
            _ => out.push('\\'),
        }
    }
    out
}

/// `\uXXXX` 还原成字符；`\\` 是转义的反斜杠，跳过以免误判后面的 `u`。
/// 孤立代理项在 Rust 字符串里放不下，保持原样。
fn unescape_unicode_characters(search: &str) -> String {
    let chars: Vec<char> = search.chars().collect();
    let mut out = String::with_capacity(search.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '\\' {
            if chars.get(index + 1) == Some(&'\\') {
                out.push_str("\\\\");
                index += 2;
                continue;
            }
            if chars.get(index + 1) == Some(&'u') && index + 6 <= chars.len() {
                let hex: String = chars[index + 2..index + 6].iter().collect();
                if hex.chars().all(|c| c.is_ascii_hexdigit()) {
                    let code = u32::from_str_radix(&hex, 16).unwrap_or(0);
                    if let Some(decoded) = char::from_u32(code) {
                        out.push(decoded);
                        index += 6;
                        continue;
                    }
                }
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn line_trimmed_candidates(content: &str, search: &str) -> Vec<String> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let search_lines = trim_trailing_empty_line(search.split('\n').collect());
    if search_lines.is_empty() {
        return Vec::new();
    }
    blocks(&content_lines, search_lines.len())
        .filter(|block| {
            block
                .iter()
                .zip(&search_lines)
                .all(|(line, wanted)| js_trim(line) == js_trim(wanted))
        })
        .map(|block| block.join("\n"))
        .collect()
}

fn indentation_flexible_candidates(content: &str, search: &str) -> Vec<String> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let search_lines = trim_trailing_empty_line(search.split('\n').collect());
    if search_lines.len() < 2 {
        return Vec::new();
    }
    let normalized = remove_common_indent(&search_lines);
    blocks(&content_lines, search_lines.len())
        .filter(|block| remove_common_indent(block) == normalized)
        .map(|block| block.join("\n"))
        .collect()
}

fn block_anchor_candidates(content: &str, search: &str) -> Vec<String> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let search_lines = trim_trailing_empty_line(search.split('\n').collect());
    if search_lines.len() < 3 {
        return Vec::new();
    }
    let first = js_trim(search_lines[0]);
    let last = js_trim(search_lines[search_lines.len() - 1]);
    blocks(&content_lines, search_lines.len())
        .filter(|block| js_trim(block[0]) == first)
        .filter(|block| js_trim(block[block.len() - 1]) == last)
        .filter(|block| {
            average_middle_similarity(block, &search_lines) >= BLOCK_ANCHOR_MIN_SIMILARITY
        })
        .map(|block| block.join("\n"))
        .collect()
}

fn blocks<'a>(lines: &'a [&'a str], size: usize) -> impl Iterator<Item = &'a [&'a str]> {
    lines.windows(size)
}

/// JS `trim()` 与 Rust `trim()` 在 Unicode 空白上只差 U+FEFF，这里补上。
fn js_trim(line: &str) -> &str {
    line.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn trim_trailing_empty_line(mut lines: Vec<&str>) -> Vec<&str> {
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

fn remove_common_indent(lines: &[&str]) -> String {
    let indent = |line: &str| line.chars().take_while(|c| *c == ' ' || *c == '\t').count();
    let min_indent = lines
        .iter()
        .filter(|l| !js_trim(l).is_empty())
        .map(|l| indent(l))
        .min();
    let Some(min_indent) = min_indent else {
        return lines.join("\n");
    };
    lines
        .iter()
        .map(|line| {
            if js_trim(line).is_empty() {
                *line
            } else {
                &line[min_indent..]
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn average_middle_similarity(actual: &[&str], expected: &[&str]) -> f64 {
    if actual.len() <= 2 {
        return 1.0;
    }
    let middle = 1..actual.len() - 1;
    let count = middle.len();
    let total: f64 = middle
        .map(|i| line_similarity(js_trim(actual[i]), js_trim(expected[i])))
        .sum();
    total / count as f64
}

fn line_similarity(left: &str, right: &str) -> f64 {
    if left == right {
        return 1.0;
    }
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let longest = left.len().max(right.len());
    if longest == 0 {
        return 1.0;
    }
    1.0 - levenshtein(&left, &right) as f64 / longest as f64
}

/// 编辑距离（按字符）。
pub fn levenshtein(left: &[char], right: &[char]) -> usize {
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (i, l) in left.iter().enumerate() {
        let mut current = vec![i + 1];
        for (j, r) in right.iter().enumerate() {
            let cost = usize::from(l != r);
            current.push(
                (previous[j + 1] + 1)
                    .min(current[j] + 1)
                    .min(previous[j] + cost),
            );
        }
        previous = current;
    }
    previous[right.len()]
}

fn apply_curly_double_quotes(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    chars
        .iter()
        .enumerate()
        .map(|(index, c)| {
            if *c != '"' {
                *c
            } else if is_opening_quote_context(&chars, index) {
                LEFT_DOUBLE_CURLY_QUOTE
            } else {
                RIGHT_DOUBLE_CURLY_QUOTE
            }
        })
        .collect()
}

fn apply_curly_single_quotes(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    chars
        .iter()
        .enumerate()
        .map(|(index, c)| {
            if *c != '\'' {
                return *c;
            }
            let previous = index.checked_sub(1).and_then(|i| chars.get(i));
            let next = chars.get(index + 1);
            if previous.is_some_and(|p| p.is_alphabetic())
                && next.is_some_and(|n| n.is_alphabetic())
            {
                return RIGHT_SINGLE_CURLY_QUOTE;
            }
            if is_opening_quote_context(&chars, index) {
                LEFT_SINGLE_CURLY_QUOTE
            } else {
                RIGHT_SINGLE_CURLY_QUOTE
            }
        })
        .collect()
}

fn is_opening_quote_context(chars: &[char], index: usize) -> bool {
    if index == 0 {
        return true;
    }
    matches!(
        chars[index - 1],
        ' ' | '\t' | '\n' | '\r' | '(' | '[' | '{' | '\u{2014}' | '\u{2013}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matched(result: EditMatch) -> (String, MatchStrategy) {
        match result {
            EditMatch::Matched {
                actual, strategy, ..
            } => (actual, strategy),
            other => panic!("expected a match, got {other:?}"),
        }
    }

    #[test]
    fn exact_wins_first() {
        let (actual, strategy) = matched(find_edit_match("let a = 1;", "a = 1", false));
        assert_eq!((actual.as_str(), strategy), ("a = 1", MatchStrategy::Exact));
    }

    #[test]
    fn same_text_repeated_is_one_unique_value() {
        match find_edit_match("x x x", "x", false) {
            EditMatch::Matched {
                candidate_count, ..
            } => assert_eq!(candidate_count, 3),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn curly_quotes_match_straight_input_and_take_the_file_text() {
        let content = "He said \u{201c}hi\u{201d} to \u{2018}me\u{2019}";
        let (actual, strategy) = matched(find_edit_match(content, "\"hi\" to 'me'", false));
        assert_eq!(strategy, MatchStrategy::QuoteNormalized);
        assert_eq!(actual, "\u{201c}hi\u{201d} to \u{2018}me\u{2019}");
    }

    #[test]
    fn read_line_prefixes_are_stripped_only_when_every_line_has_one() {
        let content = "alpha\nbeta\n";
        let (actual, strategy) = matched(find_edit_match(content, "1\talpha\n2: beta", false));
        assert_eq!(strategy, MatchStrategy::LineNumberPrefixStripped);
        assert_eq!(actual, "alpha\nbeta");
        assert_eq!(strip_read_line_number_prefixes("1\tok\nnot numbered"), None);
    }

    #[test]
    fn escaped_newlines_are_restored_in_both_strings() {
        let content = "line one\nline two";
        let (actual, strategy) = matched(find_edit_match(content, "line one\\nline two", false));
        assert_eq!(strategy, MatchStrategy::EscapeNormalized);
        assert_eq!(actual, content);
        assert_eq!(normalize_replacement_for_match(strategy, "a\\nb"), "a\nb");
        assert_eq!(
            normalize_replacement_for_match(MatchStrategy::Exact, "a\\nb"),
            "a\\nb"
        );
    }

    #[test]
    fn unicode_escapes_match_real_characters() {
        let (actual, strategy) = matched(find_edit_match("caf\u{e9} au lait", "caf\\u00e9", false));
        assert_eq!(strategy, MatchStrategy::UnicodeEscapeNormalized);
        assert_eq!(actual, "caf\u{e9}");
    }

    #[test]
    fn escaped_backslash_blocks_the_unicode_rewrite() {
        assert_eq!(unescape_unicode_characters("\\\\u0041"), "\\\\u0041");
        assert_eq!(unescape_unicode_characters("\\u0041"), "A");
        assert_eq!(unescape_unicode_characters("\\ud83d"), "\\ud83d");
    }

    #[test]
    fn line_trimmed_ignores_surrounding_whitespace_per_line() {
        let content = "    fn a() {\n        b();\n    }\n";
        let (actual, strategy) = matched(find_edit_match(content, "fn a() {\n  b();\n}\n", false));
        assert_eq!(strategy, MatchStrategy::LineTrimmed);
        assert_eq!(actual, "    fn a() {\n        b();\n    }");
    }

    #[test]
    fn indentation_flexible_needs_two_lines_and_keeps_relative_indent() {
        assert!(indentation_flexible_candidates("  a", "a").is_empty());
        let content = "\tif x {\n\t\ty\n\t}";
        let candidates = indentation_flexible_candidates(content, "if x {\n\ty\n}");
        assert_eq!(candidates, vec![content.to_string()]);
    }

    #[test]
    fn block_anchor_tolerates_a_slightly_different_middle() {
        let content = "start\n  value = 1234567890;\nend\n";
        let search = "start\n  value = 1234567891;\nend";
        let (actual, strategy) = matched(find_edit_match(content, search, false));
        assert_eq!(strategy, MatchStrategy::BlockAnchor);
        assert_eq!(actual, "start\n  value = 1234567890;\nend");
    }

    #[test]
    fn block_anchor_rejects_a_dissimilar_middle() {
        let content = "start\ncompletely different text\nend\n";
        assert_eq!(
            find_edit_match(content, "start\nxx\nend", false),
            EditMatch::NotFound
        );
    }

    #[test]
    fn distinct_fuzzy_candidates_are_ambiguous() {
        let content = "  a\n  b\n\n    a\n    b\n";
        assert_eq!(
            find_edit_match(content, "a\nb", false),
            EditMatch::Ambiguous { candidate_count: 2 }
        );
    }

    #[test]
    fn replace_all_skips_the_broad_matchers() {
        let content = "    fn a() {\n    }\n";
        let search = "  fn a() {\n  }\n";
        assert_eq!(find_edit_match(content, search, true), EditMatch::NotFound);
        assert!(matches!(
            find_edit_match(content, search, false),
            EditMatch::Matched { .. }
        ));
    }

    #[test]
    fn quote_style_is_restored_on_the_replacement() {
        let actual = "\u{201c}old\u{201d}";
        assert_eq!(
            preserve_quote_style("\"old\"", actual, "say \"new\" (\"x\")"),
            "say \u{201c}new\u{201d} (\u{201c}x\u{201d})"
        );
        let actual = "\u{2018}a\u{2019}";
        assert_eq!(
            preserve_quote_style("'a'", actual, "don't 'quote'"),
            "don\u{2019}t \u{2018}quote\u{2019}"
        );
        assert_eq!(
            preserve_quote_style("same", "same", "\"plain\""),
            "\"plain\""
        );
    }

    #[test]
    fn levenshtein_counts_edits() {
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        assert_eq!(levenshtein(&chars("kitten"), &chars("sitting")), 3);
        assert_eq!(levenshtein(&chars(""), &chars("abc")), 3);
    }
}
