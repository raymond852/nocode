//! Bash 规则策略（对齐原版 `bash-command-permission-policy.ts` / `bash-command-rule-evaluator.ts`）。
//!
//! 复合命令不能靠整串前缀放行：`git status; rm -rf /` 不得命中 `git status:*`。
//! allow 要求每条（非只读）子命令都被规则覆盖，deny / ask 只要有一条命中。
//! 动态词、重定向、后台、解析失败时一律「不安全」，此时只认整串全等。
//!
//! 建议规则按命令表（[`super::bash_registry`]）认出稳定前缀：跳过已知选项，沿子命令走到底。
//! 只读的子命令不需要授权，既不进 allow 的覆盖要求，也不进建议。
//!
//! 与原版的差异：原版在 CMD / 旧 shell 方言下只认整串授权；这边的 Bash 工具只跑 POSIX shell，没有这一层。

use std::path::Path;

use nocode_tools::bash::is_runtime_read_only_bash_command;
use serde_json::Value;

use super::bash_parse::{analyze_bash_command, BashAnalysis, BashInvocation};
use super::bash_registry::{self, CommandNode, ARG_IS_COMMAND, ARG_IS_MODULE};
use super::capability::bash_command;
use super::rules::{matches_rule_content, PermissionRule, PermissionUpdate, RuleBehavior};

const MAX_SUGGESTED_RULES: usize = 5;
const HIGH_RISK_ROOT_COMMANDS: &[&str] = &[
    "bash",
    "chgrp",
    "chmod",
    "chown",
    "cmd",
    "dd",
    "fish",
    "mkfs",
    "mount",
    "powershell",
    "pwsh",
    "rm",
    "rmdir",
    "sh",
    "umount",
    "zsh",
];
/// wrapper 选项里带取值的部分。
fn wrapper_options_with_values(name: &str) -> Option<&'static [&'static str]> {
    match name {
        "command" | "nohup" => Some(&[]),
        "env" => Some(&[
            "-C",
            "-S",
            "-u",
            "--argv0",
            "--chdir",
            "--split-string",
            "--unset",
        ]),
        "sudo" => Some(&[
            "-C",
            "-D",
            "-R",
            "-T",
            "-a",
            "-c",
            "-g",
            "-h",
            "-p",
            "-r",
            "-t",
            "-u",
            "--askpass",
            "--chdir",
            "--chroot",
            "--close-from",
            "--group",
            "--host",
            "--prompt",
            "--role",
            "--type",
            "--user",
        ]),
        "time" => Some(&["-f", "-o", "--format", "--output"]),
        _ => None,
    }
}
const WRAPPER_OPTIONS: &[&str] = &["-p", "-v", "-V", "--ignore-environment"];
const PYTHON_EXECUTABLES: &[&str] = &["python", "python3", "py"];
const TARGET_ACTIONS: &[&str] = &["just", "make"];

fn script_actions(executable: &str) -> &'static [&'static str] {
    match executable {
        "bun" => &["run"],
        "deno" => &["task"],
        "npm" => &["run", "run-script"],
        "pnpm" => &["run"],
        "yarn" => &["run"],
        _ => &[],
    }
}

/// 子命令族的固定前缀深度（`"*"` 对应 `default`）。
fn family_depth(executable: &str, first: &str) -> Option<usize> {
    match (executable, first) {
        ("aws" | "az", _) => Some(2),
        ("docker", "compose") => Some(2),
        ("gcloud", _) => Some(3),
        ("kubectl", "config") => Some(2),
        _ => None,
    }
}

/// `git status` 这样的稳定 action 词。
fn looks_like_path_or_url(token: &str) -> bool {
    let bytes = token.as_bytes();
    token.contains("://")
        || token.starts_with("./")
        || token.starts_with("../")
        || token.starts_with('/')
        || token.starts_with('~')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'))
}

