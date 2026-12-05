//! 文件检查点：Write / Edit 成功后记下改动前后的内容，回退时按它恢复。
//!
//! 对应原 `core/src/runtime/methods/{tools,file-rewind}.ts` 与
//! `contracts/src/rewind`。快照放在会话旁的产物目录，转录里只有索引，
//! 所以快照丢失时回退报不可用，而不是打不开会话。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nocode_providers::{ContentBlock, Role};
use serde::{Deserialize, Serialize};

use crate::model_step::PendingCall;
use crate::rewind::{new_rewind_id, RewindScope};
use crate::session::{write_atomic, Session, SessionRecord};

const ARTIFACT_VERSION: u32 = 1;
const ARTIFACT_KIND: &str = "workspace_file_before_change";

const NOT_APPLIED_UNSAFE: &str = "File rewind was not applied because at least one file is unsafe.";
const NOT_APPLIED_WRITE_FAILED: &str =
    "File rewind was not applied because the write failed; prior files were restored.";
const COMPENSATION_INCOMPLETE: &str =
    "Workspace file rewind failed and compensation was incomplete";

/// 检查点索引，写在转录里。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Checkpoint {
    pub checkpoint_id: String,
    /// 这一轮的用户输入。
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_message_id: Option<String>,
    /// 发起工具调用的 assistant 消息。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_message_id: Option<String>,
    pub scope: RewindScope,
    /// 产物目录下的文件名。
    pub snapshot_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_count: Option<usize>,
}

impl Checkpoint {
    /// 回退判定用的消息。
    pub fn target(&self) -> &str {
        self.target_message_id
            .as_deref()
            .unwrap_or(&self.message_id)
    }

    fn matches_message(&self, id: &str) -> bool {
        self.message_id == id
            || self.target_message_id.as_deref() == Some(id)
            || self.tool_message_id.as_deref() == Some(id)
    }

    fn is_workspace(&self) -> bool {
        matches!(self.scope, RewindScope::Workspace | RewindScope::Both)
    }
}

/// 一次变更的快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointArtifact {
    pub version: u32,
    pub kind: String,
    pub created_at: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub files: Vec<CheckpointFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointFile {
    pub path: String,
    pub existed_before: bool,
    pub before_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_content: Option<String>,
}

/// 恢复动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileAction {
    Restore,
    Delete,
}

impl FileAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Restore => "restore",
            Self::Delete => "delete",
        }
    }
}

/// 被恢复的文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestoredFile {
    pub action: FileAction,
    pub path: String,
}

fn file_state(path: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn mutated_path(call: &PendingCall) -> Option<&str> {
    mutated_file(&call.name, &call.input)
}

/// 改动文件的工具调用目标；工具名大小写不敏感，兼容旧 `path` 入参。
pub(crate) fn mutated_file<'a>(tool: &str, input: &'a serde_json::Value) -> Option<&'a str> {
    if !tool.eq_ignore_ascii_case("write") && !tool.eq_ignore_ascii_case("edit") {
        return None;
    }
    input
        .get("file_path")
        .or_else(|| input.get("path"))?
        .as_str()
}

