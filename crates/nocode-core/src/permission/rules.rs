//! 权限规则：规则值、规则集、更新与匹配（对齐原版 `rule-matching.ts` / `permission-rules.ts`）。
//!
//! 规则形态：工具名（无 ruleContent，匹配该工具全部调用）、`prefix:*`、`*` 通配、
//! `domain:host`（WebFetch）。主体取入参的 command / url / file_path / path / pattern /
//! patch_text 中第一个字符串字段。Edit 规则同时覆盖 Write。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 规则行为。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleBehavior {
    Allow,
    Ask,
    Deny,
}

/// 一条规则（JSON 形如 `{toolName, ruleContent?}`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    #[serde(rename = "toolName")]
    pub tool_name: String,
    #[serde(
        rename = "ruleContent",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub rule_content: Option<String>,
}

impl PermissionRule {
    pub fn new(tool_name: impl Into<String>, rule_content: Option<&str>) -> Self {
        Self {
            tool_name: tool_name.into(),
            rule_content: rule_content.map(str::to_string),
        }
    }

    /// 原版空串 ruleContent 视同未设置（`!rule.ruleContent`）。
    pub(super) fn content(&self) -> Option<&str> {
        self.rule_content.as_deref().filter(|c| !c.is_empty())
    }
}

/// 权限更新（原版 `PermissionUpdate`，当前只有 addRules）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionUpdate {
    pub behavior: RuleBehavior,
    pub rules: Vec<PermissionRule>,
    #[serde(rename = "type")]
    pub kind: String,
}

impl PermissionUpdate {
    pub fn add_rules(behavior: RuleBehavior, rules: Vec<PermissionRule>) -> Self {
        Self {
            behavior,
            rules,
            kind: "addRules".to_string(),
        }
    }
}

/// 规则集。落盘 JSON `{scope?,version:1,allow?,deny?,ask?,mode?}`，未知键原样保留。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PermissionRuleset {
    pub allow: Vec<PermissionRule>,
    pub ask: Vec<PermissionRule>,
    pub deny: Vec<PermissionRule>,
    /// allow / ask / deny 以外的键（scope、version、mode…）。
    extra: Map<String, Value>,
}

impl PermissionRuleset {
    /// 从 JSON 读取。非数组字段视同无规则，缺 toolName 的条目跳过（原版 `Array.isArray` 宽容语义）。
    pub fn from_value(value: Value) -> Self {
        let Value::Object(mut map) = value else {
            return Self::default();
        };
        let mut take = |key: &str| -> Vec<PermissionRule> {
            match map.remove(key) {
                Some(Value::Array(items)) => items
                    .into_iter()
                    .filter_map(|item| serde_json::from_value(item).ok())
                    .collect(),
                _ => Vec::new(),
            }
        };
        let allow = take("allow");
        let ask = take("ask");
        let deny = take("deny");
        Self {
            allow,
            ask,
            deny,
            extra: map,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut map = self.extra.clone();
        map.insert("version".to_string(), Value::from(1));
        for (key, rules) in [
            ("allow", &self.allow),
            ("ask", &self.ask),
            ("deny", &self.deny),
        ] {
            if !rules.is_empty() {
                map.insert(
                    key.to_string(),
                    serde_json::to_value(rules).unwrap_or(Value::Array(Vec::new())),
                );
            }
        }
        Value::Object(map)
    }

    pub fn rules(&self, behavior: RuleBehavior) -> &[PermissionRule] {
        match behavior {
            RuleBehavior::Allow => &self.allow,
            RuleBehavior::Ask => &self.ask,
            RuleBehavior::Deny => &self.deny,
        }
    }

    /// 合并更新并去重（`toolName\0ruleContent`），对齐 `applyPermissionUpdates`。
    pub fn apply(&mut self, updates: &[PermissionUpdate]) {
        for update in updates {
            if update.kind != "addRules" {
                continue;
            }
            let slot = match update.behavior {
                RuleBehavior::Allow => &mut self.allow,
                RuleBehavior::Ask => &mut self.ask,
                RuleBehavior::Deny => &mut self.deny,
            };
            for rule in &update.rules {
                let key = rule.rule_content.as_deref().unwrap_or("");
                let duplicate = slot.iter().any(|existing| {
                    existing.tool_name == rule.tool_name
                        && existing.rule_content.as_deref().unwrap_or("") == key
                });
                if !duplicate {
                    slot.push(rule.clone());
                }
            }
        }
    }
}

/// Edit 规则覆盖 Write。
pub(super) fn matches_rule_tool_name(rule_tool: &str, tool: &str) -> bool {
    rule_tool == tool || (tool == "Write" && rule_tool == "Edit")
}

/// 规则主体：WebFetch 用 `domain:<host>`，其余取第一个字符串入参。
pub(super) fn rule_subjects(input: &Value, tool: &str) -> Vec<String> {
    if let Some(text) = input.as_str() {
        return vec![text.to_string()];
    }
    let Some(record) = input.as_object() else {
        return Vec::new();
    };
    if tool == "WebFetch" {
        if let Some(url) = record.get("url").and_then(Value::as_str) {
            return domain_rule_subject(url).into_iter().collect();
        }
    }
    for key in [
        "command",
        "url",
        "file_path",
        "path",
        "pattern",
        "patch_text",
    ] {
        if let Some(value) = record.get(key).and_then(Value::as_str) {
            return vec![value.to_string()];
        }
    }
    Vec::new()
}

/// `domain:<host>`：host 小写、去掉结尾的点。
fn domain_rule_subject(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url.trim()).ok()?;
    let host = parsed.host_str()?.to_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    (!host.is_empty()).then(|| format!("domain:{host}"))
}

