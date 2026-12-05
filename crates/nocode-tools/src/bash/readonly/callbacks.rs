//! 策略表引用的逐命令检查。返回 true 表示这组参数不算只读。
//!
//! 对应原 `bash-readonly-policy-callbacks.ts` 与 `bash-readonly-policy-git-callbacks.ts`。

use std::sync::OnceLock;

use regex::Regex;

use super::static_regex;
use super::tables::SED_SAFE_FLAGS;

/// xargs 只能驱动这些命令。
pub const XARGS_TARGET_COMMANDS: [&str; 8] = [
    "echo", "printf", "wc", "grep", "egrep", "fgrep", "head", "tail",
];

const XARGS_VALUE_FLAGS: [&str; 7] = ["-I", "-n", "-P", "-L", "-s", "-E", "-d"];

const SED_QUIET_FLAGS: [&str; 3] = ["-n", "--quiet", "--silent"];
const SED_ZERO_TERMINATED_FLAGS: [&str; 2] = ["-z", "--zero-terminated"];
const SED_SUBSTITUTION_PREFIX: &str = "s/";
const SED_SUBSTITUTION_ESCAPES: &str = "/\\&123456789.^$*+?()[]{}|";
const SED_SUBSTITUTION_DELIMITERS: usize = 2;

const TPUT_DANGEROUS_CAPABILITIES: [&str; 24] = [
    "clear", "flash", "if", "init", "iprog", "is1", "is2", "is3", "mc0", "mc4", "mc5", "mc5i",
    "mc5p", "pfkey", "pfloc", "pfx", "pfxl", "reset", "rf", "rmcup", "rs1", "rs2", "rs3", "smcup",
];

const TEST_NUMERIC_OPERATORS: [&str; 6] = ["-eq", "-ne", "-lt", "-le", "-gt", "-ge"];

const DOCKER_DANGEROUS_GLOBAL_FLAGS: [&str; 8] = [
    "-H",
    "-c",
    "--config",
    "--context",
    "--host",
    "--tlscacert",
    "--tlscert",
    "--tlskey",
];

static_regex!(sed_print_command, r"^(?:[1-9][0-9]*(?:,[1-9][0-9]*)?)?p$");
static_regex!(sed_substitution_flags, r"^[gpimIM]*[1-9]?[gpimIM]*$");
static_regex!(jq_env_variable, r"\$ENV(?-u:\b)");
static_regex!(ps_environment_form, r"^[a-zA-Z]*e[a-zA-Z]*$");
static_regex!(lsof_internet_with_host, r"^-[a-zA-Z]*i\S*@");
static_regex!(lsof_internet_flag, r"^-[a-zA-Z]*i$");
static_regex!(
    ss_keyword,
    r"^(dst|src|dport|sport|and|or|not|eq|ne|ge|le|gt|lt|autobound|state|exclude|dev|fwmark|cgroup)$"
);
static_regex!(
    ss_value_keyword,
    r"^(state|exclude|dport|sport|dev|fwmark|cgroup)$"
);
static_regex!(ss_value_flag, r"^(-f|--family|-A|--query|--socket)$");
static_regex!(ss_token_separator, r"[\s()=!<>&|,]+");
static_regex!(
    test_safe_number,
    r"^-?(0[xX][0-9a-fA-F]+|[0-9]+#[0-9a-zA-Z]+|[0-9]+)$"
);
static_regex!(git_signature_format, r"%[-+ ]?G|%\(\*?signature");
static_regex!(git_remote_name, r"^[a-zA-Z0-9_][a-zA-Z0-9_-]*$");

/// `sed -i` 的各种写法。
pub fn is_sed_in_place_option(word: &str) -> bool {
    word.starts_with("-i") || word == "--in-place" || word.starts_with("--in-place=")
}