fn is_stable_action_token(token: Option<&String>) -> bool {
    token.is_some_and(|token| {
        !token.is_empty()
            && !token.starts_with('-')
            && !looks_like_path_or_url(token)
            && !token.chars().any(char::is_whitespace)
    })
}

fn is_static_assignment_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    if !bytes
        .first()
        .is_some_and(|b| *b == b'_' || b.is_ascii_alphabetic())
    {
        return false;
    }
    let len = bytes
        .iter()
        .take_while(|b| **b == b'_' || b.is_ascii_alphanumeric())
        .count();
    bytes.get(len) == Some(&b'=')
        && bytes[len + 1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"_./:@,+-".contains(b))
}

fn static_assignment_tokens(invocation: &BashInvocation) -> Option<Vec<String>> {
    invocation
        .env_assignments
        .iter()
        .map(|assignment| {
            let token = format!("{}={}", assignment.name, assignment.value);
            is_static_assignment_token(&token).then_some(token)
        })
        .collect()
}

fn executable_basename(token: &str) -> String {
    let normalized = token.replace('\\', "/");
    normalized
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_lowercase()
}

struct Unwrapped {
    executable: String,
    next_index: usize,
    prefix: Vec<String>,
}

fn unwrap_command(argv: &[String]) -> Option<Unwrapped> {
    let mut prefix = Vec::new();
    let mut index = 0;
    let mut wrapper_depth = 0;
    while index < argv.len() {
        let token = &argv[index];
        let name = executable_basename(token);
        let Some(options_with_values) = wrapper_options_with_values(&name) else {
            return Some(Unwrapped {
                executable: token.clone(),
                next_index: index + 1,
                prefix,
            });
        };
        wrapper_depth += 1;
        if wrapper_depth > 2 {
            return None;
        }
        prefix.push(token.clone());
        index += 1;
        while index < argv.len() {
            let wrapper_token = &argv[index];
            if name == "env" && is_static_assignment_token(wrapper_token) {
                prefix.push(wrapper_token.clone());
                index += 1;
                continue;
            }
            let has_value = wrapper_token.contains('=');
            let option_name = wrapper_token.split('=').next().unwrap_or_default();
            if options_with_values.contains(&option_name) {
                index += if has_value { 1 } else { 2 };
                continue;
            }
            if WRAPPER_OPTIONS.contains(&option_name) || wrapper_token.starts_with('-') {
                index += 1;
                continue;
            }
            break;
        }
    }
    None
}

fn resolve_depth_override(executable: &str, args: &[String]) -> Option<Vec<String>> {
    if PYTHON_EXECUTABLES.contains(&executable)
        && args.first().map(String::as_str) == Some("-m")
        && is_stable_action_token(args.get(1))
    {
        return Some(args[..2].to_vec());
    }
    let first = args.first().map(String::as_str).unwrap_or("");
    if script_actions(executable).contains(&first) && is_stable_action_token(args.get(1)) {
        return Some(args[..2].to_vec());
    }
    if TARGET_ACTIONS.contains(&executable) && is_stable_action_token(args.first()) {
        return Some(args[..1].to_vec());
    }
    let depth = family_depth(executable, first)?;
    if args.len() >= depth {
        let action = &args[..depth];
        if action
            .iter()
            .all(|token| is_stable_action_token(Some(token)))
        {
            return Some(action.to_vec());
        }
    }
    None
}

fn serialize_prefix(tokens: &[String]) -> Option<String> {
    if tokens.len() < 2
        || tokens
            .iter()
            .any(|token| token.is_empty() || token.chars().any(char::is_whitespace))
    {
        return None;
    }
    Some(tokens.join(" "))
}

