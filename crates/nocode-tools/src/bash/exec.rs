//! Bash 的执行层：准备输出文件、起进程、监督生命周期。对应原
//! `node-execution-adapter-{run,lifecycle,process,results}.ts` 与 `bash-file-output.ts`。
//!
//! 子进程的 stdout/stderr 直接写同一个文件，不经过本进程，所以输出再大也不占内存，转后台
//! 时也没有管道要交接。监督任务独立于工具调用运行：工具的 future 被丢弃时靠令牌通知它杀
//! 进程树，转后台后它继续跑到命令结束，把终态写回任务登记簿。

use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::sync::{oneshot, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::cwd::{posix_cwd_capture_command, read_captured_cwd};
use super::process_tree::terminate_process_tree;
use super::shell::{
    build_execution_env, current_process_env, resolve_execution_shell, shell_env_overlay,
    ExecutionEnv,
};
use super::snapshot::{apply_snapshot_source, disable_zsh_extended_glob, get_or_create_snapshot};
use crate::context::ToolContext;
use crate::read_state::now_ms;
use crate::tasks::{TaskCompletion, TaskControl, TaskSnapshot, TaskStatus, TASK_TYPE_BASH};

const OUTPUT_WATCH_INTERVAL: Duration = Duration::from_secs(5);
/// 前台命令跑满这么久才开始报进度，之后每隔一段报一次输出末尾（原版 `DEFAULT_PROGRESS_*`）。
const PROGRESS_THRESHOLD: Duration = Duration::from_millis(2_000);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(1_000);
const PROGRESS_TAIL_BYTES: u64 = 4 * 1024;
const OUTPUT_FILE_MODE: u32 = 0o600;
const BASH_RUNTIME_OUTPUT_LIMIT_BYTES: u64 = 5 * 1024 * 1024 * 1024;
const BASH_TEMP_DIRECTORY_PREFIX: &str = "nocode-bash-";
/// 子 agent 的后台命令不能比父任务活得更久，这是运行时长上限。
const SUBAGENT_BACKGROUND_BASH_MAX: Duration = Duration::from_millis(3_600_000);
/// 被信号终止后合成的退出码：超时走 SIGTERM，其余按 SIGKILL。
const EXIT_CODE_TIMED_OUT: i32 = 143;
const EXIT_CODE_KILLED: i32 = 137;
const MS_PER_SECOND: f64 = 1_000.0;
const MS_PER_MINUTE: f64 = 60.0 * MS_PER_SECOND;
const MS_PER_HOUR: f64 = 60.0 * MS_PER_MINUTE;

/// 临时目录不可用、需要退回存储根的 errno。Windows 没有 EROFS/EDQUOT，
/// 换成等价的 Win32 错误码（raw_os_error 在 Windows 上返回的是 Win32 码）。
#[cfg(unix)]
const BASH_TEMP_UNAVAILABLE_CODES: [i32; 7] = [
    libc::EACCES,
    libc::EPERM,
    libc::EROFS,
    libc::ENOENT,
    libc::ENOTDIR,
    libc::ENOSPC,
    libc::EDQUOT,
];

#[cfg(windows)]
const BASH_TEMP_UNAVAILABLE_CODES: [i32; 5] = [
    2,   // ERROR_FILE_NOT_FOUND（ENOENT）
    3,   // ERROR_PATH_NOT_FOUND（ENOTDIR）
    5,   // ERROR_ACCESS_DENIED（EACCES/EPERM）
    19,  // ERROR_WRITE_PROTECT（EROFS）
    112, // ERROR_DISK_FULL（ENOSPC）
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecStatus {
    Completed,
    Failed,
    TimedOut,
    Cancelled,
    SpawnError,
}

/// 命令的后台生命周期。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleMode {
    /// 超时就杀。
    Plain,
    /// 超时转后台。
    AutoOnTimeout,
    /// 起来就转后台。
    Explicit,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamResult {
    pub text: String,
    pub bytes: u64,
    pub truncated: bool,
    pub artifact_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    pub status: ExecStatus,
    pub exit_code: Option<i32>,
    pub stdout: StreamResult,
    pub timed_out: bool,
    pub cancelled: bool,
    pub error: Option<String>,
    pub resolved_cwd: Option<PathBuf>,
    pub started_at_ms: u64,
}

#[derive(Debug, Clone)]
pub struct ExecRequest {
    pub command: String,
    pub description: String,
    pub cwd: PathBuf,
    pub timeout_ms: f64,
    pub mode: LifecycleMode,
    pub capture_cwd: bool,
    pub inline_limit: usize,
}

#[derive(Debug)]
pub enum RunOutcome {
    Foreground(ExecResult),
    Backgrounded {
        task_id: String,
        output_path: PathBuf,
    },
}

fn stopped_result(
    status: ExecStatus,
    message: impl Into<String>,
    started_at_ms: u64,
) -> ExecResult {
    ExecResult {
        status,
        exit_code: None,
        stdout: StreamResult::default(),
        timed_out: false,
        cancelled: status == ExecStatus::Cancelled,
        error: Some(message.into()),
        resolved_cwd: None,
        started_at_ms,
    }
}

fn cancelled_before_spawn(started_at_ms: u64) -> RunOutcome {
    RunOutcome::Foreground(stopped_result(
        ExecStatus::Cancelled,
        "Execution cancelled before spawn",
        started_at_ms,
    ))
}

/// 跑一条命令，直到前台结束或转入后台。
pub async fn run_bash(mut request: ExecRequest, ctx: &ToolContext) -> RunOutcome {
    let started_at_ms = now_ms();
    if request.mode == LifecycleMode::AutoOnTimeout && request.timeout_ms <= 0.0 {
        request.mode = LifecycleMode::Plain;
    }
    if ctx.cancel.is_cancelled() {
        return cancelled_before_spawn(started_at_ms);
    }
    let (file, handle) = match prepare_output_file(ctx) {
        Ok(prepared) => prepared,
        Err(error) => {
            return RunOutcome::Foreground(stopped_result(
                ExecStatus::SpawnError,
                error.to_string(),
                started_at_ms,
            ));
        }
    };

    // shell 快照创建是异步的，用户可能在等待期间取消
    let prepared = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => None,
        prepared = prepare_child_spawn(&request, ctx) => Some(prepared),
    };
    let Some(prepared) = prepared else {
        file.discard();
        return cancelled_before_spawn(started_at_ms);
    };

    let cwd_file = prepared.cwd_file.clone();
    let child = match spawn_child(prepared, &request.cwd, handle) {
        Ok(child) => child,
        Err(error) => {
            file.discard();
            return RunOutcome::Foreground(stopped_result(
                ExecStatus::SpawnError,
                error.to_string(),
                started_at_ms,
            ));
        }
    };

    let (reply, outcome) = oneshot::channel();
    let foreground_cancel = ctx.cancel.child_token();
    // tool_batch 取消时直接丢弃工具的 future，这里要让监督任务知道
    let cancel_on_drop = foreground_cancel.clone().drop_guard();
    let supervisor = Supervisor {
        pid: child.id().map_or(0, |pid| pid as i32),
        child,
        request,
        ctx: ctx.clone(),
        file,
        cwd_file,
        started_at_ms,
        foreground_cancel,
        reply: Some(reply),
        stop: Arc::default(),
        task_id: None,
    };
    tokio::spawn(supervisor.run());

    let result = outcome.await;
    cancel_on_drop.disarm();
    result.unwrap_or_else(|_| {
        RunOutcome::Foreground(stopped_result(
            ExecStatus::SpawnError,
            "Bash supervisor stopped before the command settled",
            started_at_ms,
        ))
    })
}

/// 子进程写、这里读的输出文件。
struct BashFileOutput {
    path: PathBuf,
    created: bool,
}

impl BashFileOutput {
    fn prepare(path: PathBuf) -> io::Result<(Self, File)> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let existed = match fs::symlink_metadata(&path) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        {
            options.mode(OUTPUT_FILE_MODE).custom_flags(libc::O_NOFOLLOW);
        }
        let handle = options.open(&path)?;
        Ok((
            Self {
                path,
                created: !existed,
            },
            handle,
        ))
    }

    /// 清理失败不能覆盖取消或 spawn 的真实结果，也不能删除原有文件。
    fn discard(&self) {
        if self.created {
            let _ = fs::remove_file(&self.path);
        }
    }

    fn result(&self, max_bytes: usize) -> StreamResult {
        read_bash_output(&self.path, max_bytes).unwrap_or_else(|error| StreamResult {
            text: format!(
                "<bash output unavailable: output file {} could not be read ({}).>",
                self.path.display(),
                error_code(&error)
            ),
            ..Default::default()
        })
    }

    fn size(&self) -> Option<u64> {
        fs::metadata(&self.path).ok().map(|info| info.len())
    }

    /// 输出末尾不超过 `max_bytes` 的部分；从多字节字符中间切开时丢掉半个字符。
    fn tail(&self, max_bytes: u64) -> io::Result<String> {
        let mut file = File::open(&self.path)?;
        let size = file.metadata()?.len();
        file.seek(SeekFrom::Start(size.saturating_sub(max_bytes)))?;
        let mut buffer = Vec::new();
        file.take(max_bytes).read_to_end(&mut buffer)?;
        let start = if size > max_bytes {
            buffer
                .iter()
                .position(|byte| (byte & 0b1100_0000) != 0b1000_0000)
                .unwrap_or(buffer.len())
        } else {
            0
        };
        Ok(String::from_utf8_lossy(&buffer[start..]).into_owned())
    }
}

