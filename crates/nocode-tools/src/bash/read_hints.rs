//! Bash 对 read-file-state 的影响。对应原 `bash-read-file-state.ts` 与
//! `bash-read-file-sources.ts`。
//!
//! 两件事：格式化类命令改了模型读过的文件时给出提示；`cat`/`head`/`tail`/`sed -n`/`grep`
//! 看过的文件回填进记录（前面可以带一个 `cd <目录> &&`），模型不必再 Read 一遍就能 Edit。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use super::cwd::relative_path;
use super::exec::ExecResult;
use super::output::BashOutput;
use super::parser::{analyze_bash_command, is_permission_safe, BashInvocation, BashOperator};
use crate::context::ToolContext;
use crate::path_policy::resolve_tool_path;
use crate::read_state::{now_ms, ReadFileEntry, READ_FILE_STATE_SCHEMA_VERSION};
use crate::text_io::{read_text_file, Revision};

const MAX_BASH_READ_STATE_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_STALE_HINT_DISPLAY_PATHS: usize = 5;
const DEFAULT_HEAD_LINES: u64 = 10;
const DEFAULT_TAIL_LINES: u64 = 10;
const GREP_ALLOWED_LONG_FLAGS: [&str; 12] = [
    "--line-number",
    "--ignore-case",
    "--word-regexp",
    "--line-regexp",
    "--extended-regexp",
    "--fixed-strings",
    "--basic-regexp",
    "--perl-regexp",
    "--with-filename",
    "--no-filename",
    "--color=never",
    "--color=auto",
];

fn write_command_markers() -> &'static Regex {
    static MARKERS: OnceLock<Regex> = OnceLock::new();
    MARKERS.get_or_init(|| {
        let word = r"(?-u:\b)";
        let pattern = [
            "--write".to_string(),
            "--fix".to_string(),
            "--in-place".to_string(),
            "--auto-correct".to_string(),
            format!(r"{word}run\s+format{word}"),
            format!(r"{word}run\s+fix{word}"),
            format!(r"{word}(yarn|pnpm)\s+format{word}"),
            format!("{word}lint:file{word}"),
            format!("{word}lint:fix{word}"),
            format!("{word}black{word}"),
            format!("{word}isort{word}"),
            format!(r"{word}ruff\s+format{word}"),
            format!(r"{word}cargo\s+(fmt|fix){word}"),
            format!("{word}rustfmt{word}"),
            format!(r"{word}go\s+fmt{word}"),
            format!(r"{word}terraform\s+fmt{word}"),
            format!(r"{word}dprint\s+fmt{word}"),
            format!("{word}swiftformat{word}"),
            format!("{word}phpcbf{word}"),
        ]
        .join("|");
        Regex::new(&pattern).expect("静态正则合法")
    })
}

/// 结算后更新提示与回填。`cwd` 是命令开始时的工作目录：命令里的 `cd` 这时已经改过
/// ctx 的 cwd，回填的相对路径要按开始时的目录解析。任何一步失败都不影响 Bash 结果。
pub fn apply_read_file_state_effects(
    command: &str,
    ctx: &ToolContext,
    cwd: &Path,
    output: &mut BashOutput,
    result: &ExecResult,
) {
    // provider 错误应在 stale/backfill 前返回，避免失败结果污染 read-state
    if output.image.is_some() || output.interrupted || output.provider_error {
        return;
    }
    output.stale_hint = stale_read_file_state_hint(command, ctx, result.started_at_ms);
    // Bash cat/head/tail/sed 的 read-state 只能代表模型已经看到的内容；
    // stdout 被截断时回读完整文件会绕过 Edit/Write 的 read-before-write 语义。
    if !output.stdout_truncated {
        backfill_read_file_state(command, ctx, cwd, result.exit_code);
    }
}

