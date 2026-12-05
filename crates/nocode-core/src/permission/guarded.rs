//! guarded 模式的危险命令判定（对齐原版 `tool/handlers/guarded/*`，仅 POSIX 方言）。
//!
//! `matched` 时工具走一次性确认；`unsupported` 不阻断（回到 YOLO 基线），只代表
//! 超出了这里的有限文法。规则全部是「存在性证据」：有可靠命中就返回，未知选项不抹去命中。

use std::collections::HashMap;
use std::sync::LazyLock;

use super::bash_parse::{analyze_bash_command, CommandWord};

/// 判定结果：`Some(规则名)` 命中；`Some` 之外 false = 已支持未命中；None = 超出文法。
type RuleMatch = Option<Option<&'static str>>;
const NOT_MATCHED: RuleMatch = Some(None);
const UNSUPPORTED: RuleMatch = None;

/// 命令长度上限（超过即 unsupported）。
const MAX_LENGTH: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arity {
    Flag,
    Value,
    Optional,
}

type OptionTable = HashMap<&'static str, Arity>;

/// 扫描策略（`OptionScanPolicy`），由调用方显式声明。
#[derive(Debug, Clone, Copy)]
struct ScanPolicy {
    stop_at_operand: bool,
    abort_on_unknown: bool,
}

/// wrapper / 前置参数：首个操作数停止，未知选项只能放弃。
const WRAPPER_SCAN: ScanPolicy = ScanPolicy {
    stop_at_operand: true,
    abort_on_unknown: true,
};
/// 目标命令：选项与操作数交错，未知选项不让已知危险证据失效。
const COMMAND_SCAN: ScanPolicy = ScanPolicy {
    stop_at_operand: false,
    abort_on_unknown: false,
};

#[derive(Default)]
struct ParsedOptions<'a> {
    flags: Vec<String>,
    operands: Vec<&'a CommandWord>,
    unsupported: bool,
}

fn option_table(flags: &'static str, values: &'static str, optional: &'static str) -> OptionTable {
    let mut table = OptionTable::new();
    for (names, arity) in [
        (flags, Arity::Flag),
        (values, Arity::Value),
        (optional, Arity::Optional),
    ] {
        for name in names.split_whitespace() {
            table.insert(name, arity);
        }
    }
    table
}

fn parse_options<'a>(
    words: &[&'a CommandWord],
    table: &OptionTable,
    policy: ScanPolicy,
) -> ParsedOptions<'a> {
    let mut result = ParsedOptions::default();
    let mut ended = false;
    let mut index = 0;
    while index < words.len() {
        let word = words[index];
        if !ended && !word.dynamic && word.value == "--" {
            ended = true;
            index += 1;
            continue;
        }
        if ended || word.dynamic || !word.value.starts_with('-') || word.value == "-" {
            result.operands.push(word);
            if policy.stop_at_operand {
                result.operands.extend_from_slice(&words[index + 1..]);
                break;
            }
            index += 1;
            continue;
        }
        let long = word.value.starts_with("--");
        let equals = word.value.find('=');
        let names: Vec<String> = if long {
            vec![word.value[..equals.unwrap_or(word.value.len())].to_string()]
        } else {
            word.value[1..].chars().map(|c| format!("-{c}")).collect()
        };
        for (position, name) in names.iter().enumerate() {
            let arity = table.get(name.as_str()).copied();
            let attached = if long {
                equals.is_some()
            } else {
                position + 1 < names.len()
            };
            let Some(arity) = arity.filter(|a| !(*a == Arity::Flag && long && attached)) else {
                // 未知选项不猜 arity，也不丢弃同一簇里已识别的选项（如 `rm -rfx`）。
                result.unsupported = true;
                if policy.abort_on_unknown {
                    return result;
                }
                continue;
            };
            result.flags.push(name.clone());
            if arity == Arity::Value && !attached {
                index += 1;
                if index >= words.len() {
                    result.unsupported = true;
                }
            }
            if arity != Arity::Flag {
                break;
            }
        }
        index += 1;
    }
    result
}

/// `enabled`：后出现的正反选项覆盖先出现的。
fn enabled(flags: &[String], yes: &[&str], no: &[&str]) -> bool {
    let mut result = false;
    for flag in flags {
        if yes.contains(&flag.as_str()) {
            result = true;
        }
        if no.contains(&flag.as_str()) {
            result = false;
        }
    }
    result
}