fn read_bash_output(path: &Path, max_bytes: usize) -> io::Result<StreamResult> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut buffer = vec![0; size.min(max_bytes as u64) as usize];
    file.seek(SeekFrom::Start(0))?;
    let mut read = 0;
    while read < buffer.len() {
        match file.read(&mut buffer[read..])? {
            0 => break,
            count => read += count,
        }
    }
    buffer.truncate(read);
    Ok(StreamResult {
        text: String::from_utf8_lossy(&buffer).into_owned(),
        bytes: size,
        truncated: size > read as u64,
        artifact_path: Some(path.to_path_buf()),
    })
}

fn error_code(error: &io::Error) -> String {
    let code = match error.raw_os_error() {
        Some(libc::ENOENT) => "ENOENT",
        Some(libc::EACCES) => "EACCES",
        Some(libc::EPERM) => "EPERM",
        Some(libc::EISDIR) => "EISDIR",
        Some(libc::EMFILE) => "EMFILE",
        Some(libc::EIO) => "EIO",
        _ => "unknown",
    };
    code.to_string()
}

fn sanitize_path_segment(value: &str) -> String {
    let segment: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    if segment.is_empty() {
        "unknown".to_string()
    } else {
        segment
    }
}

#[cfg(unix)]
fn make_temp_directory() -> io::Result<PathBuf> {
    let template = std::env::temp_dir().join(format!("{BASH_TEMP_DIRECTORY_PREFIX}XXXXXX"));
    let template = CString::new(template.as_os_str().as_bytes())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let raw = template.into_raw();
    // SAFETY: raw 来自 CString::into_raw，mkdtemp 只在原地改写末尾的 X。
    let created = unsafe { libc::mkdtemp(raw) };
    let failure = created.is_null().then(io::Error::last_os_error);
    // SAFETY: raw 是上面 into_raw 交出的指针，长度没有变化。
    let path = unsafe { CString::from_raw(raw) };
    match failure {
        Some(error) => Err(error),
        None => Ok(PathBuf::from(OsStr::from_bytes(path.as_bytes()))),
    }
}