/// `prefix:*`、`*` 通配或全等。
pub(super) fn matches_rule_content(subject: &str, rule_content: &str) -> bool {
    if let Some(prefix) = rule_content.strip_suffix(":*") {
        return subject == prefix
            || subject
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with('\t'));
    }
    if rule_content.contains('*') {
        return wildcard_match(rule_content, subject);
    }
    subject == rule_content
}

/// `wildcardToRegExp` 的直接实现：`*` 匹配除换行外的任意串，其余按字面。
fn wildcard_match(pattern: &str, subject: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, rest) = parts.split_first().expect("split 至少一段");
    let Some(mut remaining) = subject.strip_prefix(first) else {
        return false;
    };
    let (last, middle) = rest.split_last().expect("含 * 时至少两段");
    for part in middle {
        let Some(found) = remaining.find(part) else {
            return false;
        };
        // JS 的 `.` 不匹配换行：被 `*` 跨过的片段里不能有换行。
        if remaining[..found].contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
            return false;
        }
        remaining = &remaining[found + part.len()..];
    }
    let Some(gap) = remaining.strip_suffix(last) else {
        return false;
    };
    !gap.contains(['\n', '\r', '\u{2028}', '\u{2029}'])
}

/// 规则默认建议（`defaultPermissionUpdates`）：取 command / url / file_path / path / pattern
/// 第一个非空字段为 ruleContent；都没有则授予整个工具。
pub fn default_permission_updates(tool: &str, input: &Value) -> Vec<PermissionUpdate> {
    let content = input.as_object().and_then(|record| {
        ["command", "url", "file_path", "path", "pattern"]
            .iter()
            .find_map(|key| {
                record
                    .get(*key)
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
            })
    });
    vec![PermissionUpdate::add_rules(
        RuleBehavior::Allow,
        vec![PermissionRule::new(tool, content)],
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prefix_rules_stop_at_word_boundaries() {
        assert!(matches_rule_content("git status", "git status:*"));
        assert!(matches_rule_content("git status -s", "git status:*"));
        assert!(matches_rule_content("git status\t-s", "git status:*"));
        assert!(!matches_rule_content("git statusx", "git status:*"));
    }

    #[test]
    fn wildcards_are_anchored_and_literal_elsewhere() {
        assert!(matches_rule_content("src/a.rs", "src/*.rs"));
        assert!(!matches_rule_content("xsrc/a.rs", "src/*.rs"));
        assert!(!matches_rule_content("src/a.rsx", "src/*.rs"));
        assert!(matches_rule_content("a(b).c", "a(*).c"));
        assert!(!matches_rule_content("aXc", "a.c"));
        assert!(matches_rule_content("anything", "*"));
        assert!(!matches_rule_content("two\nlines", "two*lines"));
    }

    #[test]
    fn subjects_prefer_the_first_string_field() {
        let input = json!({"command": "ls", "path": "/tmp"});
        assert_eq!(rule_subjects(&input, "Bash"), ["ls"]);
        assert_eq!(rule_subjects(&json!({"file_path": "a"}), "Write"), ["a"]);
        assert_eq!(
            rule_subjects(&json!({"limit": 1}), "Read"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn webfetch_subject_is_the_lowercased_domain() {
        let subjects = rule_subjects(&json!({"url": "https://Example.COM./a?b=1"}), "WebFetch");
        assert_eq!(subjects, ["domain:example.com"]);
        assert!(rule_subjects(&json!({"url": "not a url"}), "WebFetch").is_empty());
    }

    #[test]
    fn edit_rule_covers_write_but_not_the_reverse() {
        assert!(matches_rule_tool_name("Edit", "Write"));
        assert!(!matches_rule_tool_name("Write", "Edit"));
        assert!(matches_rule_tool_name("Bash", "Bash"));
    }

    #[test]
    fn ruleset_round_trips_unknown_keys_and_tolerates_bad_shapes() {
        let ruleset = PermissionRuleset::from_value(json!({
            "scope": "session",
            "version": 1,
            "allow": [{"toolName": "Bash", "ruleContent": "ls:*"}, {"nope": true}],
            "deny": "not-an-array",
            "custom": {"a": 1},
        }));
        assert_eq!(
            ruleset.allow,
            vec![PermissionRule::new("Bash", Some("ls:*"))]
        );
        assert!(ruleset.deny.is_empty());
        let value = ruleset.to_value();
        assert_eq!(value["custom"]["a"], 1);
        assert_eq!(value["scope"], "session");
        assert_eq!(value["version"], 1);
    }

    #[test]
    fn apply_dedupes_by_tool_and_content() {
        let mut ruleset = PermissionRuleset::default();
        let update = PermissionUpdate::add_rules(
            RuleBehavior::Allow,
            vec![
                PermissionRule::new("Bash", Some("ls:*")),
                PermissionRule::new("Bash", Some("ls:*")),
                PermissionRule::new("Bash", None),
            ],
        );
        ruleset.apply(std::slice::from_ref(&update));
        ruleset.apply(&[update]);
        assert_eq!(ruleset.allow.len(), 2);
    }

    #[test]
    fn default_updates_use_the_first_non_blank_field() {
        let updates = default_permission_updates("Bash", &json!({"command": "  ", "path": "x"}));
        assert_eq!(updates[0].rules[0].rule_content.as_deref(), Some("x"));
        let bare = default_permission_updates("Agent", &json!({"prompt": "x"}));
        assert_eq!(bare[0].rules[0].rule_content, None);
    }
}
