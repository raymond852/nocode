//! 回退：移动活动分支头、按检查点恢复文件，以及建立在它们之上的编辑重发与重试。
//!
//! 对应原 `core/src/runtime/methods/{rewind,rewind-message}.ts`、
//! `core/src/runtime/helpers/{rewind,commands}.ts`、`contracts/src/rewind` 与
//! `bootstrap/src/nocode-protocol-v4/commands/handlers/fork-edit-retry.ts`。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nocode_protocol::TurnAttachment;
use nocode_providers::{message_source, ContentBlock, Message, Role};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;

use crate::agent::busy_error;
use crate::checkpoints::{
    apply_file_rewind, preview_file_rewind, read_artifact, restore_files, select_checkpoint,
    select_checkpoints_for_messages, Checkpoint, CheckpointArtifact, FileRewindPreview,
    FileRewindTarget, RestoredFile,
};
use crate::reminders::{self, is_attachment, is_tool_result_message, reminder_message};
use crate::session::{BranchEntry, RewindItem, Session, Transcript};
use crate::session_fork::{self, ForkResult};
use crate::{AgentEvent, AgentHandle, TurnOutput};

/// edit 只能指向最后一轮真实用户输入。
pub const GUARD_LATEST_QUERY_EDIT_ONLY: &str = "guard.latestQueryEditOnly";
/// 有检查点不可安全恢复。
pub const GUARD_WORKSPACE_REWIND_UNSAFE: &str = "guard.workspaceRewindUnsafeFiles";
/// 没有可恢复的文件。
pub const GUARD_WORKSPACE_REWIND_UNAVAILABLE: &str = "guard.workspaceRewindUnavailable";
/// 预览通过但写入时冲突。
pub const GUARD_WORKSPACE_REWIND_CONFLICT: &str = "guard.workspaceRewindApplyConflict";

/// 抢占进行中 turn 的最长等待。
const PREEMPT_TIMEOUT: Duration = Duration::from_secs(30);
const PREEMPT_POLL: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RewindScope {
    Conversation,
    Workspace,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RewindStrategy {
    ActiveChain,
    FileOnly,
    Unavailable,
}

impl RewindStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ActiveChain => "active_chain",
            Self::FileOnly => "file_only",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RewindTargetStatus {
    ActiveChain,
    CoveredByCompact,
    Missing,
}

/// 回退目标的判定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RewindEvaluation {
    pub allowed_scopes: Vec<RewindScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_boundary_id: Option<String>,
    pub reason: String,
    pub strategy: RewindStrategy,
    pub target_status: RewindTargetStatus,
}

fn allowed_scopes(checkpoint_available: bool) -> Vec<RewindScope> {
    if checkpoint_available {
        vec![
            RewindScope::Conversation,
            RewindScope::Workspace,
            RewindScope::Both,
        ]
    } else {
        vec![RewindScope::Conversation]
    }
}

/// 判定目标在活动分支上的位置：压缩只是 provider 历史的派生边界，对话回退可以先切分支
/// 再重建，所以压缩覆盖的目标不要求 fork。
pub fn evaluate_rewind_target(
    items: &[RewindItem],
    scope: RewindScope,
    target: &str,
    checkpoint_available: bool,
) -> RewindEvaluation {
    let target_index = items.iter().position(|item| item.id == target);
    let boundary_index = items.iter().rposition(|item| item.boundary.is_some());
    let compact_boundary_id = boundary_index.and_then(|at| items[at].boundary.clone());
    let evaluation = |allowed_scopes, reason: &str, strategy, target_status| RewindEvaluation {
        allowed_scopes,
        compact_boundary_id: compact_boundary_id.clone(),
        reason: reason.to_string(),
        strategy,
        target_status,
    };
    let Some(target_index) = target_index else {
        return evaluation(
            Vec::new(),
            "target_not_found",
            RewindStrategy::Unavailable,
            RewindTargetStatus::Missing,
        );
    };
    let allowed = allowed_scopes(checkpoint_available);
    let covered = boundary_index.is_some_and(|boundary| target_index < boundary);
    if !covered {
        return if allowed.contains(&scope) {
            evaluation(
                allowed,
                "target_in_active_chain",
                RewindStrategy::ActiveChain,
                RewindTargetStatus::ActiveChain,
            )
        } else {
            evaluation(
                allowed,
                "checkpoint_required_for_workspace_rewind",
                RewindStrategy::Unavailable,
                RewindTargetStatus::ActiveChain,
            )
        };
    }
    if scope == RewindScope::Workspace {
        return if checkpoint_available {
            evaluation(
                vec![RewindScope::Workspace],
                "target_covered_by_compact_file_only_available",
                RewindStrategy::FileOnly,
                RewindTargetStatus::CoveredByCompact,
            )
        } else {
            evaluation(
                Vec::new(),
                "target_covered_by_compact_without_checkpoint",
                RewindStrategy::Unavailable,
                RewindTargetStatus::CoveredByCompact,
            )
        };
    }
    if !allowed.contains(&scope) {
        return evaluation(
            allowed,
            "checkpoint_required_for_workspace_rewind",
            RewindStrategy::Unavailable,
            RewindTargetStatus::CoveredByCompact,
        );
    }
    evaluation(
        allowed,
        "target_covered_by_compact_active_branch_rebuild",
        RewindStrategy::ActiveChain,
        RewindTargetStatus::CoveredByCompact,
    )
}

/// 可回退的用户输入：真实输入和中途引导；摘要、提醒、打断标记、工具结果都不算。
pub fn is_rewindable_prompt(message: &Message) -> bool {
    message.role == Role::User
        && !is_tool_result_message(message)
        && !is_attachment(message)
        && !matches!(
            message.meta.source.as_deref(),
            Some(message_source::COMPACT_SUMMARY | message_source::INTERRUPT)
        )
        && !message
            .meta
            .source
            .as_deref()
            .is_some_and(crate::incoming::is_incoming_source)
}

/// 开启一轮的用户输入：中途引导属于已有的轮。
pub fn is_turn_prompt(message: &Message) -> bool {
    is_rewindable_prompt(message) && message.meta.source.as_deref() != Some(message_source::GUIDE)
}

pub(crate) fn new_rewind_id() -> String {
    format!("rewind_{}", uuid::Uuid::new_v4())
}

/// 回退结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RewindResult {
    pub rewind_id: String,
    pub strategy: RewindStrategy,
    pub response: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evaluation: Option<RewindEvaluation>,
    pub restored_files: Vec<RestoredFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Checkpoint>,
    pub kept_message_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_generation: Option<u64>,
}

impl RewindResult {
    fn unavailable(rewind_id: String, response: String) -> Self {
        Self {
            rewind_id,
            strategy: RewindStrategy::Unavailable,
            response,
            evaluation: None,
            restored_files: Vec::new(),
            checkpoint: None,
            kept_message_count: 0,
            target_message_id: None,
            branch_generation: None,
        }
    }

