//! 自定义 agent markdown 的解析。对齐原版 `shared/src/subagent-profile-parser.ts`、
//! `subagent-profile-frontmatter.ts` 与 `subagent-markdown-selection.ts`：
//!
//! - frontmatter 是宽松 YAML：顶层 `key: value`、`key:` 下的 `- item` 列表、行内 `[a, b]`、
//!   空白后的 `#` 注释；`tools:` 后面没有列表项时视为没写
//! - 必须有 frontmatter、`name` 与 `description`；其余字段不合法时忽略
//! - `memory` 不合法只报诊断，profile 照常加载；`mcpServers` 不是名字列表时整个 profile 作废，
//!   免得写错的配置扩大子 agent 的 MCP 范围
//! - 项目来源的 `permissionMode` 不生效：仓库里的文件不能把子 agent 提成免确认

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use super::profiles::{AgentProfile, MemoryScope, ModelChoice, ProfileSource};
use crate::frontmatter;

/// 解析不出 profile 或字段不合法时的说明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileDiagnostic {
    pub code: &'static str,
    pub message: String,
}

/// 一个文件的解析结果：profile 与诊断可以同时存在（`memory` 不合法时）。
#[derive(Debug, Default)]
pub struct ParsedProfile {
    pub profile: Option<AgentProfile>,
    pub diagnostic: Option<ProfileDiagnostic>,
}

/// frontmatter `color` 可取的值（原版 `VALID_COLORS`）。
pub const VALID_COLORS: [&str; 8] = [
    "red", "blue", "green", "yellow", "purple", "orange", "pink", "cyan",
];
const VALID_PERMISSION_MODES: [&str; 6] = [
    "acceptEdits",
    "auto",
    "bypassPermissions",
    "default",
    "dontAsk",
    "plan",
];
/// 这些 model 值表示沿用父 agent 的模型。
const INHERIT_NAMES: [&str; 5] = ["inherit", "main", "sonnet", "opus", "haiku"];
const MCP_SERVERS: &str = "mcpServers";

/// frontmatter 里的值。
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Str(String),
    Bool(bool),
    Num(f64),
    List(Vec<Value>),
    Null,
    /// 行内 `{...}` 对象。
    Map,
}

impl Value {
    fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(text) => Some(text),
            _ => None,
        }
    }
}

/// 解析一个 agent markdown。`path` 只用于诊断文本。
pub fn parse_agent_markdown(
    content: &str,
    path: Option<&Path>,
    source: ProfileSource,
) -> ParsedProfile {
    let location = path.map_or_else(|| "<inline>".to_string(), |path| path.display().to_string());
    let Some(raw_frontmatter) = frontmatter::extract(content) else {
        return diagnostic_only(
            "agent_missing_frontmatter",
            format!("Agent Markdown must include frontmatter: {location}"),
        );
    };
    let body = frontmatter::strip(content);
    let parsed = parse_agent_frontmatter(&raw_frontmatter);
    let values = &parsed.values;
    let Some(name) = scalar_string(values.get("name")) else {
        return missing_required("name", &location);
    };
    let Some(description) =
        scalar_string(values.get("description")).map(|text| text.replace("\\n", "\n"))
    else {
        return missing_required("description", &location);
    };

    let memory = values
        .get("memory")
        .and_then(Value::as_str)
        .and_then(MemoryScope::parse);
    let diagnostic =
        (values.contains_key("memory") && memory.is_none()).then(|| ProfileDiagnostic {
            code: "agent_invalid_memory_scope",
            message: format!(
                "Agent frontmatter memory must be user, project, or local: {location}"
            ),
        });
    let mcp_servers = match parsed.mcp_servers {
        McpServers::Absent => None,
        McpServers::Names(names) => Some(names),
        McpServers::Invalid => {
            return diagnostic_only(
                "agent_invalid_mcp_servers",
                format!("Agent frontmatter mcpServers must be a list of parent server names: {location}"),
            );
        }
    };
    let permission_mode = scalar_string(values.get("permissionMode"))
        .filter(|mode| VALID_PERMISSION_MODES.contains(&mode.as_str()))
        .filter(|_| source != ProfileSource::Project);

    let profile = AgentProfile {
        name,
        description,
        source,
        path: path.map(Path::to_path_buf),
        system_prompt: body.trim().to_string(),
        model: parse_model_choice(values),
        color: scalar_string(values.get("color"))
            .filter(|color| VALID_COLORS.contains(&color.as_str())),
        permission_mode,
        max_turns: positive_integer(values.get("maxTurns")),
        memory,
        allowed_tools: tool_list_field(values.get("tools"), true),
        disallowed_tools: tool_list_field(values.get("disallowedTools"), false).unwrap_or_default(),
        skills: values
            .get("skills")
            .and_then(string_list)
            .unwrap_or_default(),
        background: optional_boolean(values.get("background")).unwrap_or(false),
        inject_agents_md: optional_boolean(values.get("injectAgentsMd")),
        mcp_servers,
    };
    ParsedProfile {
        profile: Some(profile),
        diagnostic,
    }
}

