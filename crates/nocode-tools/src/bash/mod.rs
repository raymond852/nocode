//! Bash 工具。对应原 `handlers/bash*.ts` 与 `adapters/src/exec/`。
//!
//! 分层和原版一致：`parser` 与 `readonly` 判定只读，`semantics` 判定退出码语义，`exec` 负责
//! 进程生命周期，`output` 把结果写成模型内容，`read_hints` 维护 read-file-state。

mod cwd;
mod exec;
mod git_safety;
mod output;
pub mod parser;
mod process_tree;
mod read_hints;
pub mod readonly;
mod semantics;
mod shell;
mod snapshot;

use std::sync::OnceLock;

use async_trait::async_trait;
use serde_json::{json, Value};

pub use semantics::is_runtime_read_only_bash_command;

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};
use crate::required_str;
use crate::traits::{
    normalize_semantic_bool, normalize_semantic_number, PermissionKind, Tool, UnknownKeys,
};
use exec::{run_bash, ExecRequest, ExecStatus, LifecycleMode, RunOutcome};
use output::{format_model_content, to_bash_output, BackgroundInfo, BashOutput};

const DEFAULT_BASH_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_BASH_MAX_TIMEOUT_MS: u64 = 600_000;
const DEFAULT_BASH_MAX_OUTPUT_LENGTH: usize = 30_000;
const MAX_BASH_MAX_OUTPUT_LENGTH: usize = 150_000;
const MAX_MODEL_BYTES: usize = 30_000;

const BASH_DESCRIPTION_FIELD_PROMPT: &str = r#"Clear, concise description of what this command does in active voice. Never use words like "complex" or "risk" in the description - just describe what it does.

Say what the command does in plain words: do not echo the command's text, its flags, or file paths - the user reads this description, often without seeing the command.

For simple commands (git, npm, standard CLI tools), keep it brief (5-10 words):
- ls → "List files in current directory"
- git status → "Show working tree status"
- npm install → "Install package dependencies"

For commands that are harder to parse at a glance (piped commands, obscure flags, etc.), add enough context to clarify what it does:
- find . -name "*.tmp" -exec rm {} \; → "Find and delete all .tmp files recursively"
- git reset --hard origin/main → "Discard all local changes and match remote main"
- curl -s url | jq '.data[]' → "Fetch JSON from URL and extract data array elements""#;

/// 前台命令的超时策略（毫秒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BashTimeoutPolicy {
    pub default_timeout_ms: u64,
    pub max_timeout_ms: u64,
}

/// 等价 `Number.parseInt(value, 10)`：跳过前导空白，取最长的整数前缀。
fn parse_int_prefix(value: &str) -> Option<i64> {
    let trimmed = value.trim_start();
    let (negative, rest) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let parsed = digits.parse::<i64>().ok()?;
    Some(if negative { -parsed } else { parsed })
}

fn parse_positive_timeout(value: Option<&str>) -> Option<u64> {
    let value = value.filter(|value| !value.trim().is_empty())?;
    parse_int_prefix(value)
        .filter(|parsed| *parsed > 0)
        .map(|parsed| parsed as u64)
}

fn resolve_bash_timeout_policy(default: Option<&str>, max: Option<&str>) -> BashTimeoutPolicy {
    let default_timeout_ms = parse_positive_timeout(default).unwrap_or(DEFAULT_BASH_TIMEOUT_MS);
    let max_timeout_ms = parse_positive_timeout(max)
        .unwrap_or(DEFAULT_BASH_MAX_TIMEOUT_MS)
        .max(default_timeout_ms);
    BashTimeoutPolicy {
        default_timeout_ms,
        max_timeout_ms,
    }
}

fn resolve_bash_timeout_ms(input: Option<f64>, policy: BashTimeoutPolicy) -> f64 {
    let requested = input.filter(|value| *value != 0.0 && !value.is_nan());
    requested
        .unwrap_or(policy.default_timeout_ms as f64)
        .min(policy.max_timeout_ms as f64)
}

fn timeout_policy() -> BashTimeoutPolicy {
    static POLICY: OnceLock<BashTimeoutPolicy> = OnceLock::new();
    *POLICY.get_or_init(|| {
        resolve_bash_timeout_policy(
            std::env::var("BASH_DEFAULT_TIMEOUT_MS").ok().as_deref(),
            std::env::var("BASH_MAX_TIMEOUT_MS").ok().as_deref(),
        )
    })
}

