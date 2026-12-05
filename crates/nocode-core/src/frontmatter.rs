//! 平铺 YAML frontmatter 解析（`---` 围栏内 `key: value` 行）。
//!
//! 无 yaml 依赖——对齐原版 `packages/adapters/src/{skills,commands}/index.ts`
//! 自研解析器的做法：只读顶层键，跳过空行、`#` 注释和缩进行；skill 额外支持
//! `>` / `|` 块标量。值保留原文，取用时经 [`scalar`] / [`list`] / [`boolean`] 解释。

use std::collections::BTreeMap;

fn lines(content: &str) -> impl Iterator<Item = &str> {
    content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

fn without_bom(content: &str) -> &str {
    content.strip_prefix('\u{feff}').unwrap_or(content)
}

/// 取出围栏内的文本。首行必须是 `---`，后面要有闭合的 `---` 行，否则视为没有 frontmatter。
pub fn extract(content: &str) -> Option<String> {
    let normalized = without_bom(content);
    if !normalized.starts_with("---") {
        return None;
    }
    let all: Vec<&str> = lines(normalized).collect();
    if all.first()?.trim() != "---" {
        return None;
    }
    let end = all.iter().skip(1).position(|line| line.trim() == "---")? + 1;
    Some(all[1..end].join("\n"))
}

/// 去掉 frontmatter 后的正文；没有闭合围栏时原样返回。
pub fn strip(content: &str) -> String {
    let normalized = without_bom(content);
    if !normalized.starts_with("---") {
        return content.to_string();
    }
    let all: Vec<&str> = lines(normalized).collect();
    match all.iter().skip(1).position(|line| line.trim() == "---") {
        Some(end) => all[end + 2..].join("\n"),
        None => content.to_string(),
    }
}

/// 顶层键值。`keys` 保留出现顺序（含未知键），重复键后者覆盖。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlatYaml {
    pub keys: Vec<String>,
    pub values: BTreeMap<String, String>,
    /// 没有 `:` 的行号（从 1 开始）。
    pub invalid_lines: Vec<usize>,
}

impl FlatYaml {
    pub fn scalar(&self, key: &str) -> Option<String> {
        scalar(self.values.get(key).map(String::as_str))
    }
}

fn starts_with_whitespace(line: &str) -> bool {
    line.chars().next().is_some_and(char::is_whitespace)
}

/// 解析顶层键值。`block_scalars` 打开时 `>` / `|`（可带 `+` `-`）取后续缩进行的内容。
pub fn parse_flat(frontmatter: &str, block_scalars: bool) -> FlatYaml {
    let mut out = FlatYaml::default();
    let all: Vec<&str> = lines(frontmatter).collect();
    let mut index = 0;
    while index < all.len() {
        let line = all[index];
        index += 1;
        if line.trim().is_empty() || line.trim().starts_with('#') || starts_with_whitespace(line) {
            continue;
        }
        let separator = line.find(':').filter(|position| *position > 0);
        let Some(separator) = separator else {
            out.invalid_lines.push(index);
            continue;
        };
        let key = line[..separator].trim().to_string();
        let value = line[separator + 1..].trim();
        out.keys.push(key.clone());
        match block_style(value).filter(|_| block_scalars) {
            Some(style) => {
                let (text, next) = read_block_scalar(&all, index, style);
                out.values.insert(key, text);
                index = next;
            }
            None => {
                out.values.insert(key, value.to_string());
            }
        }
    }
    out
}

#[derive(Clone, Copy)]
enum BlockStyle {
    Folded,
    Literal,
}

fn block_style(value: &str) -> Option<BlockStyle> {
    match value {
        ">" | ">+" | ">-" => Some(BlockStyle::Folded),
        "|" | "|+" | "|-" => Some(BlockStyle::Literal),
        _ => None,
    }
}

