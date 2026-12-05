//! 只读判定的数据表。由原版 `bash-readonly-policy-*.ts` 的字面量逐项生成，判定逻辑在
//! [`super`]，这里不写逻辑。

use super::callbacks as cb;
use super::{CommandPolicy, Flags, SafeFlagValue};
use SafeFlagValue::{Brace as B, Char as C, Eof as E, None as N, Number as I, String as S};

#[rustfmt::skip]
pub const FD_SAFE_FLAGS: Flags = &[
    ("-0", N), ("-1", N), ("-E", S), ("-F", N), ("-H", N), ("-I", N), ("-L", N), ("-S", S),
    ("-V", N), ("-a", N), ("-c", S), ("-d", I), ("-e", S), ("-g", N), ("-h", N), ("-i", N),
    ("-j", I), ("-o", S), ("-p", N), ("-q", N), ("-s", N), ("-t", S), ("--absolute-path", N),
    ("--and", S), ("--base-directory", S), ("--batch-size", I), ("--case-sensitive", N),
    ("--changed-before", S), ("--changed-within", S), ("--color", S), ("--exact-depth", I),
    ("--exclude", S), ("--extension", S), ("--fixed-strings", N), ("--follow", N), ("--format", S),
    ("--full-path", N), ("--glob", N), ("--help", N), ("--hidden", N), ("--hyperlink", S),
    ("--ignore-case", N), ("--ignore-file", S), ("--max-buffer-time", S), ("--max-depth", I),
    ("--max-results", I), ("--min-depth", I), ("--no-ignore", N), ("--no-ignore-parent", N),
    ("--no-ignore-vcs", N), ("--no-require-git", N), ("--one-file-system", N), ("--owner", S),
    ("--path-separator", S), ("--print0", N), ("--prune", N), ("--quiet", N), ("--regex", N),
    ("--search-path", S), ("--show-errors", N), ("--size", S), ("--strip-cwd-prefix", N),
    ("--threads", I), ("--type", S), ("--version", N),
];

#[rustfmt::skip]
pub const SORT_SAFE_FLAGS: Flags = &[
    ("-C", N), ("-M", N), ("-R", N), ("-S", S), ("-V", N), ("-b", N), ("-c", N), ("-d", N),
    ("-f", N), ("-g", N), ("-h", N), ("-i", N), ("-k", S), ("-m", N), ("-n", N), ("-r", N),
    ("-s", N), ("-t", S), ("-u", N), ("-z", N), ("--batch-size", I), ("--buffer-size", S),
    ("--check", N), ("--check-char-order", N), ("--dictionary-order", N), ("--field-separator", S),
    ("--general-numeric-sort", N), ("--help", N), ("--human-numeric-sort", N),
    ("--ignore-case", N), ("--ignore-leading-blanks", N), ("--ignore-nonprinting", N),
    ("--key", S), ("--merge", N), ("--month-sort", N), ("--numeric-sort", N), ("--parallel", I),
    ("--random-sort", N), ("--reverse", N), ("--sort", S), ("--stable", N), ("--unique", N),
    ("--version", N), ("--version-sort", N), ("--zero-terminated", N),
];

#[rustfmt::skip]
pub const BASE64_SAFE_FLAGS: Flags = &[
    ("-D", N), ("-b", I), ("-d", N), ("-h", N), ("-i", S), ("-w", I), ("--break", I),
    ("--decode", N), ("--help", N), ("--ignore-garbage", N), ("--input", S), ("--version", N),
    ("--wrap", I),
];

#[rustfmt::skip]
pub const SHA_SUM_SAFE_FLAGS: Flags = &[
    ("-b", N), ("-c", N), ("-t", N), ("-w", N), ("-z", N), ("--binary", N), ("--check", N),
    ("--help", N), ("--ignore-missing", N), ("--quiet", N), ("--status", N), ("--strict", N),
    ("--tag", N), ("--text", N), ("--version", N), ("--warn", N), ("--zero", N),
];

#[rustfmt::skip]
pub const DATE_SAFE_FLAGS: Flags = &[
    ("-I", N), ("-R", N), ("-d", S), ("-r", S), ("-u", N), ("--date", S), ("--debug", N),
    ("--help", N), ("--iso-8601", S), ("--reference", S), ("--rfc-3339", S), ("--rfc-email", N),
    ("--universal", N), ("--utc", N), ("--version", N),
];

#[rustfmt::skip]
pub const HOSTNAME_SAFE_FLAGS: Flags = &[
    ("-A", N), ("-V", N), ("-a", N), ("-d", N), ("-f", N), ("-h", N), ("-i", N), ("-I", N),
    ("-s", N), ("-v", N), ("--alias", N), ("--all-fqdns", N), ("--all-ip-addresses", N),
    ("--domain", N), ("--fqdn", N), ("--help", N), ("--ip-address", N), ("--long", N),
    ("--short", N), ("--verbose", N), ("--version", N),
];

#[rustfmt::skip]
pub const GIT_STATUS_SAFE_FLAGS: Flags = &[
    ("-b", N), ("-M", S), ("-s", N), ("-u", S), ("--ahead-behind", N), ("--branch", N),
    ("--column", N), ("--find-renames", S), ("--ignore-submodules", S), ("--ignored", N),
    ("--long", N), ("--no-ahead-behind", N), ("--no-column", N), ("--no-renames", N),
    ("--porcelain", N), ("--renames", N), ("--short", N), ("--untracked-files", S),
    ("--verbose", N), ("-v", N),
];