/// 内联输出字节上限。变量未设置时用默认值，设了但非法时也是默认值，上限 150000。
fn resolve_bash_max_output_length(configured: Option<&str>) -> usize {
    let Some(configured) = configured else {
        return DEFAULT_BASH_MAX_OUTPUT_LENGTH;
    };
    match parse_int_prefix(configured).filter(|_| !configured.trim().is_empty()) {
        Some(parsed) if parsed > 0 => (parsed as usize).min(MAX_BASH_MAX_OUTPUT_LENGTH),
        _ => DEFAULT_BASH_MAX_OUTPUT_LENGTH,
    }
}

fn bash_max_output_length() -> usize {
    static LENGTH: OnceLock<usize> = OnceLock::new();
    *LENGTH.get_or_init(|| {
        resolve_bash_max_output_length(std::env::var("BASH_MAX_OUTPUT_LENGTH").ok().as_deref())
    })
}

fn bash_provider_description(policy: BashTimeoutPolicy) -> String {
    [
        "Executes a bash command and returns its output.".to_string(),
        String::new(),
        "- Working directory persists between calls, but prefer absolute paths — `cd` in a compound command can trigger a permission prompt. Shell state (env vars, functions) does not persist; the shell is initialized from the user's profile.".to_string(),
        "- IMPORTANT: Avoid using this tool to run `find`, `grep`, `cat`, `head`, `tail`, `sed`, `awk`, or `echo` commands, unless explicitly instructed or after you have verified that a dedicated tool cannot accomplish your task. Instead, use the appropriate dedicated tool as this will provide a much better experience for the user.".to_string(),
        "- Command output is displayed to you, not reliably to the user.".to_string(),
        format!(
            "- `timeout` is in milliseconds: default {}, max {} for a foreground command.",
            policy.default_timeout_ms, policy.max_timeout_ms
        ),
        "- `run_in_background` runs the command detached: it keeps running across turns and re-invokes you when it exits. No `&` needed.".to_string(),
        String::new(),
        "# Git".to_string(),
        "- Interactive flags (`-i`, e.g. `git rebase -i`, `git add -i`) are not supported in this environment.".to_string(),
        "- Use the `gh` CLI for GitHub operations (PRs, issues, API).".to_string(),
        "- Commit or push only when the user asks. If on the default branch, branch first.".to_string(),
    ]
    .join("\n")
}

/// 超时后能转后台的命令：`sleep` 就是要等，转后台没有意义。
fn is_auto_background_eligible(command: &str, run_in_background: bool) -> bool {
    let command = command.trim();
    !run_in_background && !command.is_empty() && command.split_whitespace().next() != Some("sleep")
}

fn string_field<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