fn stale_read_file_state_hint(
    command: &str,
    ctx: &ToolContext,
    started_at_ms: u64,
) -> Option<String> {
    if !write_command_markers().is_match(command) {
        return None;
    }
    let session = ctx.session();
    let entries = session
        .read_files
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .snapshot();
    let mut changed: Vec<String> = entries
        .into_iter()
        .filter(|entry| {
            // 无法 stat 的已读文件不阻断 Bash 结果
            fs::metadata(&entry.path).is_ok_and(|info| {
                let current = Revision::from_metadata(&info).mtime_ms_floor();
                current > started_at_ms && current > entry.mtime_ms
            })
        })
        .map(|entry| entry.path)
        .collect();
    if changed.is_empty() {
        return None;
    }
    changed.sort();
    Some(format_stale_hint(&changed, &ctx.cwd()))
}

fn format_stale_hint(paths: &[String], working_directory: &Path) -> String {
    let display: Vec<String> = paths
        .iter()
        .take(MAX_STALE_HINT_DISPLAY_PATHS)
        .map(|path| {
            let relative = relative_path(working_directory, Path::new(path));
            if relative.is_empty() {
                path.clone()
            } else {
                relative
            }
        })
        .collect();
    let hidden = paths.len().saturating_sub(MAX_STALE_HINT_DISPLAY_PATHS);
    let hidden_suffix = if hidden > 0 {
        format!(" and {hidden} more")
    } else {
        String::new()
    };
    let file_word = if paths.len() == 1 { "file" } else { "files" };
    format!(
        "[This command modified {} {file_word} you've previously read: {}{hidden_suffix}. Call Read before editing.]",
        paths.len(),
        display.join(", ")
    )
}

fn backfill_read_file_state(command: &str, ctx: &ToolContext, cwd: &Path, exit_code: Option<i32>) {
    let sources = collect_bash_read_file_sources(command);
    if sources.is_empty() {
        return;
    }
    let session = ctx.session();
    for source in sources {
        if source.requires_exit_zero && exit_code != Some(0) {
            continue;
        }
        let Some(base) = source_base(&source, cwd) else {
            continue;
        };
        let Ok(path) = resolve_tool_path(&source.file_path, &base) else {
            continue;
        };
        if session
            .read_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&path)
            .is_some()
        {
            continue;
        }
        let Some(entry) = read_entry(&path, &source) else {
            continue;
        };
        session
            .read_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .set_if_absent(entry);
    }
}

/// 相对路径的根：命令开始时的目录，带 `cd` 时是 cd 的目标。目标不是目录说明 cd 失败了，
/// `&&` 后面的读命令没有跑。
fn source_base(source: &BashReadFileSource, cwd: &Path) -> Option<PathBuf> {
    let Some(directory) = &source.directory else {
        return Some(cwd.to_path_buf());
    };
    let base = resolve_tool_path(directory, cwd).ok()?;
    base.is_dir().then_some(base)
}