/// 命中优先：可靠命中直接返回；否则遇到过未知选项记 unsupported。
fn settle(rule: Option<&'static str>, parsed: &ParsedOptions<'_>) -> RuleMatch {
    match rule {
        Some(rule) => Some(Some(rule)),
        None if parsed.unsupported => UNSUPPORTED,
        None => NOT_MATCHED,
    }
}

fn when(condition: bool, rule: &'static str) -> Option<&'static str> {
    condition.then_some(rule)
}

fn command_basename(word: &CommandWord) -> Option<&str> {
    if word.dynamic {
        return None;
    }
    word.value.rsplit('/').next()
}

static WRAPPERS: LazyLock<HashMap<&'static str, OptionTable>> = LazyLock::new(|| {
    HashMap::from([
        (
            "env",
            option_table("-i --ignore-environment -0 --null -v --debug", "-u --unset -C --chdir", ""),
        ),
        (
            "time",
            option_table(
                "-a --append -p --portability -v --verbose -q --quiet",
                "-o --output -f --format",
                "",
            ),
        ),
        (
            "sudo",
            option_table(
                "-A --askpass -b --background -E --preserve-env -H --set-home -K --remove-timestamp -k --reset-timestamp -n --non-interactive -S --stdin",
                "-u --user -g --group -h --host -p --prompt -C --close-from -T --command-timeout -D --chdir -R --chroot",
                "",
            ),
        ),
    ])
});

fn is_env_assignment(value: &str) -> bool {
    let bytes = value.as_bytes();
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
}

/// 剥掉 env / time / sudo；wrapper 的未知选项决定真实命令从哪开始，猜不出只能放弃。
fn unwrap_command<'a>(input: Vec<&'a CommandWord>) -> Option<Vec<&'a CommandWord>> {
    let mut words = input;
    while let Some(first) = words.first() {
        let name = command_basename(first)?;
        let Some(table) = WRAPPERS.get(name) else {
            return Some(words);
        };
        let strip_assignments = name == "env" || name == "sudo";
        let parsed = parse_options(&words[1..], table, WRAPPER_SCAN);
        if parsed.unsupported {
            return None;
        }
        words = parsed.operands;
        if strip_assignments {
            while words.first().is_some_and(|w| is_env_assignment(&w.value)) {
                words.remove(0);
            }
        }
    }
    None
}

const FIND_FLAGS: &[&str] = &[
    "-H",
    "-L",
    "-P",
    "-O0",
    "-O1",
    "-O2",
    "-O3",
    "-depth",
    "-d",
    "-x",
    "-xdev",
    "-mount",
    "-ignore_readdir_race",
    "-noignore_readdir_race",
    "-daystart",
    "-follow",
    "-noleaf",
    "-true",
    "-false",
    "-empty",
    "-readable",
    "-writable",
    "-executable",
    "-print",
    "-print0",
    "-ls",
    "-prune",
    "-quit",
    "-a",
    "-and",
    "-o",
    "-or",
    "-not",
    "!",
    "(",
    ")",
    ",",
];
const FIND_VALUES: &[&str] = &[
    "-D",
    "-f",
    "-name",
    "-iname",
    "-path",
    "-ipath",
    "-wholename",
    "-iwholename",
    "-regex",
    "-iregex",
    "-regextype",
    "-type",
    "-xtype",
    "-size",
    "-user",
    "-group",
    "-uid",
    "-gid",
    "-perm",
    "-links",
    "-inum",
    "-samefile",
    "-newer",
    "-anewer",
    "-cnewer",
    "-atime",
    "-ctime",
    "-mtime",
    "-amin",
    "-cmin",
    "-mmin",
    "-used",
    "-maxdepth",
    "-mindepth",
    "-printf",
    "-fprint",
    "-fprint0",
    "-fls",
    "-files0-from",
];

/// `-newerXY`（X、Y 属于 a c m B t）。
fn is_newer_xy(value: &str) -> bool {
    let bytes = value.as_bytes();
    value.len() == 8
        && value.starts_with("-newer")
        && bytes[6..].iter().all(|b| b"acmBt".contains(b))
}