fn read_block_scalar(all: &[&str], start: usize, style: BlockStyle) -> (String, usize) {
    let mut index = start;
    while let Some(line) = all.get(index) {
        if !line.trim().is_empty() && !starts_with_whitespace(line) {
            break;
        }
        index += 1;
    }
    let raw = &all[start..index];
    let indent = raw
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.chars().take_while(|c| c.is_whitespace()).count())
        .min()
        .unwrap_or(0);
    let content: Vec<String> = raw
        .iter()
        .map(|line| {
            if line.trim().is_empty() {
                String::new()
            } else {
                line.chars().skip(indent).collect()
            }
        })
        .collect();
    let value = match style {
        BlockStyle::Folded => fold_lines(&content),
        BlockStyle::Literal => content.join("\n").trim().to_string(),
    };
    (value, index)
}

/// 折叠：行内用空格连接，空行分段。
fn fold_lines(lines: &[String]) -> String {
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !current.is_empty() {
                paragraphs.push(current.join(" "));
                current.clear();
            }
            continue;
        }
        current.push(trimmed);
    }
    if !current.is_empty() {
        paragraphs.push(current.join(" "));
    }
    paragraphs.join("\n").trim().to_string()
}

/// 标量：去空白、去成对引号；空值视为缺失。
pub fn scalar(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let quoted = trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')));
    if quoted {
        return Some(trimmed[1..trimmed.len() - 1].trim().to_string());
    }
    Some(trimmed.to_string())
}

/// `true` / `yes`（大小写不敏感）。
pub fn boolean(value: Option<&str>) -> bool {
    scalar(value).is_some_and(|text| matches!(text.to_lowercase().as_str(), "true" | "yes"))
}

/// `a, b` 或 `[a, b]`。
pub fn list(value: Option<&str>) -> Vec<String> {
    let Some(text) = scalar(value) else {
        return Vec::new();
    };
    let inner = text.strip_prefix('[').unwrap_or(&text);
    let inner = inner.strip_suffix(']').unwrap_or(inner);
    inner
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

/// 解析文档开头的 frontmatter。返回 (键值表, 去掉围栏后的正文)。
/// 无 frontmatter 时返回 (空表, 原文)。
pub fn parse(text: &str) -> (Vec<(String, String)>, String) {
    let Some(frontmatter) = extract(text) else {
        return (Vec::new(), without_bom(text).to_string());
    };
    let flat = parse_flat(&frontmatter, true);
    let mut entries: Vec<(String, String)> = Vec::new();
    for key in &flat.keys {
        if entries.iter().any(|(existing, _)| existing == key) {
            continue;
        }
        if let Some(value) = flat.scalar(key) {
            entries.push((key.clone(), value));
        }
    }
    (entries, strip(text))
}

/// `parent:` 下一层的键值（记忆文件的 `metadata.type`）。顶层解析跳过缩进行，这里单独读。
pub fn nested(content: &str, parent: &str, key: &str) -> Option<String> {
    let frontmatter = extract(content)?;
    let mut inside = false;
    for line in lines(&frontmatter) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !line.starts_with([' ', '\t']) {
            inside = name.trim() == parent && value.trim().is_empty();
        } else if inside && name.trim() == key {
            return scalar(Some(value.trim()));
        }
    }
    None
}