pub(crate) fn resolve_path(cwd: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

struct CapturedFile {
    path: PathBuf,
    before: Option<String>,
    calls: Vec<(String, String)>,
}

/// 一批工具调用开始前的文件状态。
///
/// 同一批里对同一文件的多次调用合成一个检查点：逐调用的内容中间态只有工具内部知道，
/// 合并后每个文件的检查点链前后仍然首尾相接，这是文件回退校验的依据。
pub(crate) struct FileCapture {
    files: Vec<CapturedFile>,
}

impl FileCapture {
    /// 工具执行前调用。读不出文本的文件（二进制、无权限）没法恢复，不记检查点。
    pub(crate) fn before(calls: &[PendingCall], cwd: &Path) -> Self {
        let mut files: Vec<CapturedFile> = Vec::new();
        for call in calls {
            let Some(raw) = mutated_path(call) else {
                continue;
            };
            let path = resolve_path(cwd, raw);
            let entry = (call.id.clone(), call.name.clone());
            if let Some(file) = files.iter_mut().find(|f| f.path == path) {
                file.calls.push(entry);
                continue;
            }
            match file_state(&path) {
                Ok(before) => files.push(CapturedFile {
                    path,
                    before,
                    calls: vec![entry],
                }),
                Err(e) => tracing::debug!("skip checkpoint for {}: {e}", path.display()),
            }
        }
        Self { files }
    }

    /// 工具执行后调用：每个至少成功改过一次的文件落一个检查点。
    pub(crate) fn commit(self, session: &Session, results: &[ContentBlock]) {
        let Some(message_id) = session.runtime.last_prompt_id.clone() else {
            return;
        };
        let tool_message_id = session
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant)
            .and_then(|m| m.meta.id.clone());
        for file in self.files {
            let Some((tool_call_id, tool_name)) = file
                .calls
                .iter()
                .rev()
                .find(|(id, _)| succeeded(results, id))
            else {
                continue;
            };
            let after = match file_state(&file.path) {
                Ok(after) => after,
                Err(e) => {
                    tracing::warn!("skip checkpoint for {}: {e}", file.path.display());
                    continue;
                }
            };
            let artifact = CheckpointArtifact {
                version: ARTIFACT_VERSION,
                kind: ARTIFACT_KIND.to_string(),
                created_at: chrono::Local::now().to_rfc3339(),
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                files: vec![CheckpointFile {
                    path: file.path.to_string_lossy().to_string(),
                    existed_before: file.before.is_some(),
                    before_content: file.before,
                    after_content: after,
                }],
            };
            persist(session, &message_id, tool_message_id.clone(), &artifact);
        }
    }
}

fn succeeded(results: &[ContentBlock], call_id: &str) -> bool {
    results.iter().any(|block| {
        matches!(block, ContentBlock::ToolResult { tool_use_id, is_error, .. }
            if tool_use_id == call_id && !is_error)
    })
}

fn persist(
    session: &Session,
    message_id: &str,
    tool_message_id: Option<String>,
    artifact: &CheckpointArtifact,
) {
    let checkpoint_id = format!("checkpoint_{}", uuid::Uuid::new_v4());
    let snapshot_ref = format!("{checkpoint_id}.json");
    let written = serde_json::to_vec_pretty(artifact)
        .map_err(std::io::Error::other)
        .and_then(|bytes| write_atomic(&session.artifact_dir().join(&snapshot_ref), &bytes));
    if let Err(e) = written {
        tracing::warn!("session {}: cannot write checkpoint: {e}", session.id);
        return;
    }
    session.append_side_record(&SessionRecord::Checkpoint {
        checkpoint: Checkpoint {
            checkpoint_id,
            message_id: message_id.to_string(),
            target_message_id: Some(message_id.to_string()),
            tool_message_id,
            scope: RewindScope::Workspace,
            snapshot_ref,
            file_count: Some(artifact.files.len()),
        },
        timestamp: chrono::Local::now().to_rfc3339(),
    });
}

/// 按 id 取检查点；不给 id 时取最新。
pub fn select_checkpoint<'a>(
    checkpoints: &'a [Checkpoint],
    id: Option<&str>,
) -> Option<&'a Checkpoint> {
    let mut workspace = checkpoints.iter().filter(|c| c.is_workspace());
    match id {
        Some(id) => workspace.find(|c| c.checkpoint_id == id),
        None => workspace.next_back(),
    }
}

/// 挂在这些消息上的检查点，按创建顺序。
pub fn select_checkpoints_for_messages<'a>(
    checkpoints: &'a [Checkpoint],
    ids: &[String],
) -> Vec<&'a Checkpoint> {
    checkpoints
        .iter()
        .filter(|c| c.is_workspace() && ids.iter().any(|id| c.matches_message(id)))
        .collect()
}