/// 有限 find 表达式：未知 arity 后不把参数值猜成动作，不递归分析 exec 载荷。
fn match_find_delete(args: &[&CommandWord]) -> RuleMatch {
    let mut expression = false;
    let mut index = 0;
    while index < args.len() {
        let word = args[index];
        let value = word.value.as_str();
        if !expression && !value.starts_with('-') && value != "!" && value != "(" {
            index += 1;
            continue;
        }
        if word.dynamic {
            return UNSUPPORTED;
        }
        // BSD 的 -d/-x 可位于起始路径前，不能提前进入表达式阶段。
        if !expression
            && ["-H", "-L", "-P", "-O0", "-O1", "-O2", "-O3", "-d", "-x"].contains(&value)
        {
            index += 1;
            continue;
        }
        if !expression && (value == "-D" || value == "-f") {
            index += 1;
            if index >= args.len() {
                return UNSUPPORTED;
            }
            index += 1;
            continue;
        }
        expression = true;
        if value == "-delete" {
            return Some(Some("find-delete"));
        }
        if ["-exec", "-execdir", "-ok", "-okdir"].contains(&value) {
            let mut closed = false;
            index += 1;
            while index < args.len() {
                let token = args[index];
                if !token.dynamic
                    && (token.value == ";"
                        || (token.value == "+"
                            && args[index - 1].value == "{}"
                            && (value == "-exec" || value == "-execdir")))
                {
                    closed = true;
                    break;
                }
                index += 1;
            }
            if !closed {
                return UNSUPPORTED;
            }
        } else if value == "-fprintf" || FIND_VALUES.contains(&value) || is_newer_xy(value) {
            index += if value == "-fprintf" { 2 } else { 1 };
            if index >= args.len() {
                return UNSUPPORTED;
            }
        } else if !FIND_FLAGS.contains(&value) {
            return UNSUPPORTED;
        }
        index += 1;
    }
    NOT_MATCHED
}

const GIT_HELP: &str = "-h --help";
const FORCE: &[&str] = &["-f", "--force"];
const NO_FORCE: &[&str] = &["--no-force"];

/// `checkout .` 一类的整树路径。
fn is_tree(word: &CommandWord) -> bool {
    !word.dynamic && matches!(word.value.as_str(), "." | "./" | ":/")
}

fn has_help(flags: &[String]) -> bool {
    flags.iter().any(|f| f == "--help" || f == "-h")
}

static GIT_FRONT: LazyLock<OptionTable> = LazyLock::new(|| {
    option_table(
        "--no-pager -P --paginate -p --literal-pathspecs --glob-pathspecs --noglob-pathspecs --icase-pathspecs --bare --no-replace-objects --no-optional-locks",
        "-C --git-dir --work-tree --namespace -c --config-env --super-prefix",
        "--exec-path",
    )
});
static GIT_RESET: LazyLock<OptionTable> = LazyLock::new(|| {
    option_table(
        "-h --help -q --quiet -v --verbose --hard --soft --mixed --merge --keep -p --patch -N --intent-to-add --no-refresh --refresh --recurse-submodules --no-recurse-submodules",
        "",
        "",
    )
});
static GIT_CLEAN: LazyLock<OptionTable> = LazyLock::new(|| {
    option_table(
        "-h --help -q --quiet -v --verbose -f --force -d -x -X -n --dry-run --no-dry-run -i --interactive",
        "-e --exclude",
        "",
    )
});
static GIT_PUSH: LazyLock<OptionTable> = LazyLock::new(|| {
    option_table(
        "-h --help -q --quiet -v --verbose -f --force --no-force --mirror --no-mirror -n --dry-run --no-dry-run --no-force-with-lease --force-if-includes --no-force-if-includes --all --branches --tags --delete -d --prune --atomic --no-atomic --porcelain --follow-tags --no-follow-tags --set-upstream -u --thin --no-thin --progress --no-progress --ipv4 -4 --ipv6 -6",
        "--repo --receive-pack --exec -o --push-option",
        "--force-with-lease --signed --recurse-submodules",
    )
});
static GIT_CHECKOUT: LazyLock<OptionTable> = LazyLock::new(|| {
    // 原版 --conflict 同时列在 flag 与 value；后写的 value 生效。
    option_table(
        "-h --help -q --quiet -v --verbose -f --force --no-force --detach --ours --theirs -m --merge -p --patch --ignore-other-worktrees --recurse-submodules --no-recurse-submodules --no-overlay --overlay",
        "-b -B --orphan --conflict",
        "",
    )
});
static GIT_RESTORE: LazyLock<OptionTable> = LazyLock::new(|| {
    option_table(
        "-h --help -q --quiet -v --verbose -W --worktree --no-worktree -S --staged --no-staged --ours --theirs -m --merge -p --patch --ignore-unmerged --overlay --no-overlay --recurse-submodules --no-recurse-submodules",
        "-s --source --conflict",
        "",
    )
});