#[rustfmt::skip]
pub const GIT_DIFF_SAFE_FLAGS: Flags = &[
    ("-B", N), ("-C", N), ("-D", N), ("-G", S), ("-M", N), ("-O", S), ("-R", N), ("-S", S),
    ("-l", N), ("-p", N), ("-s", N), ("-u", N), ("--cached", N), ("--check", N), ("--color", N),
    ("--color-words", N), ("--diff-algorithm", S), ("--diff-filter", S), ("--dirstat", N),
    ("--exit-code", N), ("--find-copies", N), ("--find-copies-harder", N), ("--find-renames", N),
    ("--full-index", N), ("--function-context", N), ("--histogram", N), ("--ignore-all-space", N),
    ("--ignore-blank-lines", N), ("--ignore-space-at-eol", N), ("--ignore-space-change", N),
    ("--inter-hunk-context", I), ("--irreversible-delete", N), ("--minimal", N),
    ("--name-only", N), ("--name-status", N), ("--no-ext-diff", N), ("--no-index", N),
    ("--no-renames", N), ("--no-color", N), ("--numstat", N), ("--patch-with-stat", N),
    ("--patience", N), ("--pickaxe-all", N), ("--pickaxe-regex", N), ("--quiet", N),
    ("--relative", S), ("--shortstat", N), ("--staged", N), ("--stat", N), ("--summary", N),
    ("--word-diff", N), ("--word-diff-regex", S), ("--ws-error-highlight", S),
];

#[rustfmt::skip]
pub const GIT_LOG_SAFE_FLAGS: Flags = &[
    ("--date", S), ("--decorate", N), ("--graph", N), ("--no-decorate", N), ("--oneline", N),
    ("--relative-date", N), ("--all", N), ("--branches", N), ("--remotes", N), ("--tags", N),
    ("--after", S), ("--before", S), ("--since", S), ("--until", S), ("-n", I), ("--max-count", I),
    ("--name-only", N), ("--name-status", N), ("--numstat", N), ("--shortstat", N), ("--stat", N),
    ("--color", N), ("--no-color", N), ("-p", N), ("-s", N), ("--no-ext-diff", N),
    ("--no-patch", N), ("--patch", N), ("-G", S), ("-S", S), ("--abbrev-commit", N),
    ("--ancestry-path", N), ("--author", S), ("--author-date-order", N), ("--boundary", N),
    ("--cherry-mark", N), ("--cherry-pick", N), ("--committer", S), ("--date-order", N),
    ("--dense", N), ("--diff-filter", S), ("--first-parent", N), ("--format", S),
    ("--full-history", N), ("--grep", S), ("--left-right", N), ("--max-age", I), ("--min-age", I),
    ("--merges", N), ("--no-max-parents", N), ("--no-merges", N), ("--no-min-parents", N),
    ("--no-walk", N), ("--pickaxe-all", N), ("--pickaxe-regex", N), ("--pretty", S),
    ("--reverse", N), ("--simplify-merges", N), ("--skip", I), ("--source", N), ("--sparse", N),
    ("--topo-order", N), ("--walk-reflogs", N),
];

#[rustfmt::skip]
pub const GIT_SHOW_SAFE_FLAGS: Flags = &[
    ("--date", S), ("--decorate", N), ("--graph", N), ("--no-decorate", N), ("--oneline", N),
    ("--relative-date", N), ("--name-only", N), ("--name-status", N), ("--numstat", N),
    ("--shortstat", N), ("--stat", N), ("--color", N), ("--no-color", N), ("-p", N), ("-s", N),
    ("--no-ext-diff", N), ("--no-patch", N), ("--patch", N), ("-m", N), ("--abbrev-commit", N),
    ("--color-words", N), ("--diff-filter", S), ("--first-parent", N), ("--format", S),
    ("--pretty", S), ("--quiet", N), ("--raw", N), ("--word-diff", N), ("--word-diff-regex", S),
];

#[rustfmt::skip]
pub const GIT_GREP_SAFE_FLAGS: Flags = &[
    ("-A", I), ("-B", I), ("-C", I), ("-E", N), ("-F", N), ("-G", N), ("-H", N), ("-L", N),
    ("-P", N), ("-c", N), ("-e", S), ("-h", N), ("-i", N), ("-l", N), ("-n", N), ("-o", N),
    ("-q", N), ("-v", N), ("-w", N), ("--after-context", I), ("--and", N), ("--basic-regexp", N),
    ("--break", N), ("--cached", N), ("--color", N), ("--context", I), ("--count", N),
    ("--extended-regexp", N), ("--files-with-matches", N), ("--files-without-match", N),
    ("--fixed-strings", N), ("--full-name", N), ("--heading", N), ("--ignore-case", N),
    ("--invert-match", N), ("--line-number", N), ("--max-depth", I), ("--no-color", N),
    ("--no-index", N), ("--not", N), ("--only-matching", N), ("--or", N), ("--perl-regexp", N),
    ("--quiet", N), ("--recurse-submodules", N), ("--threads", I), ("--untracked", N),
    ("--word-regexp", N),
];

#[rustfmt::skip]
pub const PS_SAFE_FLAGS: Flags = &[
    ("-A", N), ("-C", S), ("-F", N), ("-G", S), ("-H", N), ("-L", N), ("-N", N), ("-T", N),
    ("-U", S), ("-V", N), ("-a", N), ("-c", N), ("-d", N), ("-e", N), ("-f", N), ("-g", S),
    ("-j", N), ("-l", N), ("-m", N), ("-n", S), ("-p", S), ("-q", S), ("-s", S), ("-t", S),
    ("-u", S), ("-w", N), ("-ww", N), ("-y", N), ("--deselect", N), ("--forest", N),
    ("--headers", N), ("--help", N), ("--info", N), ("--no-headers", N), ("--pid", S),
    ("--quick-pid", S), ("--sid", S), ("--sort", S), ("--tty", S), ("--user", S), ("--version", N),
    ("--width", I),
];

#[rustfmt::skip]
pub const PYRIGHT_SAFE_FLAGS: Flags = &[
    ("--dependencies", N), ("--level", S), ("--outputjson", N), ("--pythonplatform", S),
    ("--pythonversion", S), ("--stats", N), ("--verbose", N), ("--version", N), ("--warnings", N),
];

