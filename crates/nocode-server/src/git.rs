//! Git 面板接口：状态、差异、暂存、提交、推送、分支、AI 提交信息。
//!
//! 全部调用 `git` 命令行，行为与用户自己在终端里一致。工作区走白名单校验；
//! `GIT_TERMINAL_PROMPT=0` 让需要凭据的操作直接失败，不挂起。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use nocode_providers::{CompletionRequest, ContentBlock, Message, Role, StreamEvent};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::process::Command;

use crate::workspace_fs::resolve_allowed;
use crate::AppState;

/// 单文件 diff 的展示上限（原版 180K 字符 / 1200 行）。
const MAX_DIFF_CHARS: usize = 180_000;
const MAX_DIFF_LINES: usize = 1200;
/// 未跟踪文件超过这个大小不数行。
const UNTRACKED_COUNT_MAX_BYTES: u64 = 1024 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// 带路径参数的命令前面加的全局选项：路径按字面匹配。否则 `pages/[id].tsx` 是个
/// glob，丢弃它会顺带还原 `pages/i.tsx`、`pages/d.tsx`。不放进 [`run_git`] 统一加：
/// 它会经环境变量传给钩子，按 glob 取文件的 pre-commit 钩子（lint-staged 等）就坏了。
const LITERAL_PATHSPECS: &str = "--literal-pathspecs";
/// 推送是用户显式的操作，pre-push 钩子可能要跑完整套测试，超时放宽到 10 分钟
/// （原版 DEFAULT_GIT_PUSH_TIMEOUT_MS）。
const PUSH_TIMEOUT: Duration = Duration::from_secs(10 * 60);

// 提交信息生成的上限，取自原版 gitCommitMessageGenerator.ts
const MAX_PROMPT_FILES: usize = 20;
const MAX_DIFF_FILES: usize = 8;
const MAX_PROMPT_DIFF_CHARS: usize = 12_000;
const MAX_DIFF_CHARS_PER_FILE: usize = 2_000;
const MAX_COMMIT_MESSAGE_CHARS: usize = 1_000;
const COMMIT_MESSAGE_MAX_TOKENS: u32 = 1024;
const CONVENTIONAL_TYPES: &[&str] = &[
    "feat", "fix", "docs", "style", "refactor", "perf", "test", "build", "ci", "chore", "revert",
];

fn json_ok(value: Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

fn fail(status: StatusCode, message: impl Into<String>) -> Response {
    (status, message.into()).into_response()
}

struct GitOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl GitOutput {
    fn ok(&self) -> bool {
        self.code == Some(0)
    }

    fn error_text(&self) -> String {
        let text = if self.stderr.trim().is_empty() {
            &self.stdout
        } else {
            &self.stderr
        };
        text.trim().to_string()
    }
}

async fn run_git(cwd: &Path, args: &[&str], timeout: Duration) -> Result<GitOutput, String> {
    run_git_env(cwd, args, timeout, &[]).await
}

/// 同 [`run_git`]，另设几个环境变量。
async fn run_git_env(
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
    env: &[(&str, &str)],
) -> Result<GitOutput, String> {
    let mut command = Command::new("git");
    command
        .args(["-c", "core.quotepath=off", "-c", "color.ui=false"])
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .envs(env.iter().copied())
        .kill_on_drop(true);
    nocode_tools::process::hide_console_window_async(&mut command);
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| format!("git {} timed out", args.first().copied().unwrap_or("")))?
        .map_err(|e| format!("failed to run git: {e}"))?;
    Ok(GitOutput {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

async fn git_checked(cwd: &Path, args: &[&str]) -> Result<GitOutput, Response> {
    let output = run_git(cwd, args, GIT_TIMEOUT)
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if output.ok() {
        Ok(output)
    } else {
        Err(fail(StatusCode::UNPROCESSABLE_ENTITY, output.error_text()))
    }
}

fn workspace_of(state: &AppState, raw: Option<&str>) -> Result<PathBuf, Response> {
    let raw = raw.ok_or_else(|| fail(StatusCode::BAD_REQUEST, "workspace required"))?;
    resolve_allowed(state, raw).ok_or_else(|| fail(StatusCode::FORBIDDEN, "workspace not allowed"))
}

/// 一个变更文件。`index` / `worktree` 是 porcelain 的 XY，`.` 表示该侧无变更。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
struct FileChange {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    orig_path: Option<String>,
    index: String,
    worktree: String,
    /// modified | added | deleted | renamed | untracked | conflicted
    kind: &'static str,
    added: u64,
    removed: u64,
}

#[derive(Debug, Default, PartialEq, serde::Serialize)]
struct StatusSummary {
    branch: Option<String>,
    upstream: Option<String>,
    ahead: u64,
    behind: u64,
    files: Vec<FileChange>,
}

fn kind_of(index: &str, worktree: &str) -> &'static str {
    match (index, worktree) {
        (i, w) if i == "R" || w == "R" || i == "C" => "renamed",
        (i, w) if i == "A" || w == "A" => "added",
        (i, w) if i == "D" || w == "D" => "deleted",
        _ => "modified",
    }
}

/// 解析 `git status --porcelain=v2 --branch -z`。
fn parse_status(raw: &str) -> StatusSummary {
    let mut out = StatusSummary::default();
    let mut parts = raw.split('\0');
    while let Some(entry) = parts.next() {
        if let Some(header) = entry.strip_prefix("# ") {
            let (key, value) = header.split_once(' ').unwrap_or((header, ""));
            match key {
                "branch.head" if value != "(detached)" => out.branch = Some(value.to_string()),
                "branch.upstream" => out.upstream = Some(value.to_string()),
                "branch.ab" => {
                    let mut counts = value.split(' ').map(|v| v[1..].parse().unwrap_or(0));
                    out.ahead = counts.next().unwrap_or(0);
                    out.behind = counts.next().unwrap_or(0);
                }
                _ => {}
            }
            continue;
        }
        let mut change =
            |xy: &str, path: &str, orig_path: Option<String>, kind: Option<&'static str>| {
                let (index, worktree) = xy.split_at(1.min(xy.len()));
                out.files.push(FileChange {
                    path: path.to_string(),
                    orig_path,
                    index: index.to_string(),
                    worktree: worktree.to_string(),
                    kind: kind.unwrap_or_else(|| kind_of(index, worktree)),
                    added: 0,
                    removed: 0,
                });
            };
        match entry.split_once(' ') {
            Some(("1", rest)) => {
                let fields: Vec<&str> = rest.splitn(8, ' ').collect();
                if let [xy, .., path] = fields[..] {
                    change(xy, path, None, None);
                }
            }
            Some(("2", rest)) => {
                let fields: Vec<&str> = rest.splitn(9, ' ').collect();
                if let [xy, .., path] = fields[..] {
                    let orig = parts.next().map(str::to_string);
                    change(xy, path, orig, Some("renamed"));
                }
            }
            Some(("u", rest)) => {
                let fields: Vec<&str> = rest.splitn(10, ' ').collect();
                if let [xy, .., path] = fields[..] {
                    change(xy, path, None, Some("conflicted"));
                }
            }
            Some(("?", path)) => change("??", path, None, Some("untracked")),
            _ => {}
        }
    }
    out
}

/// 解析 `git diff --numstat -z`，把增删行数累加到对应文件。
fn apply_numstat(raw: &str, files: &mut [FileChange]) {
    let mut parts = raw.split('\0');
    while let Some(entry) = parts.next() {
        let mut fields = entry.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        // 重命名时路径字段为空，新旧路径跟在后面
        let path = if path.is_empty() {
            let _old = parts.next();
            parts.next().unwrap_or_default()
        } else {
            path
        };
        if let Some(file) = files.iter_mut().find(|f| f.path == path) {
            file.added += added.parse().unwrap_or(0);
            file.removed += removed.parse().unwrap_or(0);
        }
    }
}

/// numstat 不含未跟踪文件：按行数算新增。大文件和二进制不读，保持 0。
fn count_untracked(cwd: &Path, files: &mut [FileChange]) {
    for file in files.iter_mut().filter(|f| f.kind == "untracked") {
        let path = cwd.join(&file.path);
        if std::fs::metadata(&path).is_ok_and(|m| m.len() <= UNTRACKED_COUNT_MAX_BYTES) {
            if let Ok(text) = std::fs::read_to_string(&path) {
                file.added = text.lines().count() as u64;
            }
        }
    }
}

async fn read_status(cwd: &Path) -> Result<Option<StatusSummary>, String> {
    let status = run_git(
        cwd,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
        ],
        GIT_TIMEOUT,
    )
    .await?;
    if !status.ok() {
        return Ok(None);
    }
    let mut summary = parse_status(&status.stdout);
    for args in [
        &["diff", "--numstat", "-z"][..],
        &["diff", "--cached", "--numstat", "-z"][..],
    ] {
        if let Ok(numstat) = run_git(cwd, args, GIT_TIMEOUT).await {
            apply_numstat(&numstat.stdout, &mut summary.files);
        }
    }
    count_untracked(cwd, &mut summary.files);
    Ok(Some(summary))
}