fn diagnostic_only(code: &'static str, message: String) -> ParsedProfile {
    ParsedProfile {
        profile: None,
        diagnostic: Some(ProfileDiagnostic { code, message }),
    }
}

fn missing_required(field: &str, location: &str) -> ParsedProfile {
    diagnostic_only(
        "agent_missing_required_frontmatter",
        format!("Agent frontmatter must include {field}: {location}"),
    )
}

fn scalar_string(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn positive_integer(value: Option<&Value>) -> Option<u32> {
    match value? {
        Value::Num(number) if number.fract() == 0.0 && *number > 0.0 => {
            u32::try_from(*number as u64).ok()
        }
        Value::Str(text) if !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()) => {
            text.parse::<u32>().ok().filter(|n| *n > 0)
        }
        _ => None,
    }
}

fn optional_boolean(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(flag) => Some(*flag),
        Value::Str(text) if text.eq_ignore_ascii_case("true") => Some(true),
        Value::Str(text) if text.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}

/// `tools` / `disallowedTools`：非空才算写了；`tools` 写成空数组时保留空表（等于继承全部）。
fn tool_list_field(value: Option<&Value>, keep_empty_array: bool) -> Option<Vec<String>> {
    let value = value?;
    match parse_tool_list(value) {
        Some(list) => Some(list),
        None if keep_empty_array && matches!(value, Value::List(_)) => Some(Vec::new()),
        None => None,
    }
}

/// 逗号或空白分隔（括号里的不拆），保留规则原文。
fn tool_specs(value: &Value) -> Option<Vec<String>> {
    let raw = match value {
        Value::List(_) => string_list(value)?,
        Value::Str(text) => {
            let mut items = Vec::new();
            let mut current = String::new();
            let mut depth = 0usize;
            for c in text.chars() {
                if c == '(' {
                    depth += 1;
                }
                if c == ')' {
                    depth = depth.saturating_sub(1);
                }
                if depth == 0 && (c == ',' || c.is_whitespace()) {
                    if !current.trim().is_empty() {
                        items.push(current.trim().to_string());
                    }
                    current.clear();
                    continue;
                }
                current.push(c);
            }
            if !current.trim().is_empty() {
                items.push(current.trim().to_string());
            }
            items
        }
        _ => return None,
    };
    Some(raw)
}

/// `Bash(git *)` 取工具名 `Bash`。
fn parse_tool_list(value: &Value) -> Option<Vec<String>> {
    let names: Vec<String> = tool_specs(value)?
        .iter()
        .map(|spec| tool_name_from_spec(spec))
        .filter(|name| !name.is_empty())
        .collect();
    (!names.is_empty()).then_some(names)
}

/// 文件里 `tools` 的原文（`Bash(git push:*)` 这样的规则不拆成工具名），设置页编辑用。
pub fn tool_specs_in(content: &str) -> Vec<String> {
    let Some(raw) = frontmatter::extract(content) else {
        return Vec::new();
    };
    parse_agent_frontmatter(&raw)
        .values
        .get("tools")
        .and_then(tool_specs)
        .unwrap_or_default()
}