#[rustfmt::skip]
pub const MAN_SAFE_FLAGS: Flags = &[
    ("-S", S), ("-a", N), ("-d", N), ("-f", N), ("-h", N), ("-k", N), ("-s", S), ("-w", N),
    ("--all", N), ("--apropos", N), ("--whatis", N),
];

#[rustfmt::skip]
pub const NETSTAT_SAFE_FLAGS: Flags = &[
    ("-I", S), ("-L", N), ("-a", N), ("-f", S), ("-g", N), ("-i", N), ("-l", N), ("-m", N),
    ("-n", N), ("-r", N), ("-s", N), ("-v", N),
];

#[rustfmt::skip]
pub const LSOF_SAFE_FLAGS: Flags = &[
    ("-?", N), ("-A", S), ("-C", N), ("-E", N), ("-F", N), ("-H", N), ("-K", N), ("-L", N),
    ("-N", N), ("-O", N), ("-P", N), ("-Q", N), ("-R", N), ("-S", N), ("-T", N), ("-U", N),
    ("-V", N), ("-X", N), ("-a", N), ("-b", N), ("-c", S), ("-d", S), ("-e", S), ("-g", N),
    ("-h", N), ("-i", N), ("-k", S), ("-l", N), ("-n", N), ("-o", N), ("-p", S), ("-r", N),
    ("-s", N), ("-t", N), ("-u", S), ("-v", N), ("-x", N),
];

#[rustfmt::skip]
pub const PGREP_SAFE_FLAGS: Flags = &[
    ("-F", S), ("-G", S), ("-L", N), ("-O", S), ("-P", S), ("-U", S), ("-V", N), ("-a", N),
    ("-c", N), ("-d", S), ("-f", N), ("-g", S), ("-i", N), ("-l", N), ("-n", N), ("-o", N),
    ("-r", S), ("-s", S), ("-t", S), ("-u", S), ("-v", N), ("-w", N), ("-x", N), ("--count", N),
    ("--delimiter", S), ("--euid", S), ("--exact", N), ("--full", N), ("--group", S),
    ("--help", N), ("--ignore-case", N), ("--inverse", N), ("--lightweight", N),
    ("--list-full", N), ("--list-name", N), ("--logpidfile", N), ("--newest", N), ("--ns", S),
    ("--nslist", S), ("--older", S), ("--oldest", N), ("--parent", S), ("--pgroup", S),
    ("--pidfile", S), ("--runstates", S), ("--session", S), ("--terminal", S), ("--uid", S),
    ("--version", N),
];

#[rustfmt::skip]
pub const TPUT_SAFE_FLAGS: Flags = &[
    ("-T", S), ("-V", N), ("-x", N),
];

#[rustfmt::skip]
pub const SS_SAFE_FLAGS: Flags = &[
    ("-0", N), ("-4", N), ("-6", N), ("-A", S), ("-E", N), ("-H", N), ("-M", N), ("-O", N),
    ("-S", N), ("-V", N), ("-Z", N), ("-a", N), ("-b", N), ("-d", N), ("-e", N), ("-f", S),
    ("-h", N), ("-i", N), ("-l", N), ("-m", N), ("-n", N), ("-o", N), ("-p", N), ("-s", N),
    ("-t", N), ("-u", N), ("-w", N), ("-x", N), ("-z", N), ("--all", N), ("--bpf", N),
    ("--cgroup", N), ("--contexts", N), ("--context", N), ("--dccp", N), ("--events", N),
    ("--extended", N), ("--family", S), ("--help", N), ("--inet-sockopt", N), ("--info", N),
    ("--ipv4", N), ("--ipv6", N), ("--listening", N), ("--memory", N), ("--mptcp", N),
    ("--no-header", N), ("--numeric", N), ("--oneline", N), ("--options", N), ("--packet", N),
    ("--processes", N), ("--query", S), ("--raw", N), ("--sctp", N), ("--socket", S),
    ("--summary", N), ("--tcp", N), ("--tipc", N), ("--tipcinfo", N), ("--tos", N), ("--udp", N),
    ("--unix", N), ("--version", N), ("--vsock", N),
];

#[rustfmt::skip]
pub const TEST_SAFE_FLAGS: Flags = &[
    ("-b", S), ("-c", S), ("-d", S), ("-e", S), ("-ef", S), ("-eq", S), ("-f", S), ("-g", S),
    ("-G", S), ("-ge", S), ("-gt", S), ("-h", S), ("-k", S), ("-L", S), ("-le", S), ("-lt", S),
    ("-N", S), ("-n", S), ("-ne", S), ("-nt", S), ("-O", S), ("-ot", S), ("-p", S), ("-r", S),
    ("-s", S), ("-S", S), ("-t", S), ("-u", S), ("-w", S), ("-x", S), ("-z", S),
];

#[rustfmt::skip]
pub const DOCKER_LOGS_SAFE_FLAGS: Flags = &[
    ("-f", N), ("-n", S), ("-t", N), ("--details", N), ("--follow", N), ("--since", S),
    ("--tail", S), ("--timestamps", N), ("--until", S),
];

#[rustfmt::skip]
pub const DOCKER_INSPECT_SAFE_FLAGS: Flags = &[
    ("-f", S), ("-s", N), ("--format", S), ("--size", N), ("--type", S),
];

#[rustfmt::skip]
pub const GH_JSON_REPO_FLAGS: Flags = &[
    ("-R", S), ("--repo", S), ("--json", S),
];