/// GET /api/git/status?workspace=
pub(crate) async fn status(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let cwd = match workspace_of(&state, q.get("workspace").map(String::as_str)) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    match read_status(&cwd).await {
        Ok(Some(summary)) => {
            let config = |key: &'static str| {
                let cwd = cwd.clone();
                async move {
                    run_git(&cwd, &["config", key], GIT_TIMEOUT)
                        .await
                        .ok()
                        .map(|o| o.stdout.trim().to_string())
                        .filter(|v| !v.is_empty())
                }
            };
            // 还没有上游的分支会推到哪个远端，「发布分支」按钮上写出来
            let remote = async {
                match (&summary.upstream, &summary.branch) {
                    (None, Some(branch)) => push_remote(&cwd, branch).await.ok(),
                    _ => None,
                }
            };
            let (name, email, remote) =
                tokio::join!(config("user.name"), config("user.email"), remote);
            let mut value = serde_json::to_value(&summary).unwrap_or(json!({}));
            value["is_repo"] = json!(true);
            value["identity_configured"] = json!(name.is_some() && email.is_some());
            value["push_remote"] = json!(remote);
            json_ok(value)
        }
        Ok(None) => json_ok(json!({"is_repo": false, "files": []})),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// 按原版上限截断。返回文本与是否截断。
fn clip_diff(text: &str) -> (String, bool) {
    let mut end = text.len();
    let mut truncated = false;
    if let Some((position, _)) = text.char_indices().nth(MAX_DIFF_CHARS) {
        end = position;
        truncated = true;
    }
    if let Some((position, _)) = text[..end].match_indices('\n').nth(MAX_DIFF_LINES - 1) {
        end = position + 1;
        truncated = true;
    }
    (text[..end].to_string(), truncated)
}

/// 分支对比的基线：远端默认分支，退回 main / master。
async fn base_ref(cwd: &Path) -> Option<String> {
    if let Ok(head) = run_git(
        cwd,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        GIT_TIMEOUT,
    )
    .await
    {
        if head.ok() {
            return Some(head.stdout.trim().to_string());
        }
    }
    for candidate in ["main", "master"] {
        let exists = run_git(
            cwd,
            &["rev-parse", "--verify", "--quiet", candidate],
            GIT_TIMEOUT,
        )
        .await;
        if exists.is_ok_and(|o| o.ok()) {
            return Some(candidate.to_string());
        }
    }
    None
}

async fn read_diff(cwd: &Path, source: &str, path: &str) -> Result<String, String> {
    let output = match source {
        "staged" => {
            run_git(
                cwd,
                &[LITERAL_PATHSPECS, "diff", "--cached", "--no-ext-diff", "--", path],
                GIT_TIMEOUT,
            )
            .await?
        }
        "untracked" => {
            // 有差异时退出码为 1，属于正常
            run_git(
                cwd,
                &[
                    "diff",
                    "--no-index",
                    "--no-ext-diff",
                    "--",
                    "/dev/null",
                    path,
                ],
                GIT_TIMEOUT,
            )
            .await?
        }
        "branch" => {
            let base = base_ref(cwd).await.ok_or("no base branch")?;
            let merge_base = run_git(cwd, &["merge-base", "HEAD", &base], GIT_TIMEOUT).await?;
            if !merge_base.ok() {
                return Err(merge_base.error_text());
            }
            run_git(
                cwd,
                &[
                    LITERAL_PATHSPECS,
                    "diff",
                    "--no-ext-diff",
                    merge_base.stdout.trim(),
                    "--",
                    path,
                ],
                GIT_TIMEOUT,
            )
            .await?
        }
        _ => {
            run_git(
                cwd,
                &[LITERAL_PATHSPECS, "diff", "--no-ext-diff", "--", path],
                GIT_TIMEOUT,
            )
            .await?
        }
    };
    if matches!(output.code, Some(0 | 1)) {
        Ok(output.stdout)
    } else {
        Err(output.error_text())
    }
}

/// GET /api/git/diff?workspace=&path=&source=unstaged|staged|untracked|branch
pub(crate) async fn diff(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let cwd = match workspace_of(&state, q.get("workspace").map(String::as_str)) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    let Some(path) = q.get("path").filter(|p| !p.is_empty()) else {
        return fail(StatusCode::BAD_REQUEST, "path required");
    };
    if let Err(msg) = check_git_path(&cwd, path) {
        return fail(StatusCode::FORBIDDEN, msg);
    }
    let source = q.get("source").map_or("unstaged", String::as_str);
    match read_diff(&cwd, source, path).await {
        Ok(text) => {
            let (diff, truncated) = clip_diff(&text);
            json_ok(json!({"diff": diff, "truncated": truncated}))
        }
        Err(e) => fail(StatusCode::UNPROCESSABLE_ENTITY, e),
    }
}

/// 解析 `git diff --name-status -z`：重命名、复制的状态后面跟旧路径和新路径。
fn parse_name_status(raw: &str) -> Vec<FileChange> {
    let mut files = Vec::new();
    let mut parts = raw.split('\0').filter(|part| !part.is_empty());
    while let Some(status) = parts.next() {
        let code = status.get(..1).unwrap_or_default();
        let orig_path = matches!(code, "R" | "C")
            .then(|| parts.next().map(str::to_string))
            .flatten();
        let Some(path) = parts.next() else {
            break;
        };
        let kind = match code {
            "A" => "added",
            "D" => "deleted",
            "R" => "renamed",
            "C" => "copied",
            "T" => "typechange",
            "U" => "conflicted",
            _ => "modified",
        };
        files.push(FileChange {
            path: path.to_string(),
            orig_path,
            index: code.to_string(),
            worktree: ".".to_string(),
            kind,
            added: 0,
            removed: 0,
        });
    }
    files
}

/// 「分支」来源的文件列表。
#[derive(Debug, PartialEq, serde::Serialize)]
struct BranchCompare {
    /// 对比的默认分支，界面上写明「相对哪个分支」。
    base: String,
    files: Vec<FileChange>,
}

/// 「分支」来源：从和默认分支的分叉点到工作区，已提交、未提交、未跟踪的改动都列，
/// 和单文件的「分支」diff（[`read_diff`]）是同一个口径，没有上游也能用。
/// 原版只列「上游...HEAD」之间已提交的改动，这里有意不同。
async fn read_compare(cwd: &Path) -> Result<BranchCompare, String> {
    let base = base_ref(cwd).await.ok_or("no base branch")?;
    let merge_base = run_git(cwd, &["merge-base", "HEAD", &base], GIT_TIMEOUT).await?;
    if !merge_base.ok() {
        // 浅克隆找不到分叉点时 git 什么都不说
        let error = merge_base.error_text();
        return Err(if error.is_empty() {
            format!("no merge base with {base}")
        } else {
            error
        });
    }
    let merge_base = merge_base.stdout.trim();
    let names = run_git(
        cwd,
        &["diff", "--name-status", "-z", "-M", merge_base, "--"],
        GIT_TIMEOUT,
    )
    .await?;
    if !names.ok() {
        return Err(names.error_text());
    }
    let mut files = parse_name_status(&names.stdout);
    if let Ok(numstat) = run_git(
        cwd,
        &["diff", "--numstat", "-z", "-M", merge_base, "--"],
        GIT_TIMEOUT,
    )
    .await
    {
        apply_numstat(&numstat.stdout, &mut files);
    }
    let status = run_git(
        cwd,
        &["status", "--porcelain=v2", "-z", "--untracked-files=all"],
        GIT_TIMEOUT,
    )
    .await?;
    if status.ok() {
        let tracked = files.len();
        let untracked = parse_status(&status.stdout).files;
        files.extend(untracked.into_iter().filter(|f| f.kind == "untracked"));
        count_untracked(cwd, &mut files[tracked..]);
    }
    Ok(BranchCompare { base, files })
}

/// GET /api/git/compare?workspace=：「分支」来源的文件列表，口径见 [`read_compare`]。
pub(crate) async fn compare(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let cwd = match workspace_of(&state, q.get("workspace").map(String::as_str)) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    match read_compare(&cwd).await {
        Ok(compare) => json_ok(serde_json::to_value(&compare).unwrap_or(json!({}))),
        Err(e) => fail(StatusCode::UNPROCESSABLE_ENTITY, e),
    }
}

#[derive(Deserialize)]
pub(crate) struct PathsBody {
    workspace: String,
    #[serde(default)]
    paths: Vec<String>,
}

/// 工作区内的相对路径：每个分量都得是普通文件名（或 `.`），绝对路径、盘符/UNC
/// 前缀、`..` 一律拒绝。分隔符按平台解析——Windows 上 `\` 也是分隔符，`..\x`
/// 同样被拦；Unix 上 `\` 只是文件名里的普通字符。开头的 `:` 是 pathspec 魔法
/// （`:/`、`:(top)`）；git 调用都带了 `--literal-pathspecs`，这里再挡一层。
fn is_workspace_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with(':')
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

fn relative_paths(paths: &[String]) -> Option<Vec<&str>> {
    (!paths.is_empty() && paths.iter().all(|path| is_workspace_relative(path)))
        .then(|| paths.iter().map(String::as_str).collect())
}

/// 校验 diff 接口的路径。`untracked` 分支走 `git diff --no-index`，path 会被当作
/// 普通文件直接读取：除了词法检查，所在目录存在时还要 canonicalize 确认没有
/// 经由目录符号链接跳出工作区。末级分量是指向文件的符号链接没关系——git 只读
/// 链接本身（diff 里是链接目标的文字）；指向目录则不行：git 会把它当目录，去读
/// 里面与 `/dev/null` 同名的文件。
fn check_git_path(cwd: &Path, path: &str) -> Result<(), &'static str> {
    const ESCAPES: &str = "path escapes workspace";
    if !is_workspace_relative(path) {
        return Err(ESCAPES);
    }
    let full = cwd.join(path);
    let root = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    if let Some(Ok(parent)) = full.parent().map(Path::canonicalize) {
        if !parent.starts_with(&root) {
            return Err(ESCAPES);
        }
    }
    if let Ok(target) = full.canonicalize() {
        if target.is_dir() && !target.starts_with(&root) {
            return Err(ESCAPES);
        }
    }
    Ok(())
}