/// 规则里的工具名：去掉括号里的参数部分。
pub(super) fn tool_name_from_spec(spec: &str) -> String {
    let trimmed = spec.trim();
    match trimmed.find('(') {
        Some(index) => trimmed[..index].trim().to_string(),
        None => trimmed.to_string(),
    }
}

/// 数组取非空字符串项；字符串按逗号与空白拆。
fn string_list(value: &Value) -> Option<Vec<String>> {
    let list: Vec<String> = match value {
        Value::List(items) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect(),
        Value::Str(text) => text
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect(),
        _ => return None,
    };
    (!list.is_empty()).then_some(list)
}

/// `model: provider/model[$档位]` 或 `custom:<provider>:<model>`，`thoughtLevel` 覆盖档位。
fn parse_model_choice(values: &BTreeMap<String, Value>) -> Option<ModelChoice> {
    let value = values.get("model")?.as_str()?.trim();
    if value.is_empty() || INHERIT_NAMES.contains(&value) {
        return None;
    }
    let mut choice = match value.strip_prefix("custom:") {
        Some(body) => {
            let (provider, model) = decode_custom_model(body);
            let model = model?;
            if provider.trim().is_empty() || model.trim().is_empty() {
                return None;
            }
            ModelChoice {
                provider: provider.trim().to_string(),
                model: model.trim().to_string(),
                reasoning_level: None,
            }
        }
        None => {
            let separator = value.find('/').filter(|index| *index > 0)?;
            let provider = &value[..separator];
            let raw_model = &value[separator + 1..];
            let (model, level) = match raw_model.find('$') {
                Some(index) if index > 0 && index < raw_model.len() - 1 => (
                    &raw_model[..index],
                    Some(raw_model[index + 1..].to_string()),
                ),
                _ => (raw_model, None),
            };
            if model.is_empty() {
                return None;
            }
            ModelChoice {
                provider: provider.to_string(),
                model: model.to_string(),
                reasoning_level: level,
            }
        }
    };
    if let Some(level) = values
        .get("thoughtLevel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|level| !level.is_empty())
    {
        choice.reasoning_level = Some(level.to_string());
    }
    Some(choice)
}

/// `custom:` 之后的部分：URI 编码的 provider 与模型名；旧格式 `builtin:<x>:<model>` 不编码。
fn decode_custom_model(body: &str) -> (String, Option<String>) {
    let Some(separator) = body.find(':') else {
        return (safe_decode(body), None);
    };
    let parts: Vec<&str> = body.split(':').collect();
    if parts.len() >= 3 && parts[0] == "builtin" {
        return (
            format!("{}:{}", parts[0], parts[1]),
            Some(safe_decode(&parts[2..].join(":"))),
        );
    }
    (
        safe_decode(&body[..separator]),
        Some(safe_decode(&body[separator + 1..])),
    )
}

/// `decodeURIComponent`，编码不合法时原样返回。
fn safe_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = value
                .get(index + 1..index + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok());
            let Some(byte) = hex else {
                return value.to_string();
            };
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_string())
}

/// `mcpServers` 的三种状态：没写、名字列表、写错。
#[derive(Debug, PartialEq)]
enum McpServers {
    Absent,
    Names(Vec<String>),
    Invalid,
}

struct AgentFrontmatter {
    values: BTreeMap<String, Value>,
    mcp_servers: McpServers,
}

fn parse_agent_frontmatter(text: &str) -> AgentFrontmatter {
    let loose = parse_loose(text);
    let mut values = loose.values;
    if loose.bare_keys.contains("tools") {
        values.remove("tools");
    }
    let mcp_servers = match values.get(MCP_SERVERS) {
        None => McpServers::Absent,
        Some(value) => mcp_server_names(
            value,
            loose.bare_keys.contains(MCP_SERVERS)
                || loose.invalid_nested_keys.contains(MCP_SERVERS),
        ),
    };
    AgentFrontmatter {
        values,
        mcp_servers,
    }
}

fn mcp_server_names(value: &Value, malformed: bool) -> McpServers {
    let Value::List(items) = value else {
        return McpServers::Invalid;
    };
    if malformed {
        return McpServers::Invalid;
    }
    let mut names = Vec::new();
    for item in items {
        let Some(name) = item.as_str().map(str::trim).filter(|name| !name.is_empty()) else {
            return McpServers::Invalid;
        };
        names.push(name.to_string());
    }
    McpServers::Names(names)
}