/// 只接受完整的安全语法：`-n` 加打印命令，或对 stdin 的单条替换。
pub fn sed(_command: &str, args: &[String]) -> bool {
    let mut index = 0;
    let mut quiet = false;
    let mut zero_terminated = false;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            index += 1;
            break;
        }
        if !arg.starts_with('-') {
            break;
        }
        let flags: Vec<String> = if arg.starts_with("--") {
            vec![arg.to_string()]
        } else {
            arg[1..].chars().map(|flag| format!("-{flag}")).collect()
        };
        if flags.is_empty()
            || flags
                .iter()
                .any(|flag| !SED_SAFE_FLAGS.iter().any(|(safe, _)| safe == flag))
        {
            return true;
        }
        quiet |= flags
            .iter()
            .any(|flag| SED_QUIET_FLAGS.contains(&flag.as_str()));
        zero_terminated |= flags
            .iter()
            .any(|flag| SED_ZERO_TERMINATED_FLAGS.contains(&flag.as_str()));
        index += 1;
    }

    let Some(script) = args.get(index).filter(|script| !script.is_empty()) else {
        return true;
    };
    if script
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return true;
    }
    let files = &args[index + 1..];
    // GNU sed 会重排脚本后的选项；不能把后置 -e/-f/-i 当普通文件名跳过。
    if files
        .iter()
        .any(|file| file.starts_with('-') && file != "-")
    {
        return true;
    }
    if quiet
        && script
            .split(';')
            .all(|command| sed_print_command().is_match(command.trim()))
    {
        return false;
    }
    quiet || zero_terminated || !files.is_empty() || !is_readonly_sed_substitution(script)
}

fn is_readonly_sed_substitution(script: &str) -> bool {
    if !script.starts_with(SED_SUBSTITUTION_PREFIX) || script.contains(';') {
        return false;
    }
    let chars: Vec<(usize, char)> = script.char_indices().collect();
    let mut delimiters = 0;
    let mut last_delimiter = None;
    let mut index = SED_SUBSTITUTION_PREFIX.len();
    while index < chars.len() {
        let (position, character) = chars[index];
        if character == '\\' {
            index += 1;
            let escaped = chars.get(index).map(|(_, c)| *c);
            if !escaped.is_some_and(|c| SED_SUBSTITUTION_ESCAPES.contains(c)) {
                return false;
            }
        } else if character == '/' {
            delimiters += 1;
            last_delimiter = Some(position);
        }
        index += 1;
    }
    let Some(last) = last_delimiter else {
        return false;
    };
    delimiters == SED_SUBSTITUTION_DELIMITERS
        && sed_substitution_flags().is_match(&script[last + 1..])
}

pub fn jq(_command: &str, args: &[String]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg.is_empty() {
            index += 1;
            continue;
        }
        if is_jq_dangerous_option(arg) {
            return true;
        }
        if arg == "--" {
            return jq_filter_is_dangerous(args.get(index + 1).map_or("", String::as_str));
        }
        if arg == "--indent" {
            index += 2;
            continue;
        }
        if arg.starts_with('-') {
            index += 1;
            continue;
        }
        return jq_filter_is_dangerous(arg);
    }
    false
}

fn is_jq_dangerous_option(word: &str) -> bool {
    word.starts_with("-f")
        || word.starts_with("-L")
        || [
            "--argfile",
            "--from-file",
            "--library-path",
            "--rawfile",
            "--run-tests",
            "--slurpfile",
        ]
        .iter()
        .any(|flag| {
            word == *flag
                || word
                    .strip_prefix(flag)
                    .is_some_and(|rest| rest.starts_with('='))
        })
}

/// 单词前后都不能连着标识符字符。`extra_before` 是前一个字符额外不允许的集合。
fn word_occurs(text: &str, word: &str, extra_before: &[u8]) -> bool {
    let bytes = text.as_bytes();
    text.match_indices(word).any(|(at, _)| {
        let before_ok = at == 0 || {
            let previous = bytes[at - 1];
            !(previous.is_ascii_alphanumeric()
                || previous == b'_'
                || extra_before.contains(&previous))
        };
        let after_ok = bytes
            .get(at + word.len())
            .is_none_or(|next| !(next.is_ascii_alphanumeric() || *next == b'_'));
        before_ok && after_ok
    })
}

fn jq_filter_is_dangerous(filter: &str) -> bool {
    jq_env_variable().is_match(filter)
        || word_occurs(filter, "env", b"$.")
        || word_occurs(filter, "include", b"")
        || word_occurs(filter, "import", b"")
}

