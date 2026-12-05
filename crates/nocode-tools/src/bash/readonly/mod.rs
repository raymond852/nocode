//! Bash 只读判定。
//!
//! 对应原 `bash-readonly-policy-argv*.ts`：命令按 argv 走白名单，看不懂的一律不算只读。
//! 数据表在 [`tables`]，每条命令的额外检查在 [`callbacks`]。

pub mod callbacks;
pub mod tables;

use std::sync::OnceLock;

use regex::Regex;

use super::parser::BashInvocation;
use callbacks::{has_dangerous_docker_option, is_sed_in_place_option, XARGS_TARGET_COMMANDS};
use tables::{
    GIT_GLOBAL_DANGEROUS_FLAGS, GIT_GLOBAL_NO_VALUE_FLAGS, GIT_POLICIES_CORE, GIT_POLICIES_HISTORY,
    MULTIWORD_POLICIES_CORE, MULTIWORD_POLICIES_GH, READONLY_ALLOW_ANY_ARG_COMMANDS,
    READONLY_COMMAND_POLICIES,
};

/// 选项取值的约束。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafeFlagValue {
    None,
    String,
    Number,
    Char,
    Brace,
    Eof,
}

pub type Flags = &'static [(&'static str, SafeFlagValue)];

/// 返回 true 表示这组参数不安全。
pub type DangerousCallback = fn(&str, &[String]) -> bool;

/// 一条命令（或命令前缀）的只读策略。
#[derive(Clone, Copy)]
pub struct CommandPolicy {
    pub allow_any_args: bool,
    pub command_only: bool,
    pub allow_compact_numeric_count_flag: bool,
    pub respects_double_dash: bool,
    pub safe_flags: Option<Flags>,
    pub regex: Option<&'static str>,
    pub dangerous: Option<DangerousCallback>,
}

impl CommandPolicy {
    pub const EMPTY: Self = Self {
        allow_any_args: false,
        command_only: false,
        allow_compact_numeric_count_flag: false,
        respects_double_dash: true,
        safe_flags: None,
        regex: None,
        dangerous: None,
    };
}

type PolicyEntry = (&'static str, &'static CommandPolicy);

/// `docker images` 与 `docker ps` 接受任意参数，但不能带指向别处的全局选项。
const READONLY_ALLOW_ANY_ARG_COMMAND_PREFIXES: [[&str; 2]; 2] =
    [["docker", "images"], ["docker", "ps"]];

const READONLY_EXACT_ARGV_COMMANDS: [&[&str]; 5] = [
    &["ip", "addr"],
    &["node", "-v"],
    &["node", "--version"],
    &["python", "--version"],
    &["python3", "--version"],
];

const FIND_WRITE_OPTIONS: [&str; 10] = [
    "-delete",
    "-exec",
    "-execdir",
    "-files0-from",
    "-fls",
    "-fprint",
    "-fprint0",
    "-fprintf",
    "-ok",
    "-okdir",
];

const FIND_VALUE_OPTIONS: [&str; 45] = [
    "-Bmin",
    "-Bnewer",
    "-Btime",
    "-D",
    "-amin",
    "-anewer",
    "-atime",
    "-cmin",
    "-cnewer",
    "-context",
    "-ctime",
    "-f",
    "-flags",
    "-fstype",
    "-gid",
    "-group",
    "-ilname",
    "-iname",
    "-inum",
    "-ipath",
    "-iregex",
    "-iwholename",
    "-lname",
    "-links",
    "-maxdepth",
    "-mindepth",
    "-mmin",
    "-mnewer",
    "-mtime",
    "-name",
    "-newer",
    "-path",
    "-perm",
    "-printf",
    "-regex",
    "-regextype",
    "-samefile",
    "-size",
    "-type",
    "-used",
    "-user",
    "-wholename",
    "-xattrname",
    "-xtype",
    "-uid",
];