fn match_git(words: &[&CommandWord]) -> RuleMatch {
    let front = parse_options(words, &GIT_FRONT, WRAPPER_SCAN);
    if front.unsupported || front.operands.first().is_some_and(|w| w.dynamic) {
        return UNSUPPORTED;
    }
    let Some((head, args)) = front.operands.split_first() else {
        return NOT_MATCHED;
    };
    let table: &OptionTable = match head.value.as_str() {
        "reset" => &GIT_RESET,
        "clean" => &GIT_CLEAN,
        "push" => &GIT_PUSH,
        "checkout" => &GIT_CHECKOUT,
        "restore" => &GIT_RESTORE,
        "stash" => {
            if args.first().is_some_and(|w| w.dynamic) {
                return UNSUPPORTED;
            }
            if args.first().map(|w| w.value.as_str()) != Some("clear") {
                return NOT_MATCHED;
            }
            let table = option_table(GIT_HELP, "", "");
            let parsed = parse_options(&args[1..], &table, COMMAND_SCAN);
            return settle(when(!has_help(&parsed.flags), "git-stash-clear"), &parsed);
        }
        "worktree" => {
            if args.first().is_some_and(|w| w.dynamic) {
                return UNSUPPORTED;
            }
            if args.first().map(|w| w.value.as_str()) != Some("remove") {
                return NOT_MATCHED;
            }
            let table = option_table("-h --help -f --force --no-force", "", "");
            let parsed = parse_options(&args[1..], &table, COMMAND_SCAN);
            let hit = !has_help(&parsed.flags) && enabled(&parsed.flags, FORCE, NO_FORCE);
            return settle(when(hit, "git-worktree-force-remove"), &parsed);
        }
        _ => return UNSUPPORTED,
    };
    let parsed = parse_options(args, table, COMMAND_SCAN);
    let flags = &parsed.flags;
    let operands = &parsed.operands;
    // Git 的 -h/--help 是可靠的查询退出；未知选项不改变这一点。
    if has_help(flags) {
        return NOT_MATCHED;
    }
    let dry_run = enabled(flags, &["-n", "--dry-run"], &["--no-dry-run"]);
    let force = enabled(flags, FORCE, NO_FORCE);
    match head.value.as_str() {
        "reset" => {
            let hard = enabled(
                flags,
                &["--hard"],
                &["--soft", "--mixed", "--merge", "--keep", "-p", "--patch"],
            );
            settle(when(hard, "git-reset-hard"), &parsed)
        }
        "clean" => settle(when(!dry_run && force, "git-clean-force"), &parsed),
        "push" => {
            let refspecs: &[&CommandWord] = if flags.iter().any(|f| f == "--repo") {
                operands
            } else {
                operands.get(1..).unwrap_or(&[])
            };
            // glob 会让整词标为 dynamic，但已知的 + 前缀仍是强推证据。
            let forced = force
                || enabled(flags, &["--force-with-lease"], &["--no-force-with-lease"])
                || enabled(flags, &["--mirror"], &["--no-mirror"])
                || refspecs.iter().any(|w| w.value.starts_with('+'));
            settle(when(!dry_run && forced, "git-push-force"), &parsed)
        }
        "checkout" => {
            let hit = force || operands.iter().any(|w| is_tree(w));
            settle(when(hit, "git-discard-tree"), &parsed)
        }
        "restore" => {
            let staged_only = enabled(flags, &["-S", "--staged"], &["--no-staged"])
                && !enabled(flags, &["-W", "--worktree"], &["--no-worktree"]);
            let hit = !staged_only && operands.iter().any(|w| is_tree(w));
            settle(when(hit, "git-discard-tree"), &parsed)
        }
        _ => NOT_MATCHED,
    }
}