#[rustfmt::skip]
pub const TREE_SAFE_FLAGS: Flags = &[
    ("-A", N), ("-C", N), ("-D", N), ("-F", N), ("-H", S), ("-I", S), ("-J", N), ("-L", I),
    ("-N", N), ("-P", S), ("-Q", N), ("-S", N), ("-T", S), ("-U", N), ("-X", N), ("-a", N),
    ("-c", N), ("-d", N), ("-f", N), ("-g", N), ("-h", N), ("-i", N), ("-l", N), ("-n", N),
    ("-p", N), ("-q", N), ("-r", N), ("-s", N), ("-t", N), ("-u", N), ("-v", N), ("-x", N),
    ("--authority", S), ("--charset", S), ("--device", N), ("--dirsfirst", N), ("--du", N),
    // `--infofile FILE` 会把 info 输出写到任意路径（写原语），不列入安全表
    ("--fflinks", N), ("--filelimit", I), ("--filesfirst", N), ("--fromfile", N),
    ("--fromtabfile", N), ("--gitfile", S), ("--gitignore", N), ("--help", N), ("--hintro", S),
    ("--houtro", S), ("--hyperlink", N), ("--ignore-case", N), ("--inodes", N), ("--info", N),
    ("--matchdirs", N), ("--metafirst", N), ("--nolinks", N), ("--noreport", N),
    ("--prune", N), ("--scheme", S), ("--si", N), ("--sort", S), ("--timefmt", S),
    ("--version", N),
];

#[rustfmt::skip]
pub const CAT_SAFE_FLAGS: Flags = &[
    ("-A", N), ("-E", N), ("-T", N), ("-b", N), ("-e", N), ("-n", N), ("-s", N), ("-t", N),
    ("-u", N), ("-v", N), ("--number", N), ("--number-nonblank", N), ("--show-all", N),
    ("--show-ends", N), ("--show-nonprinting", N), ("--show-tabs", N), ("--squeeze-blank", N),
];

#[rustfmt::skip]
pub const HEAD_TAIL_SAFE_FLAGS: Flags = &[
    ("-c", I), ("-n", I), ("-q", N), ("-v", N), ("--bytes", I), ("--lines", I), ("--quiet", N),
    ("--silent", N), ("--verbose", N),
];

#[rustfmt::skip]
pub const WC_SAFE_FLAGS: Flags = &[
    ("-L", N), ("-c", N), ("-l", N), ("-m", N), ("-w", N), ("--bytes", N), ("--chars", N),
    ("--lines", N), ("--max-line-length", N), ("--words", N),
];

#[rustfmt::skip]
pub const RG_SAFE_FLAGS: Flags = &[
    ("-A", I), ("-B", I), ("-C", I), ("-F", N), ("-H", N), ("-L", N), ("-N", N), ("-S", N),
    ("-T", S), ("-c", N), ("-e", S), ("-g", S), ("-h", N), ("-i", N), ("-l", N), ("-m", I),
    ("-n", N), ("-s", N), ("-t", S), ("-u", N), ("-v", N), ("-w", N), ("-x", N),
    ("--after-context", I), ("--before-context", I), ("--case-sensitive", N), ("--context", I),
    ("--count", N), ("--count-matches", N), ("--files", N), ("--files-with-matches", N),
    ("--fixed-strings", N), ("--follow", N), ("--glob", S), ("--hidden", N), ("--ignore-case", N),
    ("--ignore-file", S), ("--iglob", S), ("--invert-match", N), ("--json", N),
    ("--line-number", N), ("--line-regexp", N), ("--max-count", I), ("--max-depth", I),
    ("--max-filesize", S), ("--no-filename", N), ("--no-ignore", N), ("--no-ignore-parent", N),
    ("--no-ignore-vcs", N), ("--no-line-number", N), ("--pcre2", N), ("--regexp", S),
    ("--smart-case", N), ("--sort", S), ("--sortr", S), ("--type", S), ("--type-not", S),
    ("--unrestricted", N), ("--with-filename", N), ("--word-regexp", N),
];

#[rustfmt::skip]
pub const GREP_SAFE_FLAGS: Flags = &[
    ("-A", I), ("-B", I), ("-C", I), ("-E", N), ("-F", N), ("-G", N), ("-H", N), ("-I", N),
    ("-L", N), ("-P", N), ("-R", N), ("-a", N), ("-b", N), ("-c", N), ("-D", S), ("-d", S),
    ("-e", S), ("-f", S), ("-h", N), ("-i", N), ("-l", N), ("-m", I), ("-n", N), ("-o", N),
    ("-q", N), ("-r", N), ("-s", N), ("-T", N), ("-u", N), ("-U", N), ("-v", N), ("-V", N),
    ("-w", N), ("-x", N), ("-Z", N), ("-z", N), ("--after-context", I), ("--basic-regexp", N),
    ("--before-context", I), ("--binary", N), ("--binary-files", S), ("--byte-offset", N),
    ("--color", S), ("--colour", S), ("--context", I), ("--count", N),
    ("--dereference-recursive", N), ("--directories", S), ("--devices", S), ("--exclude", S),
    ("--exclude-dir", S), ("--exclude-from", S), ("--extended-regexp", N), ("--file", S),
    ("--files-with-matches", N), ("--files-without-match", N), ("--fixed-strings", N),
    ("--group-separator", S), ("--help", N), ("--ignore-case", N), ("--include", S),
    ("--initial-tab", N), ("--invert-match", N), ("--label", S), ("--line-buffered", N),
    ("--line-number", N), ("--line-regexp", N), ("--max-count", I), ("--no-group-separator", N),
    ("--no-filename", N), ("--no-ignore-case", N), ("--no-messages", N), ("--null", N),
    ("--null-data", N), ("--only-matching", N), ("--perl-regexp", N), ("--quiet", N),
    ("--recursive", N), ("--regexp", S), ("--silent", N), ("--text", N),
    ("--unix-byte-offsets", N), ("--version", N), ("--with-filename", N), ("--word-regexp", N),
];

#[rustfmt::skip]
pub const SED_SAFE_FLAGS: Flags = &[
    ("-n", N), ("--quiet", N), ("--silent", N), ("-E", N), ("-r", N), ("--regexp-extended", N),
    ("--posix", N), ("-z", N), ("--zero-terminated", N),
];

#[rustfmt::skip]
pub const XARGS_SAFE_FLAGS: Flags = &[
    ("-0", N), ("-E", E), ("-I", B), ("-L", I), ("-P", I), ("-d", C), ("-n", I), ("-r", N),
    ("-s", I), ("-t", N), ("-x", N),
];