/// 命令表里认得的选项占几个词：`--dir x` 两个，`--dir=x` 和不带参数的一个；`--` 结束选项。
/// 不认得的返回 None。
fn skip_known_option(node: &CommandNode, args: &[String], index: usize) -> Option<usize> {
    let token = &args[index];
    if !token.starts_with('-') || token == "-" {
        return None;
    }
    if token == "--" {
        return Some(index + 1);
    }
    let (name, inline_value) = match token.split_once('=') {
        Some((name, _)) => (name, true),
        None => (token.as_str(), false),
    };
    if node.value_options.iter().any(|option| option == name) {
        return Some(index + if inline_value { 1 } else { 2 });
    }
    node.plain_options
        .iter()
        .any(|option| option == name)
        .then_some(index + 1)
}

fn skip_leading_known_options<'a>(node: &CommandNode, args: &'a [String]) -> &'a [String] {
    let mut index = 0;
    while index < args.len() {
        let Some(end) = skip_known_option(node, args, index) else {
            break;
        };
        index = end;
    }
    &args[index.min(args.len())..]
}

fn resolve_stable_command_prefix(invocation: &BashInvocation) -> Option<String> {
    let assignments = static_assignment_tokens(invocation)?;
    if invocation.argv.is_empty() {
        return None;
    }
    let unwrapped = unwrap_command(&invocation.argv)?;
    let executable = executable_basename(&unwrapped.executable);
    if HIGH_RISK_ROOT_COMMANDS.contains(&executable.as_str()) {
        return None;
    }
    let mut prefix = assignments;
    prefix.extend(unwrapped.prefix);
    prefix.push(unwrapped.executable);
    let remaining = &invocation.argv[unwrapped.next_index..];
    if let Some(action) = resolve_depth_override(&executable, remaining) {
        prefix.extend(action);
        return serialize_prefix(&prefix);
    }
    let mut node = bash_registry::command(&executable)?;
    // `pnpm --dir x run lint`：全局选项跳过后再看深度覆盖
    let after_options = skip_leading_known_options(node, remaining);
    if let Some(action) = resolve_depth_override(&executable, after_options) {
        prefix.extend(action);
        return serialize_prefix(&prefix);
    }
    let mut index = 0;
    let mut matched = false;
    while index < remaining.len() {
        if let Some(end) = skip_known_option(node, remaining, index) {
            index = end;
            continue;
        }
        let token = &remaining[index];
        if let Some(child) = node
            .children
            .iter()
            .find(|child| child.names.contains(token))
        {
            prefix.push(token.clone());
            matched = true;
            node = child;
            index += 1;
            continue;
        }
        // `npx prettier`：参数本身是命令或模块时它也是前缀的一部分
        if node.flags & (ARG_IS_COMMAND | ARG_IS_MODULE) != 0 && !looks_like_path_or_url(token) {
            prefix.push(token.clone());
            matched = true;
        }
        break;
    }
    if matched {
        serialize_prefix(&prefix)
    } else {
        None
    }
}

fn normalize_invocation(invocation: &BashInvocation) -> String {
    let mut tokens = static_assignment_tokens(invocation).unwrap_or_default();
    tokens.extend(invocation.argv.iter().cloned());
    tokens.join(" ")
}

fn invocation_rule_subjects(invocation: &BashInvocation) -> Vec<String> {
    let raw = normalize_invocation(invocation);
    match resolve_stable_command_prefix(invocation) {
        Some(prefix) if prefix != raw => vec![raw, prefix],
        _ => vec![raw],
    }
}

fn is_analysis_safe(analysis: &BashAnalysis) -> bool {
    analysis.is_permission_safe()
        && !analysis.has_redirects
        && !analysis.commands.is_empty()
        && analysis.commands.iter().all(|invocation| {
            !invocation.has_redirects
                && !invocation.has_dynamic_words
                && static_assignment_tokens(invocation).is_some()
        })
}

fn exact_update(raw_command: &str) -> Vec<PermissionUpdate> {
    vec![PermissionUpdate::add_rules(
        RuleBehavior::Allow,
        vec![PermissionRule::new("Bash", Some(raw_command))],
    )]
}