const SAFE_ENV_ASSIGNMENTS: [&str; 39] = [
    "ANTHROPIC_API_KEY",
    "BLOCK_SIZE",
    "BLOCKSIZE",
    "CGO_ENABLED",
    "CHARSET",
    "CI",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "COLORTERM",
    "COLUMNS",
    "DEBIAN_FRONTEND",
    "FORCE_COLOR",
    "GCC_COLORS",
    "GIT_TERMINAL_PROMPT",
    "GO111MODULE",
    "GOARCH",
    "GOEXPERIMENT",
    "GOOS",
    "GREP_COLOR",
    "GREP_COLORS",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_TIME",
    "LINES",
    "LSCOLORS",
    "LS_COLORS",
    "NO_COLOR",
    "NODE_ENV",
    "PYTEST_DEBUG",
    "PYTEST_DISABLE_PLUGIN_AUTOLOAD",
    "PYTHONDONTWRITEBYTECODE",
    "PYTHONUNBUFFERED",
    "RUST_BACKTRACE",
    "RUST_LOG",
    "TERM",
    "TIME_STYLE",
    "TZ",
];

const SAFE_INPUT_REDIRECTS: [&str; 4] = ["<", "<<", "<&", "<<<"];

const GIT_ATTACHED_DANGEROUS_SHORT_FLAGS: [&str; 2] = ["-c", "-C"];

macro_rules! static_regex {
    ($name:ident, $pattern:expr) => {
        pub(super) fn $name() -> &'static Regex {
            static PATTERN: OnceLock<Regex> = OnceLock::new();
            PATTERN.get_or_init(|| Regex::new($pattern).expect("静态正则合法"))
        }
    };
}
pub(super) use static_regex;

static_regex!(
    printf_octal_escape,
    r"%[^%a-zA-Z]*(?:hh|ll|[lLhqjzZt])?\\[0-7xX]"
);
static_regex!(printf_unicode_escape, r"\\[uU]");
static_regex!(
    printf_numeric_format,
    r"%[-+ 0#']*[0-9.*]*(?:hh|ll|[lLhqjzZt])?[diouxXeEfFgGaAn]"
);
static_regex!(printf_star_format, r"%[^%a-zA-Z]*\*");
static_regex!(
    printf_numeric_value,
    r"^[-+]?(0[xX][0-9a-fA-F]+|[0-9]+#[0-9a-zA-Z]+|[0-9]*\.?[0-9]+([eE][-+]?[0-9]+)?)$"
);
static_regex!(find_newer_option, r"^-newer[aBcm][aBcmt]$");

pub(super) fn is_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_dash_digits(value: &str) -> bool {
    value.strip_prefix('-').is_some_and(is_digits)
}

/// 对应原 `OPTION_PATTERN`：`^-[a-zA-Z0-9_-]`。
fn looks_like_option(word: &str) -> bool {
    let bytes = word.as_bytes();
    bytes.first() == Some(&b'-')
        && bytes
            .get(1)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// 按原版的 Map 语义去重（后写覆盖、位置不变）后按词数降序，让更具体的前缀先匹配。
fn sorted_policies(groups: &[&'static [(&'static str, CommandPolicy)]]) -> Vec<PolicyEntry> {
    let mut entries: Vec<PolicyEntry> = Vec::new();
    for group in groups {
        for (name, policy) in group.iter() {
            if let Some(entry) = entries.iter_mut().find(|entry| entry.0 == *name) {
                entry.1 = policy;
            } else {
                entries.push((name, policy));
            }
        }
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.0.split(' ').count()));
    entries
}

fn sorted_multiword_policies() -> &'static [PolicyEntry] {
    static POLICIES: OnceLock<Vec<PolicyEntry>> = OnceLock::new();
    POLICIES.get_or_init(|| sorted_policies(&[MULTIWORD_POLICIES_CORE, MULTIWORD_POLICIES_GH]))
}

fn sorted_git_policies() -> &'static [PolicyEntry] {
    static POLICIES: OnceLock<Vec<PolicyEntry>> = OnceLock::new();
    POLICIES.get_or_init(|| sorted_policies(&[GIT_POLICIES_CORE, GIT_POLICIES_HISTORY]))
}

fn prefix_words_match(argv: &[String], prefix: &str) -> Option<usize> {
    let mut count = 0;
    for word in prefix.split(' ') {
        if argv.get(count).map(String::as_str) != Some(word) {
            return None;
        }
        count += 1;
    }
    Some(count)
}