struct LooseFrontmatter {
    values: BTreeMap<String, Value>,
    /// `key:` 后面没有值也没有列表项。
    bare_keys: HashSet<String>,
    /// 列表下出现了缩进的映射：不是名字列表。
    invalid_nested_keys: HashSet<String>,
}

fn parse_loose(text: &str) -> LooseFrontmatter {
    let mut out = LooseFrontmatter {
        values: BTreeMap::new(),
        bare_keys: HashSet::new(),
        invalid_nested_keys: HashSet::new(),
    };
    let mut pending: Option<String> = None;
    for raw_line in text.split('\n') {
        let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line = raw_line.trim_end();
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if let (Some(key), Some(item)) = (pending.clone(), list_item(line)) {
            out.bare_keys.remove(&key);
            let is_mcp = key == MCP_SERVERS;
            if is_mcp && is_unquoted_mapping(item) {
                out.invalid_nested_keys.insert(key.clone());
            }
            let parsed = if is_mcp {
                mcp_list_item(item)
            } else {
                parse_scalar(item, false)
            };
            match out.values.get_mut(&key) {
                Some(Value::List(items)) => items.push(parsed),
                _ => {
                    out.values.insert(key, Value::List(vec![parsed]));
                }
            }
            continue;
        }
        if let Some(key) = pending.take() {
            if raw_line.starts_with(char::is_whitespace) {
                // 块状 mapping 不是名字列表，不能被空数组吞掉
                out.invalid_nested_keys.insert(key);
                continue;
            }
        }
        let Some((key, raw_value)) = key_value(line) else {
            continue;
        };
        if raw_value.trim().is_empty() {
            out.values.insert(key.to_string(), Value::List(Vec::new()));
            out.bare_keys.insert(key.to_string());
            pending = Some(key.to_string());
            continue;
        }
        let is_mcp = key == MCP_SERVERS;
        if is_mcp && has_unquoted_inline_mapping(raw_value) {
            out.invalid_nested_keys.insert(key.to_string());
        }
        out.values
            .insert(key.to_string(), parse_scalar(raw_value, is_mcp));
    }
    out
}

/// `- item`（`-` 后至少一个空白）。
fn list_item(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix('-')?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(rest.trim_start())
}

/// 顶层 `key: value`；键以字母开头，只含字母数字、`_`、`-`。
fn key_value(line: &str) -> Option<(&str, &str)> {
    let first = line.chars().next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let key_end = line
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(line.len());
    let key = &line[..key_end];
    let rest = line[key_end..].trim_start().strip_prefix(':')?;
    Some((key, rest.trim_start()))
}

fn parse_scalar(raw: &str, inline_item_scalars: bool) -> Value {
    let value = strip_inline_comment(raw.trim());
    if value == "true" {
        return Value::Bool(true);
    }
    if value == "false" {
        return Value::Bool(false);
    }
    if !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()) {
        return value.parse::<f64>().map_or(Value::Null, Value::Num);
    }
    if value.starts_with('[') && value.ends_with(']') && value.len() >= 2 {
        let inner = &value[1..value.len() - 1];
        let items = split_top_level(inner, inline_item_scalars, inline_item_scalars);
        return Value::List(
            items
                .iter()
                .map(|item| {
                    if inline_item_scalars {
                        mcp_list_item(item)
                    } else {
                        Value::Str(unquote(strip_inline_comment(item.trim())))
                    }
                })
                .collect(),
        );
    }
    if value.starts_with('{') && value.ends_with('}') && value.len() >= 2 {
        return match serde_json::from_str::<serde_json::Value>(value) {
            Ok(_) => Value::Map,
            Err(_) => Value::Str(value.to_string()),
        };
    }
    Value::Str(unquote(value))
}