pub struct BashTool;

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "Bash"
    }

    fn description(&self) -> &str {
        static DESCRIPTION: OnceLock<String> = OnceLock::new();
        DESCRIPTION.get_or_init(|| bash_provider_description(timeout_policy()))
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The command to execute"},
                "timeout": {
                    "type": "number",
                    "description": format!(
                        "Optional timeout in milliseconds (max {} for a foreground command)",
                        timeout_policy().max_timeout_ms
                    )
                },
                "description": {"type": "string", "description": BASH_DESCRIPTION_FIELD_PROMPT},
                "run_in_background": {
                    "type": "boolean",
                    "description": "Set to true to run this command in the background."
                },
                "dangerouslyDisableSandbox": {
                    "type": "boolean",
                    "description": "Set this to true to dangerously override sandbox mode and run commands without sandboxing."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    /// 原版是 `.strict()`：多余的参数报给模型。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Reject
    }

    fn permission(&self) -> PermissionKind {
        PermissionKind::Execute
    }

    fn permission_for(&self, input: &Value) -> PermissionKind {
        match string_field(input, "command") {
            Some(command) if is_runtime_read_only_bash_command(command, None) => {
                PermissionKind::ReadOnly
            }
            _ => PermissionKind::Execute,
        }
    }

    fn permission_in_context(&self, input: &Value, ctx: &ToolContext) -> PermissionKind {
        match string_field(input, "command") {
            Some(command) if is_runtime_read_only_bash_command(command, Some(&ctx.cwd())) => {
                PermissionKind::ReadOnly
            }
            _ => PermissionKind::Execute,
        }
    }

    /// 免审批的只读命令也串行：`cd` 这类状态变化靠 cwd 捕获写回。
    fn concurrency_safe(&self, _input: &Value) -> bool {
        false
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::artifact(bash_max_output_length(), MAX_MODEL_BYTES)
            .tail()
            .compact_sizes()
    }

    fn normalize_input(&self, mut input: Value) -> Value {
        normalize_semantic_number(&mut input, "timeout");
        normalize_semantic_bool(&mut input, "run_in_background");
        normalize_semantic_bool(&mut input, "dangerouslyDisableSandbox");
        input
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let command = match required_str(input, "command") {
            Ok(command) => command,
            Err(message) => return ToolOutcome::err(message),
        };
        if command.trim().is_empty() {
            return ToolOutcome::ok("");
        }

        let run_in_background = input
            .get("run_in_background")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let timeout_ms = resolve_bash_timeout_ms(
            input.get("timeout").and_then(Value::as_f64),
            timeout_policy(),
        );
        let eligible_for_auto_background = is_auto_background_eligible(&command, run_in_background);
        let mode = if run_in_background {
            LifecycleMode::Explicit
        } else if eligible_for_auto_background {
            LifecycleMode::AutoOnTimeout
        } else {
            LifecycleMode::Plain
        };
        // 命令开始时的目录：命令里的 `cd` 会在结算时改掉 ctx 的 cwd
        let cwd = ctx.cwd();
        let request = ExecRequest {
            command: command.clone(),
            description: string_field(input, "description")
                .unwrap_or_default()
                .to_string(),
            cwd: cwd.clone(),
            timeout_ms,
            mode,
            capture_cwd: !run_in_background,
            inline_limit: bash_max_output_length(),
        };

        match run_bash(request, ctx).await {
            RunOutcome::Backgrounded {
                task_id,
                output_path,
            } => {
                // 自动转后台只在超时计时器到点时发生，这里记录的就是触发它的超时
                let timed_out_after_ms =
                    (eligible_for_auto_background && timeout_ms > 0.0).then_some(timeout_ms);
                format_model_content(&BashOutput {
                    background: Some(BackgroundInfo {
                        task_id,
                        output_path,
                        timed_out_after_ms,
                    }),
                    ..Default::default()
                })
            }
            RunOutcome::Foreground(result) => {
                let decision = cwd::decide_cwd_policy(
                    result.status == ExecStatus::Completed,
                    result.exit_code,
                    result.resolved_cwd.as_deref(),
                    ctx.workspace(),
                    ctx.subagent_scope,
                );
                if let Some(next) = decision.next_working_directory {
                    ctx.set_cwd(next);
                }
                let mut output =
                    to_bash_output(&result, &command, decision.stderr_suffix.as_deref());
                read_hints::apply_read_file_state_effects(
                    &command,
                    ctx,
                    &cwd,
                    &mut output,
                    &result,
                );
                format_model_content(&output)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::format_compact_bytes;
    use crate::read_state::ReadFileEntry;
    use crate::tasks::{TaskSnapshot, TaskStatus};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tempfile::{tempdir, TempDir};
    use tokio_util::sync::CancellationToken;

    fn sandbox() -> (TempDir, ToolContext) {
        let dir = tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        (dir, ToolContext::new(root))
    }

    async fn run(ctx: &ToolContext, command: &str) -> ToolOutcome {
        BashTool.execute(&json!({ "command": command }), ctx).await
    }

    fn process_alive(pid: i32) -> bool {
        // SAFETY: 信号 0 只做存在性检查。
        unsafe { libc::kill(pid, 0) == 0 }
    }

    async fn read_pid(path: &Path) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "没等到 pid 文件");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn assert_process_gone(pid: i32) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while process_alive(pid) {
            assert!(Instant::now() < deadline, "进程 {pid} 还活着");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_for_terminal(ctx: &ToolContext, task_id: &str) -> TaskSnapshot {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let task = ctx.tasks.get(task_id).expect("task");
            if !task.status.is_active() {
                return task;
            }
            assert!(Instant::now() < deadline, "任务没结束: {task:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn background_task_id(output: &str) -> String {
        let start = output.find("exec_").expect("task id");
        output[start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect()
    }

    #[tokio::test]
    async fn long_commands_report_their_output_tail_while_running() {
        let (_dir, ctx) = sandbox();
        let reports = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = {
            let reports = reports.clone();
            crate::ProgressSink::new(move |progress| reports.lock().unwrap().push(progress))
        };
        // 输出文件按调用 id 命名：别的测试用的 id 结束时会删掉同名文件
        let ctx = ctx.for_call(uuid::Uuid::new_v4().to_string()).with_progress(sink);
        let out = run(&ctx, "echo first; sleep 3.4; echo last").await;
        assert!(out.ok, "{}", out.output);
        let reports = reports.lock().unwrap();
        // 2 秒之后开始，每秒一次：3.4 秒的命令报两次左右
        assert!(!reports.is_empty() && reports.len() <= 3, "{reports:?}");
        let first = &reports[0];
        assert!(first.elapsed_ms.unwrap() >= 2_000, "{first:?}");
        assert_eq!(first.output_tail.as_deref(), Some("first\n"));
        assert!(first.progress.is_none() && first.total.is_none());
    }

    #[tokio::test]
    async fn quick_commands_report_no_progress() {
        let (_dir, ctx) = sandbox();
        let reports = Arc::new(AtomicUsize::new(0));
        let sink = {
            let reports = reports.clone();
            crate::ProgressSink::new(move |_| {
                reports.fetch_add(1, Ordering::SeqCst);
            })
        };
        let ctx = ctx.for_call(uuid::Uuid::new_v4().to_string()).with_progress(sink);
        assert!(run(&ctx, "echo hi").await.ok);
        assert_eq!(reports.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn stdout_and_stderr_share_one_stream() {
        let (_dir, ctx) = sandbox();
        let out = run(&ctx, "echo out; echo err >&2").await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(out.output, "out\nerr");
    }

    #[tokio::test]
    async fn failures_report_the_exit_code_with_output() {
        let (_dir, ctx) = sandbox();
        let out = run(&ctx, "echo out; echo err >&2; exit 3").await;
        assert!(!out.ok);
        assert_eq!(out.output, "Exit code 3\nout\nerr");
    }

    #[tokio::test]
    async fn grep_without_matches_is_not_a_failure() {
        let (_dir, ctx) = sandbox();
        std::fs::write(ctx.cwd().join("a.txt"), "hello\n").unwrap();
        let out = run(&ctx, "grep missing a.txt").await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(out.output, "");
    }

    #[tokio::test]
    async fn empty_commands_do_nothing() {
        let (_dir, ctx) = sandbox();
        let out = run(&ctx, "   ").await;
        assert!(out.ok);
        assert_eq!(out.output, "");
    }

    #[tokio::test]
    async fn missing_command_is_a_tool_error() {
        let (_dir, ctx) = sandbox();
        let out = BashTool.execute(&json!({}), &ctx).await;
        assert!(!out.ok);
    }

    #[tokio::test]
    async fn a_missing_working_directory_is_reported_as_spawn_failure() {
        let (dir, ctx) = sandbox();
        let gone = dir.path().join("gone");
        ctx.set_cwd(gone);
        let out = run(&ctx, "echo hi").await;
        assert!(out.ok, "命令没启动不算命令失败");
        assert!(!out.output.contains("hi"), "{}", out.output);
        assert!(!out.output.is_empty());
    }

    #[tokio::test]
    async fn runtime_variables_do_not_reach_the_child() {
        let (_dir, ctx) = sandbox();
        let out = run(
            &ctx,
            "echo \"${OTEL_SERVICE_NAME:-unset}:$GIT_EDITOR:$PYTHONUTF8\"",
        )
        .await;
        assert!(out.output.ends_with("unset:true:1"), "{}", out.output);
    }

    #[tokio::test]
    async fn the_command_ends_when_the_shell_exits_even_with_children_left() {
        let (_dir, ctx) = sandbox();
        let started = Instant::now();
        let out = run(&ctx, "nohup sleep 5 >/dev/null 2>&1 &\necho $!").await;
        assert!(started.elapsed() < Duration::from_secs(3));
        let pid: i32 = out.output.trim().parse().unwrap();
        assert!(process_alive(pid));
        // SAFETY: 测试自己启动的进程。
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    #[tokio::test]
    async fn plain_timeouts_kill_the_whole_tree() {
        let (_dir, ctx) = sandbox();
        let pid_file = ctx.cwd().join("pid");
        let command = format!("sleep 30 & echo $! > {}\nwait", pid_file.display());
        let input = json!({"command": format!("sleep 0; {command}"), "timeout": 300});
        // 首个词是 sleep 的命令不转后台
        let out = BashTool.execute(&input, &ctx).await;
        assert!(out.ok, "{}", out.output);
        assert!(
            out.output.contains("Command timed out after 300ms"),
            "{}",
            out.output
        );
        assert!(
            out.output
                .contains("<error>Command was aborted before completion</error>"),
            "{}",
            out.output
        );
        assert_process_gone(read_pid(&pid_file).await).await;
    }

    #[tokio::test]
    async fn slow_commands_move_to_the_background_on_timeout() {
        let (_dir, ctx) = sandbox();
        let input = json!({
            "command": "echo begin; sleep 0.6; echo finished",
            "timeout": 100,
            "description": "Wait a moment"
        });
        let out = BashTool.execute(&input, &ctx).await;
        assert!(out.ok);
        assert!(
            out.output
                .contains("did not complete within its 1s timeout"),
            "{}",
            out.output
        );
        let task_id = background_task_id(&out.output);
        assert_eq!(
            ctx.tasks.get(&task_id).unwrap().description,
            "Wait a moment"
        );

        let task = wait_for_terminal(&ctx, &task_id).await;
        assert_eq!(task.status, TaskStatus::Completed);
        assert_eq!(task.exit_code, Some(0));
        let log = std::fs::read_to_string(task.output_file.unwrap()).unwrap();
        assert_eq!(log, "begin\nfinished\n");
    }

    #[tokio::test]
    async fn turn_cancellation_leaves_backgrounded_commands_running() {
        let (_dir, ctx) = sandbox();
        let cancel = CancellationToken::new();
        let turn = ctx.for_turn(cancel.clone(), None);
        let out = BashTool
            .execute(
                &json!({"command": "sleep 0.3; echo survived", "run_in_background": true}),
                &turn,
            )
            .await;
        cancel.cancel();
        let task = wait_for_terminal(&ctx, &background_task_id(&out.output)).await;
        assert_eq!(task.status, TaskStatus::Completed);
        assert_eq!(
            std::fs::read_to_string(task.output_file.unwrap()).unwrap(),
            "survived\n"
        );
    }

    #[tokio::test]
    async fn background_failures_reach_the_registry() {
        let (_dir, ctx) = sandbox();
        let input = json!({"command": "echo nope; exit 4", "run_in_background": true});
        let out = BashTool.execute(&input, &ctx.for_call("call-7")).await;
        assert!(
            out.output
                .starts_with("Command running in background with ID: exec_"),
            "{}",
            out.output
        );
        let task = wait_for_terminal(&ctx, &background_task_id(&out.output)).await;
        assert_eq!(task.status, TaskStatus::Failed);
        assert_eq!(task.exit_code, Some(4));
        assert_eq!(task.tool_use_id.as_deref(), Some("call-7"));
        assert_eq!(task.command.as_deref(), Some("echo nope; exit 4"));
        let notifications = ctx.tasks.drain_notifications(None);
        assert_eq!(notifications.len(), 1);
    }

    #[tokio::test]
    async fn stopping_a_task_kills_its_tree() {
        let (_dir, ctx) = sandbox();
        let pid_file = ctx.cwd().join("pid");
        let command = format!("sleep 30 & echo $! > {}\nwait", pid_file.display());
        let out = BashTool
            .execute(
                &json!({"command": command, "run_in_background": true}),
                &ctx,
            )
            .await;
        let task_id = background_task_id(&out.output);
        let pid = read_pid(&pid_file).await;
        ctx.tasks.stop_by(&task_id, None).unwrap();
        let task = wait_for_terminal(&ctx, &task_id).await;
        assert_eq!(task.status, TaskStatus::Killed);
        assert_eq!(task.exit_code, Some(137));
        assert_process_gone(pid).await;
    }

    #[tokio::test]
    async fn cancellation_kills_the_tree() {
        let (_dir, ctx) = sandbox();
        let cancel = CancellationToken::new();
        let turn = ctx.for_turn(cancel.clone(), None);
        let pid_file = ctx.cwd().join("pid");
        let command = format!("sleep 30 & echo $! > {}\nwait", pid_file.display());
        let tool_call = {
            let turn = turn.clone();
            tokio::spawn(async move {
                BashTool
                    .execute(&json!({ "command": command }), &turn)
                    .await
            })
        };
        let pid = read_pid(&pid_file).await;
        cancel.cancel();
        let out = tool_call.await.unwrap();
        assert!(out.output.contains("Execution cancelled"), "{}", out.output);
        assert!(
            out.output.contains("Command was aborted before completion"),
            "{}",
            out.output
        );
        assert_process_gone(pid).await;
    }

    #[tokio::test]
    async fn dropping_the_tool_future_kills_the_tree() {
        let (_dir, ctx) = sandbox();
        let pid_file = ctx.cwd().join("pid");
        let command = format!("sleep 30 & echo $! > {}\nwait", pid_file.display());
        let input = json!({ "command": command });
        {
            let call = BashTool.execute(&input, &ctx);
            let drop_after = tokio::time::timeout(Duration::from_millis(400), call);
            assert!(drop_after.await.is_err());
        }
        assert_process_gone(read_pid(&pid_file).await).await;
    }

    #[tokio::test]
    async fn already_cancelled_calls_never_spawn() {
        let (_dir, ctx) = sandbox();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let marker = ctx.cwd().join("ran");
        let turn = ctx.for_turn(cancel, None);
        let out = run(&turn, &format!("touch {}", marker.display())).await;
        assert!(
            out.output.contains("Execution cancelled before spawn"),
            "{}",
            out.output
        );
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn cd_inside_the_workspace_persists() {
        let (_dir, ctx) = sandbox();
        let root = ctx.cwd();
        let out = run(&ctx, "mkdir -p a/b && cd a/b").await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(ctx.cwd(), root.join("a/b"));
        assert_eq!(
            run(&ctx, "pwd -P").await.output,
            root.join("a/b").display().to_string()
        );
    }

    #[tokio::test]
    async fn cd_outside_the_workspace_resets_with_a_notice() {
        let (_dir, ctx) = sandbox();
        let root = ctx.cwd();
        let out = run(&ctx, "cd /").await;
        assert_eq!(
            out.output,
            format!("Shell cwd was reset to {}", root.display())
        );
        assert_eq!(ctx.cwd(), root);
    }

    #[tokio::test]
    async fn failed_commands_keep_the_previous_directory() {
        let (_dir, ctx) = sandbox();
        let root = ctx.cwd();
        run(&ctx, "mkdir sub; cd sub; false").await;
        assert_eq!(ctx.cwd(), root);
    }

    #[tokio::test]
    async fn subagents_do_not_persist_their_directory() {
        let (_dir, ctx) = sandbox();
        let child = ctx.isolated();
        let root = child.cwd();
        run(&child, "mkdir sub && cd sub").await;
        assert_eq!(child.cwd(), root);
    }

    #[tokio::test]
    async fn explicit_background_does_not_capture_the_directory() {
        let (_dir, ctx) = sandbox();
        let root = ctx.cwd();
        let input = json!({"command": "mkdir sub && cd sub", "run_in_background": true});
        let out = BashTool.execute(&input, &ctx).await;
        wait_for_terminal(&ctx, &background_task_id(&out.output)).await;
        assert_eq!(ctx.cwd(), root);
    }

    #[tokio::test]
    async fn oversized_output_stays_on_disk() {
        let (_dir, ctx) = sandbox();
        let out = run(&ctx, "head -c 200000 /dev/zero | tr '\\0' a").await;
        assert!(out.ok);
        assert!(
            out.output.starts_with("<persisted-output>"),
            "{}",
            &out.output[..200]
        );
        assert!(
            out.output.contains(&format_compact_bytes(200_000)),
            "{}",
            &out.output[..200]
        );
        let path = PathBuf::from(out.artifact_path.clone().expect("artifact"));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 200_000);
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("-stdout.log"));
    }

    #[tokio::test]
    async fn small_output_leaves_no_file_behind() {
        let (_dir, ctx) = sandbox();
        let call = ctx.for_call("small-output-probe");
        run(&call, "echo tiny").await;
        let leftovers: Vec<PathBuf> = std::fs::read_dir(std::env::temp_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("nocode-bash-")
            })
            .flat_map(|entry| walkdir::WalkDir::new(entry.path()).into_iter().flatten())
            .map(|entry| entry.path().to_path_buf())
            .filter(|path| path.ends_with("small-output-probe-stdout.log"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[tokio::test]
    async fn long_failures_keep_both_ends_without_persisting() {
        let (_dir, ctx) = sandbox();
        let out = run(&ctx, "seq 1 40000; exit 2").await;
        assert!(!out.ok);
        assert!(out.bounded);
        assert!(out.artifact_path.is_none());
        assert!(
            out.output.starts_with("Exit code 2\n1\n2\n"),
            "{}",
            &out.output[..40]
        );
    }

    fn remember_read(ctx: &ToolContext, path: &Path, mtime_ms: u64) {
        ctx.session().read_files.lock().unwrap().set(ReadFileEntry {
            schema_version: crate::read_state::READ_FILE_STATE_SCHEMA_VERSION,
            tool: Some("Read".into()),
            path: path.to_string_lossy().into_owned(),
            content: "old".into(),
            offset: None,
            limit: None,
            is_partial_view: false,
            read_at_ms: 1,
            revision_id: "rev".into(),
            mtime_ms,
            size_bytes: 3,
        });
    }

    #[tokio::test]
    async fn formatters_that_touch_read_files_produce_a_hint() {
        let (_dir, ctx) = sandbox();
        let path = ctx.cwd().join("a.txt");
        std::fs::write(&path, "old").unwrap();
        remember_read(&ctx, &path, 1);
        let out = run(
            &ctx,
            &format!("sleep 0.02; echo new > {}; true --fix", path.display()),
        )
        .await;
        assert_eq!(
            out.output,
            "[This command modified 1 file you've previously read: a.txt. Call Read before editing.]"
        );
    }

    #[tokio::test]
    async fn read_commands_backfill_the_read_state() {
        let (_dir, ctx) = sandbox();
        let path = ctx.cwd().join("a.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        assert_eq!(run(&ctx, "cat a.txt").await.output, "one\ntwo");
        let session = ctx.session();
        let state = session.read_files.lock().unwrap();
        let entry = state.get(&path).expect("回填");
        assert_eq!(entry.tool, None);
        assert_eq!(entry.content, "one\ntwo\n");
        assert!(entry.is_strict_full_read());
    }

    #[tokio::test]
    async fn a_cd_prefixed_read_lets_edit_run_without_a_read() {
        let (_dir, ctx) = sandbox();
        let root = ctx.cwd();
        std::fs::create_dir(root.join("sub")).unwrap();
        let path = root.join("sub/a.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        std::fs::write(root.join("a.txt"), "top\n").unwrap();
        // cd 失败时后面的 cat 没跑，什么都不记
        run(&ctx, "cd missing && cat a.txt").await;
        assert!(ctx
            .session()
            .read_files
            .lock()
            .unwrap()
            .get(&root.join("a.txt"))
            .is_none());

        let out = run(&ctx, "cd sub && sed -n '1,2p' a.txt").await;
        assert_eq!(out.output, "one\ntwo");
        // cwd 已经跟着 cd 走了，回填仍按命令开始时的目录解析
        assert_eq!(ctx.cwd(), root.join("sub"));
        {
            let session = ctx.session();
            let state = session.read_files.lock().unwrap();
            let entry = state.get(&path).expect("回填");
            assert_eq!((entry.offset, entry.limit), (Some(1), Some(2)));
        }
        let edit = crate::edit::EditTool
            .execute(
                &json!({"file_path": path, "old_string": "two", "new_string": "2"}),
                &ctx,
            )
            .await;
        assert!(edit.ok, "{}", edit.output);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n2\nthree\n");
    }

    #[tokio::test]
    async fn failed_or_truncated_reads_are_not_backfilled() {
        let (_dir, ctx) = sandbox();
        let path = ctx.cwd().join("a.txt");
        std::fs::write(&path, "one\n").unwrap();
        let big = ctx.cwd().join("big.txt");
        std::fs::write(&big, "x".repeat(40_000)).unwrap();
        run(&ctx, "grep missing a.txt").await;
        run(&ctx, "cat big.txt").await;
        let session = ctx.session();
        let state = session.read_files.lock().unwrap();
        assert!(state.get(&path).is_none());
        assert!(state.get(&big).is_none());
    }

    #[test]
    fn read_only_classification_drives_the_permission() {
        let tool = BashTool;
        assert_eq!(
            tool.permission_for(&json!({"command": "ls -la"})),
            PermissionKind::ReadOnly
        );
        assert_eq!(
            tool.permission_for(&json!({"command": "rm -rf a"})),
            PermissionKind::Execute
        );
        assert_eq!(
            tool.permission_for(&json!({"command": ""})),
            PermissionKind::Execute
        );
        assert_eq!(tool.permission_for(&json!({})), PermissionKind::Execute);
        assert!(!tool.concurrency_safe(&json!({"command": "ls"})));
    }

    #[test]
    fn git_reads_need_a_trusted_repository() {
        let (_dir, ctx) = sandbox();
        let root = ctx.cwd();
        let input = json!({"command": "git status"});
        assert_eq!(BashTool.permission_for(&input), PermissionKind::ReadOnly);
        // 工作目录看起来是裸仓库：配置和 hooks 由目录内容决定
        std::fs::create_dir_all(root.join("objects")).unwrap();
        std::fs::create_dir_all(root.join("refs")).unwrap();
        std::fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(
            BashTool.permission_in_context(&input, &ctx),
            PermissionKind::Execute
        );
        assert_eq!(
            BashTool.permission_in_context(&json!({"command": "ls"}), &ctx),
            PermissionKind::ReadOnly
        );
    }

    #[test]
    fn inputs_are_normalized_before_validation() {
        let normalized = BashTool.normalize_input(json!({
            "command": "ls",
            "timeout": "5000",
            "run_in_background": "yes"
        }));
        assert_eq!(normalized["timeout"], json!(5000));
        assert_eq!(normalized["run_in_background"], json!(true));
    }

    #[test]
    fn the_schema_uses_the_original_contract() {
        let schema = BashTool.input_schema();
        let properties = schema["properties"].as_object().unwrap();
        for field in [
            "command",
            "timeout",
            "description",
            "run_in_background",
            "dangerouslyDisableSandbox",
        ] {
            assert!(properties.contains_key(field), "{field}");
        }
        assert_eq!(schema["required"], json!(["command"]));
        assert_eq!(schema["additionalProperties"], json!(false));
        assert!(BashTool
            .description()
            .contains("default 120000, max 600000"));
    }

    #[test]
    fn timeouts_follow_the_policy() {
        let policy = resolve_bash_timeout_policy(None, None);
        assert_eq!(
            policy,
            BashTimeoutPolicy {
                default_timeout_ms: 120_000,
                max_timeout_ms: 600_000
            }
        );
        assert_eq!(resolve_bash_timeout_ms(None, policy), 120_000.0);
        assert_eq!(resolve_bash_timeout_ms(Some(0.0), policy), 120_000.0);
        assert_eq!(resolve_bash_timeout_ms(Some(1_500.5), policy), 1_500.5);
        assert_eq!(
            resolve_bash_timeout_ms(Some(9_000_000.0), policy),
            600_000.0
        );
        assert_eq!(resolve_bash_timeout_ms(Some(-5.0), policy), -5.0);

        let custom = resolve_bash_timeout_policy(Some("900000"), Some("1000"));
        assert_eq!(
            custom,
            BashTimeoutPolicy {
                default_timeout_ms: 900_000,
                max_timeout_ms: 900_000
            }
        );
        let invalid = resolve_bash_timeout_policy(Some(" "), Some("abc"));
        assert_eq!(invalid, policy);
        assert_eq!(
            resolve_bash_timeout_policy(Some("-5"), Some("700000x")).max_timeout_ms,
            700_000
        );
    }

    #[test]
    fn output_limits_follow_the_environment() {
        assert_eq!(resolve_bash_max_output_length(None), 30_000);
        assert_eq!(resolve_bash_max_output_length(Some("  ")), 30_000);
        assert_eq!(resolve_bash_max_output_length(Some("abc")), 30_000);
        assert_eq!(resolve_bash_max_output_length(Some("-1")), 30_000);
        assert_eq!(resolve_bash_max_output_length(Some("5000")), 5_000);
        assert_eq!(resolve_bash_max_output_length(Some("9999999")), 150_000);
    }

    #[test]
    fn sleep_is_never_moved_to_the_background() {
        assert!(is_auto_background_eligible("ls", false));
        assert!(is_auto_background_eligible("sleepy", false));
        assert!(!is_auto_background_eligible("sleep 5", false));
        assert!(!is_auto_background_eligible("  sleep\t5", false));
        assert!(!is_auto_background_eligible("ls", true));
        assert!(!is_auto_background_eligible("  ", false));
    }
}