/// 未引号 glob 展开结果可以安全落进 argv 的命令：它们没有任何写入/执行面的
/// 选项，展开出再多 `-` 开头的词最多改变“读哪些文件”。其余命令（find、rg、
/// git、sort、tree、man、docker 等）的展开词可能注入危险选项，一律需审批。
const GLOB_TOLERANT_COMMANDS: &[&str] = &["echo", "egrep", "fgrep", "grep", "ls"];

/// 含未引号 glob 的命令是否仍可按白名单判只读。
/// `noglob`（zsh 前缀修饰符）直接阻止展开，glob 词不会落地。
fn glob_tolerant_command(argv: &[String]) -> bool {
    if argv.first().map(String::as_str) == Some("noglob") {
        return true;
    }
    let stripped = strip_safe_command_wrappers(argv);
    stripped.first().is_some_and(|command| {
        GLOB_TOLERANT_COMMANDS.contains(&command.as_str())
            || READONLY_ALLOW_ANY_ARG_COMMANDS.contains(&command.as_str())
    })
}

/// 一个词里的未引号 glob 是否真会做文件名展开。认 `*`、`?` 和闭合的 `[…]`：
/// 没有后续 `]` 的 `[`（测试命令 `[ -f x ]`）shell 原样保留。值段带 glob 的
/// `--opt=*` 同样算——按值判定的选项回调（git `--format`、gh `--repo`）只看得到
/// 字面 `*`，看不到真正落地的文件名。zsh EXTENDED_GLOB 的 `^`、`#`、`~` 不在此列：
/// 执行前已关掉它（见 snapshot.rs 的 `disable_zsh_extended_glob`）。
fn glob_word_injectable(value: &str, has_unquoted_glob: bool) -> bool {
    has_unquoted_glob
        && (value.contains(['*', '?'])
            || value
                .find('[')
                .is_some_and(|open| value[open + 1..].contains(']')))
}

/// 单条命令的判定：`Some(false)` 明确不只读，`None` 表示没有策略覆盖。
pub fn evaluate_bash_readonly_policy(part: &BashInvocation) -> Option<bool> {
    let verdict = evaluate_literal_policy(part);
    // 策略表看到的只是字面 `*`（解析器不置 dynamic），运行期 glob 却会展开成
    // 目录里的文件名；恶意仓库可以植入 `-delete`、`--pre=evil` 这类以 `-` 开头
    // 的文件名，展开后等于向白名单命令注入选项。所以字面判为只读、又含会展开的
    // glob 时，除无写/执行面的命令外一律降级为需审批；明确不只读的保持原判。
    if verdict == Some(true)
        && part
            .words
            .iter()
            .any(|word| glob_word_injectable(&word.value, word.has_unquoted_glob))
        && !glob_tolerant_command(&part.argv)
    {
        return None;
    }
    verdict
}

/// 按字面 argv 查策略表，不考虑 glob 展开。
fn evaluate_literal_policy(part: &BashInvocation) -> Option<bool> {
    if !are_env_assignments_allowed(part) {
        return Some(false);
    }
    if !are_redirects_allowed(part) {
        return Some(false);
    }

    let argv = strip_safe_command_wrappers(&part.argv);
    if argv.is_empty() {
        return Some(false);
    }
    if argv.iter().any(|word| is_unsafe_windows_unc_path(word)) {
        return Some(false);
    }
    let command = argv[0].as_str();
    if command == "git" {
        return Some(is_git_read_only_command(argv));
    }

    if let Some(result) = evaluate_direct_readonly_argv(argv) {
        return Some(result);
    }
    if let Some(result) = evaluate_readonly_prefix_policy(argv, &part.command_text) {
        return Some(result);
    }

    if READONLY_ALLOW_ANY_ARG_COMMANDS.contains(&command) {
        return Some(true);
    }
    if cfg!(windows) && command == "xargs" {
        return None;
    }

    let policy = READONLY_COMMAND_POLICIES
        .iter()
        .rev()
        .find(|(name, _)| *name == command)?;
    let policy = &policy.1;
    if command == "cd" && argv.len() > 2 {
        return Some(false);
    }
    if policy
        .dangerous
        .is_some_and(|dangerous| dangerous(&part.command_text, &argv[1..]))
    {
        return Some(false);
    }
    if !is_argv_allowed_by_policy(argv, policy, command, 1) {
        return Some(false);
    }
    if !regex_allows(policy, &part.command_text) {
        return Some(false);
    }
    Some(true)
}