fn suggested_updates(
    raw_command: &str,
    safe: bool,
    required: &[&BashInvocation],
) -> Vec<PermissionUpdate> {
    if raw_command.is_empty() {
        return Vec::new();
    }
    if !safe || required.is_empty() || required.len() > MAX_SUGGESTED_RULES {
        return exact_update(raw_command);
    }
    let mut rules: Vec<PermissionRule> = Vec::new();
    for invocation in required {
        let Some(prefix) = resolve_stable_command_prefix(invocation) else {
            return exact_update(raw_command);
        };
        let content = format!("{prefix}:*");
        if !rules
            .iter()
            .any(|r| r.rule_content.as_deref() == Some(content.as_str()))
        {
            rules.push(PermissionRule::new("Bash", Some(&content)));
        }
    }
    if rules.is_empty() || rules.len() > MAX_SUGGESTED_RULES {
        return exact_update(raw_command);
    }
    vec![PermissionUpdate::add_rules(RuleBehavior::Allow, rules)]
}

/// 针对一条 Bash 命令解析好的规则策略。
pub(super) struct BashRulePolicy {
    exact_commands: Vec<String>,
    safe: bool,
    all_subject_groups: Vec<Vec<String>>,
    required_subject_groups: Vec<Vec<String>>,
    pub suggested_updates: Vec<PermissionUpdate>,
}

impl BashRulePolicy {
    /// `cwd` 是这次调用的工作目录：git 命令算不算只读要看那里的 git 环境。
    pub fn for_command(command: &str, cwd: Option<&Path>) -> Self {
        let raw = command.trim();
        let exact_commands = if command == raw {
            vec![raw.to_string()]
        } else {
            vec![command.to_string(), raw.to_string()]
        };
        let analysis = analyze_bash_command(command);
        let safe = is_analysis_safe(&analysis);
        let (all, required): (Vec<&BashInvocation>, Vec<&BashInvocation>) = if safe {
            let all: Vec<&BashInvocation> = analysis.commands.iter().collect();
            let required = all
                .iter()
                .copied()
                .filter(|invocation| {
                    !is_runtime_read_only_bash_command(&invocation.command_text, cwd)
                })
                .collect();
            (all, required)
        } else {
            (Vec::new(), Vec::new())
        };
        let subjects = |invocations: &[&BashInvocation]| -> Vec<Vec<String>> {
            invocations
                .iter()
                .map(|invocation| invocation_rule_subjects(invocation))
                .collect()
        };
        Self {
            exact_commands,
            safe,
            all_subject_groups: subjects(&all),
            required_subject_groups: subjects(&required),
            suggested_updates: suggested_updates(raw, safe, &required),
        }
    }

    pub fn for_input(input: &Value, cwd: Option<&Path>) -> Option<Self> {
        bash_command(input).map(|command| Self::for_command(command, cwd))
    }