fn read_entry(path: &Path, source: &BashReadFileSource) -> Option<ReadFileEntry> {
    let info = fs::metadata(path).ok()?;
    if !info.is_file() || info.len() > MAX_BASH_READ_STATE_FILE_BYTES {
        return None;
    }
    let file = read_text_file(path).ok()?;
    let selected = select_read_content(&file.content, source)?;
    Some(ReadFileEntry {
        schema_version: READ_FILE_STATE_SCHEMA_VERSION,
        tool: None,
        path: path.to_string_lossy().into_owned(),
        content: selected.content,
        // offset 缺省表示整文件；显式 offset=1 的 Read 也仍算整文件读
        offset: selected.offset,
        limit: selected.limit,
        is_partial_view: false,
        read_at_ms: now_ms(),
        revision_id: file.revision.id.clone(),
        mtime_ms: file.revision.mtime_ms_floor(),
        size_bytes: file.revision.size_bytes,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BashReadFileSource {
    pub file_path: String,
    /// 命令开头 `cd` 的目标（原样）：`file_path` 相对它解析。
    pub directory: Option<String>,
    pub start_line: Option<u64>,
    pub end_line: Option<u64>,
    pub tail_lines: Option<u64>,
    pub requires_exit_zero: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedReadContent {
    pub content: String,
    pub offset: Option<u64>,
    pub limit: Option<u64>,
}

pub fn collect_bash_read_file_sources(command: &str) -> Vec<BashReadFileSource> {
    if command.contains(['|', '<', '>']) {
        return Vec::new();
    }
    let analysis = analyze_bash_command(command);
    if !is_permission_safe(&analysis) || analysis.has_redirects || analysis.commands.is_empty() {
        return Vec::new();
    }

    // 模型常在读命令前带一个 `cd <工作区> &&`，原版遇到它整条放弃。只认开头这一个：
    // 它不读不写，只换后面相对路径的根
    let directory = leading_cd_directory(&analysis.commands);
    let commands = &analysis.commands[usize::from(directory.is_some())..];
    let single = commands.len() == 1;
    let mut sources = Vec::new();
    for part in commands {
        let source = parse_sed_print_source(part)
            .or_else(|| parse_cat_source(part))
            .or_else(|| parse_head_source(part))
            .or_else(|| parse_tail_source(part))
            .or_else(|| {
                if single {
                    parse_grep_source(part)
                } else {
                    None
                }
            });
        match source {
            Some(source) => sources.push(BashReadFileSource {
                directory: directory.clone(),
                ..source
            }),
            None if !single && is_simple_ignored_command(&part.command_text) => {}
            None => return Vec::new(),
        }
    }
    sources
}

/// `cd <目录> && …` 的目录。只认字面路径：`cd -`、`cd ~…`、带选项的都不认；后面不是 `&&`
/// 也不认，`;`、`||` 时 cd 失败了后面照样在原目录里跑。
fn leading_cd_directory(commands: &[BashInvocation]) -> Option<String> {
    let [first, next, ..] = commands else {
        return None;
    };
    if first.has_assignment_prefix || next.operator_before != Some(BashOperator::And) {
        return None;
    }
    match first.argv.as_slice() {
        [name, directory]
            if name == "cd" && !directory.is_empty() && !directory.starts_with(['-', '~']) =>
        {
            Some(directory.clone())
        }
        _ => None,
    }
}

/// `^\s*(echo|printf|true|:)\b`
fn is_simple_ignored_command(text: &str) -> bool {
    let text = text.trim_start();
    ["echo", "printf", "true", ":"].iter().any(|name| {
        text.strip_prefix(name).is_some_and(|rest| {
            let next_is_word = rest
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            // `:` 不是单词字符，`\b` 要求后面紧跟单词字符
            if *name == ":" {
                next_is_word
            } else {
                !next_is_word
            }
        })
    })
}

pub fn select_read_content(
    content: &str,
    source: &BashReadFileSource,
) -> Option<SelectedReadContent> {
    if let Some(tail_lines) = source.tail_lines {
        let mut lines: Vec<&str> = content.split('\n').collect();
        if lines.last() == Some(&"") {
            lines.pop();
        }
        if lines.is_empty() {
            return None;
        }
        let limit = tail_lines.min(lines.len() as u64);
        let offset = lines.len() as u64 - limit + 1;
        return Some(SelectedReadContent {
            content: lines[(offset - 1) as usize..].join("\n"),
            offset: Some(offset),
            limit: Some(limit),
        });
    }

    let Some(start_line) = source.start_line else {
        return Some(SelectedReadContent {
            content: content.to_string(),
            offset: None,
            limit: None,
        });
    };

    let lines: Vec<&str> = content.split('\n').collect();
    let start = start_line.max(1);
    let end = start.max(source.end_line.unwrap_or(start));
    if start > lines.len() as u64 {
        return None;
    }
    let last = end.min(lines.len() as u64) as usize;
    Some(SelectedReadContent {
        content: lines[(start - 1) as usize..last].join("\n"),
        offset: Some(start),
        limit: Some(end - start + 1),
    })
}

fn parse_cat_source(part: &BashInvocation) -> Option<BashReadFileSource> {
    let argv = &part.argv;
    if argv.first().map(String::as_str) != Some("cat") {
        return None;
    }
    let mut file_path: Option<&String> = None;
    for arg in &argv[1..] {
        if arg.starts_with('-') {
            if arg != "-n" && arg != "--number" {
                return None;
            }
            continue;
        }
        if file_path.is_some() {
            return None;
        }
        file_path = Some(arg);
    }
    let file_path = concrete_file_path(file_path)?;
    Some(BashReadFileSource {
        file_path,
        ..Default::default()
    })
}

fn parse_head_source(part: &BashInvocation) -> Option<BashReadFileSource> {
    if part.argv.first().map(String::as_str) != Some("head") {
        return None;
    }
    let (count, file_path) = parse_head_tail_count(&part.argv, DEFAULT_HEAD_LINES)?;
    Some(BashReadFileSource {
        file_path,
        start_line: Some(1),
        end_line: Some(count),
        ..Default::default()
    })
}

fn parse_tail_source(part: &BashInvocation) -> Option<BashReadFileSource> {
    if part.argv.first().map(String::as_str) != Some("tail") {
        return None;
    }
    let (count, file_path) = parse_head_tail_count(&part.argv, DEFAULT_TAIL_LINES)?;
    Some(BashReadFileSource {
        file_path,
        tail_lines: Some(count),
        ..Default::default()
    })
}

fn parse_head_tail_count(argv: &[String], default_count: u64) -> Option<(u64, String)> {
    let mut count = None;
    let mut file_path: Option<&String> = None;
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "-n" || arg == "--lines" {
            count = Some(positive_integer(args.next()?)?);
        } else if let Some(value) = arg.strip_prefix("--lines=") {
            count = Some(positive_integer(value)?);
        } else if let Some(value) = arg.strip_prefix("-n").filter(|value| is_digits(value)) {
            count = Some(value.parse().ok()?);
        } else if let Some(value) = arg.strip_prefix('-').filter(|value| is_digits(value)) {
            count = Some(value.parse().ok()?);
        } else if arg.starts_with('-') || file_path.is_some() {
            return None;
        } else {
            file_path = Some(arg);
        }
    }
    Some((
        count.unwrap_or(default_count),
        concrete_file_path(file_path)?,
    ))
}

fn parse_sed_print_source(part: &BashInvocation) -> Option<BashReadFileSource> {
    let argv = &part.argv;
    if argv.first().map(String::as_str) != Some("sed") {
        return None;
    }
    let mut quiet = false;
    let mut expression: Option<&String> = None;
    let mut file_path: Option<&String> = None;

    for arg in &argv[1..] {
        if let Some(long) = arg.strip_prefix("--") {
            if long == "in-place" || long.starts_with("in-place=") || long == "expression" {
                return None;
            }
            quiet |= long == "quiet" || long == "silent";
        } else if arg.starts_with('-') {
            if arg.contains('i') || arg == "-e" {
                return None;
            }
            quiet |= arg.contains('n');
        } else if expression.is_none() {
            expression = Some(arg);
        } else if file_path.is_none() {
            file_path = Some(arg);
        } else {
            return None;
        }
    }

    if !quiet {
        return None;
    }
    let expression = expression?;
    let file_path = concrete_file_path(file_path)?;
    let printed = expression.strip_suffix('p')?;
    let (start, end) = match printed.split_once(',') {
        Some((start, end)) => (start, end),
        None => (printed, printed),
    };
    if !is_digits(start) || !is_digits(end) {
        return None;
    }
    Some(BashReadFileSource {
        file_path,
        start_line: Some(start.parse().ok()?),
        end_line: Some(end.parse().ok()?),
        ..Default::default()
    })
}

fn parse_grep_source(part: &BashInvocation) -> Option<BashReadFileSource> {
    let argv = &part.argv;
    if !matches!(
        argv.first().map(String::as_str),
        Some("grep" | "egrep" | "fgrep")
    ) {
        return None;
    }
    let mut pattern: Option<&String> = None;
    let mut file_path: Option<&String> = None;

    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg.starts_with('-') && arg != "-" {
            if arg == "-A" || arg == "-B" || arg == "-C" {
                if !is_digits(args.next()?) {
                    return None;
                }
            } else if !is_allowed_grep_flag(arg) {
                return None;
            }
        } else if pattern.is_none() {
            pattern = Some(arg);
        } else if file_path.is_none() {
            file_path = Some(arg);
        } else {
            return None;
        }
    }

    pattern?;
    let file_path = concrete_file_path(file_path)?;
    if file_path.contains(['*', '?', '[', '{']) {
        return None;
    }
    Some(BashReadFileSource {
        file_path,
        requires_exit_zero: true,
        ..Default::default()
    })
}

fn is_allowed_grep_flag(arg: &str) -> bool {
    if GREP_ALLOWED_LONG_FLAGS.contains(&arg) {
        return true;
    }
    // ^-[ABC]\d+$
    if let Some(rest) = arg
        .strip_prefix("-A")
        .or(arg.strip_prefix("-B"))
        .or(arg.strip_prefix("-C"))
    {
        if is_digits(rest) {
            return true;
        }
    }
    // ^--(?:after-context|before-context|context)=\d+$
    for prefix in ["--after-context=", "--before-context=", "--context="] {
        if arg.strip_prefix(prefix).is_some_and(is_digits) {
            return true;
        }
    }
    // ^-[niwxEFGPHh]+$
    arg.strip_prefix('-').is_some_and(|flags| {
        !flags.is_empty() && flags.chars().all(|flag| "niwxEFGPHh".contains(flag))
    })
}

fn concrete_file_path(value: Option<&String>) -> Option<String> {
    value
        .filter(|value| !value.is_empty() && value.as_str() != "-")
        .cloned()
}

fn is_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn positive_integer(value: &str) -> Option<u64> {
    if !is_digits(value) {
        return None;
    }
    value.parse::<u64>().ok().filter(|count| *count > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(command: &str) -> BashReadFileSource {
        let mut sources = collect_bash_read_file_sources(command);
        assert_eq!(sources.len(), 1, "{command}");
        sources.remove(0)
    }

    #[test]
    fn whole_file_reads_have_no_range() {
        assert_eq!(
            one("cat a.txt"),
            BashReadFileSource {
                file_path: "a.txt".into(),
                ..Default::default()
            }
        );
        assert_eq!(one("cat -n a.txt").file_path, "a.txt");
    }

    #[test]
    fn head_tail_and_sed_keep_their_ranges() {
        let head = one("head -n 5 a");
        assert_eq!((head.start_line, head.end_line), (Some(1), Some(5)));
        assert_eq!(one("head a").end_line, Some(10));
        assert_eq!(one("head -7 a").end_line, Some(7));
        assert_eq!(one("head -n7 a").end_line, Some(7));
        assert_eq!(one("head --lines=3 a").end_line, Some(3));
        assert_eq!(one("tail -3 a").tail_lines, Some(3));
        assert_eq!(one("tail a").tail_lines, Some(10));
        let sed = one("sed -n 2,4p a");
        assert_eq!((sed.start_line, sed.end_line), (Some(2), Some(4)));
        let single = one("sed -n 9p a");
        assert_eq!((single.start_line, single.end_line), (Some(9), Some(9)));
    }

    #[test]
    fn grep_counts_only_when_alone_and_successful() {
        let grep = one("grep -n -A2 foo a.txt");
        assert!(grep.requires_exit_zero);
        assert_eq!(grep.file_path, "a.txt");
        assert!(collect_bash_read_file_sources("grep foo a.txt && cat b").is_empty());
        assert!(collect_bash_read_file_sources("grep -r foo src").is_empty());
        assert!(collect_bash_read_file_sources("grep foo 'a*.txt'").is_empty());
        assert!(collect_bash_read_file_sources("grep foo").is_empty());
    }

    #[test]
    fn a_leading_cd_moves_the_root_of_relative_paths() {
        let sources = collect_bash_read_file_sources(
            "cd /w/repo && sed -n '1,45p' src/lib.rs && echo \"=== b ===\" && sed -n 9p /abs/b.rs",
        );
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].directory.as_deref(), Some("/w/repo"));
        assert_eq!(sources[0].file_path, "src/lib.rs");
        assert_eq!(
            (sources[0].start_line, sources[0].end_line),
            (Some(1), Some(45))
        );
        assert_eq!(sources[1].file_path, "/abs/b.rs");
        // cd 后面只有一条 grep 时仍算单独一条
        let grep = one("cd /w && grep -n foo a.txt");
        assert_eq!(grep.directory.as_deref(), Some("/w"));
        assert!(grep.requires_exit_zero);
        for command in [
            "cd /w; cat a",
            "cd /w || cat a",
            "cd - && cat a",
            "cd ~/w && cat a",
            "cd -P /w && cat a",
            "cd && cat a",
            "cd /w",
            "cd /w && echo hi",
            "cd /w && cd x && cat a",
            "cat a && cd /w && cat b",
            "cd /w && cat a | head",
        ] {
            assert!(
                collect_bash_read_file_sources(command).is_empty(),
                "{command}"
            );
        }
    }

    #[test]
    fn unrelated_commands_disable_the_backfill() {
        for command in [
            "ls",
            "cat a | wc",
            "cat a > b",
            "cat a b",
            "cat -",
            "head -n x a",
            "sed -i 2p a",
            "sed 2p a",
            "sed -n 2d a",
            "rm a",
        ] {
            assert!(
                collect_bash_read_file_sources(command).is_empty(),
                "{command}"
            );
        }
    }

    #[test]
    fn simple_companions_are_ignored_in_lists() {
        let sources = collect_bash_read_file_sources("echo hi; cat a; true");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].file_path, "a");
        assert!(collect_bash_read_file_sources("echo hi").is_empty());
        assert!(collect_bash_read_file_sources("echoes hi; cat a").is_empty());
    }

    #[test]
    fn selection_follows_the_source_shape() {
        let text = "a\nb\nc\n";
        let whole = BashReadFileSource {
            file_path: "f".into(),
            ..Default::default()
        };
        assert_eq!(
            select_read_content(text, &whole),
            Some(SelectedReadContent {
                content: text.into(),
                offset: None,
                limit: None
            })
        );
        let tail = BashReadFileSource {
            file_path: "f".into(),
            tail_lines: Some(2),
            ..Default::default()
        };
        assert_eq!(
            select_read_content(text, &tail),
            Some(SelectedReadContent {
                content: "b\nc".into(),
                offset: Some(2),
                limit: Some(2)
            })
        );
        let range = BashReadFileSource {
            file_path: "f".into(),
            start_line: Some(2),
            end_line: Some(9),
            ..Default::default()
        };
        assert_eq!(
            select_read_content(text, &range),
            Some(SelectedReadContent {
                content: "b\nc\n".into(),
                offset: Some(2),
                limit: Some(8)
            })
        );
        let past = BashReadFileSource {
            file_path: "f".into(),
            start_line: Some(9),
            ..Default::default()
        };
        assert_eq!(select_read_content(text, &past), None);
        assert_eq!(select_read_content("", &tail), None);
    }

    #[test]
    fn stale_hint_lists_at_most_five_paths() {
        let paths: Vec<String> = (0..7).map(|index| format!("/w/{index}.txt")).collect();
        let hint = format_stale_hint(&paths, Path::new("/w"));
        assert_eq!(
            hint,
            "[This command modified 7 files you've previously read: 0.txt, 1.txt, 2.txt, 3.txt, 4.txt and 2 more. Call Read before editing.]"
        );
        let single = format_stale_hint(&["/w".to_string()], Path::new("/w"));
        assert_eq!(
            single,
            "[This command modified 1 file you've previously read: /w. Call Read before editing.]"
        );
    }

    #[test]
    fn write_markers_need_word_boundaries() {
        for command in [
            "cargo fmt",
            "npm run format",
            "pnpm format",
            "eslint --fix .",
            "black a.py",
            "x --write",
        ] {
            assert!(write_command_markers().is_match(command), "{command}");
        }
        for command in ["cargo build", "blackbox a", "ls -la"] {
            assert!(!write_command_markers().is_match(command), "{command}");
        }
    }
}