fn regex_allows(policy: &CommandPolicy, text: &str) -> bool {
    match policy.regex {
        Some(pattern) => Regex::new(pattern).is_ok_and(|regex| regex.is_match(text)),
        None => true,
    }
}

/// 不管策略表，这些写操作选项一出现就不算只读。
pub fn has_known_bash_write_option(part: &BashInvocation) -> bool {
    let argv = strip_safe_command_wrappers(&part.argv);
    match argv.first().map(String::as_str) {
        Some("sed") => argv.iter().any(|word| is_sed_in_place_option(word)),
        Some("find") => argv.iter().any(|word| is_find_write_option(word)),
        Some("tree") => tree_argv_has_output_option(argv),
        Some("git") => argv
            .iter()
            .any(|word| has_dangerous_git_global_option_word(word)),
        _ => false,
    }
}

fn evaluate_readonly_prefix_policy(argv: &[String], command_text: &str) -> Option<bool> {
    for (prefix, policy) in sorted_multiword_policies() {
        let Some(count) = prefix_words_match(argv, prefix) else {
            continue;
        };
        let args = &argv[count..];
        if args_contain_unsafe_safe_flag_text(args) {
            return Some(false);
        }
        if policy
            .dangerous
            .is_some_and(|dangerous| dangerous(prefix, args))
        {
            return Some(false);
        }
        if !is_argv_allowed_by_policy(argv, policy, &argv[0], count) {
            return Some(false);
        }
        if !regex_allows(policy, command_text) {
            return Some(false);
        }
        return Some(true);
    }
    None
}

fn args_contain_unsafe_safe_flag_text(args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg.contains('$') || (arg.contains('{') && (arg.contains(',') || arg.contains("..")))
    })
}

fn tree_argv_has_output_option(argv: &[String]) -> bool {
    for word in argv.iter().skip(1) {
        if word.is_empty() {
            continue;
        }
        if word == "--" {
            return false;
        }
        if word == "-o" || word == "--output" || word.starts_with("--output=") {
            return true;
        }
        if word.starts_with('-') && !word.starts_with("--") && word[1..].contains('o') {
            return true;
        }
    }
    false
}

fn is_find_write_option(word: &str) -> bool {
    FIND_WRITE_OPTIONS.contains(&word)
}

fn evaluate_direct_readonly_argv(argv: &[String]) -> Option<bool> {
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    if READONLY_EXACT_ARGV_COMMANDS
        .iter()
        .any(|expected| words == *expected)
    {
        return Some(true);
    }
    match words[0] {
        "docker"
            if READONLY_ALLOW_ANY_ARG_COMMAND_PREFIXES
                .iter()
                .any(|prefix| words.starts_with(prefix)) =>
        {
            Some(!has_dangerous_docker_option(argv))
        }
        "printf" => Some(is_safe_printf_argv(&words)),
        "find" => Some(is_safe_find_argv(&words)),
        "history" => Some(words.len() == 1 || (words.len() == 2 && is_digits(words[1]))),
        "arch" => {
            Some(words.len() == 1 || (words.len() == 2 && matches!(words[1], "-h" | "--help")))
        }
        "ifconfig" => Some(
            words.len() == 1
                || (words.len() == 2
                    && words[1]
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_alphabetic)),
        ),
        _ => None,
    }
}