    /// `evaluateBashRules`：规则已按工具名过滤。
    pub fn evaluate(&self, behavior: RuleBehavior, rules: &[&PermissionRule]) -> bool {
        if rules.iter().any(|rule| rule.content().is_none()) {
            return true;
        }
        let exact_hit = self.exact_commands.iter().any(|c| !c.is_empty())
            && rules.iter().any(|rule| {
                rule.content()
                    .is_some_and(|content| self.exact_commands.iter().any(|c| c == content))
            });
        if exact_hit {
            return true;
        }
        if !self.safe {
            return false;
        }
        let covered = |subjects: &Vec<String>| {
            subjects.iter().any(|subject| {
                rules.iter().any(|rule| {
                    rule.content()
                        .is_none_or(|content| matches_rule_content(subject, content))
                })
            })
        };
        if behavior == RuleBehavior::Allow {
            !self.required_subject_groups.is_empty()
                && self.required_subject_groups.iter().all(covered)
        } else {
            self.all_subject_groups.iter().any(covered)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(content: &str) -> PermissionRule {
        PermissionRule::new("Bash", Some(content))
    }

    fn eval(command: &str, behavior: RuleBehavior, contents: &[&str]) -> bool {
        let rules: Vec<PermissionRule> = contents.iter().map(|c| rule(c)).collect();
        let refs: Vec<&PermissionRule> = rules.iter().collect();
        BashRulePolicy::for_command(command, None).evaluate(behavior, &refs)
    }

    fn suggestion(command: &str) -> Vec<String> {
        BashRulePolicy::for_command(command, None)
            .suggested_updates
            .iter()
            .flat_map(|update| &update.rules)
            .map(|rule| rule.rule_content.clone().unwrap())
            .collect()
    }

    #[test]
    fn allow_requires_every_command_to_be_covered() {
        assert!(eval(
            "git push origin",
            RuleBehavior::Allow,
            &["git push:*"]
        ));
        assert!(eval(
            "git push && npm run test",
            RuleBehavior::Allow,
            &["git push:*", "npm run test:*"]
        ));
        assert!(!eval(
            "git push; rm -rf /",
            RuleBehavior::Allow,
            &["git push:*"]
        ));
        assert!(!eval("git push | sh", RuleBehavior::Allow, &["git push:*"]));
        // 只读的不用覆盖；全是只读时没有要授权的，规则不算命中
        assert!(eval("ls && git push", RuleBehavior::Allow, &["git push:*"]));
        assert!(!eval(
            "git status && git log",
            RuleBehavior::Allow,
            &["git status:*", "git log:*"]
        ));
    }

    /// 原版 `bash-command-permission-policy.test.ts` 的表。
    #[test]
    fn stable_prefixes_follow_the_command_table() {
        for (command, expected) in [
            ("pnpm run lint --fix", "pnpm run lint:*"),
            ("pnpm --dir /tmp/project run lint --fix", "pnpm run lint:*"),
            ("git -C packages/app push origin main", "git push:*"),
            ("python3 -m pytest tests/unit", "python3 -m pytest:*"),
            ("sudo -u build git push origin main", "sudo git push:*"),
            ("docker compose up --detach", "docker compose up:*"),
            ("FOO=bar pnpm run lint --fix", "FOO=bar pnpm run lint:*"),
        ] {
            assert_eq!(suggestion(command), [expected], "{command}");
        }
    }

    #[test]
    fn unknown_or_risky_commands_fall_back_to_the_exact_command() {
        for command in [
            "curl https://example.com/archive.tgz",
            "rm -rf ./dist",
            "pnpm run lint > lint.txt",
            "pnpm run $(node choose-script.js)",
            "FOO=$BAR pnpm run lint",
        ] {
            assert_eq!(suggestion(command), [command], "{command}");
        }
    }

    #[test]
    fn compound_suggestions_skip_read_only_parts_and_stop_at_five() {
        assert_eq!(
            suggestion("ls && pnpm run lint --fix && git push origin main"),
            ["pnpm run lint:*", "git push:*"]
        );
        let six = ["a", "b", "c", "d", "e", "f"]
            .map(|script| format!("pnpm run {script}"))
            .join(" && ");
        assert_eq!(suggestion(&six), [six.as_str()]);
    }

    #[test]
    fn saved_prefixes_match_after_global_options() {
        assert!(eval(
            "pnpm --dir /tmp/project run lint -- --second",
            RuleBehavior::Allow,
            &["pnpm run lint:*"]
        ));
        assert!(eval(
            "git -C packages/app push origin main",
            RuleBehavior::Allow,
            &["git push:*"]
        ));
    }

    #[test]
    fn partial_grants_do_not_cover_a_compound_command() {
        let command = "npm run test && rm -rf ./out";
        assert!(!eval(command, RuleBehavior::Allow, &["npm run test:*"]));
        assert!(eval(
            command,
            RuleBehavior::Allow,
            &["npm run test:*", "rm -rf ./out"]
        ));
        assert!(eval(command, RuleBehavior::Deny, &["rm:*"]));
        assert!(eval(command, RuleBehavior::Ask, &["npm run:*"]));
        assert!(!eval(command, RuleBehavior::Allow, &["npm run:*"]));
        assert!(eval(command, RuleBehavior::Allow, &[command]));
        assert!(eval(
            "npm run test --watch",
            RuleBehavior::Allow,
            &["npm run:*"]
        ));
        assert!(eval(
            "pnpm run lint --fix",
            RuleBehavior::Allow,
            &["pnpm *"]
        ));
    }

    #[test]
    fn unsafe_commands_match_only_their_whole_text() {
        let rules = ["pnpm run:*", "pnpm run lint > lint.txt"];
        assert!(eval(
            "pnpm run lint > lint.txt",
            RuleBehavior::Allow,
            &rules
        ));
        assert!(!eval(
            "pnpm run lint > other.txt",
            RuleBehavior::Allow,
            &rules
        ));
    }

    #[test]
    fn deny_and_ask_match_any_command() {
        assert!(eval("ls; rm -rf /", RuleBehavior::Deny, &["rm:*"]));
        assert!(eval("ls && rm -rf /", RuleBehavior::Ask, &["rm:*"]));
        assert!(!eval("ls", RuleBehavior::Deny, &["rm:*"]));
    }

    #[test]
    fn unsafe_commands_only_match_exactly() {
        assert!(!eval(
            "git status > /tmp/x",
            RuleBehavior::Allow,
            &["git status:*"]
        ));
        assert!(!eval(
            "git status $(rm -rf /)",
            RuleBehavior::Allow,
            &["git status:*"]
        ));
        assert!(!eval(
            "git status &",
            RuleBehavior::Allow,
            &["git status:*"]
        ));
        assert!(!eval(
            "(git status)",
            RuleBehavior::Allow,
            &["git status:*"]
        ));
        assert!(eval(
            "git status > /tmp/x",
            RuleBehavior::Allow,
            &["git status > /tmp/x"]
        ));
        assert!(!eval("rm $(cat list)", RuleBehavior::Deny, &["rm:*"]));
    }

    #[test]
    fn whole_tool_rule_matches_anything() {
        let rules = [PermissionRule::new("Bash", None)];
        let refs: Vec<&PermissionRule> = rules.iter().collect();
        assert!(
            BashRulePolicy::for_command("rm -rf / > x", None).evaluate(RuleBehavior::Allow, &refs)
        );
    }

    #[test]
    fn assignments_are_part_of_the_subject() {
        assert!(!eval(
            "FOO=1 git status",
            RuleBehavior::Allow,
            &["git status:*"]
        ));
        assert!(eval(
            "FOO=1 git status",
            RuleBehavior::Allow,
            &["FOO=1 git status:*"]
        ));
    }

    #[test]
    fn stable_prefixes_are_extra_subjects() {
        assert!(eval(
            "npm run build --watch",
            RuleBehavior::Allow,
            &["npm run build:*"]
        ));
        assert!(eval("make test V=1", RuleBehavior::Allow, &["make test:*"]));
    }

    #[test]
    fn suggestions_use_stable_prefixes_or_fall_back_to_exact() {
        assert_eq!(suggestion("npm run build"), ["npm run build:*"]);
        assert_eq!(suggestion("python -m pytest -q"), ["python -m pytest:*"]);
        assert_eq!(suggestion("aws s3 ls bucket"), ["aws s3 ls:*"]);
        assert_eq!(suggestion("sudo make install"), ["sudo make install:*"]);
        assert_eq!(suggestion("make a && make b"), ["make a:*", "make b:*"]);
        assert_eq!(suggestion("rm -rf build"), ["rm -rf build"]);
        assert_eq!(suggestion("  git status > x "), ["git status > x"]);
    }

    #[test]
    fn empty_command_has_no_suggestion() {
        assert!(BashRulePolicy::for_command("   ", None)
            .suggested_updates
            .is_empty());
    }
}