#[rustfmt::skip]
pub const FILE_SAFE_FLAGS: Flags = &[
    ("-0", N), ("-F", S), ("-L", N), ("-b", N), ("-c", N), ("-f", S), ("-h", N), ("-i", N),
    ("-k", N), ("-l", N), ("-m", S), ("-n", N), ("-p", N), ("-r", N), ("-s", N), ("-v", N),
    ("--apple", N), ("--brief", N), ("--check-encoding", N), ("--dereference", N),
    ("--exclude", S), ("--exclude-quiet", S), ("--help", N), ("--keep-going", N), ("--list", N),
    ("--magic-file", S), ("--mime", N), ("--mime-encoding", N), ("--mime-type", N),
    ("--no-buffer", N), ("--no-dereference", N), ("--preserve-date", N), ("--print0", N),
    ("--raw", N), ("--separator", S), ("--special-files", N), ("--version", N),
];

#[rustfmt::skip]
pub const JQ_SAFE_FLAGS: Flags = &[
    ("-C", N), ("-M", N), ("-S", N), ("-c", N), ("-e", N), ("-n", N), ("-r", N), ("-s", N),
    ("--color-output", N), ("--compact-output", N), ("--exit-status", N), ("--indent", I),
    ("--monochrome-output", N), ("--null-input", N), ("--raw-output", N), ("--slurp", N),
    ("--sort-keys", N), ("--tab", N),
];

#[rustfmt::skip]
pub const GIT_GLOBAL_NO_VALUE_FLAGS: &[&str] = &[
    "--no-pager", "--paginate",
];

#[rustfmt::skip]
pub const GIT_GLOBAL_DANGEROUS_FLAGS: &[&str] = &[
    "-c", "-C", "--attr-source", "--bare", "--config-env", "--exec-path", "--git-dir",
    "--namespace", "--shallow-file", "--super-prefix", "--work-tree",
];

#[rustfmt::skip]
pub const READONLY_ALLOW_ANY_ARG_COMMANDS: &[&str] = &[
    "basename", "cal", "cat", "cmp", "column", "comm", "cut", "df", "diff", "dirname", "du",
    "expand", "expr", "false", "fmt", "fold", "free", "groups", "head", "hexdump", "id", "locale",
    "nl", "nproc", "numfmt", "od", "paste", "pr", "readlink", "realpath", "rev", "seq", "sleep",
    "stat", "strings", "tac", "tail", "tr", "true", "tsort", "type", "uname", "unexpand", "uptime",
    "wc", "which",
];