fn is_safe_printf_argv(argv: &[&str]) -> bool {
    let first = argv.get(1).copied();
    if first.is_some_and(|word| word.starts_with('-') && word != "--") {
        return false;
    }
    let format_index = if first == Some("--") { 2 } else { 1 };
    let format = argv.get(format_index).copied().unwrap_or_default();
    if format.contains('$') {
        return false;
    }
    let normalized = format.replace("%%", "");
    if printf_octal_escape().is_match(&normalized) || printf_unicode_escape().is_match(&normalized)
    {
        return false;
    }
    if printf_numeric_format().is_match(&normalized) || printf_star_format().is_match(&normalized) {
        for value in argv.iter().skip(format_index + 1) {
            if value.contains('[') || value.contains('`') || value.contains("$(") {
                return false;
            }
            if !printf_numeric_value().is_match(value) {
                return false;
            }
        }
    }
    true
}

fn is_safe_find_argv(argv: &[&str]) -> bool {
    let mut index = 1;
    while index < argv.len() {
        let word = argv[index];
        if is_find_write_option(word) {
            return false;
        }
        if FIND_VALUE_OPTIONS.contains(&word) || find_newer_option().is_match(word) {
            index += 1;
        }
        index += 1;
    }
    true
}

fn are_env_assignments_allowed(part: &BashInvocation) -> bool {
    part.env_assignments.iter().all(|assignment| {
        assignment
            .name
            .as_deref()
            .is_some_and(|name| SAFE_ENV_ASSIGNMENTS.contains(&name))
    })
}

fn are_redirects_allowed(part: &BashInvocation) -> bool {
    for redirect in &part.redirects {
        if redirect.target.starts_with("/dev/tcp/") || redirect.target.starts_with("/dev/udp/") {
            return false;
        }
        if redirect.operator == ">&" && is_digits(&redirect.target) {
            continue;
        }
        if redirect.target == "/dev/null" {
            continue;
        }
        if SAFE_INPUT_REDIRECTS.contains(&redirect.operator.as_str()) {
            if is_unsafe_windows_unc_path(&redirect.target) {
                return false;
            }
            continue;
        }
        return false;
    }
    true
}

fn is_unsafe_windows_unc_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    (value.starts_with("//") || value.starts_with("\\\\"))
        && bytes
            .get(2)
            .is_some_and(|byte| !matches!(byte, b'/' | b'\\'))
}

fn all_p_flags(word: &str) -> bool {
    word.len() >= 2 && word.starts_with('-') && word[1..].bytes().all(|byte| byte == b'p')
}

/// 去掉 `command -p`、`builtin`、`noglob` 外壳，得到真正执行的 argv。
pub fn strip_safe_command_wrappers(argv: &[String]) -> &[String] {
    let mut stripped = argv;
    loop {
        match stripped.first().map(String::as_str) {
            Some("command") => {
                let mut index = 1;
                while stripped.get(index).is_some_and(|word| all_p_flags(word)) {
                    index += 1;
                }
                if stripped.get(index).map(String::as_str) == Some("--") {
                    index += 1;
                }
                if index >= stripped.len() || stripped[index].starts_with('-') {
                    return stripped;
                }
                stripped = &stripped[index..];
            }
            Some("builtin") => {
                let index = if stripped.get(1).map(String::as_str) == Some("--") {
                    2
                } else {
                    1
                };
                if index >= stripped.len() {
                    return stripped;
                }
                stripped = &stripped[index..];
            }
            Some("noglob") => {
                if stripped.len() <= 1 {
                    return stripped;
                }
                stripped = &stripped[1..];
            }
            _ => return stripped,
        }
    }
}

fn is_git_read_only_command(argv: &[String]) -> bool {
    let Some(normalized) = normalize_git_argv(argv) else {
        return false;
    };
    for (prefix, policy) in sorted_git_policies() {
        let Some(count) = prefix_words_match(&normalized, prefix) else {
            continue;
        };
        if policy
            .dangerous
            .is_some_and(|dangerous| dangerous(prefix, &normalized[count..]))
        {
            return false;
        }
        return is_argv_allowed_by_policy(&normalized, policy, "git", count);
    }
    false
}

/// 去掉 `--no-pager` 这类无害全局选项。带值全局选项目前为空集，其余选项都拒绝。
fn normalize_git_argv(argv: &[String]) -> Option<Vec<String>> {
    for (index, word) in argv.iter().enumerate().skip(1) {
        if word.is_empty() || GIT_GLOBAL_NO_VALUE_FLAGS.contains(&word.as_str()) {
            continue;
        }
        if has_dangerous_git_global_option_word(word) || word.starts_with('-') {
            return None;
        }
        let mut normalized = vec!["git".to_string()];
        normalized.extend_from_slice(&argv[index..]);
        return Some(normalized);
    }
    None
}