/// Windows 没有 mkdtemp：用 UUID 后缀建目录，极小概率撞名时重试几次。
#[cfg(windows)]
fn make_temp_directory() -> io::Result<PathBuf> {
    let base = std::env::temp_dir();
    for _ in 0..8 {
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let candidate = base.join(format!("{BASH_TEMP_DIRECTORY_PREFIX}{suffix}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique temporary directory",
    ))
}

/// 每个进程一个临时根，权限 0700。创建失败不缓存，下一次调用重试。
fn bash_temp_root() -> io::Result<PathBuf> {
    static ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);
    let mut root = ROOT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(path) = root.as_ref() {
        return Ok(path.clone());
    }
    let path = make_temp_directory()?;
    *root = Some(path.clone());
    Ok(path)
}

/// 优先隔离到系统临时目录（搜索数据目录会把正在写入的输出再次读回），不可用时退回存储根。
fn prepare_output_file(ctx: &ToolContext) -> io::Result<(BashFileOutput, File)> {
    let session = sanitize_path_segment(ctx.session_id.as_deref().unwrap_or("unknown-session"));
    let call_id = ctx
        .tool_call_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let relative =
        Path::new(&session).join(format!("{}-stdout.log", sanitize_path_segment(&call_id)));
    match bash_temp_root().and_then(|root| BashFileOutput::prepare(root.join(&relative))) {
        Ok(prepared) => Ok(prepared),
        Err(error)
            if error
                .raw_os_error()
                .is_some_and(|code| BASH_TEMP_UNAVAILABLE_CODES.contains(&code)) =>
        {
            BashFileOutput::prepare(ctx.storage_path("cli/exec").join(&relative))
        }
        Err(error) => Err(error),
    }
}