/// 读快照并校验结构。`snapshot_ref` 只能是产物目录下的文件名。
pub fn read_artifact(
    session: &Session,
    checkpoint: &Checkpoint,
) -> Result<CheckpointArtifact, String> {
    let name = Path::new(&checkpoint.snapshot_ref);
    if name.file_name() != Some(name.as_os_str()) {
        return Err(format!("invalid snapshot ref: {}", checkpoint.snapshot_ref));
    }
    let text = std::fs::read_to_string(session.artifact_dir().join(name))
        .map_err(|e| format!("cannot read {}: {e}", checkpoint.snapshot_ref))?;
    let artifact: CheckpointArtifact =
        serde_json::from_str(&text).map_err(|e| format!("invalid snapshot: {e}"))?;
    if artifact.version != ARTIFACT_VERSION
        || artifact.kind != ARTIFACT_KIND
        || artifact.files.is_empty()
    {
        return Err(format!("unsupported snapshot: {}", checkpoint.snapshot_ref));
    }
    Ok(artifact)
}

fn write_file_state(path: &Path, content: Option<&str>) -> std::io::Result<()> {
    match content {
        Some(content) => write_atomic(path, content.as_bytes()),
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// 一步文件写入：写之前记下现状，失败时反向补偿，避免多文件恢复停在半途。
struct Journal {
    entries: Vec<(PathBuf, Option<String>)>,
}

impl Journal {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    fn write(&mut self, path: &Path, content: Option<&str>) -> Result<(), String> {
        let state = file_state(path).map_err(|e| format!("{}: {e}", path.display()))?;
        self.entries.push((path.to_path_buf(), state));
        write_file_state(path, content).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn compensate(self) -> Result<(), String> {
        for (path, state) in self.entries.into_iter().rev() {
            write_file_state(&path, state.as_deref())
                .map_err(|e| format!("{COMPENSATION_INCOMPLETE}: {}: {e}", path.display()))?;
        }
        Ok(())
    }
}

/// 依次恢复文件。失败时已动过的文件放回原样并返回错误。
pub fn restore_files(files: &[CheckpointFile]) -> Result<Vec<RestoredFile>, String> {
    let mut journal = Journal::new();
    let mut restored = Vec::new();
    for file in files {
        let delete = !file.existed_before || file.before_content.is_none();
        let content = if delete {
            None
        } else {
            file.before_content.as_deref()
        };
        if let Err(error) = journal.write(Path::new(&file.path), content) {
            journal.compensate()?;
            return Err(error);
        }
        let action = if delete {
            FileAction::Delete
        } else {
            FileAction::Restore
        };
        restored.push(RestoredFile {
            action,
            path: file.path.clone(),
        });
    }
    Ok(restored)
}

/// 不能安全恢复的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileRewindUnsafeReason {
    CheckpointUnreadable,
    ExternalModified,
    FileReadFailed,
    UnsupportedCheckpoint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileRewindSafeFile {
    pub action: FileAction,
    pub operation_count: usize,
    pub path: String,
    pub tool_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileRewindUnsafeFile {
    pub operation_count: usize,
    pub path: String,
    pub reason: FileRewindUnsafeReason,
    pub tool_names: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// 文件级回退的预览。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FileRewindPreview {
    pub can_apply: bool,
    pub safe_files: Vec<FileRewindSafeFile>,
    pub unsafe_files: Vec<FileRewindUnsafeFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileRewindApplyResult {
    pub applied: bool,
    pub preview: FileRewindPreview,
    pub response: String,
}

/// 文件级回退的目标：指定消息集合，或指定检查点，都没有时取最新检查点。
#[derive(Debug, Clone, Default)]
pub struct FileRewindTarget {
    pub checkpoint_id: Option<String>,
    pub message_ids: Vec<String>,
}

struct Operation {
    action: FileAction,
    after: Option<String>,
    before: Option<String>,
    checkpoint_id: String,
    path: PathBuf,
    tool_name: String,
}

#[derive(Default)]
struct Aggregate {
    action: Option<FileAction>,
    operation_count: usize,
    tool_names: BTreeSet<String>,
    unsafe_reason: Option<(FileRewindUnsafeReason, Option<String>)>,
}

impl Aggregate {
    fn tool_names(&self) -> Vec<String> {
        self.tool_names.iter().cloned().collect()
    }
}

fn mark_unsafe(
    aggregates: &mut BTreeMap<String, Aggregate>,
    path: String,
    reason: FileRewindUnsafeReason,
    message: Option<String>,
    tool_name: &str,
) {
    let aggregate = aggregates.entry(path).or_default();
    aggregate.operation_count += 1;
    aggregate.tool_names.insert(tool_name.to_string());
    if aggregate.unsafe_reason.is_none() {
        aggregate.unsafe_reason = Some((reason, message));
    }
}

struct Plan {
    preview: FileRewindPreview,
    operations: Vec<Operation>,
}

fn target_checkpoints(checkpoints: &[Checkpoint], target: &FileRewindTarget) -> Vec<Checkpoint> {
    if !target.message_ids.is_empty() {
        return select_checkpoints_for_messages(checkpoints, &target.message_ids)
            .into_iter()
            .cloned()
            .collect();
    }
    select_checkpoint(checkpoints, target.checkpoint_id.as_deref())
        .into_iter()
        .cloned()
        .collect()
}

fn read_operations(
    session: &Session,
    checkpoints: &[Checkpoint],
    unreadable: &mut Vec<FileRewindUnsafeFile>,
    unsafe_files: &mut BTreeMap<String, Aggregate>,
) -> Vec<Operation> {
    let mut operations = Vec::new();
    for checkpoint in checkpoints {
        let artifact = match read_artifact(session, checkpoint) {
            Ok(artifact) => artifact,
            Err(message) => {
                unreadable.push(FileRewindUnsafeFile {
                    operation_count: checkpoint.file_count.unwrap_or(1).max(1),
                    path: format!("checkpoint:{}", checkpoint.checkpoint_id),
                    reason: FileRewindUnsafeReason::CheckpointUnreadable,
                    tool_names: Vec::new(),
                    message: Some(message),
                });
                continue;
            }
        };
        for file in artifact.files {
            let action = if file.existed_before && file.before_content.is_some() {
                FileAction::Restore
            } else {
                FileAction::Delete
            };
            let Some(after) = file.after_content else {
                mark_unsafe(
                    unsafe_files,
                    file.path,
                    FileRewindUnsafeReason::UnsupportedCheckpoint,
                    None,
                    &artifact.tool_name,
                );
                continue;
            };
            operations.push(Operation {
                action,
                after: Some(after),
                before: file.before_content,
                checkpoint_id: checkpoint.checkpoint_id.clone(),
                path: PathBuf::from(file.path),
                tool_name: artifact.tool_name.clone(),
            });
        }
    }
    operations
}

/// 倒着模拟：最新的变更先撤，文件现状必须等于这次变更写下的内容，否则是外部改过，
/// 恢复会覆盖别人的修改。
fn build_plan(session: &Session, target: &FileRewindTarget) -> Plan {
    let empty = FileRewindPreview::default();
    let transcript = match session.read_transcript() {
        Ok(transcript) => transcript,
        Err(message) => {
            let preview = FileRewindPreview {
                unsafe_files: vec![FileRewindUnsafeFile {
                    operation_count: 1,
                    path: "workspace".to_string(),
                    reason: FileRewindUnsafeReason::CheckpointUnreadable,
                    tool_names: Vec::new(),
                    message: Some(message),
                }],
                ..empty
            };
            return Plan {
                preview,
                operations: Vec::new(),
            };
        }
    };
    let checkpoints = target_checkpoints(transcript.checkpoints(), target);
    if checkpoints.is_empty() {
        return Plan {
            preview: empty,
            operations: Vec::new(),
        };
    }

    let mut unsafe_by_path = BTreeMap::new();
    let mut unreadable = Vec::new();
    let operations = read_operations(session, &checkpoints, &mut unreadable, &mut unsafe_by_path);

    let mut safe_by_path: BTreeMap<String, Aggregate> = BTreeMap::new();
    let mut simulated: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut apply = Vec::new();
    for (index, operation) in operations.iter().enumerate().rev() {
        let key = operation.path.to_string_lossy().to_string();
        let aggregate = safe_by_path.entry(key.clone()).or_default();
        aggregate.operation_count += 1;
        aggregate.tool_names.insert(operation.tool_name.clone());
        aggregate.action = Some(operation.action);
        if unsafe_by_path.contains_key(&key) {
            continue;
        }
        let current = match simulated.get(&key) {
            Some(state) => Ok(state.clone()),
            None => file_state(&operation.path),
        };
        let current = match current {
            Ok(current) => current,
            Err(e) => {
                let reason = FileRewindUnsafeReason::FileReadFailed;
                mark_unsafe(
                    &mut unsafe_by_path,
                    key,
                    reason,
                    Some(e.to_string()),
                    &operation.tool_name,
                );
                continue;
            }
        };
        if current != operation.after {
            let reason = FileRewindUnsafeReason::ExternalModified;
            mark_unsafe(&mut unsafe_by_path, key, reason, None, &operation.tool_name);
            continue;
        }
        simulated.insert(key, operation.before.clone());
        apply.push(index);
    }

    let mut unsafe_files = unreadable;
    for (path, aggregate) in unsafe_by_path {
        safe_by_path.remove(&path);
        let total = operations
            .iter()
            .filter(|o| o.path.to_string_lossy() == path)
            .count();
        let tool_names = aggregate.tool_names();
        let (reason, message) = aggregate
            .unsafe_reason
            .unwrap_or((FileRewindUnsafeReason::UnsupportedCheckpoint, None));
        unsafe_files.push(FileRewindUnsafeFile {
            operation_count: aggregate.operation_count.max(total),
            path,
            reason,
            tool_names,
            message,
        });
    }
    unsafe_files.sort_by(|a, b| a.path.cmp(&b.path));
    let safe_files: Vec<FileRewindSafeFile> = safe_by_path
        .into_iter()
        .map(|(path, aggregate)| FileRewindSafeFile {
            action: aggregate.action.unwrap_or(FileAction::Restore),
            operation_count: aggregate.operation_count,
            tool_names: aggregate.tool_names(),
            path,
        })
        .collect();
    let can_apply = !safe_files.is_empty() && unsafe_files.is_empty();
    let order = if unsafe_files.is_empty() {
        apply
    } else {
        Vec::new()
    };
    Plan {
        preview: FileRewindPreview {
            can_apply,
            safe_files,
            unsafe_files,
        },
        operations: take_in_order(operations, order),
    }
}

fn take_in_order(operations: Vec<Operation>, order: Vec<usize>) -> Vec<Operation> {
    let mut slots: Vec<Option<Operation>> = operations.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|at| slots[at].take())
        .collect()
}

/// 预览文件级回退。
pub fn preview_file_rewind(session: &Session, target: &FileRewindTarget) -> FileRewindPreview {
    build_plan(session, target).preview
}

/// 应用文件级回退。文件全部写成功后调用 `commit_after_apply` 提交组合回退的分支移动；
/// 它失败时文件也放回原样。
pub fn apply_file_rewind(
    session: &mut Session,
    target: &FileRewindTarget,
    commit_after_apply: impl FnOnce(&mut Session) -> Result<(), String>,
) -> Result<FileRewindApplyResult, String> {
    let plan = build_plan(session, target);
    if !plan.preview.can_apply {
        return Ok(FileRewindApplyResult {
            applied: false,
            preview: plan.preview,
            response: NOT_APPLIED_UNSAFE.to_string(),
        });
    }
    let mut journal = Journal::new();
    let mut failure = None;
    for operation in &plan.operations {
        let content = match operation.action {
            FileAction::Delete => None,
            FileAction::Restore => operation.before.as_deref(),
        };
        if let Err(error) = journal.write(&operation.path, content) {
            failure = Some(error);
            break;
        }
    }
    let failure = match failure {
        Some(error) => Some(error),
        None => commit_after_apply(session).err(),
    };
    if let Some(message) = failure {
        journal.compensate()?;
        let mut preview = plan.preview;
        preview.can_apply = false;
        preview.unsafe_files.push(FileRewindUnsafeFile {
            operation_count: 1,
            path: "workspace".to_string(),
            reason: FileRewindUnsafeReason::FileReadFailed,
            tool_names: Vec::new(),
            message: Some(message),
        });
        return Ok(FileRewindApplyResult {
            applied: false,
            preview,
            response: NOT_APPLIED_WRITE_FAILED.to_string(),
        });
    }

    let mut checkpoint_ids: Vec<String> = Vec::new();
    for operation in &plan.operations {
        if !checkpoint_ids.contains(&operation.checkpoint_id) {
            checkpoint_ids.push(operation.checkpoint_id.clone());
        }
    }
    session.append_side_record(&SessionRecord::FileRewind {
        rewind_id: new_rewind_id(),
        checkpoint_ids,
        target_message: target.message_ids.first().cloned(),
        timestamp: chrono::Local::now().to_rfc3339(),
    });
    let count = plan.preview.safe_files.len();
    let plural = if count == 1 { "" } else { "s" };
    Ok(FileRewindApplyResult {
        applied: true,
        preview: plan.preview,
        response: format!("Rewound {count} file{plural} from summary checkpoints."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nocode_providers::Message;
    use serde_json::json;

    struct Fixture {
        _base: tempfile::TempDir,
        workspace: PathBuf,
        session: Session,
    }

    fn fixture() -> Fixture {
        let base = tempfile::tempdir().unwrap();
        let workspace = base.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session =
            Session::create_in(base.path().join("sessions"), None, "p".into(), "m".into());
        session.push(Message::user_text("change it"));
        session.push(Message::assistant_text("working"));
        Fixture {
            _base: base,
            workspace,
            session,
        }
    }

    fn call(id: &str, name: &str, input: serde_json::Value) -> PendingCall {
        PendingCall {
            id: id.into(),
            name: name.into(),
            input,
            input_error: None,
        }
    }

    fn result(id: &str, is_error: bool) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_use_id: id.into(),
            content: "ok".into(),
            is_error,
            images: vec![],
        }
    }

    /// 模拟一次写工具：捕获、写入、提交。
    fn write_through(fixture: &Fixture, id: &str, path: &Path, content: &str) {
        let calls = vec![call(id, "Write", json!({"file_path": path}))];
        let capture = FileCapture::before(&calls, &fixture.workspace);
        std::fs::write(path, content).unwrap();
        capture.commit(&fixture.session, &[result(id, false)]);
    }

    fn checkpoints(session: &Session) -> Vec<Checkpoint> {
        session.read_transcript().unwrap().checkpoints().to_vec()
    }

    #[test]
    fn successful_write_records_before_and_after() {
        let fixture = fixture();
        let path = fixture.workspace.join("a.txt");
        std::fs::write(&path, "old").unwrap();
        write_through(&fixture, "c1", &path, "new");
        let all = checkpoints(&fixture.session);
        assert_eq!(all.len(), 1);
        assert_eq!(
            all[0].message_id,
            fixture.session.runtime.last_prompt_id.clone().unwrap()
        );
        assert_eq!(all[0].tool_message_id, fixture.session.messages[1].meta.id);
        let artifact = read_artifact(&fixture.session, &all[0]).unwrap();
        assert_eq!(artifact.tool_call_id, "c1");
        assert_eq!(artifact.kind, "workspace_file_before_change");
        assert_eq!(artifact.files[0].before_content.as_deref(), Some("old"));
        assert_eq!(artifact.files[0].after_content.as_deref(), Some("new"));
        assert!(artifact.files[0].existed_before);
    }

    #[test]
    fn failed_or_unrelated_calls_leave_no_checkpoint() {
        let fixture = fixture();
        let path = fixture.workspace.join("a.txt");
        let calls = vec![
            call("c1", "edit", json!({"path": path})),
            call("c2", "Read", json!({"file_path": path})),
            call("c3", "Bash", json!({"command": "ls"})),
        ];
        let capture = FileCapture::before(&calls, &fixture.workspace);
        capture.commit(&fixture.session, &[result("c1", true), result("c2", false)]);
        assert!(checkpoints(&fixture.session).is_empty());
    }

    #[test]
    fn same_file_twice_in_a_batch_is_one_checkpoint() {
        let fixture = fixture();
        let path = fixture.workspace.join("a.txt");
        std::fs::write(&path, "v0").unwrap();
        let calls = vec![
            call("c1", "Edit", json!({"file_path": "a.txt"})),
            call("c2", "Edit", json!({"file_path": "a.txt"})),
        ];
        let capture = FileCapture::before(&calls, &fixture.workspace);
        std::fs::write(&path, "v2").unwrap();
        capture.commit(
            &fixture.session,
            &[result("c1", false), result("c2", false)],
        );
        let all = checkpoints(&fixture.session);
        assert_eq!(all.len(), 1);
        let artifact = read_artifact(&fixture.session, &all[0]).unwrap();
        assert_eq!(artifact.tool_call_id, "c2");
        assert_eq!(artifact.files[0].before_content.as_deref(), Some("v0"));
        assert_eq!(artifact.files[0].after_content.as_deref(), Some("v2"));
    }

    #[test]
    fn restore_writes_before_and_deletes_new_files() {
        let fixture = fixture();
        let old = fixture.workspace.join("old.txt");
        let new = fixture.workspace.join("nested/new.txt");
        std::fs::write(&old, "changed").unwrap();
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::write(&new, "created").unwrap();
        let files = vec![
            CheckpointFile {
                path: old.to_string_lossy().into(),
                existed_before: true,
                before_content: Some("original".into()),
                after_content: Some("changed".into()),
            },
            CheckpointFile {
                path: new.to_string_lossy().into(),
                existed_before: false,
                before_content: None,
                after_content: Some("created".into()),
            },
        ];
        let restored = restore_files(&files).unwrap();
        assert_eq!(restored[0].action, FileAction::Restore);
        assert_eq!(restored[1].action, FileAction::Delete);
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "original");
        assert!(!new.exists());
    }

    #[test]
    fn restore_rolls_back_when_a_later_write_fails() {
        let fixture = fixture();
        let good = fixture.workspace.join("good.txt");
        std::fs::write(&good, "current").unwrap();
        // 父路径是普通文件，第二个写入必然失败
        let blocker = fixture.workspace.join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let files = vec![
            CheckpointFile {
                path: good.to_string_lossy().into(),
                existed_before: true,
                before_content: Some("before".into()),
                after_content: None,
            },
            CheckpointFile {
                path: blocker.join("child.txt").to_string_lossy().into(),
                existed_before: true,
                before_content: Some("before".into()),
                after_content: None,
            },
        ];
        assert!(restore_files(&files).is_err());
        assert_eq!(std::fs::read_to_string(&good).unwrap(), "current");
    }

    #[test]
    fn preview_walks_the_chain_backwards() {
        let fixture = fixture();
        let path = fixture.workspace.join("a.txt");
        write_through(&fixture, "c1", &path, "one");
        write_through(&fixture, "c2", &path, "two");
        let target = FileRewindTarget {
            message_ids: vec![fixture.session.runtime.last_prompt_id.clone().unwrap()],
            ..Default::default()
        };
        let preview = preview_file_rewind(&fixture.session, &target);
        assert!(preview.can_apply);
        assert_eq!(preview.safe_files.len(), 1);
        assert_eq!(preview.safe_files[0].operation_count, 2);
        assert_eq!(preview.safe_files[0].action, FileAction::Delete);
        assert_eq!(preview.safe_files[0].tool_names, vec!["Write".to_string()]);
    }

    #[test]
    fn external_change_blocks_apply() {
        let mut fixture = fixture();
        let path = fixture.workspace.join("a.txt");
        std::fs::write(&path, "old").unwrap();
        write_through(&fixture, "c1", &path, "new");
        std::fs::write(&path, "edited by someone else").unwrap();
        let target = FileRewindTarget::default();
        let preview = preview_file_rewind(&fixture.session, &target);
        assert!(!preview.can_apply);
        assert_eq!(
            preview.unsafe_files[0].reason,
            FileRewindUnsafeReason::ExternalModified
        );

        let applied = apply_file_rewind(&mut fixture.session, &target, |_| Ok(())).unwrap();
        assert!(!applied.applied);
        assert_eq!(applied.response, NOT_APPLIED_UNSAFE);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "edited by someone else"
        );
    }

    #[test]
    fn missing_snapshot_is_unsafe_not_a_crash() {
        let mut fixture = fixture();
        let path = fixture.workspace.join("a.txt");
        write_through(&fixture, "c1", &path, "new");
        std::fs::remove_dir_all(fixture.session.artifact_dir()).unwrap();
        let applied = apply_file_rewind(&mut fixture.session, &FileRewindTarget::default(), |_| {
            Ok(())
        })
        .unwrap();
        assert!(!applied.applied);
        assert_eq!(
            applied.preview.unsafe_files[0].reason,
            FileRewindUnsafeReason::CheckpointUnreadable
        );
        assert!(applied.preview.unsafe_files[0]
            .path
            .starts_with("checkpoint:"));
        assert!(path.exists());
    }

    #[test]
    fn apply_restores_and_records_the_rewind() {
        let mut fixture = fixture();
        let path = fixture.workspace.join("a.txt");
        std::fs::write(&path, "old").unwrap();
        write_through(&fixture, "c1", &path, "new");
        let id = checkpoints(&fixture.session)[0].checkpoint_id.clone();
        let applied = apply_file_rewind(&mut fixture.session, &FileRewindTarget::default(), |_| {
            Ok(())
        })
        .unwrap();
        assert!(applied.applied);
        assert_eq!(applied.response, "Rewound 1 file from summary checkpoints.");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(rewound_checkpoints(&fixture.session), vec![id]);
    }

    /// 转录里 `file_rewind` 记录登记的检查点。
    fn rewound_checkpoints(session: &Session) -> Vec<String> {
        std::fs::read_to_string(session.transcript_path())
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<SessionRecord>(line).ok())
            .flat_map(|record| match record {
                SessionRecord::FileRewind { checkpoint_ids, .. } => checkpoint_ids,
                _ => Vec::new(),
            })
            .collect()
    }

    #[test]
    fn failed_commit_puts_files_back() {
        let mut fixture = fixture();
        let path = fixture.workspace.join("a.txt");
        std::fs::write(&path, "old").unwrap();
        write_through(&fixture, "c1", &path, "new");
        let applied = apply_file_rewind(&mut fixture.session, &FileRewindTarget::default(), |_| {
            Err("branch cut failed".to_string())
        })
        .unwrap();
        assert!(!applied.applied);
        assert_eq!(applied.response, NOT_APPLIED_WRITE_FAILED);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert!(rewound_checkpoints(&fixture.session).is_empty());
    }

    #[test]
    fn unknown_target_previews_as_empty() {
        let fixture = fixture();
        let target = FileRewindTarget {
            checkpoint_id: Some("nope".into()),
            ..Default::default()
        };
        assert_eq!(
            preview_file_rewind(&fixture.session, &target),
            FileRewindPreview::default()
        );
    }

    #[test]
    fn traversal_snapshot_ref_is_rejected() {
        let fixture = fixture();
        let checkpoint = Checkpoint {
            checkpoint_id: "c".into(),
            message_id: "m".into(),
            target_message_id: None,
            tool_message_id: None,
            scope: RewindScope::Workspace,
            snapshot_ref: "../../secret.json".into(),
            file_count: None,
        };
        assert!(read_artifact(&fixture.session, &checkpoint).is_err());
    }
}