#[rustfmt::skip]
pub const READONLY_COMMAND_POLICIES: &[(&str, CommandPolicy)] = &[
    ("alias", CommandPolicy { command_only: true, ..CommandPolicy::EMPTY }),
    ("base64", CommandPolicy { respects_double_dash: false, safe_flags: Some(BASE64_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("cat", CommandPolicy { safe_flags: Some(CAT_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("cd", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("cut", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("date", CommandPolicy { dangerous: Some(cb::date), safe_flags: Some(DATE_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("diff", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("dirname", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("du", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("echo", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("egrep", CommandPolicy { safe_flags: Some(GREP_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("false", CommandPolicy { command_only: true, ..CommandPolicy::EMPTY }),
    ("fd", CommandPolicy { safe_flags: Some(FD_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("file", CommandPolicy { safe_flags: Some(FILE_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("find", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("fgrep", CommandPolicy { safe_flags: Some(GREP_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("fdfind", CommandPolicy { safe_flags: Some(FD_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("grep", CommandPolicy { safe_flags: Some(GREP_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("head", CommandPolicy { safe_flags: Some(HEAD_TAIL_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("help", CommandPolicy { safe_flags: Some(&[
        ("-d", N), ("-m", N), ("-s", N),
    ]), ..CommandPolicy::EMPTY }),
    ("hexdump", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("hostname", CommandPolicy { regex: Some(r#"^hostname(?:\s+(?:-[a-zA-Z]|--[a-zA-Z-]+))*\s*$"#), safe_flags: Some(HOSTNAME_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("id", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("jq", CommandPolicy { dangerous: Some(cb::jq), safe_flags: Some(JQ_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("lsof", CommandPolicy { dangerous: Some(cb::lsof), safe_flags: Some(LSOF_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("ls", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("man", CommandPolicy { dangerous: Some(cb::man), safe_flags: Some(MAN_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("md5sum", CommandPolicy { safe_flags: Some(SHA_SUM_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("netstat", CommandPolicy { safe_flags: Some(NETSTAT_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("nl", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("pgrep", CommandPolicy { safe_flags: Some(PGREP_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("ps", CommandPolicy { dangerous: Some(cb::ps), safe_flags: Some(PS_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("pyright", CommandPolicy { respects_double_dash: false, dangerous: Some(cb::pyright), safe_flags: Some(PYRIGHT_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("printf", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("pwd", CommandPolicy { command_only: true, ..CommandPolicy::EMPTY }),
    ("readlink", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("realpath", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("rev", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("rg", CommandPolicy { safe_flags: Some(RG_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("sed", CommandPolicy { dangerous: Some(cb::sed), safe_flags: Some(SED_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("sha1sum", CommandPolicy { safe_flags: Some(SHA_SUM_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("sha256sum", CommandPolicy { safe_flags: Some(SHA_SUM_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("sort", CommandPolicy { safe_flags: Some(SORT_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("ss", CommandPolicy { dangerous: Some(cb::ss), safe_flags: Some(SS_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("stat", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("strings", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("tail", CommandPolicy { safe_flags: Some(HEAD_TAIL_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("test", CommandPolicy { respects_double_dash: false, dangerous: Some(cb::test), safe_flags: Some(TEST_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("tput", CommandPolicy { dangerous: Some(cb::tput), safe_flags: Some(TPUT_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("tr", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("tree", CommandPolicy { safe_flags: Some(TREE_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("true", CommandPolicy { command_only: true, ..CommandPolicy::EMPTY }),
    ("uniq", CommandPolicy { dangerous: Some(cb::uniq), allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("uname", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("wc", CommandPolicy { safe_flags: Some(WC_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("which", CommandPolicy { allow_any_args: true, ..CommandPolicy::EMPTY }),
    ("whoami", CommandPolicy { command_only: true, ..CommandPolicy::EMPTY }),
    ("xargs", CommandPolicy { dangerous: Some(cb::xargs), safe_flags: Some(XARGS_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("[", CommandPolicy { respects_double_dash: false, dangerous: Some(cb::test), safe_flags: Some(TEST_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("[[", CommandPolicy { respects_double_dash: false, dangerous: Some(cb::test), safe_flags: Some(TEST_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
];

#[rustfmt::skip]
pub const GIT_POLICIES_CORE: &[(&str, CommandPolicy)] = &[
    ("git blame", CommandPolicy { safe_flags: Some(&[
        ("--color", N), ("--no-color", N), ("-C", N), ("-L", S), ("-M", N), ("-e", N), ("-f", N),
        ("-l", N), ("-n", N), ("-p", N), ("-s", N), ("-t", N), ("-w", N), ("--abbrev", I),
        ("--date", S), ("--ignore-rev", S), ("--ignore-revs-file", S), ("--incremental", N),
        ("--line-porcelain", N), ("--porcelain", N), ("--root", N), ("--score-debug", N),
        ("--show-email", N), ("--show-name", N), ("--show-number", N), ("--show-stats", N),
    ]), ..CommandPolicy::EMPTY }),
    ("git branch", CommandPolicy { dangerous: Some(cb::git_branch), safe_flags: Some(&[
        ("-a", N), ("-i", N), ("-l", N), ("-r", N), ("-v", N), ("-vv", N), ("--abbrev", I),
        ("--all", N), ("--color", N), ("--column", N), ("--contains", S), ("--ignore-case", N),
        ("--list", N), ("--merged", N), ("--no-abbrev", N), ("--no-color", N), ("--no-column", N),
        ("--no-contains", S), ("--no-merged", N), ("--points-at", S), ("--remotes", N),
        ("--show-current", N), ("--sort", S), ("--verbose", N),
    ]), ..CommandPolicy::EMPTY }),
    ("git cat-file", CommandPolicy { safe_flags: Some(&[
        ("-e", N), ("-p", N), ("-s", N), ("-t", N), ("--allow-undetermined-type", N),
        ("--batch-check", N),
    ]), ..CommandPolicy::EMPTY }),
    ("git config --get", CommandPolicy { safe_flags: Some(&[
        ("-z", N), ("--bool", N), ("--bool-or-int", N), ("--default", S), ("--expiry-date", N),
        ("--global", N), ("--int", N), ("--local", N), ("--name-only", N), ("--null", N),
        ("--path", N), ("--show-origin", N), ("--show-scope", N), ("--system", N), ("--type", S),
        ("--worktree", N),
    ]), ..CommandPolicy::EMPTY }),
    ("git describe", CommandPolicy { safe_flags: Some(&[
        ("--abbrev", I), ("--always", N), ("--broken", N), ("--candidates", I), ("--contains", N),
        ("--dirty", N), ("--exclude", S), ("--exact-match", N), ("--first-match", N),
        ("--long", N), ("--match", S), ("--tags", N),
    ]), ..CommandPolicy::EMPTY }),
    ("git diff", CommandPolicy { safe_flags: Some(GIT_DIFF_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("git for-each-ref", CommandPolicy { dangerous: Some(cb::git_revision_format), safe_flags: Some(&[
        ("--contains", S), ("--count", I), ("--format", S), ("--merged", S), ("--no-contains", S),
        ("--no-merged", S), ("--points-at", S), ("--sort", S),
    ]), ..CommandPolicy::EMPTY }),
    ("git grep", CommandPolicy { safe_flags: Some(GIT_GREP_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("git log", CommandPolicy { allow_compact_numeric_count_flag: true, dangerous: Some(cb::git_revision_format), safe_flags: Some(GIT_LOG_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("git ls-files", CommandPolicy { safe_flags: Some(&[
        ("-c", N), ("-d", N), ("-f", N), ("-i", N), ("-k", N), ("-m", N), ("-o", N), ("-s", N),
        ("-t", N), ("-u", N), ("-v", N), ("-x", S), ("-X", S), ("-z", N), ("--abbrev", I),
        ("--cached", N), ("--debug", N), ("--deleted", N), ("--directory", N), ("--eol", N),
        ("--error-unmatch", N), ("--exclude", S), ("--exclude-from", S),
        ("--exclude-per-directory", S), ("--exclude-standard", N), ("--full-name", N),
        ("--ignored", N), ("--killed", N), ("--modified", N), ("--no-empty-directory", N),
        ("--others", N), ("--recurse-submodules", N), ("--stage", N), ("--unmerged", N),
    ]), ..CommandPolicy::EMPTY }),
];

#[rustfmt::skip]
pub const GIT_POLICIES_HISTORY: &[(&str, CommandPolicy)] = &[
    ("git ls-remote", CommandPolicy { dangerous: Some(cb::git_ls_remote), safe_flags: Some(&[
        ("-b", N), ("-h", N), ("-q", N), ("-t", N), ("--branches", N), ("--exit-code", N),
        ("--get-url", N), ("--heads", N), ("--quiet", N), ("--refs", N), ("--sort", S),
        ("--symref", N), ("--tags", N),
    ]), ..CommandPolicy::EMPTY }),
    ("git merge-base", CommandPolicy { safe_flags: Some(&[
        ("--all", N), ("--fork-point", N), ("--independent", N), ("--is-ancestor", N),
        ("--octopus", N),
    ]), ..CommandPolicy::EMPTY }),
    ("git reflog", CommandPolicy { dangerous: Some(cb::git_reflog), safe_flags: Some(&[
        ("--date", S), ("--decorate", N), ("--graph", N), ("--no-decorate", N), ("--oneline", N),
        ("--relative-date", N), ("--all", N), ("--branches", N), ("--remotes", N), ("--tags", N),
        ("--after", S), ("--before", S), ("--since", S), ("--until", S), ("-n", I),
        ("--max-count", I), ("--name-only", N), ("--name-status", N), ("--numstat", N),
        ("--shortstat", N), ("--stat", N), ("--grep", S),
    ]), ..CommandPolicy::EMPTY }),
    ("git remote show", CommandPolicy { dangerous: Some(cb::git_remote_show), safe_flags: Some(&[
        ("-n", N),
    ]), ..CommandPolicy::EMPTY }),
    ("git remote", CommandPolicy { dangerous: Some(cb::git_remote_verbose_only), safe_flags: Some(&[
        ("-v", N), ("--verbose", N),
    ]), ..CommandPolicy::EMPTY }),
    ("git rev-list", CommandPolicy { dangerous: Some(cb::git_revision_format), safe_flags: Some(&[
        ("--all", N), ("--branches", N), ("--remotes", N), ("--tags", N), ("--after", S),
        ("--before", S), ("--since", S), ("--until", S), ("-n", I), ("--max-count", I),
        ("--abbrev", I), ("--abbrev-commit", N), ("--ancestry-path", N), ("--count", N),
        ("--dense", N), ("--first-parent", N), ("--format", S), ("--full-history", N),
        ("--graph", N), ("--grep", S), ("--max-age", I), ("--max-parents", I), ("--merges", N),
        ("--min-age", I), ("--min-parents", I), ("--no-max-parents", N), ("--no-merges", N),
        ("--no-min-parents", N), ("--oneline", N), ("--pretty", S), ("--reverse", N),
        ("--skip", I), ("--source", N), ("--sparse", N), ("--walk-reflogs", N),
    ]), ..CommandPolicy::EMPTY }),
    ("git rev-parse", CommandPolicy { safe_flags: Some(&[
        ("--abbrev-ref", N), ("--absolute-git-dir", N), ("--git-common-dir", N), ("--git-dir", N),
        ("--is-bare-repository", N), ("--is-inside-git-dir", N), ("--is-inside-work-tree", N),
        ("--is-shallow-repository", N), ("--is-shallow-update", N), ("--path-prefix", N),
        ("--short", S), ("--show-cdup", N), ("--show-prefix", N),
        ("--show-superproject-working-tree", N), ("--show-toplevel", N), ("--symbolic", N),
        ("--symbolic-full-name", N), ("--verify", N),
    ]), ..CommandPolicy::EMPTY }),
    ("git shortlog", CommandPolicy { dangerous: Some(cb::git_revision_format), safe_flags: Some(&[
        ("--all", N), ("--branches", N), ("--remotes", N), ("--tags", N), ("--after", S),
        ("--before", S), ("--since", S), ("--until", S), ("-c", N), ("-e", N), ("-n", N),
        ("-s", N), ("--author", S), ("--committer", N), ("--email", N), ("--format", S),
        ("--group", S), ("--no-merges", N), ("--numbered", N), ("--summary", N),
    ]), ..CommandPolicy::EMPTY }),
    ("git show", CommandPolicy { dangerous: Some(cb::git_revision_format), safe_flags: Some(GIT_SHOW_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("git stash list", CommandPolicy { safe_flags: Some(&[
        ("--date", S), ("--decorate", N), ("--graph", N), ("--no-decorate", N), ("--oneline", N),
        ("--relative-date", N), ("--all", N), ("--branches", N), ("--remotes", N), ("--tags", N),
        ("-n", I), ("--max-count", I),
    ]), ..CommandPolicy::EMPTY }),
    ("git stash show", CommandPolicy { safe_flags: Some(&[
        ("--name-only", N), ("--name-status", N), ("--numstat", N), ("--shortstat", N),
        ("--stat", N), ("--color", N), ("--no-color", N), ("-p", N), ("-s", N),
        ("--no-ext-diff", N), ("--no-patch", N), ("--patch", N), ("--abbrev", I),
        ("--diff-filter", S), ("--word-diff", N), ("--word-diff-regex", S),
    ]), ..CommandPolicy::EMPTY }),
    ("git status", CommandPolicy { safe_flags: Some(GIT_STATUS_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("git tag", CommandPolicy { dangerous: Some(cb::git_tag), safe_flags: Some(&[
        ("-i", N), ("-l", N), ("-n", I), ("--column", N), ("--contains", S), ("--format", S),
        ("--ignore-case", N), ("--list", N), ("--merged", S), ("--no-column", N),
        ("--no-contains", S), ("--no-merged", S), ("--points-at", S), ("--sort", S),
    ]), ..CommandPolicy::EMPTY }),
    ("git worktree list", CommandPolicy { safe_flags: Some(&[
        ("-v", N), ("--expire", S), ("--porcelain", N), ("--verbose", N),
    ]), ..CommandPolicy::EMPTY }),
];

#[rustfmt::skip]
pub const MULTIWORD_POLICIES_CORE: &[(&str, CommandPolicy)] = &[
    ("docker inspect", CommandPolicy { dangerous: Some(cb::docker), safe_flags: Some(DOCKER_INSPECT_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("docker logs", CommandPolicy { dangerous: Some(cb::docker), safe_flags: Some(DOCKER_LOGS_SAFE_FLAGS), ..CommandPolicy::EMPTY }),
    ("gh auth status", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-a", N), ("-h", S), ("--active", N), ("--hostname", S), ("--json", S),
    ]), ..CommandPolicy::EMPTY }),
];

#[rustfmt::skip]
pub const MULTIWORD_POLICIES_GH: &[(&str, CommandPolicy)] = &[
    ("gh issue list", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-L", I), ("--limit", I), ("-s", S),
        ("--app", S), ("--assignee", S), ("--author", S), ("--label", S), ("--milestone", S),
        ("--search", S), ("--state", S),
    ]), ..CommandPolicy::EMPTY }),
    ("gh issue status", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(GH_JSON_REPO_FLAGS), ..CommandPolicy::EMPTY }),
    ("gh issue view", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("--comments", N),
    ]), ..CommandPolicy::EMPTY }),
    ("gh label list", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-L", I), ("--limit", I), ("-S", S),
        ("--order", S), ("--search", S), ("--sort", S),
    ]), ..CommandPolicy::EMPTY }),
    ("gh pr checks", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("--fail-fast", N), ("--interval", I),
        ("--required", N), ("--watch", N),
    ]), ..CommandPolicy::EMPTY }),
    ("gh pr diff", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--color", S), ("--name-only", N), ("--patch", N),
    ]), ..CommandPolicy::EMPTY }),
    ("gh pr list", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-L", I), ("--limit", I), ("-s", S),
        ("--app", S), ("--assignee", S), ("--author", S), ("--base", S), ("--draft", N),
        ("--head", S), ("--label", S), ("--search", S), ("--state", S),
    ]), ..CommandPolicy::EMPTY }),
    ("gh pr status", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-c", N), ("--conflict-status", N),
    ]), ..CommandPolicy::EMPTY }),
    ("gh pr view", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("--comments", N),
    ]), ..CommandPolicy::EMPTY }),
    ("gh release list", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-L", I), ("--limit", I), ("-O", S),
        ("--exclude-drafts", N), ("--exclude-pre-releases", N), ("--order", S),
    ]), ..CommandPolicy::EMPTY }),
    ("gh release view", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(GH_JSON_REPO_FLAGS), ..CommandPolicy::EMPTY }),
    ("gh repo view", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("--json", S),
    ]), ..CommandPolicy::EMPTY }),
    ("gh run list", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-L", I), ("--limit", I), ("-b", S), ("-c", S),
        ("-e", S), ("-s", S), ("-u", S), ("-w", S), ("--branch", S), ("--commit", S),
        ("--created", S), ("--event", S), ("--status", S), ("--user", S), ("--workflow", S),
    ]), ..CommandPolicy::EMPTY }),
    ("gh run view", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-a", I), ("-j", S), ("-v", N), ("--attempt", I),
        ("--exit-status", N), ("--job", S), ("--log", N), ("--log-failed", N), ("--verbose", N),
    ]), ..CommandPolicy::EMPTY }),
    ("gh search code", CommandPolicy { safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-L", I), ("--limit", I), ("--extension", S),
        ("--filename", S), ("--language", S), ("--match", S), ("--owner", S), ("--size", S),
    ]), ..CommandPolicy::EMPTY }),
    ("gh search commits", CommandPolicy { safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-L", I), ("--limit", I), ("--author", S),
        ("--author-date", S), ("--author-email", S), ("--author-name", S), ("--committer", S),
        ("--committer-date", S), ("--committer-email", S), ("--committer-name", S), ("--hash", S),
        ("--merge", N), ("--order", S), ("--owner", S), ("--parent", S), ("--sort", S),
        ("--tree", S), ("--visibility", S),
    ]), ..CommandPolicy::EMPTY }),
    ("gh search issues", CommandPolicy { safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-L", I), ("--limit", I), ("--app", S),
        ("--assignee", S), ("--author", S), ("--closed", S), ("--commenter", S), ("--comments", S),
        ("--created", S), ("--include-prs", N), ("--interactions", S), ("--involves", S),
        ("--label", S), ("--language", S), ("--locked", N), ("--match", S), ("--mentions", S),
        ("--milestone", S), ("--no-assignee", N), ("--no-label", N), ("--no-milestone", N),
        ("--no-project", N), ("--order", S), ("--owner", S), ("--project", S), ("--reactions", S),
        ("--sort", S), ("--state", S), ("--team-mentions", S), ("--updated", S),
        ("--visibility", S),
    ]), ..CommandPolicy::EMPTY }),
    ("gh search prs", CommandPolicy { safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-L", I), ("--limit", I), ("-B", S), ("-H", S),
        ("--app", S), ("--assignee", S), ("--author", S), ("--base", S), ("--checks", S),
        ("--closed", S), ("--commenter", S), ("--comments", S), ("--created", S), ("--draft", N),
        ("--head", S), ("--interactions", S), ("--involves", S), ("--label", S), ("--language", S),
        ("--locked", N), ("--match", S), ("--mentions", S), ("--merged", N), ("--merged-at", S),
        ("--milestone", S), ("--no-assignee", N), ("--no-label", N), ("--no-milestone", N),
        ("--no-project", N), ("--order", S), ("--owner", S), ("--project", S), ("--reactions", S),
        ("--review", S), ("--review-requested", S), ("--reviewed-by", S), ("--sort", S),
        ("--state", S), ("--team-mentions", S), ("--updated", S), ("--visibility", S),
    ]), ..CommandPolicy::EMPTY }),
    ("gh search repos", CommandPolicy { safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-L", I), ("--limit", I), ("--archived", N),
        ("--created", S), ("--followers", S), ("--forks", S), ("--good-first-issues", S),
        ("--help-wanted-issues", S), ("--include-forks", S), ("--language", S), ("--license", S),
        ("--match", S), ("--number-topics", S), ("--order", S), ("--owner", S), ("--size", S),
        ("--sort", S), ("--stars", S), ("--topic", S), ("--updated", S), ("--visibility", S),
    ]), ..CommandPolicy::EMPTY }),
    ("gh workflow list", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("--json", S), ("-L", I), ("--limit", I), ("-a", N),
        ("--all", N),
    ]), ..CommandPolicy::EMPTY }),
    ("gh workflow view", CommandPolicy { dangerous: Some(cb::gh), safe_flags: Some(&[
        ("-R", S), ("--repo", S), ("-r", S), ("-y", N), ("--ref", S), ("--yaml", N),
    ]), ..CommandPolicy::EMPTY }),
];