async fn on_paths(state: &AppState, body: &PathsBody, command: &[&str]) -> Response {
    let cwd = match workspace_of(state, Some(&body.workspace)) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    let Some(paths) = relative_paths(&body.paths) else {
        return fail(StatusCode::BAD_REQUEST, "relative paths required");
    };
    let mut args = vec![LITERAL_PATHSPECS];
    args.extend_from_slice(command);
    args.push("--");
    args.extend(paths);
    match git_checked(&cwd, &args).await {
        Ok(_) => json_ok(json!({"ok": true})),
        Err(response) => response,
    }
}

pub(crate) async fn stage(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<PathsBody>,
) -> Response {
    on_paths(&state, &body, &["add"]).await
}

pub(crate) async fn unstage(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<PathsBody>,
) -> Response {
    on_paths(&state, &body, &["reset", "-q", "HEAD"]).await
}

/// 丢弃工作区改动：已跟踪文件恢复，未跟踪文件删除。
pub(crate) async fn discard(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<PathsBody>,
) -> Response {
    let cwd = match workspace_of(&state, Some(&body.workspace)) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    let Some(paths) = relative_paths(&body.paths) else {
        return fail(StatusCode::BAD_REQUEST, "relative paths required");
    };
    let summary = match read_status(&cwd).await {
        Ok(Some(summary)) => summary,
        Ok(None) => return fail(StatusCode::UNPROCESSABLE_ENTITY, "not a git repository"),
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let is_untracked = |path: &&str| {
        summary
            .files
            .iter()
            .any(|f| f.path == *path && f.kind == "untracked")
    };
    let (untracked, tracked): (Vec<&str>, Vec<&str>) =
        paths.into_iter().partition(|p| is_untracked(p));
    if !tracked.is_empty() {
        let mut args = vec![LITERAL_PATHSPECS, "restore", "--worktree", "--"];
        args.extend(tracked);
        if let Err(response) = git_checked(&cwd, &args).await {
            return response;
        }
    }
    if !untracked.is_empty() {
        let mut args = vec![LITERAL_PATHSPECS, "clean", "-f", "--"];
        args.extend(untracked);
        if let Err(response) = git_checked(&cwd, &args).await {
            return response;
        }
    }
    json_ok(json!({"ok": true}))
}

#[derive(Deserialize)]
pub(crate) struct CommitBody {
    workspace: String,
    message: String,
    #[serde(default)]
    include_unstaged: bool,
    #[serde(default)]
    push: bool,
}

/// POST /api/git/commit：可先暂存全部改动，可随后推送。
pub(crate) async fn commit(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<CommitBody>,
) -> Response {
    let cwd = match workspace_of(&state, Some(&body.workspace)) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    if body.message.trim().is_empty() {
        return fail(StatusCode::BAD_REQUEST, "commit message required");
    }
    if body.include_unstaged {
        if let Err(response) = git_checked(&cwd, &["add", "-A"]).await {
            return response;
        }
    }
    if let Err(response) = git_checked(&cwd, &["commit", "-m", &body.message]).await {
        return response;
    }
    if body.push {
        if let Err(e) = push_branch(&cwd).await {
            // 提交已成功，推送失败单独告知
            return json_ok(json!({"ok": true, "pushed": false, "push_error": e}));
        }
    }
    json_ok(json!({"ok": true, "pushed": body.push}))
}

/// 读一项 git 配置；没配或读不出来都是 None。
async fn git_config(cwd: &Path, key: &str) -> Option<String> {
    let output = run_git(cwd, &["config", "--get", key], GIT_TIMEOUT)
        .await
        .ok()?;
    let value = output.stdout.trim();
    (output.ok() && !value.is_empty()).then(|| value.to_string())
}

/// 没有上游的分支推到哪个远端（原版 resolvePushRemote）：分支自己配的远端 →
/// `remote.pushDefault` → `origin` → 唯一的远端。没有远端、有多个又没配时报错。
async fn push_remote(cwd: &Path, branch: &str) -> Result<String, String> {
    if let Some(remote) = git_config(cwd, &format!("branch.{branch}.remote")).await {
        return Ok(remote);
    }
    if let Some(remote) = git_config(cwd, "remote.pushDefault").await {
        return Ok(remote);
    }
    let output = run_git(cwd, &["remote"], GIT_TIMEOUT).await?;
    if !output.ok() {
        return Err(output.error_text());
    }
    let remotes: Vec<&str> = output
        .stdout
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    match remotes[..] {
        _ if remotes.contains(&"origin") => Ok("origin".to_string()),
        [only] => Ok(only.to_string()),
        [] => Err("No Git remote is configured for the current repository.".to_string()),
        _ => Err("Multiple Git remotes are configured. Configure branch.<name>.remote or remote.pushDefault first.".to_string()),
    }
}

/// 推送结果：推送后的上游，界面提示「已推送到 {upstream}」。
struct Pushed {
    branch: String,
    upstream: Option<String>,
}

/// 有上游时直接 `git push`；没有时推到 [`push_remote`] 的同名分支并建立跟踪。
async fn push_branch(cwd: &Path) -> Result<Pushed, String> {
    let summary = read_status(cwd).await?.ok_or("not a git repository")?;
    let branch = summary
        .branch
        .ok_or("Cannot push while HEAD is detached.")?;
    let output = if summary.upstream.is_some() {
        run_git(cwd, &["push"], PUSH_TIMEOUT).await?
    } else {
        let remote = push_remote(cwd, &branch).await?;
        run_git(
            cwd,
            &["push", "--set-upstream", &remote, &branch],
            PUSH_TIMEOUT,
        )
        .await?
    };
    if !output.ok() {
        return Err(output.error_text());
    }
    let upstream = match read_status(cwd).await {
        Ok(Some(after)) => after.upstream,
        _ => summary.upstream,
    };
    Ok(Pushed { branch, upstream })
}

#[derive(Deserialize)]
pub(crate) struct WorkspaceBody {
    workspace: String,
    /// 界面语言（决定提交信息语言）。
    #[serde(default)]
    locale: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

pub(crate) async fn push(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<WorkspaceBody>,
) -> Response {
    let cwd = match workspace_of(&state, Some(&body.workspace)) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    match push_branch(&cwd).await {
        Ok(pushed) => json_ok(json!({
            "ok": true,
            "branch": pushed.branch,
            "upstream": pushed.upstream,
        })),
        Err(e) => fail(StatusCode::UNPROCESSABLE_ENTITY, e),
    }
}

/// GET /api/git/branches?workspace=：本地分支，最近提交的在前。和原版一样不列远端分支：
/// 切换不猜远端（`--no-guess`），点了也切不过去。
pub(crate) async fn branches(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let cwd = match workspace_of(&state, q.get("workspace").map(String::as_str)) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    // `lstrip=2` 而不是 `short`：有同名标签时 `short` 会写成 `heads/<name>`
    let format = "--format=%(refname:lstrip=2)%00%(committerdate:unix)";
    let refs = match git_checked(
        &cwd,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            format,
            "refs/heads",
        ],
    )
    .await
    {
        Ok(output) => output,
        Err(response) => return response,
    };
    let current = run_git(&cwd, &["branch", "--show-current"], GIT_TIMEOUT)
        .await
        .map(|o| o.stdout.trim().to_string())
        .unwrap_or_default();
    let list: Vec<Value> = refs
        .stdout
        .lines()
        .filter_map(|line| {
            let (name, date) = line.split_once('\0')?;
            Some(json!({
                "name": name,
                "current": name == current,
                "date": date.parse::<u64>().unwrap_or(0),
            }))
        })
        .collect();
    json_ok(json!({"current": current, "branches": list}))
}

#[derive(Deserialize)]
pub(crate) struct CheckoutBody {
    workspace: String,
    branch: String,
    #[serde(default)]
    create: bool,
}

/// 切换分支被挡住的原因（原版 `GitBranchMutationIssue`）。界面按 `code` 选文案；
/// 被改动挡住的两种带上受影响的路径（相对仓库根目录），`detail` 是 git 的原始报错。
#[derive(Debug, PartialEq, serde::Serialize)]
struct BranchIssue {
    code: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

impl BranchIssue {
    fn new(code: &'static str, detail: Option<String>) -> Self {
        Self {
            code,
            paths: Vec::new(),
            detail: detail.filter(|d| !d.is_empty()),
        }
    }
}

/// git 目录里有这些就是有进行中的操作（原版 `GIT_OPERATION_MARKERS`）。
pub(crate) const OPERATION_MARKERS: &[&str] = &[
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "REBASE_HEAD",
    "rebase-merge",
    "rebase-apply",
    "BISECT_LOG",
];

/// 有没有进行中的 merge、rebase、cherry-pick、revert、bisect。各版本 git 的报错不稳定，
/// 照原版先看 git 目录里的标记。`--git-path` 给的路径相对 `cwd`。
async fn operation_in_progress(cwd: &Path) -> Result<bool, String> {
    let mut args = vec!["rev-parse"];
    for marker in OPERATION_MARKERS {
        args.extend(["--git-path", marker]);
    }
    let output = run_git(cwd, &args, GIT_TIMEOUT).await?;
    if !output.ok() {
        return Err(output.error_text());
    }
    Ok(output
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .any(|path| cwd.join(path).exists()))
}

/// 仓库的 git 目录和公共目录，给文件监听用：linked worktree 的 HEAD、index 在前者，refs 在后者；
/// 普通仓库两个相同。不是仓库、没装 git 时为 None。
pub(crate) async fn repository_dirs(cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    let output = run_git(
        cwd,
        &["rev-parse", "--absolute-git-dir", "--git-common-dir"],
        GIT_TIMEOUT,
    )
    .await
    .ok()
    .filter(GitOutput::ok)?;
    let mut lines = output.stdout.lines().map(str::trim);
    let git_dir = PathBuf::from(lines.next().filter(|line| !line.is_empty())?);
    // 公共目录可能是相对 cwd 的
    let common_dir = cwd.join(lines.next().filter(|line| !line.is_empty())?);
    Some((git_dir, common_dir))
}

/// 标题行下面缩进的那几行路径（原版 `extractIndentedPaths`）：空行跳过，遇到不缩进的行为止。
fn indented_paths(lines: &[&str], header: &str) -> Vec<String> {
    let Some(start) = lines.iter().position(|line| {
        let line = line.to_lowercase();
        ["checkout", "switch"]
            .iter()
            .any(|verb| line.contains(&format!("{header}{verb}")))
    }) else {
        return Vec::new();
    };
    lines[start + 1..]
        .iter()
        .filter(|line| !line.is_empty())
        .take_while(|line| line.starts_with(char::is_whitespace))
        .map(|line| line.trim().to_string())
        .collect()
}

/// 把 `git switch` 的报错归成几类（原版 `parseGitBranchMutationIssues`）。按英文报错认，
/// 所以这条命令要用 `LC_ALL=C` 跑。已跟踪的和未跟踪的都会被覆盖时，git 两段都报，只取前一段。
fn parse_branch_issue(output: &GitOutput) -> BranchIssue {
    let detail = output.error_text();
    let lines: Vec<&str> = detail.lines().map(str::trim_end).collect();
    for (header, code) in [
        (
            "your local changes to the following files would be overwritten by ",
            "tracked-changes-would-be-overwritten",
        ),
        (
            "the following untracked working tree files would be overwritten by ",
            "untracked-changes-would-be-overwritten",
        ),
    ] {
        let paths = indented_paths(&lines, header);
        if !paths.is_empty() {
            return BranchIssue {
                code,
                paths,
                detail: Some(detail),
            };
        }
    }
    let lower = detail.to_lowercase();
    let in_progress = [
        "merging",
        "rebasing",
        "cherry-picking",
        "reverting",
        "bisecting",
    ]
    .iter()
    .any(|verb| lower.contains(&format!("cannot switch branch while {verb}")))
        || lower.contains("you have not concluded your merge")
        || lower.contains("rebase in progress");
    let code = if lower.contains("already exists") {
        "branch-already-exists"
    } else if lower.contains("invalid reference:") {
        "target-branch-not-found"
    } else if lower.contains("is already used by worktree at")
        || lower.contains("is already checked out at")
    {
        // 后一种是 2.42 之前的 git 的说法
        "branch-in-other-worktree"
    } else if lower.contains("resolve your current index first") {
        "conflicts-present"
    } else if in_progress {
        "operation-in-progress"
    } else {
        "unknown"
    };
    BranchIssue::new(code, Some(detail))
}

/// 切换分支（原版 `switchBranch` / `createBranchAndSwitch`），`create` 时从当前 HEAD 新建再切换。
/// 先报仓库已知的阻塞原因，免得只看到一句含糊的 git 报错。里层 `Ok(changed)` 是切过去了
/// （已经在这个分支上时为 false），`Err(issue)` 是被挡住了；外层的 `Err` 是这里不是仓库或者 git 跑不起来。
async fn switch_branch(
    cwd: &Path,
    name: &str,
    create: bool,
) -> Result<Result<bool, BranchIssue>, String> {
    if name.is_empty() {
        return Ok(Err(BranchIssue::new("invalid-branch-name", None)));
    }
    let args = [
        "status",
        "--porcelain=v2",
        "--branch",
        "-z",
        "--untracked-files=no",
    ];
    let status = run_git(cwd, &args, GIT_TIMEOUT).await?;
    if !status.ok() {
        return Err(status.error_text());
    }
    let status = parse_status(&status.stdout);
    if !create && status.branch.as_deref() == Some(name) {
        return Ok(Ok(false));
    }
    if status.files.iter().any(|file| file.kind == "conflicted") {
        return Ok(Err(BranchIssue::new("conflicts-present", None)));
    }
    if operation_in_progress(cwd).await? {
        return Ok(Err(BranchIssue::new("operation-in-progress", None)));
    }
    // 也挡住了 `-` 开头的名字，后面的 switch 不会把它当选项
    let format = run_git(cwd, &["check-ref-format", "--branch", name], GIT_TIMEOUT).await?;
    if !format.ok() {
        let detail = Some(format.error_text());
        return Ok(Err(BranchIssue::new("invalid-branch-name", detail)));
    }
    // 不猜远端：没有这个本地分支就报找不到，不悄悄建一个跟踪分支
    let mut args = vec!["switch", "--no-guess"];
    if create {
        args.push("-c");
    }
    args.push(name);
    let output = run_git_env(cwd, &args, GIT_TIMEOUT, &[("LC_ALL", "C")]).await?;
    Ok(if output.ok() {
        Ok(true)
    } else {
        Err(parse_branch_issue(&output))
    })
}

/// POST /api/git/checkout：git 拒绝不算请求失败，回 `{ok:false, branch, issue}`，界面按原因提示，
/// 被未提交的改动挡住时走「先提交再切换」。成功回 `{ok:true, branch, changed, created}`。
pub(crate) async fn checkout(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<CheckoutBody>,
) -> Response {
    let cwd = match workspace_of(&state, Some(&body.workspace)) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    let name = body.branch.trim();
    match switch_branch(&cwd, name, body.create).await {
        Ok(Ok(changed)) => json_ok(json!({
            "ok": true,
            "branch": name,
            "changed": changed,
            "created": body.create,
        })),
        Ok(Err(issue)) => json_ok(json!({"ok": false, "branch": name, "issue": issue})),
        Err(e) => fail(StatusCode::UNPROCESSABLE_ENTITY, e),
    }
}

fn clip_text(value: &str, max_chars: usize, marker: &str) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let keep = max_chars.saturating_sub(marker.chars().count() + 1);
    let head: String = value.chars().take(keep).collect();
    format!("{}\n{marker}", head.trim_end())
}

/// 原版 `buildDiffSummary`。
fn diff_summary(diffs: &[(String, String)]) -> String {
    let mut total = 0usize;
    let mut chunks = Vec::new();
    for (path, patch) in diffs.iter().take(MAX_DIFF_FILES) {
        let header = format!("--- {path}");
        let body = match patch.trim() {
            "" => "(diff unavailable)",
            text => text,
        };
        let remaining = MAX_PROMPT_DIFF_CHARS.saturating_sub(total);
        if remaining == 0 {
            break;
        }
        let clipped = clip_text(
            body,
            MAX_DIFF_CHARS_PER_FILE.min(remaining),
            "...diff truncated...",
        );
        let chunk = format!("{header}\n{clipped}");
        total += chunk.chars().count();
        chunks.push(chunk);
    }
    chunks.join("\n\n")
}

/// 原版 `buildGitCommitMessageGenerationPrompt`（提示词逐字保留）。
fn commit_prompt(
    branch: Option<&str>,
    locale: Option<&str>,
    files: &[FileChange],
    diffs: &[(String, String)],
) -> String {
    let language = if locale.is_some_and(|l| l.to_lowercase().starts_with("zh")) {
        "Chinese"
    } else {
        "English"
    };
    let visible = &files[..files.len().min(MAX_PROMPT_FILES)];
    let omitted = files.len() - visible.len();
    let file_summary = visible
        .iter()
        .map(|f| format!("- {} {} (+{}/-{})", f.kind, f.path, f.added, f.removed))
        .collect::<Vec<_>>()
        .join("\n");
    let diff_text = diff_summary(diffs);
    let omitted_line = (omitted > 0).then(|| format!("- ... {omitted} more files"));
    let lines = [
        "Write exactly one Git commit message for the workspace changes below.".to_string(),
        "Return only the commit message text.".to_string(),
        String::new(),
        "Hard requirements:".to_string(),
        "- The first line must be a valid Conventional Commit subject.".to_string(),
        "- Use one of: feat, fix, docs, style, refactor, perf, test, build, ci, chore, revert."
            .to_string(),
        "- Keep the Conventional Commit type and optional scope in English.".to_string(),
        "- Write the subject and any body in the current language.".to_string(),
        "- Keep the subject under 72 characters.".to_string(),
        "- Use the current session conversation context only to infer user intent.".to_string(),
        "- Do not mention the conversation, chat, prompt, or user request explicitly.".to_string(),
        "- Do not explain your reasoning.".to_string(),
        "- Do not repeat these instructions.".to_string(),
        String::new(),
        format!(
            "Current branch: {}",
            branch
                .map(str::trim)
                .filter(|b| !b.is_empty())
                .unwrap_or("(detached or unknown)")
        ),
        format!("Current language: {language}"),
        String::new(),
        "Current session conversation context:".to_string(),
        "(not provided)".to_string(),
        String::new(),
        "Changed files:".to_string(),
        if file_summary.is_empty() {
            "- (no file summary available)".to_string()
        } else {
            file_summary
        },
        omitted_line.unwrap_or_default(),
        String::new(),
        "Diff excerpts:".to_string(),
        if diff_text.is_empty() {
            "(diff unavailable; infer only from the changed file summary)".to_string()
        } else {
            diff_text
        },
    ];
    lines
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 原版 `CONVENTIONAL_COMMIT_RE`：`type(scope)!: subject`，subject 1–100 字符。
fn is_conventional_subject(subject: &str) -> bool {
    let Some((prefix, text)) = subject.split_once(": ") else {
        return false;
    };
    let prefix = prefix.strip_suffix('!').unwrap_or(prefix);
    let kind = match prefix.split_once('(') {
        Some((kind, scope)) => {
            let scope_ok = scope
                .strip_suffix(')')
                .is_some_and(|s| !s.is_empty() && !s.contains(')'));
            if !scope_ok {
                return false;
            }
            kind
        }
        None => prefix,
    };
    let length = text.chars().count();
    CONVENTIONAL_TYPES.contains(&kind) && (1..=100).contains(&length)
}

/// 原版 `stripGeneratedCommitMessageDecorations`。
fn strip_decorations(value: &str) -> String {
    let trimmed = value.trim();
    let unfenced = trimmed
        .strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("```"))
        .map(|body| {
            let body = body
                .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            body.trim()
        })
        .unwrap_or(trimmed);
    const PREFIX: &str = "commit message:";
    let without_prefix = match unfenced.get(..PREFIX.len()) {
        Some(head) if head.eq_ignore_ascii_case(PREFIX) => unfenced[PREFIX.len()..].trim(),
        _ => unfenced,
    };
    for quote in ['"', '\''] {
        if without_prefix.len() >= 2
            && without_prefix.starts_with(quote)
            && without_prefix.ends_with(quote)
        {
            return without_prefix[1..without_prefix.len() - 1].to_string();
        }
    }
    without_prefix.to_string()
}

fn validate_commit_message(raw: &str) -> Result<String, String> {
    let stripped = strip_decorations(raw);
    let message: String = stripped
        .trim()
        .chars()
        .take(MAX_COMMIT_MESSAGE_CHARS)
        .collect();
    let message = message.trim().to_string();
    if message.is_empty() {
        return Err("模型没有返回可用的 Conventional Commit 提交消息。".to_string());
    }
    let subject = message.lines().next().unwrap_or_default().trim();
    if is_conventional_subject(subject) {
        Ok(message)
    } else {
        Err("模型没有返回可用的 Conventional Commit 提交消息。".to_string())
    }
}

/// 跑一次不带工具的补全，收集文本。
async fn complete_text(
    provider: Option<&str>,
    model: Option<&str>,
    prompt: String,
) -> Result<String, String> {
    let mut resolved = nocode_providers::ProviderRegistry::load()
        .resolve(provider, model)
        .map_err(|_| "未读取到当前模型。".to_string())?;
    resolved.network = nocode_core::config::load(&Default::default()).egress(&resolved.network);
    let client = nocode_providers::build_client(&resolved);
    let request = CompletionRequest {
        model: resolved.model.clone(),
        messages: vec![Message::new(
            Role::User,
            vec![ContentBlock::Text { text: prompt }],
        )],
        max_tokens: COMMIT_MESSAGE_MAX_TOKENS,
        ..Default::default()
    };
    let mut stream = client
        .stream(&request)
        .await
        .map_err(|e| format!("模型请求失败。{e}"))?;
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        match event.map_err(|e| format!("模型请求失败。{e}"))? {
            StreamEvent::TextDelta(delta) => text.push_str(&delta),
            StreamEvent::MessageStop { .. } => break,
            _ => {}
        }
    }
    Ok(text)
}