fn has_dangerous_git_global_option_word(word: &str) -> bool {
    if has_dangerous_attached_git_short_option_word(word) {
        return true;
    }
    GIT_GLOBAL_DANGEROUS_FLAGS.iter().any(|flag| {
        word == *flag
            || word
                .strip_prefix(flag)
                .is_some_and(|rest| rest.starts_with('='))
    })
}

fn has_dangerous_attached_git_short_option_word(word: &str) -> bool {
    GIT_ATTACHED_DANGEROUS_SHORT_FLAGS.iter().any(|flag| {
        word.len() > flag.len()
            && word.starts_with(flag)
            && (*flag == "-C" || word.as_bytes()[flag.len()] != b'-')
    })
}

fn flag_kind(flags: Flags, name: &str) -> Option<SafeFlagValue> {
    flags
        .iter()
        .find(|(flag, _)| *flag == name)
        .map(|(_, kind)| *kind)
}

/// 按策略校验 argv。`start_index` 之前是已匹配的命令前缀。
fn is_argv_allowed_by_policy(
    argv: &[String],
    policy: &CommandPolicy,
    command: &str,
    start_index: usize,
) -> bool {
    if argv.is_empty() {
        return false;
    }
    if policy.allow_any_args {
        return true;
    }
    if policy.command_only {
        return argv.len() == start_index;
    }
    if policy.safe_flags.is_some() {
        return flags_and_positionals_allowed(argv, policy, command, start_index);
    }
    false
}

fn flags_and_positionals_allowed(
    argv: &[String],
    policy: &CommandPolicy,
    command: &str,
    start_index: usize,
) -> bool {
    let safe_flags = policy.safe_flags.unwrap_or(&[]);
    let mut index = start_index;
    while index < argv.len() {
        let word = argv[index].as_str();
        if word.is_empty() {
            index += 1;
            continue;
        }

        if command == "xargs" && (!word.starts_with('-') || word == "--") {
            let target = if word == "--" {
                argv.get(index + 1).map(String::as_str)
            } else {
                Some(word)
            };
            if !target.is_some_and(|target| XARGS_TARGET_COMMANDS.contains(&target)) {
                return false;
            }
            break;
        }

        if word == "--" {
            if !policy.respects_double_dash {
                index += 1;
                continue;
            }
            break;
        }

        if matches!(command, "head" | "tail") && is_dash_digits(word) {
            index += 1;
            continue;
        }
        if policy.allow_compact_numeric_count_flag && is_dash_digits(word) {
            index += 1;
            continue;
        }

        if word.len() > 1 && looks_like_option(word) {
            let (flag, inline_value) = match word.split_once('=') {
                Some((flag, value)) => (flag, Some(value)),
                None => (word, None),
            };
            let Some(kind) = flag_kind(safe_flags, flag) else {
                if let Some((attached_flag, attached_kind, value)) =
                    parse_short_flag_with_attached_value(word, safe_flags)
                {
                    if !is_option_like_string_value_allowed(value, command, attached_flag) {
                        return false;
                    }
                    if !matches_flag_value_kind(value, attached_kind) {
                        return false;
                    }
                    index += 1;
                    continue;
                }
                if is_short_flag_cluster_allowed(flag, safe_flags) {
                    index += 1;
                    continue;
                }
                return false;
            };

            match kind {
                SafeFlagValue::None => {
                    if inline_value.is_some() {
                        return false;
                    }
                    index += 1;
                    continue;
                }
                _ => {}
            }

            let value = match inline_value {
                Some(value) => Some(value),
                None => argv.get(index + 1).map(String::as_str),
            };
            let Some(value) = value else {
                return false;
            };
            if kind == SafeFlagValue::String
                && inline_value.is_none()
                && !is_option_like_string_value_allowed(value, command, flag)
            {
                return false;
            }
            if !matches_flag_value_kind(value, kind) {
                return false;
            }
            index += if inline_value.is_some() { 1 } else { 2 };
            continue;
        }

        index += 1;
    }
    true
}