fn mcp_list_item(raw: &str) -> Value {
    let value = strip_inline_comment(raw.trim());
    if is_quoted(value) {
        return Value::Str(unquote(value));
    }
    if value.starts_with('[') && value.ends_with(']') {
        return Value::Null;
    }
    if value == "~" || value.eq_ignore_ascii_case("null") {
        return Value::Null;
    }
    if value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false") {
        return Value::Bool(value.eq_ignore_ascii_case("true"));
    }
    if let Ok(number) = value.parse::<f64>() {
        if value
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E'))
        {
            return Value::Num(number);
        }
    }
    Value::Str(value.to_string())
}

fn has_unquoted_inline_mapping(raw: &str) -> bool {
    let value = strip_inline_comment(raw.trim());
    if !(value.starts_with('[') && value.ends_with(']') && value.len() >= 2) {
        return false;
    }
    split_top_level(&value[1..value.len() - 1], true, false)
        .iter()
        .any(|item| is_unquoted_mapping(item))
}

/// `{...}` 或 `key: value` 形式的列表项（加了引号的不算）。
fn is_unquoted_mapping(raw: &str) -> bool {
    let value = strip_inline_comment(raw.trim());
    if is_quoted(value) {
        return false;
    }
    if value.starts_with('{') && value.ends_with('}') {
        return true;
    }
    match value.find(':') {
        Some(index) if index > 0 => {
            value[index + 1..].is_empty() || value[index + 1..].starts_with(char::is_whitespace)
        }
        _ => false,
    }
}

fn is_quoted(value: &str) -> bool {
    value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
}

fn unquote(value: &str) -> String {
    if value.len() == 1 && (value == "\"" || value == "'") {
        return String::new();
    }
    if is_quoted(value) {
        return value[1..value.len() - 1].to_string();
    }
    value.to_string()
}

/// 去掉引号外、空白之后的 `#` 注释。
fn strip_inline_comment(value: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut previous: Option<char> = None;
    for (index, c) in value.char_indices() {
        if (c == '"' || c == '\'') && previous != Some('\\') {
            quote = match quote {
                Some(open) if open == c => None,
                Some(open) => Some(open),
                None => Some(c),
            };
        }
        if quote.is_none() && c == '#' && previous.is_some_and(char::is_whitespace) {
            return value[..index].trim_end();
        }
        previous = Some(c);
    }
    value
}