    /// 回退被拒绝：不改动任何状态。
    fn rejected(
        reason: &str,
        checkpoint_id: Option<&str>,
        message_id: Option<&str>,
        evaluation: Option<RewindEvaluation>,
    ) -> Self {
        let mut result = Self::unavailable(
            new_rewind_id(),
            format_unavailable_rewind_response(reason, checkpoint_id, message_id),
        );
        if let Some(strategy) = evaluation.as_ref().map(|e| e.strategy) {
            result.strategy = strategy;
        }
        result.evaluation = evaluation;
        result.target_message_id = message_id.map(str::to_string);
        result
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// 回退不可用时给用户看的说明。
pub fn format_unavailable_rewind_response(
    reason: &str,
    checkpoint_id: Option<&str>,
    message_id: Option<&str>,
) -> String {
    let target = checkpoint_id.map(|id| format!(" {id}")).unwrap_or_default();
    let message_target = message_id.map(|id| format!(" {id}")).unwrap_or_default();
    match reason {
        "no_checkpoint_available" => "No workspace checkpoint is available yet.".to_string(),
        "target_checkpoint_not_found" => {
            if message_id.is_some() {
                format!("No workspace checkpoint was found for message{message_target}.")
            } else {
                format!("Checkpoint{target} was not found.")
            }
        }
        "target_message_not_found" => {
            format!("Message{message_target} is not available in the active conversation branch.")
        }
        "target_message_is_not_user_prompt" => {
            format!("Message{message_target} is not a rewindable user prompt.")
        }
        "checkpoint_snapshot_unavailable" => {
            format!("Checkpoint{target} cannot be restored because its snapshot artifact is unavailable.")
        }
        "target_covered_by_compact_requires_fork" => {
            let shown = if message_target.is_empty() {
                &target
            } else {
                &message_target
            };
            format!("Message{shown} is covered by compact for conversation rewind; create a fork to rewind conversation history.")
        }
        other => format!("Workspace rewind is unavailable: {other}."),
    }
}

fn file_lines(restored: &[RestoredFile]) -> String {
    restored
        .iter()
        .map(|file| format!("{} {}", file.action.as_str(), file.path))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 跳过空行拼正文：恢复 0 个文件时列表那一行不占位。
pub(crate) fn join_lines(lines: &[String]) -> String {
    lines
        .iter()
        .filter(|line| !line.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

fn workspace_notice_body(
    checkpoint: &Checkpoint,
    strategy: RewindStrategy,
    restored: &[RestoredFile],
    rewind_id: &str,
) -> String {
    join_lines(&[
        "Workspace rewind applied.".to_string(),
        format!("rewindId: {rewind_id}"),
        format!("checkpointId: {}", checkpoint.checkpoint_id),
        format!("strategy: {}", strategy.as_str()),
        format!("restoredFiles: {}", restored.len()),
        file_lines(restored),
        "Conversation history was not rewritten by this file restore.".to_string(),
    ])
}

/// `/rewind` 的状态行。
pub fn format_rewind_status(session: &Session) -> Result<String, String> {
    let transcript = session.read_transcript()?;
    let Some(checkpoint) = select_checkpoint(transcript.checkpoints(), None) else {
        return Ok("No workspace checkpoint is available yet.".to_string());
    };
    let file_text = match checkpoint.file_count {
        Some(count) => format!("{count} file{}", plural(count)),
        None => "unknown files".to_string(),
    };
    Ok(format!(
        "Latest checkpoint: {} ({file_text}). Run /rewind latest to restore workspace files from it.",
        checkpoint.checkpoint_id
    ))
}

const FILE_ONLY_NOTE: &str =
    " Workspace files were restored; conversation history stayed at the compacted context.";

fn strategy_note(strategy: RewindStrategy) -> &'static str {
    if strategy == RewindStrategy::FileOnly {
        FILE_ONLY_NOTE
    } else {
        ""
    }
}

/// 恢复一个检查点。不给 id 时取最新。
pub fn rewind_workspace_to_checkpoint(
    session: &mut Session,
    target: Option<&str>,
) -> Result<RewindResult, String> {
    let transcript = session.read_transcript()?;
    let Some(checkpoint) = select_checkpoint(transcript.checkpoints(), target).cloned() else {
        let reason = if target.is_some() {
            "target_checkpoint_not_found"
        } else {
            "no_checkpoint_available"
        };
        return Ok(RewindResult::rejected(reason, target, None, None));
    };
    let evaluation = evaluate_rewind_target(
        transcript.timeline(),
        RewindScope::Workspace,
        checkpoint.target(),
        true,
    );
    let checkpoint_id = checkpoint.checkpoint_id.clone();
    if !matches!(
        evaluation.strategy,
        RewindStrategy::ActiveChain | RewindStrategy::FileOnly
    ) {
        let reason = evaluation.reason.clone();
        return Ok(RewindResult::rejected(
            &reason,
            Some(&checkpoint_id),
            None,
            Some(evaluation),
        ));
    }
    let artifact = match read_artifact(session, &checkpoint) {
        Ok(artifact) => artifact,
        Err(e) => {
            tracing::warn!("workspace rewind checkpoint read failed: {e}");
            return Ok(RewindResult::rejected(
                "checkpoint_snapshot_unavailable",
                Some(&checkpoint_id),
                None,
                Some(evaluation),
            ));
        }
    };
    let restored = restore_files(&artifact.files)?;
    let rewind_id = new_rewind_id();
    let strategy = evaluation.strategy;
    let body = workspace_notice_body(&checkpoint, strategy, &restored, &rewind_id);
    session.push(reminder_message(reminders::SOURCE_REWIND_NOTICE, &body));
    let response = format!(
        "Rewound workspace to checkpoint {checkpoint_id}: restored {} file{}.{}",
        restored.len(),
        plural(restored.len()),
        strategy_note(strategy)
    );
    Ok(RewindResult {
        rewind_id,
        strategy,
        response,
        evaluation: Some(evaluation),
        restored_files: restored,
        checkpoint: Some(checkpoint),
        kept_message_count: 0,
        target_message_id: None,
        branch_generation: None,
    })
}

/// 恢复挂在这条消息上的最新检查点。
pub fn rewind_workspace_to_message(
    session: &mut Session,
    target: &str,
) -> Result<RewindResult, String> {
    let transcript = session.read_transcript()?;
    let ids = [target.to_string()];
    let selected = select_checkpoints_for_messages(transcript.checkpoints(), &ids);
    let Some(checkpoint) = selected.last() else {
        return Ok(RewindResult::rejected(
            "target_checkpoint_not_found",
            None,
            Some(target),
            None,
        ));
    };
    let checkpoint_id = checkpoint.checkpoint_id.clone();
    rewind_workspace_to_checkpoint(session, Some(&checkpoint_id))
}

/// provider 历史范围内的活动分支：压缩边界之前只留保留尾部。
fn compact_scoped_branch(transcript: &Transcript) -> Vec<BranchEntry> {
    let ids: HashSet<String> = transcript
        .provider_history()
        .iter()
        .filter_map(|message| message.meta.id.clone())
        .collect();
    let mut branch = transcript.branch();
    branch.retain(|entry| ids.contains(&entry.id));
    branch
}

fn branch_items(entries: &[BranchEntry]) -> Vec<RewindItem> {
    entries
        .iter()
        .map(|entry| RewindItem {
            id: entry.id.clone(),
            boundary: entry.boundary.clone(),
        })
        .collect()
}

/// 消息级撤销可能跨过多个文件变更：先读全所有快照，再从新到旧写文件，这样快照缺失
/// 这类可预见的失败不会发生在工作区已经半回退之后。
fn rewind_workspace_cascade(session: &mut Session, target: &str) -> Result<RewindResult, String> {
    let transcript = session.read_transcript()?;
    let active = compact_scoped_branch(&transcript);
    let mut suffix: Vec<String> = match active.iter().position(|entry| entry.id == target) {
        Some(at) => active[at..].iter().map(|entry| entry.id.clone()).collect(),
        None => Vec::new(),
    };
    if suffix.is_empty() {
        suffix.push(target.to_string());
    }
    let checkpoints: Vec<Checkpoint> =
        select_checkpoints_for_messages(transcript.checkpoints(), &suffix)
            .into_iter()
            .cloned()
            .collect();
    let (Some(baseline), Some(latest)) = (checkpoints.first(), checkpoints.last()) else {
        return Ok(RewindResult::rejected(
            "target_checkpoint_not_found",
            None,
            Some(target),
            None,
        ));
    };
    if checkpoints.len() == 1 {
        return rewind_workspace_to_checkpoint(session, Some(&latest.checkpoint_id));
    }

    let evaluation =
        evaluate_rewind_target(&branch_items(&active), RewindScope::Workspace, target, true);
    if !matches!(
        evaluation.strategy,
        RewindStrategy::ActiveChain | RewindStrategy::FileOnly
    ) {
        let reason = evaluation.reason.clone();
        return Ok(RewindResult::rejected(
            &reason,
            Some(&latest.checkpoint_id),
            Some(target),
            Some(evaluation),
        ));
    }
    let mut artifacts: Vec<CheckpointArtifact> = Vec::new();
    for checkpoint in checkpoints.iter().rev() {
        match read_artifact(session, checkpoint) {
            Ok(artifact) => artifacts.push(artifact),
            Err(e) => {
                tracing::warn!("workspace cascade rewind checkpoint read failed: {e}");
                return Ok(RewindResult::rejected(
                    "checkpoint_snapshot_unavailable",
                    Some(&checkpoint.checkpoint_id),
                    Some(target),
                    None,
                ));
            }
        }
    }
    let files: Vec<_> = artifacts
        .into_iter()
        .flat_map(|artifact| artifact.files)
        .collect();
    let restored = restore_files(&files)?;

    let rewind_id = new_rewind_id();
    let strategy = evaluation.strategy;
    let body = format!(
        "{}\nrestoredCheckpoints: {}",
        workspace_notice_body(baseline, strategy, &restored, &rewind_id),
        checkpoints.len()
    );
    session.push(reminder_message(reminders::SOURCE_REWIND_NOTICE, &body));
    let response = format!(
        "Rewound workspace through {} checkpoint{} to checkpoint {}: restored {} file{}.{}",
        checkpoints.len(),
        plural(checkpoints.len()),
        baseline.checkpoint_id,
        restored.len(),
        plural(restored.len()),
        strategy_note(strategy)
    );
    Ok(RewindResult {
        rewind_id,
        strategy,
        response,
        evaluation: Some(evaluation),
        restored_files: restored,
        checkpoint: Some(baseline.clone()),
        kept_message_count: 0,
        target_message_id: Some(target.to_string()),
        branch_generation: None,
    })
}

enum ConversationPlan {
    Available {
        evaluation: RewindEvaluation,
        head: Option<String>,
        kept: usize,
        rewind_id: String,
        effective_target: String,
    },
    Unavailable {
        evaluation: Option<RewindEvaluation>,
        reason: String,
    },
}

/// 目标定位只看分支、不看压缩：回退目标可以在当前压缩边界之前。
fn build_conversation_plan(
    session: &Session,
    target: &str,
    remap_assistant_anchor: bool,
) -> Result<ConversationPlan, String> {
    let branch = session.read_transcript()?.branch();
    let requested = branch.iter().position(|entry| entry.id == target);
    let mut index = requested;
    if remap_assistant_anchor {
        if let Some(at) = requested {
            if !is_rewindable_prompt(&branch[at].message) {
                index = branch[..at]
                    .iter()
                    .rposition(|entry| is_rewindable_prompt(&entry.message));
            }
        }
    }
    let effective = index.map_or(target, |at| branch[at].id.as_str());
    let evaluation = evaluate_rewind_target(
        &branch_items(&branch),
        RewindScope::Conversation,
        effective,
        false,
    );
    let Some(index) = index.filter(|_| evaluation.strategy == RewindStrategy::ActiveChain) else {
        let reason = if index.is_some() {
            evaluation.reason.clone()
        } else if requested.is_some() {
            "target_message_is_not_user_prompt".to_string()
        } else {
            "target_message_not_found".to_string()
        };
        return Ok(ConversationPlan::Unavailable {
            evaluation: Some(evaluation),
            reason,
        });
    };
    let entry = &branch[index];
    if !is_rewindable_prompt(&entry.message) {
        return Ok(ConversationPlan::Unavailable {
            evaluation: Some(evaluation),
            reason: "target_message_is_not_user_prompt".to_string(),
        });
    }
    Ok(ConversationPlan::Available {
        evaluation,
        head: entry.head_before.clone(),
        kept: index,
        rewind_id: new_rewind_id(),
        effective_target: entry.id.clone(),
    })
}

fn apply_conversation_plan(
    session: &mut Session,
    plan: ConversationPlan,
    target: &str,
) -> Result<RewindResult, String> {
    let (evaluation, head, kept, rewind_id, effective_target) = match plan {
        ConversationPlan::Available {
            evaluation,
            head,
            kept,
            rewind_id,
            effective_target,
        } => (evaluation, head, kept, rewind_id, effective_target),
        // 没提交的回退不留痕：不写记录，也不动分支
        ConversationPlan::Unavailable { evaluation, reason } => {
            return Ok(RewindResult::rejected(
                &reason,
                None,
                Some(target),
                evaluation,
            ));
        }
    };
    let generation = session.commit_rewind(&rewind_id, &effective_target, head)?;
    crate::goals::refresh_goal_state_after_rewind(session);
    Ok(RewindResult {
        rewind_id,
        strategy: evaluation.strategy,
        response: format!("Rewound conversation to before message {target}."),
        evaluation: Some(evaluation),
        restored_files: Vec::new(),
        checkpoint: None,
        kept_message_count: kept,
        target_message_id: Some(target.to_string()),
        branch_generation: Some(generation),
    })
}

/// 把活动分支回退到目标用户输入之前。纯对话范围（`None` 或 `Conversation`）允许用同一轮的
/// assistant 消息当锚点；其它范围要求目标就是用户输入。
pub fn rewind_conversation_to_message(
    session: &mut Session,
    scope: Option<RewindScope>,
    target: &str,
) -> Result<RewindResult, String> {
    let remap = matches!(scope, None | Some(RewindScope::Conversation));
    let plan = build_conversation_plan(session, target, remap)?;
    apply_conversation_plan(session, plan, target)
}

/// 按范围回退到某条消息。
pub fn rewind_to_message(
    session: &mut Session,
    scope: RewindScope,
    target: &str,
) -> Result<RewindResult, String> {
    match scope {
        RewindScope::Workspace => rewind_workspace_to_message(session, target),
        RewindScope::Both => {
            let workspace = rewind_workspace_to_message(session, target)?;
            if workspace.strategy != RewindStrategy::ActiveChain {
                return Ok(workspace);
            }
            let mut conversation = rewind_conversation_to_message(session, Some(scope), target)?;
            conversation.response = format!("{}\n{}", workspace.response, conversation.response);
            Ok(conversation)
        }
        RewindScope::Conversation => rewind_conversation_to_message(session, Some(scope), target),
    }
}

/// 消息级撤销：跨过目标之后的全部检查点。
pub fn rewind_cascade_to_message(
    session: &mut Session,
    scope: RewindScope,
    target: &str,
) -> Result<RewindResult, String> {
    match scope {
        RewindScope::Workspace => rewind_workspace_cascade(session, target),
        RewindScope::Both => {
            let plan = build_conversation_plan(session, target, false)?;
            if matches!(plan, ConversationPlan::Unavailable { .. }) {
                return apply_conversation_plan(session, plan, target);
            }
            let workspace = rewind_workspace_cascade(session, target)?;
            if workspace.strategy != RewindStrategy::ActiveChain {
                return Ok(workspace);
            }
            // 恢复文件的说明晚于分支判定写入，它属于新分支
            let notice = session.messages.last().cloned();
            let mut conversation = apply_conversation_plan(session, plan, target)?;
            if let Some(notice) = notice {
                session.push(fresh_copy(&notice));
            }
            conversation.response = format!("{}\n{}", workspace.response, conversation.response);
            Ok(conversation)
        }
        RewindScope::Conversation => rewind_conversation_to_message(session, Some(scope), target),
    }
}

/// `/rewind` 与 `/fork` 解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedRewindCommand {
    Status,
    Apply { checkpoint: Option<String> },
    Fork { checkpoint: Option<String> },
    Message { scope: RewindScope, message: String },
    CascadeMessage { scope: RewindScope, message: String },
}

fn scope_from_command(value: &str) -> Option<RewindScope> {
    match value {
        "conversation" | "message" => Some(RewindScope::Conversation),
        "code" | "workspace" => Some(RewindScope::Workspace),
        "both" => Some(RewindScope::Both),
        _ => None,
    }
}

fn parse_message_args(args: &str) -> Option<(RewindScope, String)> {
    let parts: Vec<&str> = args.split_whitespace().collect();
    let [scope, message] = parts.as_slice() else {
        return None;
    };
    Some((scope_from_command(scope)?, (*message).to_string()))
}

fn parse_fork_args(args: &str) -> ParsedRewindCommand {
    let checkpoint = (!args.is_empty() && args != "latest").then(|| args.to_string());
    ParsedRewindCommand::Fork { checkpoint }
}

/// 解析 `/rewind` 与 `/fork`；不是这两个命令时返回 None。
pub fn parse_rewind_command(input: &str) -> Option<ParsedRewindCommand> {
    let trimmed = input.trim();
    if trimmed == "/fork" {
        return Some(ParsedRewindCommand::Fork { checkpoint: None });
    }
    if let Some(args) = trimmed.strip_prefix("/fork ") {
        return Some(parse_fork_args(args.trim()));
    }
    if trimmed == "/rewind" {
        return Some(ParsedRewindCommand::Status);
    }
    let args = trimmed.strip_prefix("/rewind ")?.trim();
    if args.is_empty() || args == "status" || args == "help" || args == "-h" {
        return Some(ParsedRewindCommand::Status);
    }
    if args == "fork" {
        return Some(ParsedRewindCommand::Fork { checkpoint: None });
    }
    if let Some(rest) = args.strip_prefix("fork ") {
        return Some(parse_fork_args(rest.trim()));
    }
    if let Some(rest) = args.strip_prefix("cascade ") {
        if let Some((scope, message)) = parse_message_args(rest.trim()) {
            return Some(ParsedRewindCommand::CascadeMessage { scope, message });
        }
    }
    if let Some((scope, message)) = parse_message_args(args) {
        return Some(ParsedRewindCommand::Message { scope, message });
    }
    if args == "latest" {
        return Some(ParsedRewindCommand::Apply { checkpoint: None });
    }
    Some(ParsedRewindCommand::Apply {
        checkpoint: Some(args.to_string()),
    })
}

/// 命令执行结果。
#[derive(Debug, Clone)]
pub enum RewindOutcome {
    Status(String),
    Rewound(Box<RewindResult>),
    /// 前端切到新会话。
    Forked(Box<ForkResult>),
}

impl RewindOutcome {
    /// 给用户看的回复。
    pub fn response(&self) -> &str {
        match self {
            Self::Status(text) => text,
            Self::Rewound(result) => &result.response,
            Self::Forked(result) => &result.response,
        }
    }
}

/// 执行一条解析好的命令。
pub fn execute_rewind_command(
    session: &mut Session,
    command: ParsedRewindCommand,
) -> Result<RewindOutcome, String> {
    let rewound = |result: RewindResult| RewindOutcome::Rewound(Box::new(result));
    Ok(match command {
        ParsedRewindCommand::Status => RewindOutcome::Status(format_rewind_status(session)?),
        ParsedRewindCommand::Apply { checkpoint } => rewound(rewind_workspace_to_checkpoint(
            session,
            checkpoint.as_deref(),
        )?),
        ParsedRewindCommand::Fork { checkpoint } => RewindOutcome::Forked(Box::new(
            session_fork::fork_workspace_from_checkpoint(session, checkpoint.as_deref())?,
        )),
        ParsedRewindCommand::Message { scope, message } => {
            rewound(rewind_to_message(session, scope, &message)?)
        }
        ParsedRewindCommand::CascadeMessage { scope, message } => {
            rewound(rewind_cascade_to_message(session, scope, &message)?)
        }
    })
}

/// 编辑重发时怎么处理工作区。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WorkspaceMode {
    /// 只回退对话。
    #[default]
    Preserve,
    /// 这一轮的文件改动一起撤销。
    Rewind,
}

/// 编辑最后一条用户输入。
#[derive(Debug, Clone)]
pub struct EditRequest {
    pub target_message_id: String,
    pub new_text: String,
    /// `None` 保留原附件；`Some` 换成这些附件，空列表表示清空。
    pub attachments: Option<Vec<TurnAttachment>>,
    pub workspace_mode: WorkspaceMode,
}

/// 编辑结果。
#[derive(Debug, Clone)]
pub enum EditOutcome {
    /// 工作区不能安全回退：对话和文件都没动。
    Blocked {
        reason_code: &'static str,
        preview: FileRewindPreview,
    },
    Completed(TurnOutput),
}

/// 重发一轮要提交的内容：用户输入和紧跟它的附件提醒，身份重新分配。
fn fresh_copy(message: &Message) -> Message {
    let mut copy = message.clone();
    copy.meta.id = None;
    copy.meta.parent = None;
    copy.meta.timestamp = None;
    copy
}

fn turn_input(branch: &[BranchEntry], prompt: usize) -> Vec<Message> {
    let mut input = vec![fresh_copy(&branch[prompt].message)];
    input.extend(
        branch[prompt + 1..]
            .iter()
            .take_while(|entry| {
                entry.message.meta.source.as_deref() == Some(reminders::SOURCE_PROMPT_ATTACHMENT)
            })
            .map(|entry| fresh_copy(&entry.message)),
    );
    input
}

/// 换掉文本、保留图片和文件块。
fn replace_text(message: &mut Message, text: &str) {
    message
        .content
        .retain(|block| !matches!(block, ContentBlock::Text { .. }));
    if !text.is_empty() || message.content.is_empty() {
        message.content.insert(
            0,
            ContentBlock::Text {
                text: text.to_string(),
            },
        );
    }
}

fn has_attachment_blocks(message: &Message) -> bool {
    message
        .content
        .iter()
        .any(|block| !matches!(block, ContentBlock::Text { .. }))
}

/// `message_id` 所在那一轮的全部消息 id，文件撤销按它们找检查点。引导输入也算在这一轮里。
pub fn turn_message_ids(session: &Session, message_id: &str) -> Result<Vec<String>, String> {
    let branch = session.read_transcript()?.branch();
    let found = branch
        .iter()
        .position(|entry| entry.id == message_id)
        .ok_or_else(|| format!("message not found: {message_id}"))?;
    let start = branch[..=found]
        .iter()
        .rposition(|entry| is_turn_prompt(&entry.message))
        .ok_or_else(|| format!("message not in a turn: {message_id}"))?;
    let end = branch[found + 1..]
        .iter()
        .position(|entry| is_turn_prompt(&entry.message))
        .map_or(branch.len(), |offset| found + 1 + offset);
    Ok(branch[start..end]
        .iter()
        .map(|entry| entry.id.clone())
        .collect())
}

/// 最后一条可编辑的用户输入和 assistant 回复的 id。转录读不出来时都没有。
pub fn latest_message_ids(session: &Session) -> (Option<String>, Option<String>) {
    let Ok(transcript) = session.read_transcript() else {
        return (None, None);
    };
    let branch = transcript.branch();
    let user = latest_prompt(&branch).map(|at| branch[at].id.clone());
    let assistant = latest_reply(&branch).map(|(reply, _)| branch[reply].id.clone());
    (user, assistant)
}

/// 这一轮新落盘的用户输入：活动分支上排在 `head_before`（开始前的末尾）之后的最后一条。
/// 开始前的末尾已不在活动分支上（编辑回退过）时分不清，返回 None。
pub fn prompt_after(session: &Session, head_before: Option<&str>) -> Option<String> {
    let transcript = session.read_transcript().ok()?;
    let branch = transcript.branch();
    let start = match head_before {
        Some(id) => branch.iter().position(|entry| entry.id == id)? + 1,
        None => 0,
    };
    let at = latest_prompt(&branch)?;
    (at >= start).then(|| branch[at].id.clone())
}

/// 这一轮用户输入之后的全部消息 id，文件回退按它们找检查点。
fn suffix_ids(branch: &[BranchEntry], prompt: usize) -> Vec<String> {
    branch[prompt..]
        .iter()
        .map(|entry| entry.id.clone())
        .collect()
}

fn latest_prompt(branch: &[BranchEntry]) -> Option<usize> {
    branch
        .iter()
        .rposition(|entry| is_rewindable_prompt(&entry.message))
}

/// 最新的 assistant 回复及其所属轮的用户输入。
fn latest_reply(branch: &[BranchEntry]) -> Option<(usize, usize)> {
    let reply = branch.iter().rposition(|entry| {
        entry.message.role == Role::Assistant && !entry.message.text().trim().is_empty()
    })?;
    let prompt = branch[..reply]
        .iter()
        .rposition(|entry| is_turn_prompt(&entry.message))?;
    Some((reply, prompt))
}

fn require_active_chain(result: RewindResult, target: &str) -> Result<(), String> {
    if result.strategy != RewindStrategy::ActiveChain {
        return Err(format!(
            "conversation rewind unavailable for {target}: {}",
            result.strategy.as_str()
        ));
    }
    Ok(())
}

impl AgentHandle {
    /// 执行 `/rewind` 或 `/fork`。和 turn 互斥。
    pub async fn run_rewind_command(
        &self,
        session: Arc<Mutex<Session>>,
        command: ParsedRewindCommand,
    ) -> Result<RewindOutcome, String> {
        let session_id = session.lock().await.id.clone();
        let Some(guard) = self
            .begin_exclusive(&session, CancellationToken::new())
            .await
        else {
            return Err(busy_error(&session_id));
        };
        let result = execute_rewind_command(&mut *session.lock().await, command);
        drop(guard);
        result
    }

    /// 打断进行中的 turn 并等它收尾。
    async fn preempt_active_turn(&self, session_id: &str) -> Result<(), String> {
        if !self.has_active_turn(session_id) {
            return Ok(());
        }
        self.interrupt_session(session_id);
        let deadline = Instant::now() + PREEMPT_TIMEOUT;
        while self.has_active_turn(session_id) {
            if Instant::now() >= deadline {
                return Err(busy_error(session_id));
            }
            tokio::time::sleep(PREEMPT_POLL).await;
        }
        Ok(())
    }

    /// 编辑最后一条用户输入并重发：先截断这一轮，再按新内容开始新的一轮。
    pub async fn edit_user_query(
        &self,
        session: Arc<Mutex<Session>>,
        request: EditRequest,
        tx: mpsc::Sender<AgentEvent>,
    ) -> Result<EditOutcome, String> {
        let EditRequest {
            target_message_id: target,
            new_text,
            attachments,
            workspace_mode,
        } = request;
        let session_id = session.lock().await.id.clone();
        let branch = session.lock().await.read_transcript()?.branch();
        let prompt = latest_prompt(&branch).filter(|&at| branch[at].id == target).ok_or_else(|| {
            format!("{GUARD_LATEST_QUERY_EDIT_ONLY}: editUserQuery target {target} 不是最后一轮 real user query")
        })?;
        // 附件要在截断之前解析：引用失效得在历史还完整时暴露
        let mut input = match &attachments {
            Some(attachments) => crate::attachments::build_user_messages(
                &new_text,
                attachments,
                &self.tool_context().cwd(),
            ),
            None => {
                let mut input = turn_input(&branch, prompt);
                replace_text(&mut input[0], &new_text);
                input
            }
        };
        let has_input =
            !new_text.trim().is_empty() || input.len() > 1 || has_attachment_blocks(&input[0]);
        if !has_input {
            return Err("proto.invalidPayload: input must not be empty".to_string());
        }
        // 重发时带上页面 widget 现在的状态（原轮的快照不在 turn_input 里）
        if let Some((data_dir, id)) = self.gen_ui_state_source(&session_id) {
            input.extend(crate::gen_ui::state_reminder(&data_dir, &id));
        }

        self.preempt_active_turn(&session_id).await?;
        let Some(guard) = self
            .begin_exclusive(&session, CancellationToken::new())
            .await
        else {
            return Err(busy_error(&session_id));
        };
        let transcript_len = {
            let mut session = session.lock().await;
            if workspace_mode == WorkspaceMode::Rewind {
                let target_files = FileRewindTarget {
                    checkpoint_id: None,
                    message_ids: suffix_ids(&branch, prompt),
                };
                let preview = preview_file_rewind(&session, &target_files);
                if !preview.can_apply {
                    let reason_code = if preview.unsafe_files.is_empty() {
                        GUARD_WORKSPACE_REWIND_UNAVAILABLE
                    } else {
                        GUARD_WORKSPACE_REWIND_UNSAFE
                    };
                    return Ok(EditOutcome::Blocked {
                        reason_code,
                        preview,
                    });
                }
                let applied = apply_file_rewind(&mut session, &target_files, |session| {
                    let result = rewind_conversation_to_message(session, None, &target)?;
                    require_active_chain(result, &target)
                })?;
                if !applied.applied {
                    return Ok(EditOutcome::Blocked {
                        reason_code: GUARD_WORKSPACE_REWIND_CONFLICT,
                        preview: applied.preview,
                    });
                }
            } else {
                let result = rewind_conversation_to_message(&mut session, None, &target)?;
                require_active_chain(result, &target)?;
            }
            std::fs::metadata(session.transcript_path()).map_or(0, |meta| meta.len())
        };
        drop(guard);
        let rewound = AgentEvent::ConversationRewound { transcript_len };
        let _ = tx.send(rewound).await;
        let output = self
            .submit_inner(session, input, None, None, None, tx)
            .await?;
        Ok(EditOutcome::Completed(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoints::FileCapture;
    use crate::model_step::PendingCall;
    use crate::session::CompactionParts;
    use serde_json::json;
    use std::path::{Path, PathBuf};

    fn item(id: &str) -> RewindItem {
        RewindItem {
            id: id.into(),
            boundary: None,
        }
    }

    fn boundary(id: &str) -> RewindItem {
        RewindItem {
            id: format!("compact_boundary:{id}"),
            boundary: Some(id.into()),
        }
    }

    #[test]
    fn evaluation_matrix() {
        use RewindScope::{Both, Conversation, Workspace};
        use RewindStrategy::{ActiveChain, FileOnly, Unavailable};
        let items = vec![item("before"), boundary("b1"), item("after")];

        let missing = evaluate_rewind_target(&items, Conversation, "nope", true);
        assert_eq!(missing.reason, "target_not_found");
        assert_eq!(missing.strategy, Unavailable);
        assert_eq!(missing.target_status, RewindTargetStatus::Missing);
        assert_eq!(missing.compact_boundary_id.as_deref(), Some("b1"));

        let active = evaluate_rewind_target(&items, Conversation, "after", false);
        assert_eq!(active.reason, "target_in_active_chain");
        assert_eq!(active.strategy, ActiveChain);
        assert_eq!(active.allowed_scopes, vec![Conversation]);

        let no_checkpoint = evaluate_rewind_target(&items, Workspace, "after", false);
        assert_eq!(
            no_checkpoint.reason,
            "checkpoint_required_for_workspace_rewind"
        );
        assert_eq!(no_checkpoint.strategy, Unavailable);

        let file_only = evaluate_rewind_target(&items, Workspace, "before", true);
        assert_eq!(
            file_only.reason,
            "target_covered_by_compact_file_only_available"
        );
        assert_eq!(file_only.strategy, FileOnly);
        assert_eq!(
            file_only.target_status,
            RewindTargetStatus::CoveredByCompact
        );

        let covered = evaluate_rewind_target(&items, Workspace, "before", false);
        assert_eq!(
            covered.reason,
            "target_covered_by_compact_without_checkpoint"
        );
        assert_eq!(covered.strategy, Unavailable);

        let rebuild = evaluate_rewind_target(&items, Conversation, "before", false);
        assert_eq!(
            rebuild.reason,
            "target_covered_by_compact_active_branch_rebuild"
        );
        assert_eq!(rebuild.strategy, ActiveChain);

        let both = evaluate_rewind_target(&items, Both, "before", false);
        assert_eq!(both.reason, "checkpoint_required_for_workspace_rewind");
        assert_eq!(both.target_status, RewindTargetStatus::CoveredByCompact);
    }

    #[test]
    fn unavailable_responses_are_verbatim() {
        let cases = [
            (
                "no_checkpoint_available",
                None,
                None,
                "No workspace checkpoint is available yet.",
            ),
            (
                "target_checkpoint_not_found",
                Some("c1"),
                None,
                "Checkpoint c1 was not found.",
            ),
            (
                "target_checkpoint_not_found",
                None,
                Some("m1"),
                "No workspace checkpoint was found for message m1.",
            ),
            (
                "target_message_not_found",
                None,
                Some("m1"),
                "Message m1 is not available in the active conversation branch.",
            ),
            (
                "target_message_is_not_user_prompt",
                None,
                Some("m1"),
                "Message m1 is not a rewindable user prompt.",
            ),
            (
                "checkpoint_snapshot_unavailable",
                Some("c1"),
                None,
                "Checkpoint c1 cannot be restored because its snapshot artifact is unavailable.",
            ),
            (
                "target_not_found",
                None,
                None,
                "Workspace rewind is unavailable: target_not_found.",
            ),
        ];
        for (reason, checkpoint, message, expected) in cases {
            assert_eq!(
                format_unavailable_rewind_response(reason, checkpoint, message),
                expected
            );
        }
    }

    #[test]
    fn parses_commands_like_the_original() {
        use ParsedRewindCommand as C;
        let conversation = RewindScope::Conversation;
        assert_eq!(parse_rewind_command("hello"), None);
        assert_eq!(parse_rewind_command("/rewinder"), None);
        assert_eq!(parse_rewind_command(" /rewind "), Some(C::Status));
        assert_eq!(parse_rewind_command("/rewind status"), Some(C::Status));
        assert_eq!(parse_rewind_command("/rewind -h"), Some(C::Status));
        assert_eq!(
            parse_rewind_command("/rewind latest"),
            Some(C::Apply { checkpoint: None })
        );
        assert_eq!(
            parse_rewind_command("/rewind checkpoint_1"),
            Some(C::Apply {
                checkpoint: Some("checkpoint_1".into())
            })
        );
        assert_eq!(
            parse_rewind_command("/rewind message m1"),
            Some(C::Message {
                scope: conversation,
                message: "m1".into()
            })
        );
        assert_eq!(
            parse_rewind_command("/rewind code m1"),
            Some(C::Message {
                scope: RewindScope::Workspace,
                message: "m1".into()
            })
        );
        assert_eq!(
            parse_rewind_command("/rewind cascade both m1"),
            Some(C::CascadeMessage {
                scope: RewindScope::Both,
                message: "m1".into()
            })
        );
        assert_eq!(
            parse_rewind_command("/fork"),
            Some(C::Fork { checkpoint: None })
        );
        assert_eq!(
            parse_rewind_command("/fork latest"),
            Some(C::Fork { checkpoint: None })
        );
        assert_eq!(
            parse_rewind_command("/rewind fork c1"),
            Some(C::Fork {
                checkpoint: Some("c1".into())
            })
        );
    }

    struct Fixture {
        _base: tempfile::TempDir,
        workspace: PathBuf,
        session: Session,
    }

    fn fixture() -> Fixture {
        let base = tempfile::tempdir().unwrap();
        let workspace = base.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let session =
            Session::create_in(base.path().join("sessions"), None, "p".into(), "m".into());
        Fixture {
            _base: base,
            workspace,
            session,
        }
    }

    impl Fixture {
        fn turn(&mut self, prompt: &str, reply: &str) -> (String, String) {
            self.session.push(Message::user_text(prompt));
            let user = self.session.head().unwrap().to_string();
            self.session.push(Message::assistant_text(reply));
            (user, self.session.head().unwrap().to_string())
        }

        fn write(&self, id: &str, path: &Path, content: &str) {
            let calls = vec![PendingCall {
                id: id.into(),
                name: "Write".into(),
                input: json!({"file_path": path}),
                input_error: None,
            }];
            let capture = FileCapture::before(&calls, &self.workspace);
            std::fs::write(path, content).unwrap();
            capture.commit(
                &self.session,
                &[ContentBlock::ToolResult {
                    tool_use_id: id.into(),
                    content: "ok".into(),
                    is_error: false,
                    images: vec![],
                }],
            );
        }

        fn checkpoints(&self) -> Vec<Checkpoint> {
            self.session
                .read_transcript()
                .unwrap()
                .checkpoints()
                .to_vec()
        }

        fn texts(&self) -> Vec<String> {
            self.session.messages.iter().map(Message::text).collect()
        }
    }

    #[test]
    fn conversation_rewind_keeps_the_prefix_and_survives_reload() {
        let mut f = fixture();
        f.turn("one", "first");
        let (second, _) = f.turn("two", "second");
        let result = rewind_conversation_to_message(&mut f.session, None, &second).unwrap();
        assert_eq!(result.strategy, RewindStrategy::ActiveChain);
        assert_eq!(
            result.response,
            format!("Rewound conversation to before message {second}.")
        );
        assert_eq!(result.kept_message_count, 2);
        assert_eq!(result.branch_generation, Some(1));
        assert_eq!(f.texts(), vec!["one", "first"]);

        f.session.push(Message::user_text("two again"));
        let dir = f.session.transcript_path().parent().unwrap().to_path_buf();
        let loaded = Session::load_from(dir, &f.session.id).unwrap();
        let texts: Vec<String> = loaded.messages.iter().map(Message::text).collect();
        assert_eq!(texts, vec!["one", "first", "two again"]);
        assert_eq!(loaded.branch_generation(), 1);
        // 旧分支留在文件里
        let raw = std::fs::read_to_string(f.session.transcript_path()).unwrap();
        assert!(raw.contains("\"second\""));
    }

    #[test]
    fn assistant_anchor_only_remaps_for_pure_conversation_scope() {
        let mut f = fixture();
        let (user, assistant) = f.turn("one", "first");
        let strict = rewind_to_message(&mut f.session, RewindScope::Both, &assistant).unwrap();
        assert_eq!(strict.strategy, RewindStrategy::Unavailable);
        assert_eq!(
            strict.response,
            format!("No workspace checkpoint was found for message {assistant}.")
        );

        let strict =
            rewind_conversation_to_message(&mut f.session, Some(RewindScope::Both), &assistant)
                .unwrap();
        assert_eq!(
            strict.response,
            format!("Message {assistant} is not a rewindable user prompt.")
        );
        assert_eq!(f.texts().len(), 2);

        let remapped = rewind_conversation_to_message(&mut f.session, None, &assistant).unwrap();
        assert_eq!(remapped.strategy, RewindStrategy::ActiveChain);
        assert_eq!(
            remapped.response,
            format!("Rewound conversation to before message {assistant}.")
        );
        assert!(f.session.messages.is_empty());
        assert_ne!(user, assistant);
    }

    #[test]
    fn reminders_are_not_rewind_targets_but_are_walked_past() {
        let mut f = fixture();
        f.session.push(Message::user_text("one"));
        let prompt = f.session.head().unwrap().to_string();
        f.session
            .push(reminder_message(reminders::SOURCE_TODO, "todo"));
        let reminder = f.session.head().unwrap().to_string();
        f.session.push(Message::assistant_text("reply"));

        let strict =
            rewind_conversation_to_message(&mut f.session, Some(RewindScope::Both), &reminder)
                .unwrap();
        assert_eq!(strict.strategy, RewindStrategy::ActiveChain);
        assert_eq!(
            strict.response,
            format!("Message {reminder} is not a rewindable user prompt.")
        );

        let remapped = rewind_conversation_to_message(&mut f.session, None, &reminder).unwrap();
        assert_eq!(remapped.kept_message_count, 0);
        assert!(f.session.messages.is_empty());
        assert_ne!(prompt, reminder);
    }

    #[test]
    fn failed_turns_only_report_their_own_prompt() {
        let mut f = fixture();
        assert_eq!(prompt_after(&f.session, None), None);
        let (first, _) = f.turn("one", "first");
        // 空会话的第一轮
        assert_eq!(
            prompt_after(&f.session, None).as_deref(),
            Some(first.as_str())
        );

        let head = f.session.head().map(str::to_string);
        // 这一轮的输入还没落盘就失败了：不能把上一轮的输入算给它
        assert_eq!(prompt_after(&f.session, head.as_deref()), None);
        f.session.push(Message::user_text("two"));
        let second = f.session.head().unwrap().to_string();
        assert_eq!(
            prompt_after(&f.session, head.as_deref()).as_deref(),
            Some(second.as_str())
        );

        // 开始前的末尾被编辑回退掉了，分不清哪条是这一轮的
        rewind_conversation_to_message(&mut f.session, None, &first).unwrap();
        f.session.push(Message::user_text("one again"));
        assert_eq!(prompt_after(&f.session, head.as_deref()), None);
    }

    #[test]
    fn unknown_target_records_nothing() {
        let mut f = fixture();
        f.turn("one", "first");
        let before = std::fs::read_to_string(f.session.transcript_path()).unwrap();
        let result = rewind_conversation_to_message(&mut f.session, None, "nope").unwrap();
        assert_eq!(result.strategy, RewindStrategy::Unavailable);
        assert_eq!(
            result.response,
            "Message nope is not available in the active conversation branch."
        );
        assert_eq!(
            std::fs::read_to_string(f.session.transcript_path()).unwrap(),
            before
        );
    }

    #[test]
    fn rewind_before_compaction_rebuilds_the_full_history() {
        let mut f = fixture();
        f.turn("one", "first");
        let (second, _) = f.turn("two", "second");
        let tail = f.session.messages[3].clone();
        f.session.apply_compaction(
            "auto",
            CompactionParts {
                leading: Vec::new(),
                summary: Message::user_text("summary").with_source(message_source::COMPACT_SUMMARY),
                preserved: vec![tail],
                attachments: Vec::new(),
            },
            10,
        );
        f.session.runtime.compact_failures = 2;
        f.turn("three", "third");
        assert_eq!(f.texts(), vec!["summary", "second", "three", "third"]);

        let result = rewind_conversation_to_message(&mut f.session, None, &second).unwrap();
        assert_eq!(result.strategy, RewindStrategy::ActiveChain);
        assert_eq!(
            result.evaluation.unwrap().target_status,
            RewindTargetStatus::CoveredByCompact
        );
        assert_eq!(f.texts(), vec!["one", "first"]);
        assert_eq!(f.session.runtime.compact_failures, 0);
    }

    #[test]
    fn workspace_rewind_restores_and_leaves_a_notice() {
        let mut f = fixture();
        let (user, _) = f.turn("one", "first");
        let path = f.workspace.join("a.txt");
        std::fs::write(&path, "old").unwrap();
        f.write("c1", &path, "new");
        let checkpoint = f.checkpoints()[0].checkpoint_id.clone();

        let status = format_rewind_status(&f.session).unwrap();
        assert_eq!(
            status,
            format!("Latest checkpoint: {checkpoint} (1 file). Run /rewind latest to restore workspace files from it.")
        );

        let result = rewind_workspace_to_message(&mut f.session, &user).unwrap();
        assert_eq!(result.strategy, RewindStrategy::ActiveChain);
        assert_eq!(
            result.response,
            format!("Rewound workspace to checkpoint {checkpoint}: restored 1 file.")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        let notice = f.session.messages.last().unwrap();
        assert_eq!(
            notice.meta.source.as_deref(),
            Some(reminders::SOURCE_REWIND_NOTICE)
        );
        let body = reminders::reminder_body(notice).unwrap();
        assert!(body.starts_with("Workspace rewind applied.\nrewindId: rewind_"));
        assert!(body.contains(&format!(
            "checkpointId: {checkpoint}\nstrategy: active_chain\nrestoredFiles: 1\nrestore {}\n",
            path.display()
        )));
        assert!(body.ends_with("Conversation history was not rewritten by this file restore."));
    }

    #[test]
    fn workspace_rewind_after_compaction_is_file_only() {
        let mut f = fixture();
        f.turn("one", "first");
        let path = f.workspace.join("a.txt");
        f.write("c1", &path, "new");
        f.session.apply_compaction(
            "auto",
            CompactionParts {
                leading: Vec::new(),
                summary: Message::user_text("summary").with_source(message_source::COMPACT_SUMMARY),
                preserved: Vec::new(),
                attachments: Vec::new(),
            },
            10,
        );
        let result = rewind_workspace_to_checkpoint(&mut f.session, None).unwrap();
        assert_eq!(result.strategy, RewindStrategy::FileOnly);
        assert!(result.response.ends_with(FILE_ONLY_NOTE));
        assert!(!path.exists());
    }

    #[test]
    fn missing_snapshot_makes_rewind_unavailable() {
        let mut f = fixture();
        f.turn("one", "first");
        f.write("c1", &f.workspace.join("a.txt"), "new");
        let id = f.checkpoints()[0].checkpoint_id.clone();
        std::fs::remove_dir_all(f.session.artifact_dir()).unwrap();
        let result = rewind_workspace_to_checkpoint(&mut f.session, Some(&id)).unwrap();
        assert_eq!(
            result.response,
            format!(
                "Checkpoint {id} cannot be restored because its snapshot artifact is unavailable."
            )
        );
        assert_eq!(f.texts().len(), 2);
    }

    #[test]
    fn no_checkpoints_reports_status_and_refuses() {
        let mut f = fixture();
        assert_eq!(
            format_rewind_status(&f.session).unwrap(),
            "No workspace checkpoint is available yet."
        );
        let latest = rewind_workspace_to_checkpoint(&mut f.session, None).unwrap();
        assert_eq!(latest.response, "No workspace checkpoint is available yet.");
        let missing = rewind_workspace_to_checkpoint(&mut f.session, Some("c9")).unwrap();
        assert_eq!(missing.response, "Checkpoint c9 was not found.");
    }

    #[test]
    fn cascade_restores_every_checkpoint_after_the_target_newest_first() {
        let mut f = fixture();
        let (first, _) = f.turn("one", "first");
        let path = f.workspace.join("a.txt");
        std::fs::write(&path, "v0").unwrap();
        f.write("c1", &path, "v1");
        f.turn("two", "second");
        f.write("c2", &path, "v2");
        f.write("c3", &f.workspace.join("b.txt"), "created");

        let result =
            rewind_cascade_to_message(&mut f.session, RewindScope::Workspace, &first).unwrap();
        let baseline = f.checkpoints()[0].checkpoint_id.clone();
        assert_eq!(
            result.response,
            format!("Rewound workspace through 3 checkpoints to checkpoint {baseline}: restored 3 files.")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v0");
        assert!(!f.workspace.join("b.txt").exists());
        let body = reminders::reminder_body(f.session.messages.last().unwrap()).unwrap();
        assert!(body.ends_with("\nrestoredCheckpoints: 3"));
    }

    #[test]
    fn cascade_reads_all_snapshots_before_touching_files() {
        let mut f = fixture();
        let (first, _) = f.turn("one", "first");
        let path = f.workspace.join("a.txt");
        f.write("c1", &path, "v1");
        f.write("c2", &path, "v2");
        let oldest = f.checkpoints()[0].clone();
        std::fs::remove_file(f.session.artifact_dir().join(&oldest.snapshot_ref)).unwrap();
        let result =
            rewind_cascade_to_message(&mut f.session, RewindScope::Workspace, &first).unwrap();
        assert_eq!(
            result.response,
            format!(
                "Checkpoint {} cannot be restored because its snapshot artifact is unavailable.",
                oldest.checkpoint_id
            )
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v2");
    }

    #[test]
    fn cascade_both_rewinds_files_then_conversation_and_keeps_the_notice() {
        let mut f = fixture();
        f.turn("zero", "reply zero");
        let (target, _) = f.turn("one", "first");
        let path = f.workspace.join("a.txt");
        f.write("c1", &path, "v1");
        f.turn("two", "second");
        f.write("c2", &path, "v2");

        let result = rewind_cascade_to_message(&mut f.session, RewindScope::Both, &target).unwrap();
        assert_eq!(result.strategy, RewindStrategy::ActiveChain);
        let lines: Vec<&str> = result.response.lines().collect();
        assert!(lines[0].starts_with("Rewound workspace through 2 checkpoints"));
        assert_eq!(
            lines[1],
            format!("Rewound conversation to before message {target}.")
        );
        assert!(!path.exists());
        assert_eq!(f.session.messages.len(), 3);
        assert_eq!(
            f.session.messages[2].meta.source.as_deref(),
            Some(reminders::SOURCE_REWIND_NOTICE)
        );

        let dir = f.session.transcript_path().parent().unwrap().to_path_buf();
        let loaded = Session::load_from(dir, &f.session.id).unwrap();
        assert_eq!(loaded.messages.len(), 3);
    }

    #[test]
    fn cascade_both_precheck_rejects_before_touching_files() {
        let mut f = fixture();
        let (_, assistant) = f.turn("one", "first");
        let path = f.workspace.join("a.txt");
        f.write("c1", &path, "v1");
        let result =
            rewind_cascade_to_message(&mut f.session, RewindScope::Both, &assistant).unwrap();
        assert_eq!(
            result.response,
            format!("Message {assistant} is not a rewindable user prompt.")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v1");
    }

    #[test]
    fn both_scope_drops_the_notice_with_the_old_branch() {
        let mut f = fixture();
        let (target, _) = f.turn("one", "first");
        let path = f.workspace.join("a.txt");
        f.write("c1", &path, "v1");
        let result = rewind_to_message(&mut f.session, RewindScope::Both, &target).unwrap();
        assert_eq!(result.strategy, RewindStrategy::ActiveChain);
        assert!(f.session.messages.is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn execute_routes_every_action() {
        let mut f = fixture();
        let (user, _) = f.turn("one", "first");
        let status = execute_rewind_command(&mut f.session, ParsedRewindCommand::Status).unwrap();
        assert_eq!(
            status.response(),
            "No workspace checkpoint is available yet."
        );
        let command = parse_rewind_command(&format!("/rewind conversation {user}")).unwrap();
        let rewound = execute_rewind_command(&mut f.session, command).unwrap();
        assert!(matches!(rewound, RewindOutcome::Rewound(_)));
        assert!(f.session.messages.is_empty());
    }

    mod turns {
        use super::*;
        use crate::{AgentConfig, AlwaysAllowGate};
        use async_trait::async_trait;
        use futures::Stream;
        use nocode_providers::{
            CompletionRequest, ModelClient, ProviderError, RetryPolicy, StopReason, StreamEvent,
            Usage,
        };
        use nocode_tools::{PermissionKind, Tool, ToolContext, ToolOutcome};
        use std::collections::VecDeque;
        use std::pin::Pin;

        fn stop(reason: StopReason) -> StreamEvent {
            StreamEvent::MessageStop {
                stop_reason: reason,
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    ..Usage::default()
                },
            }
        }

        fn text(reply: &str) -> Vec<StreamEvent> {
            vec![
                StreamEvent::TextDelta(reply.into()),
                stop(StopReason::EndTurn),
            ]
        }

        fn write_call(id: &str, path: &Path, content: &str) -> Vec<StreamEvent> {
            vec![
                StreamEvent::ToolUseStart {
                    id: id.into(),
                    name: "Write".into(),
                },
                StreamEvent::ToolInputDelta {
                    id: id.into(),
                    json: json!({"file_path": path, "content": content}).to_string(),
                },
                stop(StopReason::ToolUse),
            ]
        }

        /// 空事件列表表示这次请求挂起到被打断。
        #[derive(Default)]
        struct Client {
            replies: Mutex<VecDeque<Vec<StreamEvent>>>,
            requests: Mutex<Vec<CompletionRequest>>,
        }

        #[async_trait]
        impl ModelClient for Client {
            async fn stream(
                &self,
                req: &CompletionRequest,
            ) -> Result<
                Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>,
                ProviderError,
            > {
                self.requests.lock().await.push(req.clone());
                let events = self
                    .replies
                    .lock()
                    .await
                    .pop_front()
                    .expect("script exhausted");
                if events.is_empty() {
                    return Ok(Box::pin(futures::stream::pending()));
                }
                Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
            }
        }

        struct WriteTool;

        #[async_trait]
        impl Tool for WriteTool {
            fn name(&self) -> &'static str {
                "Write"
            }
            fn description(&self) -> &'static str {
                "write"
            }
            fn input_schema(&self) -> serde_json::Value {
                json!({"type": "object"})
            }
            fn permission(&self) -> PermissionKind {
                PermissionKind::Write
            }
            async fn execute(&self, input: &serde_json::Value, _ctx: &ToolContext) -> ToolOutcome {
                let path = input["file_path"].as_str().unwrap();
                std::fs::write(path, input["content"].as_str().unwrap()).unwrap();
                ToolOutcome::ok("written")
            }
        }

        struct Harness {
            _base: tempfile::TempDir,
            client: Arc<Client>,
            agent: Arc<AgentHandle>,
            session: Arc<Mutex<Session>>,
        }

        fn harness(replies: Vec<Vec<StreamEvent>>) -> Harness {
            let base = tempfile::tempdir().unwrap();
            let workspace = base.path().join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            let client = Arc::new(Client {
                replies: Mutex::new(replies.into()),
                requests: Mutex::default(),
            });
            let config = AgentConfig {
                model: "test-model".into(),
                retry: RetryPolicy {
                    base_delay_ms: 0,
                    jitter: false,
                    ..RetryPolicy::default()
                },
                ..AgentConfig::default()
            };
            let agent = Arc::new(AgentHandle::new(
                client.clone(),
                vec![Arc::new(WriteTool)],
                Arc::new(ToolContext::new(&workspace)),
                Arc::new(AlwaysAllowGate),
                config,
            ));
            let session =
                Session::create_in(base.path().join("sessions"), None, "p".into(), "m".into());
            Harness {
                _base: base,
                client,
                agent,
                session: Arc::new(Mutex::new(session)),
            }
        }

        fn sink() -> mpsc::Sender<AgentEvent> {
            let (tx, mut rx) = mpsc::channel(1024);
            tokio::spawn(async move { while rx.recv().await.is_some() {} });
            tx
        }

        impl Harness {
            async fn run(&self, text: &str) {
                self.agent
                    .submit(self.session.clone(), text, sink())
                    .await
                    .unwrap();
            }

            async fn texts(&self) -> Vec<String> {
                self.session
                    .lock()
                    .await
                    .messages
                    .iter()
                    .map(Message::text)
                    .collect()
            }

            async fn id_of(&self, text: &str) -> String {
                let session = self.session.lock().await;
                let message = session.messages.iter().find(|m| m.text() == text).unwrap();
                message.meta.id.clone().unwrap()
            }

            async fn checkpoints(&self) -> Vec<Checkpoint> {
                self.session
                    .lock()
                    .await
                    .read_transcript()
                    .unwrap()
                    .checkpoints()
                    .to_vec()
            }

            fn edit(&self, target: String, new_text: &str) -> EditRequest {
                EditRequest {
                    target_message_id: target,
                    new_text: new_text.into(),
                    attachments: None,
                    workspace_mode: WorkspaceMode::Preserve,
                }
            }
        }

        #[tokio::test]
        async fn tool_step_records_a_checkpoint_under_the_turn_prompt() {
            let probe = tempfile::tempdir().unwrap();
            let path = probe.path().join("a.txt");
            std::fs::write(&path, "old").unwrap();
            let h = harness(vec![write_call("c1", &path, "new"), text("done")]);
            h.run("change it").await;
            let checkpoints = h.checkpoints().await;
            assert_eq!(checkpoints.len(), 1);
            assert_eq!(checkpoints[0].message_id, h.id_of("change it").await);
            let session = h.session.lock().await;
            let artifact = read_artifact(&session, &checkpoints[0]).unwrap();
            assert_eq!(artifact.tool_name, "Write");
            assert_eq!(artifact.files[0].before_content.as_deref(), Some("old"));
            assert_eq!(artifact.files[0].after_content.as_deref(), Some("new"));
        }

        #[tokio::test]
        async fn edit_truncates_the_turn_and_reruns_with_new_text() {
            let h = harness(vec![text("first"), text("second")]);
            h.run("original").await;
            let target = h.id_of("original").await;
            let outcome = h
                .agent
                .edit_user_query(h.session.clone(), h.edit(target, "edited"), sink())
                .await
                .unwrap();
            assert!(matches!(outcome, EditOutcome::Completed(_)));
            assert_eq!(h.texts().await, vec!["edited", "second"]);
            let requests = h.client.requests.lock().await;
            let last = requests.last().unwrap();
            assert_eq!(
                last.messages
                    .iter()
                    .filter(|m| m.text().contains("original"))
                    .count(),
                0
            );
        }

        #[tokio::test]
        async fn edit_keeps_the_original_attachments_by_default() {
            let h = harness(vec![text("first"), text("second")]);
            let image = ContentBlock::Image {
                media_type: "image/png".into(),
                data: "AAAA".into(),
                name: None,
            };
            let input = vec![
                Message::new(
                    Role::User,
                    vec![
                        ContentBlock::Text {
                            text: "original".into(),
                        },
                        image,
                    ],
                ),
                reminder_message(reminders::SOURCE_PROMPT_ATTACHMENT, "file body"),
            ];
            h.agent
                .submit_inner(h.session.clone(), input, None, None, None, sink())
                .await
                .unwrap();
            let target = h.id_of("original").await;
            h.agent
                .edit_user_query(h.session.clone(), h.edit(target, "edited"), sink())
                .await
                .unwrap();
            let session = h.session.lock().await;
            assert_eq!(session.messages[0].text(), "edited");
            assert!(matches!(
                session.messages[0].content[1],
                ContentBlock::Image { .. }
            ));
            assert_eq!(
                session.messages[1].meta.source.as_deref(),
                Some(reminders::SOURCE_PROMPT_ATTACHMENT)
            );
            assert_eq!(session.messages[2].text(), "second");
        }

        #[tokio::test]
        async fn edit_can_clear_attachments_but_not_everything() {
            let h = harness(vec![text("first"), text("second")]);
            h.run("original").await;
            let target = h.id_of("original").await;
            let mut empty = h.edit(target.clone(), "  ");
            empty.attachments = Some(Vec::new());
            let error = h
                .agent
                .edit_user_query(h.session.clone(), empty, sink())
                .await
                .unwrap_err();
            assert_eq!(error, "proto.invalidPayload: input must not be empty");
            assert_eq!(h.texts().await, vec!["original", "first"]);

            let mut cleared = h.edit(target, "edited");
            cleared.attachments = Some(Vec::new());
            h.agent
                .edit_user_query(h.session.clone(), cleared, sink())
                .await
                .unwrap();
            assert_eq!(h.texts().await, vec!["edited", "second"]);
        }

        #[tokio::test]
        async fn edit_only_targets_the_latest_prompt() {
            let h = harness(vec![text("first"), text("second")]);
            h.run("one").await;
            h.run("two").await;
            let older = h.id_of("one").await;
            let error = h
                .agent
                .edit_user_query(h.session.clone(), h.edit(older.clone(), "x"), sink())
                .await
                .unwrap_err();
            assert_eq!(
                error,
                format!("guard.latestQueryEditOnly: editUserQuery target {older} 不是最后一轮 real user query")
            );
            assert_eq!(h.texts().await.len(), 4);
        }

        #[tokio::test]
        async fn edit_with_workspace_rewind_undoes_the_turn_files() {
            let probe = tempfile::tempdir().unwrap();
            let path = probe.path().join("a.txt");
            std::fs::write(&path, "old").unwrap();
            let h = harness(vec![
                write_call("c1", &path, "new"),
                text("done"),
                text("redo"),
            ]);
            h.run("change it").await;
            let target = h.id_of("change it").await;
            let mut request = h.edit(target, "change it better");
            request.workspace_mode = WorkspaceMode::Rewind;
            let outcome = h
                .agent
                .edit_user_query(h.session.clone(), request, sink())
                .await
                .unwrap();
            assert!(matches!(outcome, EditOutcome::Completed(_)));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
            assert_eq!(h.texts().await, vec!["change it better", "redo"]);
        }

        #[tokio::test]
        async fn edit_blocks_when_files_changed_outside() {
            let probe = tempfile::tempdir().unwrap();
            let path = probe.path().join("a.txt");
            std::fs::write(&path, "old").unwrap();
            let h = harness(vec![write_call("c1", &path, "new"), text("done")]);
            h.run("change it").await;
            std::fs::write(&path, "someone else").unwrap();
            let target = h.id_of("change it").await;
            let mut request = h.edit(target, "edited");
            request.workspace_mode = WorkspaceMode::Rewind;
            let outcome = h
                .agent
                .edit_user_query(h.session.clone(), request, sink())
                .await
                .unwrap();
            let EditOutcome::Blocked {
                reason_code,
                preview,
            } = outcome
            else {
                panic!("expected a blocked edit");
            };
            assert_eq!(reason_code, GUARD_WORKSPACE_REWIND_UNSAFE);
            assert!(!preview.can_apply);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "someone else");
            assert_eq!(
                h.texts().await.first().map(String::as_str),
                Some("change it")
            );
            assert!(!h.agent.has_active_turn(&h.session.lock().await.id));
        }

        #[tokio::test]
        async fn edit_without_file_changes_cannot_rewind_the_workspace() {
            let h = harness(vec![text("first")]);
            h.run("one").await;
            let target = h.id_of("one").await;
            let mut request = h.edit(target, "edited");
            request.workspace_mode = WorkspaceMode::Rewind;
            let outcome = h
                .agent
                .edit_user_query(h.session.clone(), request, sink())
                .await
                .unwrap();
            assert!(matches!(
                outcome,
                EditOutcome::Blocked {
                    reason_code: GUARD_WORKSPACE_REWIND_UNAVAILABLE,
                    ..
                }
            ));
        }

        #[tokio::test]
        async fn edit_preempts_a_running_turn() {
            let h = harness(vec![Vec::new(), text("after edit")]);
            let id = h.session.lock().await.id.clone();
            let running = {
                let (agent, session) = (h.agent.clone(), h.session.clone());
                tokio::spawn(async move { agent.submit(session, "original", sink()).await })
            };
            while h.client.requests.lock().await.is_empty() {
                tokio::task::yield_now().await;
            }
            assert!(h.agent.has_active_turn(&id));
            let target = h.id_of("original").await;
            h.agent
                .edit_user_query(h.session.clone(), h.edit(target, "edited"), sink())
                .await
                .unwrap();
            running.await.unwrap().unwrap();
            assert_eq!(h.texts().await, vec!["edited", "after edit"]);
        }

        #[tokio::test]
        async fn rewind_command_is_refused_during_a_turn() {
            let h = harness(vec![Vec::new()]);
            let id = h.session.lock().await.id.clone();
            let running = {
                let (agent, session) = (h.agent.clone(), h.session.clone());
                tokio::spawn(async move { agent.submit(session, "original", sink()).await })
            };
            while h.client.requests.lock().await.is_empty() {
                tokio::task::yield_now().await;
            }
            let error = h
                .agent
                .run_rewind_command(h.session.clone(), ParsedRewindCommand::Status)
                .await
                .unwrap_err();
            assert_eq!(error, busy_error(&id));
            h.agent.interrupt_session(&id);
            running.await.unwrap().unwrap();
        }
    }

    #[test]
    fn rewinding_keeps_the_goal_and_tells_the_model_again() {
        use crate::goals::{GoalStatus, SessionGoal};
        use crate::reminders::SOURCE_RESUME_GOAL_STATE;
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("sessions");
        let mut session = Session::create_in(dir.clone(), None, "p".into(), "m".into());
        session.push(Message::user_text("one"));
        session.push(Message::assistant_text("first"));
        session.push(Message::user_text("two"));
        let target = session.head().unwrap().to_string();
        session.push(Message::assistant_text("second"));
        let goal = SessionGoal::new(&session.id, "ship it".into(), GoalStatus::Active, None, 1);
        session.store_goal(Some(goal.clone()));

        let count = |session: &Session| {
            session
                .messages
                .iter()
                .filter(|m| m.meta.source.as_deref() == Some(SOURCE_RESUME_GOAL_STATE))
                .count()
        };
        let result = rewind_conversation_to_message(&mut session, None, &target).unwrap();
        assert_eq!(result.kept_message_count, 2);
        assert_eq!(session.goal, Some(goal.clone()));
        assert_eq!(count(&session), 1);
        assert_eq!(session.messages.len(), 3);

        // 回退写下的状态提醒在活动分支上，恢复时读得到
        let reloaded = Session::load_from(dir, &session.id).unwrap();
        assert_eq!(count(&reloaded), 1);
        assert_eq!(reloaded.goal, Some(goal));
    }

    #[test]
    fn rewinding_without_a_goal_adds_nothing() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("sessions");
        let mut session = Session::create_in(dir, None, "p".into(), "m".into());
        session.push(Message::user_text("one"));
        let target = session.head().unwrap().to_string();
        rewind_conversation_to_message(&mut session, None, &target).unwrap();
        assert!(session.messages.is_empty());
    }
}