const INTERPRETERS: &[&str] = &[
    "bash",
    "sh",
    "zsh",
    "cmd",
    "powershell",
    "pwsh",
    "eval",
    "source",
    ".",
    "python",
    "python3",
    "node",
    "perl",
    "ruby",
];
const RSYNC_DELETE: &[&str] = &[
    "--delete",
    "--del",
    "--delete-before",
    "--delete-during",
    "--delete-delay",
    "--delete-after",
    "--delete-excluded",
];

static RM: LazyLock<OptionTable> = LazyLock::new(|| {
    option_table(
        "-r -R --recursive -f --force -i -I --one-file-system --preserve-root --no-preserve-root -v --verbose -d --dir --help --version",
        "",
        "--interactive",
    )
});
static RSYNC: LazyLock<OptionTable> = LazyLock::new(|| {
    option_table(
        "-a -r -v -q -z -h -P -p -t -g -o -D -l -H -A -X -u -c -n --dry-run --archive --recursive --verbose --quiet --compress --progress --partial --checksum --update --numeric-ids --ignore-errors --force --help --version --delete --del --delete-before --delete-during --delete-delay --delete-after --delete-excluded",
        "-e --rsh -f --filter --include --exclude --include-from --exclude-from --files-from --rsync-path --log-file --out-format --backup-dir --suffix --chmod --chown --max-delete --timeout --bwlimit --compare-dest --copy-dest --link-dest",
        "",
    )
});