/// 按顶层逗号拆分：引号、括号（以及 `track_containers` 时的 `{}` `[]`）里的逗号不拆。
fn split_top_level(value: &str, track_containers: bool, keep_empty: bool) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let (mut braces, mut brackets, mut parens) = (0usize, 0usize, 0usize);
    for c in value.chars() {
        if (c == '"' || c == '\'') && quote.is_none() {
            quote = Some(c);
            current.push(c);
            continue;
        }
        if quote == Some(c) {
            quote = None;
            current.push(c);
            continue;
        }
        if quote.is_none() {
            match c {
                '(' => parens += 1,
                ')' => parens = parens.saturating_sub(1),
                '{' if track_containers => braces += 1,
                '}' if track_containers => braces = braces.saturating_sub(1),
                '[' if track_containers => brackets += 1,
                ']' if track_containers => brackets = brackets.saturating_sub(1),
                ',' if parens == 0 && braces == 0 && brackets == 0 => {
                    if !current.trim().is_empty() || keep_empty {
                        items.push(current.trim().to_string());
                    }
                    current.clear();
                    continue;
                }
                _ => {}
            }
        }
        current.push(c);
    }
    if !current.trim().is_empty() {
        items.push(current.trim().to_string());
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> ParsedProfile {
        parse_agent_markdown(text, Some(Path::new("/agents/a.md")), ProfileSource::User)
    }

    fn profile(text: &str) -> AgentProfile {
        let parsed = parse(text);
        assert!(parsed.diagnostic.is_none(), "{:?}", parsed.diagnostic);
        parsed.profile.unwrap()
    }

    #[test]
    fn required_fields_and_frontmatter() {
        let missing = parse("no frontmatter");
        assert!(missing.profile.is_none());
        assert_eq!(
            missing.diagnostic.unwrap().message,
            "Agent Markdown must include frontmatter: /agents/a.md"
        );
        let no_name = parse("---\ndescription: d\n---\nbody");
        assert_eq!(
            no_name.diagnostic.unwrap().message,
            "Agent frontmatter must include name: /agents/a.md"
        );
        let no_description = parse("---\nname: a\ndescription:   \n---\nbody");
        assert_eq!(
            no_description.diagnostic.unwrap().message,
            "Agent frontmatter must include description: /agents/a.md"
        );
        // 数字不是名字
        assert!(parse("---\nname: 123\ndescription: d\n---\n")
            .profile
            .is_none());
        let inline = parse_agent_markdown("---\nname: a\n---\n", None, ProfileSource::User);
        assert_eq!(
            inline.diagnostic.unwrap().message,
            "Agent frontmatter must include description: <inline>"
        );
    }

    #[test]
    fn fields_follow_the_original_parser() {
        let parsed = profile(
            "---\nname: reviewer # trailing comment\ndescription: Reviews code\\nCarefully\nmodel: zai/glm-4.6$high\ncolor: purple\npermissionMode: dontAsk\nmaxTurns: 7\nmemory: project\ntools: Read, Grep Bash(git *)\ndisallowedTools: [Write, \"Edit\"]\nskills: lint, format\nbackground: \"True\"\ninjectAgentsMd: false\n---\n\n  Review the diff.  \n",
        );
        assert_eq!(parsed.name, "reviewer");
        assert_eq!(parsed.description, "Reviews code\nCarefully");
        assert_eq!(parsed.system_prompt, "Review the diff.");
        assert_eq!(
            parsed.model,
            Some(ModelChoice {
                provider: "zai".into(),
                model: "glm-4.6".into(),
                reasoning_level: Some("high".into())
            })
        );
        assert_eq!(parsed.color.as_deref(), Some("purple"));
        assert_eq!(parsed.permission_mode.as_deref(), Some("dontAsk"));
        assert_eq!(parsed.max_turns, Some(7));
        assert_eq!(parsed.memory, Some(MemoryScope::Project));
        assert_eq!(
            parsed.allowed_tools,
            Some(vec!["Read".into(), "Grep".into(), "Bash".into()])
        );
        assert_eq!(parsed.disallowed_tools, vec!["Write", "Edit"]);
        assert_eq!(parsed.skills, vec!["lint", "format"]);
        assert!(parsed.background);
        assert_eq!(parsed.inject_agents_md, Some(false));
        assert_eq!(parsed.mcp_servers, None);
    }

    #[test]
    fn invalid_optional_fields_are_dropped() {
        let parsed = profile(
            "---\nname: a\ndescription: d\nmodel: inherit\ncolor: Magenta\npermissionMode: root\nmaxTurns: 0\nbackground: maybe\n---\n",
        );
        assert_eq!(parsed.model, None);
        assert_eq!(parsed.color, None);
        assert_eq!(parsed.permission_mode, None);
        assert_eq!(parsed.max_turns, None);
        assert!(!parsed.background);
        assert_eq!(parsed.inject_agents_md, None);
        assert_eq!(parsed.allowed_tools, None);
    }

    #[test]
    fn project_profiles_cannot_raise_the_permission_mode() {
        let text = "---\nname: a\ndescription: d\npermissionMode: bypassPermissions\n---\n";
        let project = parse_agent_markdown(text, None, ProfileSource::Project)
            .profile
            .unwrap();
        assert_eq!(project.permission_mode, None);
        let user = parse_agent_markdown(text, None, ProfileSource::User)
            .profile
            .unwrap();
        assert_eq!(user.permission_mode.as_deref(), Some("bypassPermissions"));
    }

    #[test]
    fn tool_lists_take_yaml_lists_inline_arrays_and_rules() {
        let listed = profile(
            "---\nname: a\ndescription: d\ntools:\n  - Read\n  - \"Bash(npm test)\"\n  - 3\n---\n",
        );
        assert_eq!(
            listed.allowed_tools,
            Some(vec!["Read".into(), "Bash".into()])
        );
        // `tools:` 后面没有列表项 = 没写
        let bare = profile("---\nname: a\ndescription: d\ntools:\nmodel: inherit\n---\n");
        assert_eq!(bare.allowed_tools, None);
        let empty = profile("---\nname: a\ndescription: d\ntools: []\n---\n");
        assert_eq!(empty.allowed_tools, Some(Vec::new()));
        let star = profile("---\nname: a\ndescription: d\ntools: \"*\"\n---\n");
        assert_eq!(star.allowed_tools, Some(vec!["*".into()]));
        let parens =
            profile("---\nname: a\ndescription: d\ntools: Bash(git log, git diff) Read\n---\n");
        assert_eq!(
            parens.allowed_tools,
            Some(vec!["Bash".into(), "Read".into()])
        );
    }

    #[test]
    fn invalid_memory_keeps_the_profile_with_a_diagnostic() {
        let parsed = parse("---\nname: a\ndescription: d\nmemory: team\n---\n");
        assert_eq!(parsed.profile.unwrap().memory, None);
        assert_eq!(
            parsed.diagnostic.unwrap().message,
            "Agent frontmatter memory must be user, project, or local: /agents/a.md"
        );
    }

    #[test]
    fn mcp_servers_must_be_a_list_of_names() {
        let listed =
            profile("---\nname: a\ndescription: d\nmcpServers:\n  - github\n  - 'docs'\n---\n");
        assert_eq!(
            listed.mcp_servers,
            Some(vec!["github".into(), "docs".into()])
        );
        let inline = profile("---\nname: a\ndescription: d\nmcpServers: [github, \"x:y\"]\n---\n");
        assert_eq!(
            inline.mcp_servers,
            Some(vec!["github".into(), "x:y".into()])
        );
        for bad in [
            "mcpServers:\n  github:\n    command: x",
            "mcpServers:\n  - github: {command: x}",
            "mcpServers: [{\"command\": \"x\"}]",
            "mcpServers: github",
            "mcpServers:",
            "mcpServers: [github, 3]",
            "mcpServers: [, github]",
        ] {
            let parsed = parse(&format!("---\nname: a\ndescription: d\n{bad}\n---\n"));
            assert!(parsed.profile.is_none(), "{bad}");
            assert_eq!(
                parsed.diagnostic.unwrap().code,
                "agent_invalid_mcp_servers",
                "{bad}"
            );
        }
    }

    #[test]
    fn model_values_follow_the_picker_encoding() {
        let model = |value: &str| {
            let text = format!("---\nname: a\ndescription: d\nmodel: {value}\n---\n");
            profile(&text).model
        };
        assert_eq!(model("opus"), None);
        assert_eq!(model("glm-4.6"), None);
        assert_eq!(model("/glm"), None);
        assert_eq!(model("zai/"), None);
        let trailing = model("zai/glm$").unwrap();
        assert_eq!(
            (trailing.model.as_str(), trailing.reasoning_level),
            ("glm$", None)
        );
        let custom = model("custom:my%20provider:org%2Fmodel").unwrap();
        assert_eq!(
            (custom.provider.as_str(), custom.model.as_str()),
            ("my provider", "org/model")
        );
        let legacy = model("custom:builtin:zai:glm:air").unwrap();
        assert_eq!(
            (legacy.provider.as_str(), legacy.model.as_str()),
            ("builtin:zai", "glm:air")
        );
        assert_eq!(model("custom:only-provider"), None);
        let broken = model("custom:p:%E0%A4%A").unwrap();
        assert_eq!(broken.model, "%E0%A4%A");
        let leveled =
            profile("---\nname: a\ndescription: d\nmodel: zai/glm$low\nthoughtLevel: high\n---\n")
                .model
                .unwrap();
        assert_eq!(leveled.reasoning_level.as_deref(), Some("high"));
    }

    #[test]
    fn comments_and_quotes_in_scalars() {
        assert_eq!(strip_inline_comment("value # note"), "value");
        assert_eq!(strip_inline_comment("\"a # b\""), "\"a # b\"");
        assert_eq!(strip_inline_comment("a#b"), "a#b");
        assert_eq!(unquote("\""), "");
        assert_eq!(
            split_top_level("a, (b, c), 'd, e'", false, false),
            vec!["a", "(b, c)", "'d, e'"]
        );
        assert_eq!(split_top_level("a, , b", true, true), vec!["a", "", "b"]);
    }
}