pub fn date(_command: &str, args: &[String]) -> bool {
    const VALUE_FLAGS: [&str; 5] = ["-d", "--date", "-r", "--reference", "--rfc-3339"];
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg.starts_with("--") && arg.contains('=') {
            index += 1;
            continue;
        }
        if arg.starts_with('-') {
            index += if VALUE_FLAGS.contains(&arg) { 2 } else { 1 };
            continue;
        }
        if !arg.starts_with('+') {
            return true;
        }
        index += 1;
    }
    false
}

pub fn ps(_command: &str, args: &[String]) -> bool {
    args.iter()
        .any(|arg| !arg.starts_with('-') && ps_environment_form().is_match(arg))
}

/// `uniq [INPUT [OUTPUT]]`：第二个位置参数是写入目标。原版放行任意参数，会不经确认覆盖文件。
pub fn uniq(_command: &str, args: &[String]) -> bool {
    const VALUE_FLAGS: [&str; 6] = [
        "-f",
        "-s",
        "-w",
        "--skip-fields",
        "--skip-chars",
        "--check-chars",
    ];
    let mut positional = 0;
    let mut options_ended = false;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if options_ended || word == "-" || !word.starts_with('-') {
            positional += 1;
        } else if word == "--" {
            options_ended = true;
        } else if VALUE_FLAGS.contains(&word.as_str()) {
            words.next();
        }
    }
    positional > 1
}

pub fn pyright(_command: &str, args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--watch" || arg == "-w")
}

pub fn man(_command: &str, args: &[String]) -> bool {
    const APROPOS_FLAGS: [&str; 4] = ["-k", "-f", "--apropos", "--whatis"];
    const VALUE_FLAGS: [&str; 2] = ["-S", "-s"];
    let mut is_apropos = false;
    let mut after_double_dash = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') && arg != "-" {
            if APROPOS_FLAGS.contains(&arg) {
                is_apropos = true;
            }
            index += if VALUE_FLAGS.contains(&arg) { 2 } else { 1 };
            continue;
        }
        after_double_dash = true;
        if arg.contains('/') {
            return !is_apropos;
        }
        index += 1;
    }
    false
}

/// `-i user@host` 里的主机名含字母就可能触发 DNS 解析。
fn lsof_host_has_letters(value: &str) -> bool {
    let host = value.split_once('@').map_or("", |(_, host)| host);
    host.split(':')
        .next()
        .unwrap_or_default()
        .bytes()
        .any(|byte| byte.is_ascii_alphabetic())
}

pub fn lsof(_command: &str, args: &[String]) -> bool {
    for (index, arg) in args.iter().enumerate() {
        if arg.starts_with("+m") {
            return true;
        }
        if lsof_internet_with_host().is_match(arg) && lsof_host_has_letters(arg) {
            return true;
        }
        if lsof_internet_flag().is_match(arg) {
            let next = args.get(index + 1).map_or("", String::as_str);
            if next.contains('@') && lsof_host_has_letters(next) {
                return true;
            }
        }
    }
    false
}

pub fn tput(_command: &str, args: &[String]) -> bool {
    let mut after_double_dash = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            if arg == "-S" {
                return true;
            }
            if !arg.starts_with("--") && arg.len() > 2 && arg.contains('S') {
                return true;
            }
            index += if arg == "-T" { 2 } else { 1 };
            continue;
        }
        if TPUT_DANGEROUS_CAPABILITIES.contains(&arg) {
            return true;
        }
        index += 1;
    }
    false
}

pub fn ss(_command: &str, args: &[String]) -> bool {
    let mut positional: Vec<&str> = Vec::new();
    let mut after_double_dash = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            index += if ss_value_flag().is_match(arg) { 2 } else { 1 };
            continue;
        }
        positional.push(arg);
        index += 1;
    }

    let joined = positional.join(" ");
    let mut skip_value = false;
    for token in ss_token_separator()
        .split(&joined)
        .filter(|token| !token.is_empty())
    {
        if skip_value {
            skip_value = false;
            continue;
        }
        if ss_keyword().is_match(token) {
            skip_value = ss_value_keyword().is_match(token);
            continue;
        }
        let has_name_letters = token
            .bytes()
            .any(|byte| matches!(byte, b'g'..=b'z' | b'G'..=b'Z'));
        let has_hex_letters = token
            .bytes()
            .any(|byte| matches!(byte, b'a'..=b'f' | b'A'..=b'F'));
        if has_name_letters || (has_hex_letters && (token.contains('.') || !token.contains(':'))) {
            return true;
        }
    }
    false
}

