//! Bash 命令的语义判定。对应原 `bash-semantics.ts`。
//!
//! 退出码语义决定结果算不算错误：`grep` 没匹配时退出 1，但这是正常结果。

use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;

use super::git_safety::{
    analysis_contains_git_and_directory_change, analysis_contains_git_command,
    is_git_runtime_context_unsafe,
};
use super::parser::{analyze_bash_command, is_permission_safe};
use super::readonly::{evaluate_bash_readonly_policy, has_known_bash_write_option};

const SEMANTIC_NO_MATCH_COMMANDS: [&str; 4] = ["egrep", "fgrep", "grep", "rg"];

/// 命令是否只读。`cwd` 给定时还会检查 git 运行环境是否可信。
pub fn is_runtime_read_only_bash_command(command: &str, cwd: Option<&Path>) -> bool {
    let analysis = analyze_bash_command(command);
    if !is_permission_safe(&analysis) || analysis.commands.is_empty() {
        return false;
    }
    if analysis_contains_git_and_directory_change(&analysis.commands) {
        return false;
    }
    if analysis_contains_git_command(&analysis.commands) && is_git_runtime_context_unsafe(cwd) {
        return false;
    }
    analysis.commands.iter().all(|part| {
        !has_known_bash_write_option(part) && evaluate_bash_readonly_policy(part) == Some(true)
    })
}

/// 退出 1 但不算失败的命令。只看决定退出码的最后一条命令：不能因为命令行前面出现过
/// rg/grep，就把后续 test/exit 的 1 误判成 No matches found。
pub fn semantic_non_error_exit(command: &str, exit_code: i32) -> Option<&'static str> {
    if exit_code != 1 {
        return None;
    }
    let analysis = analyze_bash_command(command);
    if analysis.has_parse_errors || analysis.has_unsupported_syntax {
        return None;
    }
    let status_command = analysis.commands.last()?;
    let name = if status_command.name == "git" {
        match git_semantic_subcommand_name(&status_command.argv) {
            Some("grep") => "grep",
            Some("diff") => "diff",
            _ => status_command.name.as_str(),
        }
    } else {
        status_command.name.as_str()
    };
    match name {
        name if SEMANTIC_NO_MATCH_COMMANDS.contains(&name) => Some("No matches found"),
        "find" => Some("Some directories were inaccessible"),
        "diff" => Some("Files differ"),
        "test" | "[" => Some("Condition is false"),
        _ => None,
    }
}

fn git_semantic_subcommand_name(argv: &[String]) -> Option<&str> {
    let mut index = 1;
    while let Some(arg) = argv.get(index) {
        if arg.starts_with('-') {
            index += if arg == "-C" || arg == "-c" { 2 } else { 1 };
            continue;
        }
        return Some(arg);
    }
    None
}

/// 去掉内部的 `<claude-code-hint/>` 行：这些内容不应成为模型可见的 stdout。
pub fn strip_hint_lines(stdout: &str) -> String {
    static HINT_LINE: OnceLock<Regex> = OnceLock::new();
    static BLANK_RUN: OnceLock<Regex> = OnceLock::new();
    if !stdout.contains("<claude-code-hint") {
        return stdout.to_string();
    }
    let hint = HINT_LINE.get_or_init(|| {
        Regex::new(r"(?mR)^[ \t]*<claude-code-hint\s+[^>]*?\s*/>[ \t]*$").expect("静态正则合法")
    });
    let blank = BLANK_RUN.get_or_init(|| Regex::new(r"\n{3,}").expect("静态正则合法"));
    let stripped = hint.replace_all(stdout, "");
    blank.replace_all(&stripped, "\n\n").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_classification_covers_pipelines_and_lists() {
        for command in [
            "ls -la | head -5",
            "git status && git log --oneline -3",
            "cat a; wc -l b",
            "cd src && ls",
        ] {
            assert!(
                is_runtime_read_only_bash_command(command, None),
                "{command}"
            );
        }
        for command in [
            "",
            "   ",
            "rm a",
            "ls && rm a",
            "cat a > b",
            "cd src && git status",
            "ls $HOME",
            "ls &",
            "if true; then ls; fi",
            "echo 'open",
        ] {
            assert!(
                !is_runtime_read_only_bash_command(command, None),
                "{command}"
            );
        }
    }

    #[test]
    fn untrusted_git_context_blocks_git_only() {
        let root = tempfile::tempdir().unwrap();
        let gone = root.path().join("gone");
        assert!(!is_runtime_read_only_bash_command(
            "git status",
            Some(&gone)
        ));
        assert!(is_runtime_read_only_bash_command("ls", Some(&gone)));
    }

    #[test]
    fn exit_one_semantics_follow_the_last_command() {
        assert_eq!(
            semantic_non_error_exit("grep x f", 1),
            Some("No matches found")
        );
        assert_eq!(
            semantic_non_error_exit("ls | rg x", 1),
            Some("No matches found")
        );
        assert_eq!(
            semantic_non_error_exit("find . -name x", 1),
            Some("Some directories were inaccessible")
        );
        assert_eq!(semantic_non_error_exit("diff a b", 1), Some("Files differ"));
        assert_eq!(
            semantic_non_error_exit("test -f a", 1),
            Some("Condition is false")
        );
        assert_eq!(
            semantic_non_error_exit("[ -f a ]", 1),
            Some("Condition is false")
        );
        assert_eq!(
            semantic_non_error_exit("git diff --exit-code", 1),
            Some("Files differ")
        );
        assert_eq!(
            semantic_non_error_exit("git -C sub grep x", 1),
            Some("No matches found")
        );
        assert_eq!(semantic_non_error_exit("git status", 1), None);
        assert_eq!(semantic_non_error_exit("grep x f && false", 1), None);
        assert_eq!(semantic_non_error_exit("grep x f", 2), None);
        assert_eq!(
            semantic_non_error_exit("if true; then grep x f; fi", 1),
            None
        );
    }

    #[test]
    fn hint_lines_disappear_without_touching_other_text() {
        assert_eq!(strip_hint_lines("plain"), "plain");
        let text = "a\n  <claude-code-hint kind=\"x\" />\n\n\nb";
        assert_eq!(strip_hint_lines(text), "a\n\nb");
        assert_eq!(
            strip_hint_lines("a <claude-code-hint x /> b"),
            "a <claude-code-hint x /> b"
        );
    }
}