struct PreparedSpawn {
    shell: String,
    args: Vec<String>,
    env: ExecutionEnv,
    cwd_file: Option<PathBuf>,
}

/// `ctx.storage_dir` 为 None 时不碰用户配置：没有快照，也不走登录 shell。
async fn prepare_child_spawn(request: &ExecRequest, ctx: &ToolContext) -> PreparedSpawn {
    let mut env = build_execution_env(current_process_env());
    env.extend(nocode_providers::network::subprocess_env(&ctx.network));
    let shell = resolve_execution_shell(&env);
    shell_env_overlay(&shell, &mut env);

    let use_user_shell_init = shell.posix_bash && ctx.storage_dir.is_some();
    let snapshot = if use_user_shell_init {
        get_or_create_snapshot(&ctx.storage_path("cli/exec"), &shell.path, &env).await
    } else {
        None
    };
    let command = disable_zsh_extended_glob(&request.command, &shell.path);
    let body = apply_snapshot_source(&command, snapshot.as_deref());

    let cwd_file = request
        .capture_cwd
        .then(|| std::env::temp_dir().join(format!("nocode-{}-cwd", Uuid::new_v4())));
    let script = match &cwd_file {
        Some(path) => posix_cwd_capture_command(&body, path),
        None => body,
    };

    let mut args = vec!["-c".to_string()];
    if use_user_shell_init && snapshot.is_none() {
        args.push("-l".to_string());
    }
    args.push(script);
    PreparedSpawn {
        shell: shell.path,
        args,
        env,
        cwd_file,
    }
}

/// 子进程自成进程组，stdout 和 stderr 共用一个文件描述。Command 在这里结束生命周期，
/// 本进程持有的写端随之关闭。
fn spawn_child(prepared: PreparedSpawn, cwd: &Path, handle: File) -> io::Result<Child> {
    let mut command = std::process::Command::new(&prepared.shell);
    command
        .args(&prepared.args)
        .current_dir(cwd)
        .env_clear()
        .envs(&prepared.env)
        .stdin(Stdio::null())
        .stdout(Stdio::from(handle.try_clone()?))
        .stderr(Stdio::from(handle));
    #[cfg(unix)]
    {
        // 子进程自成进程组，树级终止时能整组回收。
        command.process_group(0);
    }
    // Windows 不需要进程组：process_tree 的 taskkill /T 按父子关系整树终止。
    // 也别给它开控制台窗口，GUI 壳下每个命令都会闪一个黑框。
    crate::process::hide_console_window(&mut command);
    Command::from(command).spawn()
}