/// 取键值（大小写敏感，键名约定全小写）。
pub fn get<'a>(entries: &'a [(String, String)], key: &str) -> Option<&'a str> {
    entries
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_reads_one_level_under_the_parent() {
        let text = "---\nname: a\nmetadata:\n  type: \"project\"\nother:\n  type: no\n---\nbody\n";
        assert_eq!(nested(text, "metadata", "type").as_deref(), Some("project"));
        assert_eq!(nested(text, "metadata", "missing"), None);
        assert_eq!(nested("---\ntype: top\n---\n", "metadata", "type"), None);
        assert_eq!(nested("no frontmatter", "metadata", "type"), None);
    }

    #[test]
    fn parses_simple_frontmatter() {
        let (fm, body) =
            parse("---\nname: my-skill\ndescription: \"Does things\"\n---\n\nBody here\n");
        assert_eq!(get(&fm, "name"), Some("my-skill"));
        assert_eq!(get(&fm, "description"), Some("Does things"));
        assert_eq!(body, "\nBody here\n");
    }

    #[test]
    fn crlf_fences() {
        let (fm, body) = parse("---\r\nname: x\r\n---\r\nbody");
        assert_eq!(get(&fm, "name"), Some("x"));
        assert_eq!(body.trim_end_matches('\r'), "body");
    }

    #[test]
    fn no_frontmatter() {
        let (fm, body) = parse("just text");
        assert!(fm.is_empty());
        assert_eq!(body, "just text");
    }

    #[test]
    fn unclosed_fence_is_body() {
        let (fm, body) = parse("---\nname: x\nno closing");
        assert!(fm.is_empty());
        assert!(body.contains("no closing"));
    }

    #[test]
    fn non_scalar_lines_skipped() {
        let (fm, _) = parse("---\nname: x\ntools:\n  - a\n---\nbody");
        assert_eq!(get(&fm, "name"), Some("x"));
        assert!(get(&fm, "tools").is_none());
    }

    #[test]
    fn block_scalars_fold_or_keep_lines() {
        let text = "---\nname: x\ndescription: >\n  first line\n  second line\n\n  next paragraph\nwhen_to_use: |-\n  one\n    two\nlicense: MIT\n---\nbody";
        let (fm, body) = parse(text);
        assert_eq!(
            get(&fm, "description"),
            Some("first line second line\nnext paragraph")
        );
        assert_eq!(get(&fm, "when_to_use"), Some("one\n  two"));
        assert_eq!(get(&fm, "license"), Some("MIT"));
        assert_eq!(body, "body");
    }

    #[test]
    fn block_scalars_can_be_left_literal() {
        let flat = parse_flat("description: >\n  ignored\nmodel: x", false);
        assert_eq!(flat.scalar("description").as_deref(), Some(">"));
        assert_eq!(flat.scalar("model").as_deref(), Some("x"));
        assert_eq!(flat.keys, vec!["description", "model"]);
    }

    #[test]
    fn comments_blanks_and_indented_lines_are_skipped() {
        let flat = parse_flat(
            "# comment\n\nname: a\n  nested: b\nmetadata:\n  key: 1",
            true,
        );
        assert_eq!(flat.keys, vec!["name", "metadata"]);
        assert_eq!(flat.scalar("name").as_deref(), Some("a"));
        assert_eq!(flat.scalar("metadata"), None);
        assert!(flat.invalid_lines.is_empty());
    }

    #[test]
    fn lines_without_a_key_are_reported_by_number() {
        let flat = parse_flat("name: a\nnot yaml\n: empty key", true);
        assert_eq!(flat.invalid_lines, vec![2, 3]);
    }

    #[test]
    fn fences_need_their_own_lines() {
        assert_eq!(
            extract("---\nname: a\n---\nbody").as_deref(),
            Some("name: a")
        );
        assert_eq!(
            extract("\u{feff}---\r\nname: a\r\n---\r\n").as_deref(),
            Some("name: a")
        );
        assert_eq!(extract("---- \nname: a\n---"), None);
        assert_eq!(extract("---\nname: a"), None);
        assert_eq!(extract("text\n---\nname: a\n---"), None);
    }

    #[test]
    fn strip_keeps_text_without_a_closing_fence() {
        assert_eq!(strip("---\nname: a\n---\n\nbody\n"), "\nbody\n");
        assert_eq!(strip("---\nname: a\nbody"), "---\nname: a\nbody");
        assert_eq!(strip("plain"), "plain");
    }

    #[test]
    fn scalars_lists_and_booleans() {
        assert_eq!(scalar(Some("  \"  quoted  \" ")).as_deref(), Some("quoted"));
        assert_eq!(scalar(Some("'x'")).as_deref(), Some("x"));
        assert_eq!(scalar(Some("   ")), None);
        assert_eq!(scalar(None), None);
        assert_eq!(list(Some("[Read, Grep]")), vec!["Read", "Grep"]);
        assert_eq!(
            list(Some("Read, , Bash(git *)")),
            vec!["Read", "Bash(git *)"]
        );
        assert!(list(Some("")).is_empty());
        assert!(boolean(Some("Yes")));
        assert!(boolean(Some("\"true\"")));
        assert!(!boolean(Some("1")));
        assert!(!boolean(None));
    }
}