/// `mkfs.<fs>`。
fn is_mkfs_variant(name: &str) -> bool {
    name.strip_prefix("mkfs.").is_some_and(|fs| {
        !fs.is_empty()
            && fs
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

fn match_invocation(name: &str, args: &[&CommandWord]) -> RuleMatch {
    if name == "git" {
        return match_git(args);
    }
    if INTERPRETERS.contains(&name) {
        return UNSUPPORTED;
    }
    if name == "find" {
        return match_find_delete(args);
    }
    if name == "rm" {
        let parsed = parse_options(args, &RM, COMMAND_SCAN);
        // BSD rm 在首个目标后不再解析选项：目标计数单独按该语义扫描，危险选项仍保留交错扫描。
        let targets = parse_options(
            args,
            &RM,
            ScanPolicy {
                stop_at_operand: true,
                abort_on_unknown: false,
            },
        );
        let hit = enabled(&parsed.flags, &["-r", "-R", "--recursive"], &[])
            || targets.operands.len() >= 2
            || targets.operands.iter().any(|w| w.has_unquoted_glob);
        return settle(when(hit, "remove-critical-path"), &parsed);
    }
    if matches!(name, "dd" | "mount" | "umount" | "mkfs") || is_mkfs_variant(name) {
        // 只豁免独立且明确的查询形式。
        if let [only] = args {
            if !only.dynamic && matches!(only.value.as_str(), "--help" | "--version") {
                return NOT_MATCHED;
            }
        }
        return Some(when(
            !(name == "mount" && args.is_empty()),
            "system-storage",
        ));
    }
    if name == "rsync" {
        let parsed = parse_options(args, &RSYNC, COMMAND_SCAN);
        let query = parsed
            .flags
            .iter()
            .any(|f| matches!(f.as_str(), "-n" | "--dry-run" | "--help" | "--version"));
        let delete = parsed
            .flags
            .iter()
            .any(|f| RSYNC_DELETE.contains(&f.as_str()));
        return settle(when(!query && delete, "rsync-delete"), &parsed);
    }
    NOT_MATCHED
}

/// 判定危险命令；命中返回规则号 `safety.bash.<result>`。
pub(super) fn match_dangerous_command(command: &str) -> Option<String> {
    if command.chars().count() > MAX_LENGTH {
        return None;
    }
    let analysis = analyze_bash_command(command);
    // 解析失败没有可依赖的定位；局部 unsupported 节点不丢弃其它独立命令。
    if analysis.has_parse_errors {
        return None;
    }
    for invocation in &analysis.commands {
        let words: Vec<&CommandWord> = invocation.words.iter().collect();
        let Some(words) = unwrap_command(words) else {
            continue;
        };
        let Some(first) = words.first() else {
            continue;
        };
        let Some(name) = command_basename(first) else {
            continue;
        };
        if let Some(Some(rule)) = match_invocation(name, &words[1..]) {
            return Some(format!("safety.bash.{rule}"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(command: &str) -> Option<String> {
        match_dangerous_command(command)
    }

    fn assert_rule(command: &str, expected: &str) {
        assert_eq!(rule(command).as_deref(), Some(expected), "{command}");
    }

    #[test]
    fn rm_needs_recursion_or_batch_evidence() {
        assert_rule("rm -rf /", "safety.bash.remove-critical-path");
        assert_rule("rm -R build", "safety.bash.remove-critical-path");
        assert_rule("rm --recursive build", "safety.bash.remove-critical-path");
        assert_rule("rm -rfx build", "safety.bash.remove-critical-path");
        assert_rule("rm a b", "safety.bash.remove-critical-path");
        assert_rule("rm *.txt", "safety.bash.remove-critical-path");
        assert_eq!(rule("rm file.txt"), None);
        assert_eq!(rule("rm '*.txt'"), None);
    }

    #[test]
    fn git_rules_cover_the_destructive_subcommands() {
        assert_rule("git reset --hard HEAD~1", "safety.bash.git-reset-hard");
        assert_rule("git -C /x reset --hard", "safety.bash.git-reset-hard");
        assert_rule("git clean -fd", "safety.bash.git-clean-force");
        assert_rule("git push --force origin main", "safety.bash.git-push-force");
        assert_rule("git push origin +main", "safety.bash.git-push-force");
        assert_rule("git push --mirror", "safety.bash.git-push-force");
        assert_rule("git checkout .", "safety.bash.git-discard-tree");
        assert_rule("git checkout -f main", "safety.bash.git-discard-tree");
        assert_rule("git restore .", "safety.bash.git-discard-tree");
        assert_rule("git stash clear", "safety.bash.git-stash-clear");
        assert_rule(
            "git worktree remove -f wt",
            "safety.bash.git-worktree-force-remove",
        );
    }

    #[test]
    fn safe_git_forms_are_not_flagged() {
        for command in [
            "git status",
            "git reset --soft HEAD~1",
            "git reset --hard --soft",
            "git clean -n",
            "git clean -fn",
            "git push origin main",
            "git push --dry-run --force",
            "git push --force --help",
            "git checkout main",
            "git restore --staged .",
            "git stash list",
        ] {
            assert_eq!(rule(command), None, "{command}");
        }
    }

    #[test]
    fn storage_and_rsync_and_find() {
        assert_rule("dd if=/dev/zero of=/dev/sda", "safety.bash.system-storage");
        assert_rule("mkfs.ext4 /dev/sda1", "safety.bash.system-storage");
        assert_rule("mount /dev/sda1 /mnt", "safety.bash.system-storage");
        assert_eq!(rule("mount"), None);
        assert_eq!(rule("dd --help"), None);
        assert_rule("rsync -a --delete a b", "safety.bash.rsync-delete");
        assert_eq!(rule("rsync -an --delete a b"), None);
        assert_rule("find . -name '*.tmp' -delete", "safety.bash.find-delete");
        assert_eq!(rule("find . -name '*.tmp'"), None);
        assert_eq!(rule("find . -exec echo {} ; -print"), None);
    }

    #[test]
    fn wrappers_and_paths_are_seen_through() {
        assert_rule("sudo rm -rf /", "safety.bash.remove-critical-path");
        assert_rule("/bin/rm -rf /", "safety.bash.remove-critical-path");
        assert_rule("env FOO=1 rm -rf /", "safety.bash.remove-critical-path");
        assert_rule("time rm -rf /", "safety.bash.remove-critical-path");
        assert_rule(
            "sudo -u root git reset --hard",
            "safety.bash.git-reset-hard",
        );
    }

    #[test]
    fn compound_lists_are_scanned_command_by_command() {
        assert_rule("git status; rm -rf /", "safety.bash.remove-critical-path");
        assert_rule("ls && git reset --hard", "safety.bash.git-reset-hard");
        assert_rule("(ls); rm -rf /", "safety.bash.remove-critical-path");
    }

    #[test]
    fn unsupported_forms_do_not_match() {
        assert_eq!(rule("bash -c 'rm -rf /'"), None);
        assert_eq!(rule("(rm -rf /)"), None);
        assert_eq!(rule("echo 'unterminated"), None);
        assert_eq!(rule("$CMD -rf /"), None);
    }
}