struct BashTaskControl {
    stop: Arc<Notify>,
}

impl TaskControl for BashTaskControl {
    fn stop(&self) {
        self.stop.notify_one();
    }
}

/// 监督任务被运行时销毁时（进程退出）不能把进程树留下。
struct KillTreeOnDrop {
    pid: i32,
    armed: bool,
}

impl Drop for KillTreeOnDrop {
    fn drop(&mut self) {
        if self.armed {
            terminate_process_tree(self.pid);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    Timeout,
    Cancelled,
    OutputLimit,
}

enum Ended {
    Exited(ExitStatus),
    Stopped(StopReason),
    WaitFailed(io::Error),
}

struct Supervisor {
    child: Child,
    pid: i32,
    request: ExecRequest,
    ctx: ToolContext,
    file: BashFileOutput,
    cwd_file: Option<PathBuf>,
    started_at_ms: u64,
    foreground_cancel: CancellationToken,
    reply: Option<oneshot::Sender<RunOutcome>>,
    stop: Arc<Notify>,
    task_id: Option<String>,
}

impl Supervisor {
    async fn run(mut self) {
        let mut tree_guard = KillTreeOnDrop {
            pid: self.pid,
            armed: true,
        };
        let ended = self.watch().await;
        tree_guard.armed = false;
        if matches!(ended, Ended::Stopped(_)) {
            terminate_process_tree(self.pid);
        }
        let result = self.settle(ended);
        match self.task_id.take() {
            Some(task_id) => self.finish_task(&task_id, &result),
            None => {
                if let Some(reply) = self.reply.take() {
                    let _ = reply.send(RunOutcome::Foreground(result));
                }
            }
        }
    }

    async fn watch(&mut self) -> Ended {
        // 没登记 task 前取消仍算前台取消，不能把一个没人知道 id 的后台任务留下
        if self.request.mode == LifecycleMode::Explicit && !self.foreground_cancel.is_cancelled() {
            self.commit_background();
        }
        let has_deadline =
            self.request.mode != LifecycleMode::Explicit && self.request.timeout_ms > 0.0;
        let deadline = tokio::time::sleep(duration_from_ms(self.request.timeout_ms));
        tokio::pin!(deadline);
        let runtime_cap = tokio::time::sleep(SUBAGENT_BACKGROUND_BASH_MAX);
        tokio::pin!(runtime_cap);
        let mut limit_watch = tokio::time::interval_at(
            Instant::now() + OUTPUT_WATCH_INTERVAL,
            OUTPUT_WATCH_INTERVAL,
        );
        let mut progress_tick =
            tokio::time::interval_at(Instant::now() + PROGRESS_THRESHOLD, PROGRESS_INTERVAL);
        let reports_progress = self.ctx.progress.is_some();
        let stop = Arc::clone(&self.stop);
        let foreground_cancel = self.foreground_cancel.clone();

        loop {
            let backgrounded = self.task_id.is_some();
            tokio::select! {
                biased;
                status = self.child.wait() => {
                    return match status {
                        Ok(status) => Ended::Exited(status),
                        Err(error) => Ended::WaitFailed(error),
                    };
                }
                _ = foreground_cancel.cancelled(), if !backgrounded => {
                    return Ended::Stopped(StopReason::Cancelled);
                }
                _ = stop.notified(), if backgrounded => {
                    return Ended::Stopped(StopReason::Cancelled);
                }
                _ = &mut deadline, if !backgrounded && has_deadline => {
                    if self.request.mode != LifecycleMode::AutoOnTimeout {
                        return Ended::Stopped(StopReason::Timeout);
                    }
                    self.commit_background();
                }
                _ = &mut runtime_cap, if backgrounded && self.ctx.subagent_scope => {
                    return Ended::Stopped(StopReason::Cancelled);
                }
                _ = limit_watch.tick() => {
                    if self.file.size().is_some_and(|size| size > BASH_RUNTIME_OUTPUT_LIMIT_BYTES) {
                        return Ended::Stopped(StopReason::OutputLimit);
                    }
                }
                // 转后台后卡片已经收起，不再报
                _ = progress_tick.tick(), if reports_progress && !backgrounded => {
                    self.report_progress();
                }
            }
        }
    }

    fn report_progress(&self) {
        let Ok(tail) = self.file.tail(PROGRESS_TAIL_BYTES) else {
            return;
        };
        self.ctx.report_progress(crate::context::ToolProgress {
            elapsed_ms: Some(now_ms().saturating_sub(self.started_at_ms)),
            output_tail: Some(tail),
            ..Default::default()
        });
    }

    /// 先原子提交状态再回复调用方：之后父回合的取消不再影响这个进程。
    fn commit_background(&mut self) {
        let task_id = format!("exec_{}", Uuid::new_v4());
        let mut snapshot =
            TaskSnapshot::new(&task_id, TASK_TYPE_BASH, self.request.description.clone());
        snapshot.command = Some(self.request.command.clone());
        snapshot.output_file = Some(self.file.path.clone());
        snapshot.session_id = self.ctx.session_id.clone();
        snapshot.tool_use_id = self.ctx.tool_call_id.clone();
        snapshot.started_at_ms = self.started_at_ms;
        let control = BashTaskControl {
            stop: Arc::clone(&self.stop),
        };
        self.ctx.tasks.register(snapshot, Some(Arc::new(control)));
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(RunOutcome::Backgrounded {
                task_id: task_id.clone(),
                output_path: self.file.path.clone(),
            });
        }
        self.task_id = Some(task_id);
    }

    fn settle(&mut self, ended: Ended) -> ExecResult {
        let (exit_code, reason, wait_error) = match ended {
            Ended::Exited(status) => (status.code(), None, None),
            Ended::Stopped(reason) => {
                let code = if reason == StopReason::Timeout {
                    EXIT_CODE_TIMED_OUT
                } else {
                    EXIT_CODE_KILLED
                };
                (Some(code), Some(reason), None)
            }
            Ended::WaitFailed(error) => (None, None, Some(error)),
        };

        let output_limit = reason == Some(StopReason::OutputLimit);
        let mut stream = self.file.result(self.request.inline_limit);
        if self.task_id.is_none() {
            let keep_artifact = stream.truncated && !output_limit;
            if !keep_artifact {
                // 清理只是 best-effort；结果仍按前台契约隐藏冗余路径
                let _ = fs::remove_file(&self.file.path);
                stream.artifact_path = None;
            }
        }
        // 仅对空输出且非零退出做文件系统诊断，不把正常无输出命令误报为丢失
        if stream.text.is_empty()
            && exit_code.is_some_and(|code| code != 0 && code != EXIT_CODE_KILLED)
        {
            if let Some(diagnostic) = diagnose_lost_output(&self.file.path) {
                stream.text = diagnostic;
            }
        }

        let timed_out = reason == Some(StopReason::Timeout);
        let cancelled = reason == Some(StopReason::Cancelled) || output_limit;
        let status = if wait_error.is_some() {
            ExecStatus::SpawnError
        } else if timed_out {
            ExecStatus::TimedOut
        } else if cancelled {
            ExecStatus::Cancelled
        } else if exit_code == Some(0) {
            ExecStatus::Completed
        } else {
            ExecStatus::Failed
        };
        let error = if let Some(error) = wait_error {
            Some(error.to_string())
        } else if output_limit {
            Some("Command killed: output file exceeded 5GB".to_string())
        } else if timed_out {
            Some(format!(
                "Command timed out after {}",
                format_timeout_duration(self.request.timeout_ms)
            ))
        } else if cancelled {
            Some("Execution cancelled".to_string())
        } else {
            None
        };

        let resolved_cwd = self.cwd_file.take().and_then(|path| {
            if status == ExecStatus::Completed {
                read_captured_cwd(&path)
            } else {
                let _ = fs::remove_file(&path);
                None
            }
        });

        ExecResult {
            status,
            exit_code,
            stdout: stream,
            timed_out,
            cancelled,
            error,
            resolved_cwd,
            started_at_ms: self.started_at_ms,
        }
    }

    fn finish_task(&self, task_id: &str, result: &ExecResult) {
        let status = match result.status {
            ExecStatus::Completed => TaskStatus::Completed,
            ExecStatus::Failed | ExecStatus::SpawnError => TaskStatus::Failed,
            ExecStatus::TimedOut | ExecStatus::Cancelled => TaskStatus::Killed,
        };
        let mut completion = TaskCompletion::new(status);
        completion.exit_code = result.exit_code;
        completion.error = result.error.clone();
        self.ctx.tasks.finish(task_id, completion);
    }
}

fn duration_from_ms(ms: f64) -> Duration {
    Duration::try_from_secs_f64(ms / 1000.0).unwrap_or(Duration::ZERO)
}

fn lost_output_message(
    directory: &Path,
    available_mb: u128,
    files: u128,
    free_files: u128,
) -> Option<String> {
    let directory = directory.display();
    const RECOVERY_HINT: &str = "Free up space on this filesystem.";
    if available_mb < 10 {
        return Some(format!(
            "Command output was lost: the temp filesystem at {directory} is full ({available_mb}MB free). The child process's stdout/stderr writes failed with ENOSPC. {RECOVERY_HINT}"
        ));
    }
    if files > 0 && free_files < 1000 {
        return Some(format!(
            "Command output was lost: the temp filesystem at {directory} is out of inodes ({free_files} free). The child process's stdout/stderr writes failed with ENOSPC. {RECOVERY_HINT}"
        ));
    }
    None
}

#[cfg(unix)]
fn diagnose_lost_output(output_path: &Path) -> Option<String> {
    let directory = output_path.parent()?;
    let path = CString::new(directory.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs 是纯数据结构，全零是合法的初值。
    let mut info: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: path 以 NUL 结尾，info 指向可写的 statvfs。
    if unsafe { libc::statvfs(path.as_ptr(), &mut info) } != 0 {
        return None;
    }
    let available_mb = u128::from(info.f_bavail) * u128::from(info.f_frsize) / (1024 * 1024);
    lost_output_message(
        directory,
        available_mb,
        u128::from(info.f_files),
        u128::from(info.f_ffree),
    )
}

/// Windows 没有 statvfs：不做磁盘余量诊断，只保留上层的通用报错。
#[cfg(windows)]
fn diagnose_lost_output(_output_path: &Path) -> Option<String> {
    None
}

/// `1500ms`、`2s`、`1.5m`、`2h`：整数不带小数，其余保留一位。
pub fn format_timeout_duration(timeout_ms: f64) -> String {
    if !timeout_ms.is_finite() || timeout_ms < MS_PER_SECOND {
        return format!("{}ms", timeout_ms.round().max(0.0) as i64);
    }
    if timeout_ms < MS_PER_MINUTE {
        return format!("{}s", format_unit_value(timeout_ms / MS_PER_SECOND));
    }
    if timeout_ms < MS_PER_HOUR {
        return format!("{}m", format_unit_value(timeout_ms / MS_PER_MINUTE));
    }
    format!("{}h", format_unit_value(timeout_ms / MS_PER_HOUR))
}

fn format_unit_value(value: f64) -> String {
    if value.fract() == 0.0 {
        return format!("{value}");
    }
    let fixed = format!("{value:.1}");
    fixed
        .strip_suffix(".0")
        .map_or(fixed.clone(), str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    #[test]
    fn output_files_are_private_and_refuse_symlinks() {
        let root = tempdir().unwrap();
        let path = root.path().join("nested/dir/out.log");
        let (file, _handle) = BashFileOutput::prepare(path.clone()).unwrap();
        assert!(file.created);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let target = root.path().join("target");
        fs::write(&target, "x").unwrap();
        let link = root.path().join("link.log");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(BashFileOutput::prepare(link).is_err());
    }

    #[test]
    fn the_tail_drops_a_split_character() {
        let root = tempdir().unwrap();
        let path = root.path().join("out.log");
        let (file, _handle) = BashFileOutput::prepare(path.clone()).unwrap();
        fs::write(&path, "ab你好").unwrap();
        // 末尾 4 字节从「你」的中间开始
        assert_eq!(file.tail(4).unwrap(), "好");
        assert_eq!(file.tail(64).unwrap(), "ab你好");
    }

    #[test]
    fn discard_keeps_preexisting_files() {
        let root = tempdir().unwrap();
        let path = root.path().join("out.log");
        fs::write(&path, "before").unwrap();
        let (file, _handle) = BashFileOutput::prepare(path.clone()).unwrap();
        assert!(!file.created);
        file.discard();
        assert_eq!(fs::read_to_string(&path).unwrap(), "before");

        let fresh = root.path().join("fresh.log");
        let (created, _handle) = BashFileOutput::prepare(fresh.clone()).unwrap();
        created.discard();
        assert!(!fresh.exists());
    }

    #[test]
    fn results_read_the_head_and_report_the_full_size() {
        let root = tempdir().unwrap();
        let path = root.path().join("out.log");
        let (file, _handle) = BashFileOutput::prepare(path.clone()).unwrap();
        fs::write(&path, "0123456789").unwrap();
        let head = file.result(4);
        assert_eq!(head.text, "0123");
        assert_eq!(head.bytes, 10);
        assert!(head.truncated);
        assert_eq!(head.artifact_path, Some(path.clone()));
        assert!(!file.result(100).truncated);
    }

    #[test]
    fn a_missing_output_file_is_reported_inline() {
        let root = tempdir().unwrap();
        let path = root.path().join("out.log");
        let (file, _handle) = BashFileOutput::prepare(path.clone()).unwrap();
        fs::remove_file(&path).unwrap();
        let result = file.result(10);
        assert_eq!(
            result.text,
            format!(
                "<bash output unavailable: output file {} could not be read (ENOENT).>",
                path.display()
            )
        );
        assert_eq!(result.bytes, 0);
    }

    #[test]
    fn path_segments_are_sanitized() {
        assert_eq!(sanitize_path_segment("a/b c.d-e_f"), "a_b_c.d-e_f");
        assert_eq!(sanitize_path_segment(""), "unknown");
        assert_eq!(sanitize_path_segment(&"x".repeat(200)).len(), 120);
    }

    #[test]
    fn temp_directories_are_private() {
        let path = make_temp_directory().unwrap();
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(BASH_TEMP_DIRECTORY_PREFIX));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::remove_dir(path).unwrap();
    }

    #[test]
    fn lost_output_is_only_reported_on_a_full_filesystem() {
        let dir = Path::new("/t");
        assert_eq!(
            lost_output_message(dir, 3, 100, 100).as_deref(),
            Some("Command output was lost: the temp filesystem at /t is full (3MB free). The child process's stdout/stderr writes failed with ENOSPC. Free up space on this filesystem.")
        );
        assert_eq!(
            lost_output_message(dir, 100, 5000, 999).as_deref(),
            Some("Command output was lost: the temp filesystem at /t is out of inodes (999 free). The child process's stdout/stderr writes failed with ENOSPC. Free up space on this filesystem.")
        );
        assert_eq!(lost_output_message(dir, 100, 0, 0), None);
        assert_eq!(lost_output_message(dir, 100, 5000, 2000), None);
    }

    #[test]
    fn timeout_durations_read_naturally() {
        assert_eq!(format_timeout_duration(250.0), "250ms");
        assert_eq!(format_timeout_duration(1_000.0), "1s");
        assert_eq!(format_timeout_duration(1_500.0), "1.5s");
        assert_eq!(format_timeout_duration(120_000.0), "2m");
        assert_eq!(format_timeout_duration(90_000.0), "1.5m");
        assert_eq!(format_timeout_duration(3_600_000.0), "1h");
        assert_eq!(format_timeout_duration(59_990.0), "60s");
    }
}