pub fn test(_command: &str, args: &[String]) -> bool {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-v" | "-R" | "-a" | "-o") || arg.contains('['))
    {
        return true;
    }
    for (index, arg) in args.iter().enumerate() {
        if TEST_NUMERIC_OPERATORS.contains(&arg.as_str()) {
            let before = index.checked_sub(1).and_then(|at| args.get(at));
            for value in [before, args.get(index + 1)].into_iter().flatten() {
                if !test_safe_number().is_match(value) {
                    return true;
                }
            }
        }
        if arg == "-t" {
            if let Some(value) = args.get(index + 1) {
                if !test_safe_number().is_match(value) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn xargs(_command: &str, args: &[String]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let mut arg = args[index].as_str();
        if arg.is_empty() {
            index += 1;
            continue;
        }
        if arg == "--" && index + 1 < args.len() {
            index += 1;
            arg = args[index].as_str();
        }
        if arg.starts_with('-') && arg != "-" {
            index += if XARGS_VALUE_FLAGS.contains(&arg) {
                2
            } else {
                1
            };
            continue;
        }
        return !XARGS_TARGET_COMMANDS.contains(&arg);
    }
    false
}

pub fn gh(_command: &str, args: &[String]) -> bool {
    for arg in args {
        if arg.is_empty() {
            continue;
        }
        let mut value = arg.as_str();
        if arg.starts_with('-') {
            let Some((_, inline)) = arg.split_once('=') else {
                continue;
            };
            value = inline;
            if value.is_empty() {
                continue;
            }
        }
        if !value.contains('/') && !value.contains("://") && !value.contains('@') {
            continue;
        }
        if value.contains("://") || value.contains('@') {
            return true;
        }
        if value.matches('/').count() >= 2 {
            return true;
        }
    }
    false
}

pub fn docker(_command: &str, args: &[String]) -> bool {
    has_dangerous_docker_option(args)
}

/// docker 的全局选项能把命令指到别的 daemon，只读判定不能放行。
pub fn has_dangerous_docker_option(args: &[String]) -> bool {
    let short_flags: Vec<u8> = DOCKER_DANGEROUS_GLOBAL_FLAGS
        .iter()
        .filter(|flag| flag.len() == 2)
        .map(|flag| flag.as_bytes()[1])
        .collect();
    args.iter().any(|arg| {
        if DOCKER_DANGEROUS_GLOBAL_FLAGS.iter().any(|flag| {
            arg == flag
                || arg
                    .strip_prefix(flag)
                    .is_some_and(|rest| rest.starts_with('='))
                || (flag.len() == 2 && arg.len() > 2 && arg.starts_with(flag))
        }) {
            return true;
        }
        let cluster = arg
            .strip_prefix('-')
            .map(|rest| {
                rest.bytes()
                    .take_while(u8::is_ascii_alphabetic)
                    .collect::<Vec<u8>>()
            })
            .unwrap_or_default();
        cluster.len() >= 2 && cluster.iter().any(|flag| short_flags.contains(flag))
    })
}

pub fn git_revision_format(_command: &str, args: &[String]) -> bool {
    for (index, arg) in args.iter().enumerate() {
        let value = match arg.split_once('=') {
            Some((_, value)) => Some(value),
            None => args.get(index + 1).map(String::as_str),
        };
        let is_format = arg == "--format"
            || arg == "--pretty"
            || arg.starts_with("--format=")
            || arg.starts_with("--pretty=");
        if is_format
            && value
                .is_some_and(|value| !value.is_empty() && git_signature_format().is_match(value))
        {
            return true;
        }
    }
    false
}

pub fn git_reflog(_command: &str, args: &[String]) -> bool {
    const ALLOWED: [&str; 2] = ["show", "list"];
    const DANGEROUS: [&str; 5] = ["expire", "delete", "exists", "drop", "write"];
    let first_positional = args
        .iter()
        .find(|arg| !arg.is_empty() && !arg.starts_with('-'));
    if first_positional.is_some_and(|arg| !ALLOWED.contains(&arg.as_str())) {
        return true;
    }
    args.iter().any(|arg| DANGEROUS.contains(&arg.as_str()))
}

pub fn git_ls_remote(_command: &str, args: &[String]) -> bool {
    let mut after_double_dash = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && (arg.starts_with('-') || arg.is_empty()) {
            index += if arg == "--sort" { 2 } else { 1 };
            continue;
        }
        return true;
    }
    false
}

pub fn git_remote_show(_command: &str, args: &[String]) -> bool {
    let double_dash = args.iter().position(|arg| arg == "--");
    let option_args = double_dash.map_or(args, |at| &args[..at]);
    let mut positional: Vec<&String> =
        double_dash.map_or(Vec::new(), |at| args[at + 1..].iter().collect());
    positional.extend(option_args.iter().filter(|arg| *arg != "-n"));
    if !option_args.iter().any(|arg| arg == "-n") {
        return true;
    }
    if positional.len() != 1 {
        return true;
    }
    !git_remote_name().is_match(positional[0])
}

pub fn git_remote_verbose_only(_command: &str, args: &[String]) -> bool {
    args.iter().any(|arg| arg != "-v" && arg != "--verbose")
}

pub fn git_tag(_command: &str, args: &[String]) -> bool {
    git_list_like_command_is_dangerous(
        args,
        &[
            "--contains",
            "--no-contains",
            "--merged",
            "--no-merged",
            "--points-at",
            "--sort",
            "--format",
            "-n",
        ],
    )
}

pub fn git_branch(_command: &str, args: &[String]) -> bool {
    git_list_like_command_is_dangerous(
        args,
        &["--contains", "--no-contains", "--points-at", "--sort"],
    )
}

fn git_list_like_command_is_dangerous(args: &[String], value_flags: &[&str]) -> bool {
    let mut has_list = false;
    let mut after_double_dash = false;
    let mut previous_flag = String::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg.is_empty() {
            index += 1;
            continue;
        }
        if arg == "--" && !after_double_dash {
            after_double_dash = true;
            previous_flag.clear();
            index += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            if arg == "--list" || arg == "-l" || (!arg.starts_with("--") && arg[1..].contains('l'))
            {
                has_list = true;
            }
            previous_flag = arg.split('=').next().unwrap_or(arg).to_string();
            if !arg.contains('=') && value_flags.contains(&previous_flag.as_str()) {
                index += 1;
            }
            index += 1;
            continue;
        }
        if !has_list && previous_flag != "--merged" && previous_flag != "--no-merged" {
            return true;
        }
        index += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::super::is_digits;
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn sed_accepts_only_full_safe_shapes() {
        assert!(!sed("", &args(&["-n", "5p", "f"])));
        assert!(!sed("", &args(&["-n", "1,5p;7p", "f"])));
        assert!(!sed("", &args(&["s/a/b/g"])));
        assert!(sed("", &args(&["-n", "5p", "f", "-i"])));
        assert!(sed("", &args(&["-n", "w out", "f"])));
        assert!(sed("", &args(&["s/a/b/e"])));
        assert!(sed("", &args(&["s/a/b/;w x"])));
        assert!(sed("", &args(&["s/a/\\n/"])));
        assert!(sed("", &args(&["s/a/b"])));
        assert!(sed("", &args(&[])));
    }

    #[test]
    fn jq_filter_words_need_boundaries() {
        assert!(jq_filter_is_dangerous("env"));
        assert!(jq_filter_is_dangerous(".a | env.HOME"));
        assert!(jq_filter_is_dangerous("import \"a\" as a; ."));
        assert!(jq_filter_is_dangerous("$ENV.PATH"));
        assert!(!jq_filter_is_dangerous(".environment"));
        assert!(!jq_filter_is_dangerous(".env"));
        assert!(!jq_filter_is_dangerous("$env"));
        assert!(!jq_filter_is_dangerous(".included"));
    }

    #[test]
    fn man_blocks_paths_unless_searching() {
        assert!(man("", &args(&["./evil"])));
        assert!(!man("", &args(&["-k", "a/b"])));
        assert!(!man("", &args(&["ls"])));
    }

    #[test]
    fn lsof_blocks_name_resolution() {
        assert!(lsof("", &args(&["-i@example.com"])));
        assert!(lsof("", &args(&["-i", "@example.com"])));
        assert!(!lsof("", &args(&["-i@127.0.0.1:80"])));
        assert!(lsof("", &args(&["+m"])));
    }

    #[test]
    fn tput_blocks_terminal_changes() {
        assert!(tput("", &args(&["reset"])));
        assert!(tput("", &args(&["-S"])));
        assert!(tput("", &args(&["-xS"])));
        assert!(!tput("", &args(&["cols"])));
        assert!(!tput("", &args(&["-T", "reset"])));
    }

    #[test]
    fn ss_filters_must_not_resolve_names() {
        assert!(!ss("", &args(&["state", "listening"])));
        assert!(!ss("", &args(&["dst", "127.0.0.1"])));
        assert!(ss("", &args(&["dst", "example.com"])));
        assert!(!ss("", &args(&["-f", "inet", "dst", "::1"])));
    }

    #[test]
    fn test_rejects_side_effect_operands() {
        assert!(test("", &args(&["-v", "x"])));
        assert!(test("", &args(&["a[$(id)]", "-eq", "1"])));
        assert!(test("", &args(&["x", "-eq", "1"])));
        assert!(!test("", &args(&["1", "-eq", "0x1"])));
        assert!(test("", &args(&["-t", "x"])));
        assert!(!test("", &args(&["-f", "a"])));
    }

    #[test]
    fn xargs_target_must_be_allowed() {
        assert!(!xargs("", &args(&["-I", "{}", "grep", "x"])));
        assert!(xargs("", &args(&["--", "rm"])));
        assert!(!xargs("", &args(&[])));
    }

    #[test]
    fn gh_blocks_foreign_hosts() {
        assert!(gh("", &args(&["https://example.com/a"])));
        assert!(gh("", &args(&["--repo=a/b/c"])));
        assert!(gh("", &args(&["git@github.com:a/b"])));
        assert!(!gh("", &args(&["--repo=a/b", "12"])));
    }

    #[test]
    fn docker_blocks_daemon_redirection() {
        assert!(has_dangerous_docker_option(&args(&["-H", "tcp://x"])));
        assert!(has_dangerous_docker_option(&args(&["--host=tcp://x"])));
        assert!(has_dangerous_docker_option(&args(&["-Htcp://x"])));
        assert!(has_dangerous_docker_option(&args(&["-aH"])));
        assert!(!has_dangerous_docker_option(&args(&["-a", "--no-trunc"])));
    }

    #[test]
    fn git_callbacks_follow_list_semantics() {
        assert!(git_branch("", &args(&["feature"])));
        assert!(!git_branch("", &args(&["--list", "feat*"])));
        assert!(!git_branch("", &args(&["-a"])));
        assert!(!git_branch("", &args(&["--merged", "main"])));
        assert!(git_tag("", &args(&["v1"])));
        assert!(!git_tag("", &args(&["-l", "v*"])));
        assert!(!git_tag("", &args(&["-n", "5", "-l"])));
        assert!(git_reflog("", &args(&["expire"])));
        assert!(!git_reflog("", &args(&["show", "main"])));
        assert!(git_ls_remote("", &args(&["origin"])));
        assert!(!git_ls_remote("", &args(&["--sort", "v:refname"])));
        assert!(git_remote_show("", &args(&["origin"])));
        assert!(!git_remote_show("", &args(&["-n", "origin"])));
        assert!(git_remote_show("", &args(&["-n", "http://x"])));
        assert!(git_revision_format("", &args(&["--format=%G?"])));
        assert!(git_revision_format(
            "",
            &args(&["--format", "%(signature)"])
        ));
        assert!(!git_revision_format("", &args(&["--format=%H"])));
        assert!(git_remote_verbose_only("", &args(&["add"])));
    }

    #[test]
    fn digit_helper_rejects_empty() {
        assert!(is_digits("12"));
        assert!(!is_digits(""));
        assert!(!is_digits("1a"));
    }
}