/// POST /api/git/commit-message：优先用已暂存的改动；没有暂存时看全部改动。
pub(crate) async fn commit_message(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<WorkspaceBody>,
) -> Response {
    let cwd = match workspace_of(&state, Some(&body.workspace)) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    let summary = match read_status(&cwd).await {
        Ok(Some(summary)) => summary,
        Ok(None) => return fail(StatusCode::UNPROCESSABLE_ENTITY, "not a git repository"),
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let staged: Vec<FileChange> = summary
        .files
        .iter()
        .filter(|f| f.index != "." && f.kind != "untracked")
        .cloned()
        .collect();
    let (files, source) = if staged.is_empty() {
        (summary.files.clone(), None)
    } else {
        (staged, Some("staged"))
    };
    if files.is_empty() {
        return fail(StatusCode::UNPROCESSABLE_ENTITY, "no changes to commit");
    }
    let mut diffs = Vec::new();
    for file in files.iter().take(MAX_DIFF_FILES) {
        let file_source = source.unwrap_or(if file.kind == "untracked" {
            "untracked"
        } else {
            "unstaged"
        });
        let patch = read_diff(&cwd, file_source, &file.path)
            .await
            .unwrap_or_default();
        diffs.push((file.path.clone(), patch));
    }
    let prompt = commit_prompt(
        summary.branch.as_deref(),
        body.locale.as_deref(),
        &files,
        &diffs,
    );
    let provider = body
        .provider
        .as_deref()
        .or(state.agent_opts.provider.as_deref());
    let model = body.model.as_deref().or(state.agent_opts.model.as_deref());
    let generated = complete_text(provider, model, prompt)
        .await
        .and_then(|raw| validate_commit_message(&raw));
    match generated {
        Ok(message) => json_ok(json!({"message": message})),
        Err(e) => fail(StatusCode::UNPROCESSABLE_ENTITY, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_v2_headers_and_entries() {
        let raw = concat!(
            "# branch.oid abc\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\0",
            "1 .M N... 100644 100644 100644 aaa bbb src/a b.rs\0",
            "1 A. N... 000000 100644 100644 000 bbb new.rs\0",
            "2 R. N... 100644 100644 100644 aaa bbb R100 to.rs\0from.rs\0",
            "u UU N... 100644 100644 100644 100644 a b c conflict.rs\0",
            "? 新文件.txt\0",
        );
        let summary = parse_status(raw);
        assert_eq!(summary.branch.as_deref(), Some("main"));
        assert_eq!(summary.upstream.as_deref(), Some("origin/main"));
        assert_eq!((summary.ahead, summary.behind), (2, 1));
        let kinds: Vec<(&str, &str)> = summary
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.kind))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("src/a b.rs", "modified"),
                ("new.rs", "added"),
                ("to.rs", "renamed"),
                ("conflict.rs", "conflicted"),
                ("新文件.txt", "untracked"),
            ]
        );
        assert_eq!(summary.files[2].orig_path.as_deref(), Some("from.rs"));
        assert_eq!(summary.files[0].worktree, "M");
        assert_eq!(summary.files[0].index, ".");
    }

    #[test]
    fn numstat_handles_renames_and_binary() {
        let mut files = parse_status("1 .M N... 1 1 1 a b a.rs\0? img.png\0").files;
        files[1].path = "to.rs".into();
        apply_numstat(
            "3\t1\ta.rs\0-\t-\tbin\0002\t0\t\0from.rs\0to.rs\0",
            &mut files,
        );
        assert_eq!((files[0].added, files[0].removed), (3, 1));
        assert_eq!((files[1].added, files[1].removed), (2, 0));
    }

    #[test]
    fn diff_is_clipped_by_lines_and_chars() {
        let short = "a\nb\n";
        assert_eq!(clip_diff(short), (short.to_string(), false));
        let long_lines = "x\n".repeat(MAX_DIFF_LINES + 5);
        let (clipped, truncated) = clip_diff(&long_lines);
        assert!(truncated);
        assert_eq!(clipped.lines().count(), MAX_DIFF_LINES);
        let (clipped, truncated) = clip_diff(&"汉".repeat(MAX_DIFF_CHARS + 1));
        assert!(truncated);
        assert_eq!(clipped.chars().count(), MAX_DIFF_CHARS);
    }

    #[test]
    fn traversal_paths_are_rejected() {
        let good = ["src/a.rs", "./b.rs", "pages/[id].tsx"].map(String::from);
        assert!(relative_paths(&good).is_some());
        for bad in ["../a", "/etc/passwd", "a/../../b", "a/..", "", ":/x", ":(top)x"] {
            assert!(relative_paths(&[bad.to_string()]).is_none(), "{bad}");
        }
        assert!(relative_paths(&[]).is_none());
        // `\` 在 Unix 上是文件名里的普通字符，在 Windows 上是分隔符
        #[cfg(unix)]
        assert!(relative_paths(&["a\\b.txt".to_string(), "..\\x".to_string()]).is_some());
        #[cfg(windows)]
        for bad in ["..\\x", "a\\..\\..\\x", "C:\\x", "C:x", "\\x", "\\\\server\\share\\x"] {
            assert!(relative_paths(&[bad.to_string()]).is_none(), "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn git_path_check_follows_directory_symlinks_only() {
        use std::os::unix::fs::symlink;
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "x").unwrap();
        std::fs::create_dir(ws.path().join("sub")).unwrap();
        symlink(outside.path().join("secret.txt"), ws.path().join("file-link")).unwrap();
        symlink(outside.path(), ws.path().join("dir-link")).unwrap();
        symlink(ws.path().join("sub"), ws.path().join("inner-link")).unwrap();
        // 末级是指向工作区外文件的链接：git 只读链接本身，放行
        for good in ["file-link", "sub/new.txt", "missing/new.txt", "inner-link/x.txt", "a\\b"] {
            assert_eq!(check_git_path(ws.path(), good), Ok(()), "{good}");
        }
        for bad in ["dir-link", "dir-link/secret.txt", "../x", "sub/../../x"] {
            assert!(check_git_path(ws.path(), bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn conventional_subject_check_matches_the_original_regex() {
        assert!(is_conventional_subject("feat: add x"));
        assert!(is_conventional_subject("fix(ui)!: 修复输入法"));
        assert!(!is_conventional_subject("update things"));
        assert!(!is_conventional_subject("wip: nope"));
        assert!(!is_conventional_subject("feat(: broken"));
        assert!(!is_conventional_subject(&format!(
            "feat: {}",
            "x".repeat(101)
        )));
    }

    #[test]
    fn model_output_is_unwrapped_and_validated() {
        assert_eq!(
            validate_commit_message("```text\nfeat: a\n```").unwrap(),
            "feat: a"
        );
        assert_eq!(
            validate_commit_message("Commit message: fix: b").unwrap(),
            "fix: b"
        );
        assert_eq!(validate_commit_message("\"docs: c\"").unwrap(), "docs: c");
        assert!(validate_commit_message("Here is your commit message").is_err());
        assert!(validate_commit_message("   ").is_err());
    }

    #[test]
    fn prompt_lists_files_and_clips_diffs() {
        let file = |i: usize| FileChange {
            path: format!("f{i}.rs"),
            orig_path: None,
            index: ".".into(),
            worktree: "M".into(),
            kind: "modified",
            added: 1,
            removed: 2,
        };
        let files: Vec<FileChange> = (0..25).map(file).collect();
        let diffs = vec![("f0.rs".to_string(), "x".repeat(5000))];
        let prompt = commit_prompt(Some("main"), Some("zh-CN"), &files, &diffs);
        assert!(prompt.starts_with("Write exactly one Git commit message"));
        assert!(prompt.contains("Current language: Chinese"));
        assert!(prompt.contains("- modified f0.rs (+1/-2)"));
        assert!(prompt.contains("- ... 5 more files"));
        assert!(prompt.contains("...diff truncated..."));
    }

    #[tokio::test]
    async fn status_and_diff_against_a_real_repo() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "t"][..],
            &["config", "user.email", "t@example.invalid"][..],
        ] {
            assert!(run_git(cwd, args, GIT_TIMEOUT).await.unwrap().ok());
        }
        std::fs::write(cwd.join("a.txt"), "one\n").unwrap();
        run_git(cwd, &["add", "."], GIT_TIMEOUT).await.unwrap();
        run_git(cwd, &["commit", "-qm", "init"], GIT_TIMEOUT)
            .await
            .unwrap();
        std::fs::write(cwd.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(cwd.join("b.txt"), "new\n").unwrap();

        let summary = read_status(cwd).await.unwrap().expect("repo");
        assert_eq!(summary.branch.as_deref(), Some("main"));
        let modified = summary.files.iter().find(|f| f.path == "a.txt").unwrap();
        assert_eq!((modified.added, modified.removed), (1, 0));
        let added = summary
            .files
            .iter()
            .find(|f| f.path == "b.txt" && f.kind == "untracked");
        assert_eq!(added.map(|f| f.added), Some(1));

        let diff = read_diff(cwd, "unstaged", "a.txt").await.unwrap();
        assert!(diff.contains("+two"));
        let untracked = read_diff(cwd, "untracked", "b.txt").await.unwrap();
        assert!(untracked.contains("+new"));
        // 路径按字面匹配：`[ab].txt` 不能当 glob 把 a.txt 的改动也带出来
        std::fs::write(cwd.join("[ab].txt"), "x\n").unwrap();
        let add = [LITERAL_PATHSPECS, "add", "--", "[ab].txt"];
        assert!(run_git(cwd, &add, GIT_TIMEOUT).await.unwrap().ok());
        let literal = read_diff(cwd, "unstaged", "[ab].txt").await.unwrap();
        assert!(literal.is_empty(), "{literal}");
        let staged = read_diff(cwd, "staged", "[ab].txt").await.unwrap();
        assert!(staged.contains("+x") && !staged.contains("b/a.txt"), "{staged}");

        let outside = tempfile::tempdir().unwrap();
        assert!(read_status(outside.path()).await.unwrap().is_none());
    }

    #[test]
    fn name_status_keeps_both_paths_of_a_rename() {
        let files = parse_name_status("M\0a.txt\0R087\0old.txt\0new.txt\0A\0b c.txt\0D\0gone\0");
        let summary: Vec<_> = files
            .iter()
            .map(|f| (f.path.as_str(), f.orig_path.as_deref(), f.kind))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("a.txt", None, "modified"),
                ("new.txt", Some("old.txt"), "renamed"),
                ("b c.txt", None, "added"),
                ("gone", None, "deleted"),
            ]
        );
        assert!(parse_name_status("").is_empty());
    }

    async fn git(cwd: &Path, args: &[&str]) {
        let output = run_git(cwd, args, GIT_TIMEOUT).await.unwrap();
        assert!(output.ok(), "git {args:?}: {}", output.error_text());
    }

    #[tokio::test]
    async fn branch_compare_starts_at_the_merge_base() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q", "-b", "trunk"]).await;
        git(cwd, &["config", "user.name", "t"]).await;
        git(cwd, &["config", "user.email", "t@example.invalid"]).await;
        std::fs::write(cwd.join("a.txt"), "one\n").unwrap();
        std::fs::write(cwd.join("old.txt"), "a\nb\nc\nd\n").unwrap();
        git(cwd, &["add", "."]).await;
        git(cwd, &["commit", "-qm", "init"]).await;
        // 没有 main / master 也没有 origin：找不到对比的分支
        let error = read_compare(cwd).await.unwrap_err();
        assert_eq!(error, "no base branch");

        git(cwd, &["branch", "-m", "main"]).await;
        git(cwd, &["switch", "-qc", "feature"]).await;
        git(cwd, &["mv", "old.txt", "new.txt"]).await;
        std::fs::write(cwd.join("c.txt"), "x\ny\n").unwrap();
        git(cwd, &["add", "."]).await;
        git(cwd, &["commit", "-qm", "feature"]).await;
        // main 后来的提交不算进来
        git(cwd, &["switch", "-q", "main"]).await;
        std::fs::write(cwd.join("main-only.txt"), "m\n").unwrap();
        git(cwd, &["add", "."]).await;
        git(cwd, &["commit", "-qm", "main"]).await;
        git(cwd, &["switch", "-q", "feature"]).await;
        // 已提交之外，未提交和未跟踪的也列
        std::fs::write(cwd.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(cwd.join("u.txt"), "u\n").unwrap();

        let compare = read_compare(cwd).await.unwrap();
        assert_eq!(compare.base, "main");
        let summary: Vec<_> = compare
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.orig_path.as_deref(), f.kind, f.added, f.removed))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("a.txt", None, "modified", 1, 0),
                ("c.txt", None, "added", 2, 0),
                ("new.txt", Some("old.txt"), "renamed", 0, 0),
                ("u.txt", None, "untracked", 1, 0),
            ]
        );
    }

    #[tokio::test]
    async fn push_picks_the_remote_like_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q", "-b", "main"]).await;
        git(cwd, &["config", "user.name", "t"]).await;
        git(cwd, &["config", "user.email", "t@example.invalid"]).await;
        std::fs::write(cwd.join("a.txt"), "one\n").unwrap();
        git(cwd, &["add", "."]).await;
        git(cwd, &["commit", "-qm", "init"]).await;
        let error = push_branch(cwd).await.err().unwrap();
        assert_eq!(error, "No Git remote is configured for the current repository.");

        let remotes = tempfile::tempdir().unwrap();
        let bare = |name: &str| remotes.path().join(name).to_string_lossy().to_string();
        for name in ["first", "second"] {
            git(remotes.path(), &["init", "-q", "--bare", name]).await;
        }
        // 只有一个远端，不叫 origin 也用它
        git(cwd, &["remote", "add", "first", &bare("first")]).await;
        assert_eq!(push_remote(cwd, "main").await.unwrap(), "first");
        git(cwd, &["remote", "add", "second", &bare("second")]).await;
        let error = push_remote(cwd, "main").await.unwrap_err();
        assert!(error.starts_with("Multiple Git remotes"), "{error}");
        git(cwd, &["config", "remote.pushDefault", "second"]).await;
        let pushed = push_branch(cwd).await.unwrap();
        assert_eq!(pushed.branch, "main");
        assert_eq!(pushed.upstream.as_deref(), Some("second/main"));
        // 有了上游之后分支自己的远端优先
        assert_eq!(push_remote(cwd, "main").await.unwrap(), "second");

        // 远端钩子拒绝时，钩子的输出原样带回来
        let hook = remotes.path().join("second/hooks/pre-receive");
        std::fs::write(&hook, "#!/bin/sh\necho rejected by policy >&2\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(cwd.join("a.txt"), "two\n").unwrap();
        git(cwd, &["commit", "-qam", "next"]).await;
        let error = push_branch(cwd).await.err().unwrap();
        assert!(error.contains("rejected by policy"), "{error}");
    }

    fn issue_of(stderr: &str) -> BranchIssue {
        parse_branch_issue(&GitOutput {
            code: Some(1),
            stdout: String::new(),
            stderr: stderr.to_string(),
        })
    }

    #[test]
    fn switch_errors_map_to_the_original_issue_codes() {
        // 两种都会被覆盖时只取已跟踪的那段
        let both = issue_of(
            "error: Your local changes to the following files would be overwritten by checkout:\n\
             \ta.txt\n\tsub/b c.txt\n\
             Please commit your changes or stash them before you switch branches.\n\
             error: The following untracked working tree files would be overwritten by checkout:\n\
             \tu.txt\n\
             Please move or remove them before you switch branches.\nAborting\n",
        );
        assert_eq!(both.code, "tracked-changes-would-be-overwritten");
        assert_eq!(both.paths, ["a.txt", "sub/b c.txt"]);
        assert!(both
            .detail
            .unwrap()
            .starts_with("error: Your local changes"));
        // 空行跳过，遇到不缩进的行为止
        let untracked = issue_of(
            "error: The following untracked working tree files would be overwritten by switch:\n\
             \tu.txt\n\n\tv.txt\nPlease move or remove them before you switch branches.\n\tw.txt",
        );
        assert_eq!(untracked.code, "untracked-changes-would-be-overwritten");
        assert_eq!(untracked.paths, ["u.txt", "v.txt"]);
        for (stderr, code) in [
            ("fatal: invalid reference: nope", "target-branch-not-found"),
            (
                "fatal: a branch named 'other' already exists",
                "branch-already-exists",
            ),
            (
                "fatal: 'wt' is already used by worktree at '/tmp/wt'",
                "branch-in-other-worktree",
            ),
            (
                "fatal: 'wt' is already checked out at '/tmp/wt'",
                "branch-in-other-worktree",
            ),
            (
                "error: you need to resolve your current index first\na.txt: needs merge",
                "conflicts-present",
            ),
            (
                "fatal: cannot switch branch while rebasing\nConsider \"git rebase --quit\".",
                "operation-in-progress",
            ),
            ("fatal: something else", "unknown"),
        ] {
            let issue = issue_of(stderr);
            assert_eq!(issue.code, code, "{stderr}");
            assert!(issue.paths.is_empty(), "{stderr}");
            assert_eq!(issue.detail.as_deref(), Some(stderr));
        }
        assert_eq!(issue_of("  ").detail, None);
    }

    #[tokio::test]
    async fn switching_reports_what_blocks_it() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        git(cwd, &["init", "-q", "-b", "main"]).await;
        git(cwd, &["config", "user.name", "t"]).await;
        git(cwd, &["config", "user.email", "t@example.invalid"]).await;
        std::fs::create_dir(cwd.join("sub")).unwrap();
        std::fs::write(cwd.join("sub/s.txt"), "s\n").unwrap();
        std::fs::write(cwd.join("a.txt"), "one\n").unwrap();
        git(cwd, &["add", "."]).await;
        git(cwd, &["commit", "-qm", "init"]).await;
        git(cwd, &["switch", "-qc", "other"]).await;
        std::fs::write(cwd.join("a.txt"), "other\n").unwrap();
        std::fs::write(cwd.join("u.txt"), "tracked in other\n").unwrap();
        git(cwd, &["add", "."]).await;
        git(cwd, &["commit", "-qm", "other"]).await;
        git(cwd, &["switch", "-q", "main"]).await;
        let code = |outcome: Result<bool, BranchIssue>| outcome.map_err(|issue| issue.code);
        let switch = |name: &'static str, create: bool| async move {
            code(switch_branch(cwd, name, create).await.unwrap())
        };

        // 已经在这个分支上：成功，但没切
        assert_eq!(switch("main", false).await, Ok(false));
        assert_eq!(switch("", false).await, Err("invalid-branch-name"));
        assert_eq!(switch("-f", false).await, Err("invalid-branch-name"));
        assert_eq!(switch("a..b", true).await, Err("invalid-branch-name"));
        assert_eq!(switch("nope", false).await, Err("target-branch-not-found"));
        assert_eq!(switch("other", true).await, Err("branch-already-exists"));

        // 会被覆盖的改动带上路径
        std::fs::write(cwd.join("a.txt"), "local\n").unwrap();
        let issue = switch_branch(cwd, "other", false)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(issue.code, "tracked-changes-would-be-overwritten");
        assert_eq!(issue.paths, ["a.txt"]);
        git(cwd, &["checkout", "-q", "--", "a.txt"]).await;
        std::fs::write(cwd.join("u.txt"), "local\n").unwrap();
        let issue = switch_branch(cwd, "other", false)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(issue.code, "untracked-changes-would-be-overwritten");
        assert_eq!(issue.paths, ["u.txt"]);
        std::fs::remove_file(cwd.join("u.txt")).unwrap();

        // 合并冲突没解决、合并没做完：git 目录里的标记先查出来，工作区在子目录里也一样
        std::fs::write(cwd.join("a.txt"), "main\n").unwrap();
        git(cwd, &["commit", "-qam", "main"]).await;
        let merge = run_git(cwd, &["merge", "-q", "other"], GIT_TIMEOUT)
            .await
            .unwrap();
        assert!(!merge.ok());
        assert_eq!(switch("other", false).await, Err("conflicts-present"));
        git(cwd, &["add", "a.txt"]).await;
        assert_eq!(switch("other", false).await, Err("operation-in-progress"));
        let sub = switch_branch(&cwd.join("sub"), "other", false)
            .await
            .unwrap();
        assert_eq!(code(sub), Err("operation-in-progress"));
        git(cwd, &["merge", "--abort"]).await;

        // 在别的 worktree 里检出了
        let other = tempfile::tempdir().unwrap();
        let tree = other.path().join("wt");
        let tree = tree.to_string_lossy();
        git(cwd, &["worktree", "add", "-q", &tree, "-b", "elsewhere"]).await;
        assert_eq!(
            switch("elsewhere", false).await,
            Err("branch-in-other-worktree")
        );

        assert_eq!(switch("other", false).await, Ok(true));
        assert_eq!(switch("feature/x", true).await, Ok(true));
        let current = run_git(cwd, &["branch", "--show-current"], GIT_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(current.stdout.trim(), "feature/x");
        assert!(switch_branch(other.path(), "main", false).await.is_err());
    }
}