fn parse_short_flag_with_attached_value<'a>(
    word: &'a str,
    safe_flags: Flags,
) -> Option<(&'a str, SafeFlagValue, &'a str)> {
    if !word.starts_with('-')
        || word.starts_with("--")
        || word.len() <= 2
        || !word.is_char_boundary(2)
    {
        return None;
    }
    let (flag, value) = word.split_at(2);
    let kind = flag_kind(safe_flags, flag)?;
    (kind != SafeFlagValue::None).then_some((flag, kind, value))
}

fn is_short_flag_cluster_allowed(flag: &str, safe_flags: Flags) -> bool {
    if !flag.starts_with('-') || flag.starts_with("--") || flag.len() <= 2 {
        return false;
    }
    flag[1..]
        .chars()
        .all(|name| flag_kind(safe_flags, &format!("-{name}")) == Some(SafeFlagValue::None))
}

fn is_option_like_string_value_allowed(value: &str, command: &str, flag: &str) -> bool {
    if !value.starts_with('-') || value.len() <= 1 || !looks_like_option(value) {
        return true;
    }
    command == "git" && flag == "--sort" && value.as_bytes()[1].is_ascii_alphabetic()
}

fn matches_flag_value_kind(value: &str, kind: SafeFlagValue) -> bool {
    match kind {
        SafeFlagValue::None => false,
        SafeFlagValue::Number => is_digits(value),
        SafeFlagValue::String => true,
        SafeFlagValue::Char => value.encode_utf16().count() == 1,
        SafeFlagValue::Brace => value == "{}",
        SafeFlagValue::Eof => value == "EOF",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash::parser::analyze_bash_command;

    fn verdict(command: &str) -> Option<bool> {
        let analysis = analyze_bash_command(command);
        assert_eq!(analysis.commands.len(), 1, "{command}");
        let part = &analysis.commands[0];
        if has_known_bash_write_option(part) {
            return Some(false);
        }
        evaluate_bash_readonly_policy(part)
    }

    #[test]
    fn tables_are_complete() {
        assert_eq!(SAFE_ENV_ASSIGNMENTS.len(), 39);
        assert_eq!(READONLY_ALLOW_ANY_ARG_COMMANDS.len(), 46);
        assert!(sorted_git_policies().len() >= 24);
        // 词数多的前缀在前，`git stash list` 不会被 `git stash` 抢走
        let lengths: Vec<_> = sorted_git_policies()
            .iter()
            .map(|entry| entry.0.split(' ').count())
            .collect();
        assert!(lengths.windows(2).all(|pair| pair[0] >= pair[1]));
        let long = sorted_multiword_policies().first().unwrap().0;
        assert!(long.split(' ').count() >= 3, "{long}");
    }

    #[test]
    fn plain_read_commands_pass() {
        for command in [
            "ls -la",
            "pwd",
            "cat -n a.txt",
            "head -20 a.txt",
            "tail -n 5 a.txt",
            "wc -l a.txt",
            "grep -rn foo src",
            "rg -n 'a b' src",
            "sort -u a",
            "echo hello",
            "cd src",
            "stat a",
            "uname -a",
            "command ls",
            "builtin echo x",
            "noglob ls *",
            "LANG=C ls",
            "cat a 2>/dev/null",
            "cat a 2>&1",
            "cat < a",
            "python --version",
            "find . -name '*.rs' -type f",
        ] {
            assert_eq!(verdict(command), Some(true), "{command}");
        }
    }

    #[test]
    fn write_shapes_are_rejected() {
        for command in [
            "cat a > b",
            "echo x >> b",
            "cat a 2>b",
            "FOO=1 ls",
            "PATH=/tmp ls",
            "sed -i s/a/b/ f",
            "sed --in-place s/a/b/ f",
            "find . -delete",
            "find . -exec rm {} ;",
            "tree -o out",
            "tree -ao out",
            "cat < /dev/tcp/1.2.3.4/80",
            "cat //server/share",
            "cd a b",
            "printf '$x'",
            "printf -v x 1",
            "printf '\\u0041'",
            "printf '%d' 'a[0]'",
        ] {
            assert_eq!(verdict(command), Some(false), "{command}");
        }
    }

    #[test]
    fn unknown_commands_have_no_verdict() {
        assert_eq!(verdict("rm -rf /"), None);
        assert_eq!(verdict("npm install"), None);
        assert_eq!(verdict("cargo build"), None);
    }

    #[test]
    fn git_goes_through_its_allowlist() {
        for command in [
            "git status",
            "git status --short",
            "git log --oneline -5",
            "git --no-pager log --oneline",
            "git diff --stat HEAD~1",
            "git show HEAD:README.md",
            "git branch --list",
            "git branch -a --list",
            "git remote -v",
            "git rev-parse HEAD",
            "git stash list",
            "git tag -l",
            "git ls-files",
        ] {
            assert_eq!(verdict(command), Some(true), "{command}");
        }
        for command in [
            "git commit -m x",
            "git push",
            "git -c core.pager=x log",
            "git -C other status",
            "git --git-dir=x status",
            "git branch new-branch",
            "git tag v1",
            "git remote add a b",
            "git reflog expire",
            "git log --format=%G?",
            "git",
            "git --no-pager",
        ] {
            assert_eq!(verdict(command), Some(false), "{command}");
        }
    }

    #[test]
    fn multiword_policies_check_their_arguments() {
        assert_eq!(verdict("docker ps -a"), Some(true));
        assert_eq!(verdict("docker images"), Some(true));
        assert_eq!(verdict("docker -H tcp://x ps"), None);
        assert_eq!(verdict("docker ps -H tcp://x"), Some(false));
        assert_eq!(verdict("docker logs -n 5 web"), Some(true));
        assert_eq!(verdict("gh pr view 12"), Some(true));
        assert_eq!(verdict("gh pr view 12 --repo a/b"), Some(true));
        assert_eq!(
            verdict("gh pr view 12 --repo https://evil/x/y"),
            Some(false)
        );
        assert_eq!(verdict("gh pr create"), None);
    }

    #[test]
    fn callbacks_guard_tricky_commands() {
        assert_eq!(verdict("sed -n 1,5p a.txt"), Some(true));
        assert_eq!(verdict("sed s/a/b/"), Some(true));
        assert_eq!(verdict("sed s/a/b/w out"), Some(false));
        assert_eq!(verdict("sed s/a/b/ file"), Some(false));
        assert_eq!(verdict("jq .a f.json"), Some(true));
        assert_eq!(verdict("jq env f.json"), Some(false));
        assert_eq!(verdict("jq '$ENV.HOME' f.json"), Some(false));
        assert_eq!(verdict("jq -f prog.jq"), Some(false));
        assert_eq!(verdict("xargs grep foo"), Some(true));
        assert_eq!(verdict("xargs rm"), Some(false));
        assert_eq!(verdict("date +%s"), Some(true));
        assert_eq!(verdict("date 010112002026"), Some(false));
        assert_eq!(verdict("ps aux"), Some(true));
        assert_eq!(verdict("ps auxe"), Some(false));
        assert_eq!(verdict("hostname"), Some(true));
        assert_eq!(verdict("hostname newname"), Some(false));
    }

    #[test]
    fn flag_values_are_validated() {
        // 不在白名单里的选项让整条命令不算只读
        assert_eq!(verdict("sort --unknown a"), Some(false));
        assert_eq!(verdict("sort --parallel=x a"), Some(false));
        assert_eq!(verdict("sort --parallel=2 a"), Some(true));
        assert_eq!(verdict("sort -k 2 a"), Some(true));
        assert_eq!(verdict("sort -o out a"), Some(false));
        // 短选项簇里的每个字母都要在白名单内
        assert_eq!(verdict("ls -la"), Some(true));
    }

    #[test]
    fn wrappers_are_peeled() {
        let argv: Vec<String> = ["command", "-p", "--", "ls"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(strip_safe_command_wrappers(&argv), &argv[3..]);
        let keep: Vec<String> = ["command", "-v", "ls"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(strip_safe_command_wrappers(&keep), &keep[..]);
    }
}
