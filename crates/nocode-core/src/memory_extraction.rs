//! 记忆抽取：成功的 turn 之后，后台 agent 把对话里值得记住的内容写进记忆目录。
//!
//! 调度按会话串行：运行中再次调度只保留最新一份快照。游标记录已处理到的消息，
//! 抽取成功或判定跳过才前进。用的是内存里的历史：压缩切走游标时按「找不到游标」处理，
//! 和原版一致地重新看全部现存消息。

use std::fmt;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use nocode_providers::{message_source, ContentBlock, Message, Role};
use serde_json::Value;
use tokio::sync::{watch, Mutex};
use tokio_util::sync::CancellationToken;

use crate::agent::AgentHandle;
use crate::memory_agent::{
    format_memory_manifest, input_file_path, resolve_contained_memory_file_path,
    run_memory_agent_loop, scan_memory_manifest, MemoryAgentContext, MemoryManifestEntry,
    MemoryPaths,
};
use crate::reminders::{is_attachment, is_tool_result_message};
use crate::rewind::is_rewindable_prompt;
use crate::session::Session;

const MINIMUM_USER_WORDS: usize = 3;
const EXTRACTION_MAX_TURNS: u32 = 5;

/// 一次抽取的结果；只有成功才推进游标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryExtractionStatus {
    Success,
    Error,
    Aborted,
}

/// 调度时的历史快照。
#[derive(Debug, Clone)]
pub struct MemoryExtractionSnapshot {
    pub boundary_message_id: String,
    pub messages: Vec<Message>,
    pub memory_root: PathBuf,
    pub working_directory: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryExtractionSkipReason {
    DirectMemoryWrite,
    NoUserProse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryExtractionDecision {
    Run {
        message_count: usize,
    },
    Skip {
        message_count: usize,
        reason: MemoryExtractionSkipReason,
    },
}

pub fn build_memory_extraction_prompt(
    manifest: &[MemoryManifestEntry],
    message_count: usize,
) -> String {
    let existing_memories = if manifest.is_empty() {
        String::new()
    } else {
        format!(
            "\n\n## Existing memory files\n\n{}\n\nCheck this list before writing — update an existing file rather than creating a duplicate.",
            format_memory_manifest(manifest)
        )
    };
    [
        format!("You are now acting as the memory extraction subagent. Analyze the most recent ~{message_count} messages above and use them to update your persistent memory systems."),
        String::new(),
        "Available tools: Read, Grep, Glob, read-only Bash (ls/find/cat/stat/wc/head/tail and similar), and Edit/Write for paths inside the memory directory only, and Bash rm with paths inside the memory directory only. All other tools — MCP, Agent, write-capable Bash, etc — will be denied.".to_string(),
        String::new(),
        "You have a limited turn budget. Edit requires a prior Read of the same file, so the efficient strategy is: turn 1 — issue all Read calls in parallel for every file you might update; turn 2 — issue all Write/Edit calls in parallel. Do not interleave reads and writes across multiple turns.".to_string(),
        String::new(),
        format!("You MUST only use content from the last ~{message_count} messages to update your persistent memories. Do not waste any turns attempting to investigate or verify that content further — no grepping source files, no reading code to confirm a pattern exists, no git commands.{existing_memories}"),
        String::new(),
        "If nothing is worth saving, output only 'Nothing to save.' Do not explain why.".to_string(),
        String::new(),
        "If the user explicitly asks you to remember something, save it immediately as whichever type fits best. If they ask you to forget something, find and remove the relevant entry.".to_string(),
        String::new(),
        "Apply the memory types, what-not-to-save criteria, and frontmatter format from the Memory section of your system prompt — it is already in your context above.".to_string(),
    ]
    .join("\n")
}

/// 对话消息：隐藏提醒不算，中断标记算。工具结果在原版里是 assistant 消息的一部分，也不单独算。
fn is_conversation_message(message: &Message) -> bool {
    if is_tool_result_message(message) {
        return false;
    }
    !is_attachment(message) || message.meta.source.as_deref() == Some(message_source::INTERRUPT)
}

fn message_id(message: &Message) -> Option<&str> {
    message.meta.id.as_deref()
}

fn cursor_index(messages: &[Message], cursor: &str) -> Option<usize> {
    messages
        .iter()
        .position(|message| message_id(message) == Some(cursor))
}

fn count_messages_after_cursor(messages: &[Message], cursor: Option<&str>) -> usize {
    let start = cursor
        .and_then(|c| cursor_index(messages, c))
        .map_or(0, |index| index + 1);
    messages[start..]
        .iter()
        .filter(|m| is_conversation_message(m))
        .count()
}

/// 游标之后的消息；给了游标却找不到时返回 None。
fn messages_after_found_cursor<'a>(
    messages: &'a [Message],
    cursor: Option<&str>,
) -> Option<&'a [Message]> {
    match cursor {
        None => Some(messages),
        Some(cursor) => cursor_index(messages, cursor).map(|index| &messages[index + 1..]),
    }
}

fn is_memory_mutation(block: &ContentBlock, paths: MemoryPaths<'_>) -> bool {
    let ContentBlock::ToolUse { name, input, .. } = block else {
        return false;
    };
    match name.to_ascii_lowercase().as_str() {
        "write" | "edit" => input_file_path(input).is_some_and(|file_path| {
            !file_path.is_empty() && resolve_contained_memory_file_path(file_path, paths).is_some()
        }),
        // 旧的 memory 工具直接写在记忆目录里
        "memory" => matches!(
            input.get("action").and_then(Value::as_str),
            Some("save" | "delete")
        ),
        _ => false,
    }
}

fn contains_direct_memory_write(snapshot: &MemoryExtractionSnapshot, cursor: Option<&str>) -> bool {
    let Some(messages) = messages_after_found_cursor(&snapshot.messages, cursor) else {
        return false;
    };
    let paths = MemoryPaths {
        root: &snapshot.memory_root,
        working_directory: &snapshot.working_directory,
    };
    messages
        .iter()
        .filter(|message| message.role == Role::Assistant)
        .flat_map(|message| &message.content)
        .any(|block| is_memory_mutation(block, paths))
}

fn contains_eligible_user_prose(messages: &[Message], cursor: Option<&str>) -> bool {
    messages_after_found_cursor(messages, cursor)
        .unwrap_or(messages)
        .iter()
        .filter(|message| is_rewindable_prompt(message))
        .flat_map(|message| &message.content)
        .any(|block| {
            matches!(block, ContentBlock::Text { text } if text.split_whitespace().count() >= MINIMUM_USER_WORDS)
        })
}

pub fn evaluate_memory_extraction(
    snapshot: &MemoryExtractionSnapshot,
    cursor: Option<&str>,
) -> MemoryExtractionDecision {
    let message_count = count_messages_after_cursor(&snapshot.messages, cursor);
    if contains_direct_memory_write(snapshot, cursor) {
        return MemoryExtractionDecision::Skip {
            message_count,
            reason: MemoryExtractionSkipReason::DirectMemoryWrite,
        };
    }
    if !contains_eligible_user_prose(&snapshot.messages, cursor) {
        return MemoryExtractionDecision::Skip {
            message_count,
            reason: MemoryExtractionSkipReason::NoUserProse,
        };
    }
    MemoryExtractionDecision::Run { message_count }
}

pub(crate) type MemoryExtractionExecutor<T> = Arc<
    dyn Fn(T, usize, CancellationToken) -> BoxFuture<'static, MemoryExtractionStatus> + Send + Sync,
>;

struct SchedulerState<T> {
    cursor: Option<String>,
    pending: Option<(MemoryExtractionSnapshot, T)>,
}

/// 一个会话的抽取调度。`T` 是执行方要的附带数据。
pub struct MemoryExtractionScheduler<T> {
    state: std::sync::Mutex<SchedulerState<T>>,
    running: watch::Sender<bool>,
    shutdown: CancellationToken,
    execute: MemoryExtractionExecutor<T>,
}

impl<T> fmt::Debug for MemoryExtractionScheduler<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryExtractionScheduler")
            .field("running", &*self.running.borrow())
            .field("shutdown", &self.shutdown.is_cancelled())
            .finish_non_exhaustive()
    }
}

/// 实际存放在会话里的调度器。
pub type ProjectMemoryExtractionScheduler = MemoryExtractionScheduler<MemoryAgentContext>;

impl<T: Send + 'static> MemoryExtractionScheduler<T> {
    pub(crate) fn new(execute: MemoryExtractionExecutor<T>) -> Self {
        Self {
            state: std::sync::Mutex::new(SchedulerState {
                cursor: None,
                pending: None,
            }),
            running: watch::channel(false).0,
            shutdown: CancellationToken::new(),
            execute,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, SchedulerState<T>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    pub fn cursor(&self) -> Option<String> {
        self.state().cursor.clone()
    }

    #[cfg(test)]
    pub fn has_pending_work(&self) -> bool {
        *self.running.borrow() || self.state().pending.is_some()
    }

    pub(crate) fn schedule(self: &Arc<Self>, snapshot: MemoryExtractionSnapshot, payload: T) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let mut state = self.state();
        if *self.running.borrow() {
            state.pending = Some((snapshot, payload));
            return;
        }
        self.running.send_replace(true);
        drop(state);
        let scheduler = self.clone();
        tokio::spawn(async move { scheduler.run(snapshot, payload).await });
    }

    async fn run(self: Arc<Self>, snapshot: MemoryExtractionSnapshot, payload: T) {
        let mut current = (snapshot, payload);
        loop {
            self.process(current.0, current.1).await;
            let mut state = self.state();
            match state.pending.take() {
                Some(next) if !self.shutdown.is_cancelled() => current = next,
                _ => {
                    self.running.send_replace(false);
                    return;
                }
            }
        }
    }

    async fn process(&self, snapshot: MemoryExtractionSnapshot, payload: T) {
        let cursor = self.state().cursor.clone();
        let boundary = snapshot.boundary_message_id.clone();
        let message_count = match evaluate_memory_extraction(&snapshot, cursor.as_deref()) {
            MemoryExtractionDecision::Skip { .. } => {
                self.state().cursor = Some(boundary);
                return;
            }
            MemoryExtractionDecision::Run { message_count } => message_count,
        };
        let run = (self.execute)(payload, message_count, self.shutdown.clone());
        // 执行方 panic 时当作失败，否则调度器永远停在运行中
        let status = AssertUnwindSafe(run)
            .catch_unwind()
            .await
            .unwrap_or(MemoryExtractionStatus::Error);
        if !self.shutdown.is_cancelled() && status == MemoryExtractionStatus::Success {
            self.state().cursor = Some(boundary);
        }
    }

    /// 等运行中的抽取结束（含排队的那份）。
    #[cfg(test)]
    pub async fn drain(&self) {
        let mut running = self.running.subscribe();
        let _ = running.wait_for(|running| !*running).await;
    }

    /// 取消运行中的抽取，丢弃排队的快照。
    pub fn shutdown(&self) {
        self.shutdown.cancel();
        self.state().pending = None;
    }
}

async fn execute_project_memory_extraction(
    context: MemoryAgentContext,
    message_count: usize,
    cancel: CancellationToken,
) -> MemoryExtractionStatus {
    if let Err(error) = std::fs::create_dir_all(&context.memory_root) {
        tracing::warn!("memory extraction: cannot create memory directory: {error}");
        return MemoryExtractionStatus::Error;
    }
    let manifest = scan_memory_manifest(&context.memory_root);
    if cancel.is_cancelled() {
        return MemoryExtractionStatus::Aborted;
    }
    let prompt = build_memory_extraction_prompt(&manifest, message_count);
    let run = run_memory_agent_loop(
        &context,
        "project_memory_extract",
        prompt,
        EXTRACTION_MAX_TURNS,
        &cancel,
        |_| {},
    );
    match run.await {
        Ok(_) => MemoryExtractionStatus::Success,
        Err(_) if cancel.is_cancelled() => MemoryExtractionStatus::Aborted,
        Err(error) => {
            tracing::warn!(
                "session {}: memory extraction failed: {error}",
                context.session_id
            );
            MemoryExtractionStatus::Error
        }
    }
}

/// 最新一条对话消息。
fn latest_conversation_message_id(messages: &[Message]) -> Option<String> {
    messages
        .iter()
        .rev()
        .find(|message| is_conversation_message(message))
        .and_then(|message| message.meta.id.clone())
}

fn extraction_scheduler(session: &mut Session) -> Arc<ProjectMemoryExtractionScheduler> {
    session
        .runtime
        .memory_extraction
        .get_or_insert_with(|| {
            Arc::new(MemoryExtractionScheduler::new(Arc::new(
                |context, count, cancel| {
                    execute_project_memory_extraction(context, count, cancel).boxed()
                },
            )))
        })
        .clone()
}

impl AgentHandle {
    /// 成功的 turn 之后调度记忆抽取。
    pub(crate) async fn schedule_memory_extraction(&self, session: &Arc<Mutex<Session>>) {
        if !self.config().memory_extraction || self.config().subagent {
            return;
        }
        let Some(memory_root) = self.enabled_memory_root() else {
            return;
        };
        let mut session = session.lock().await;
        let Some(boundary_message_id) = latest_conversation_message_id(&session.messages) else {
            return;
        };
        let Some(context) = self.capture_memory_context(&session, memory_root.clone()) else {
            return;
        };
        let snapshot = MemoryExtractionSnapshot {
            boundary_message_id,
            messages: session.messages.clone(),
            memory_root,
            working_directory: context.working_directory.clone(),
        };
        extraction_scheduler(&mut session).schedule(snapshot, context);
    }

    /// 等这个会话的抽取收尾。
    #[cfg(test)]
    pub(crate) async fn drain_memory_extractions(&self, session: &Arc<Mutex<Session>>) {
        let scheduler = session.lock().await.runtime.memory_extraction.clone();
        if let Some(scheduler) = scheduler {
            scheduler.drain().await;
        }
    }

    /// 关闭会话：取消这个会话正在跑和排队的抽取，之后不再调度。
    pub async fn shutdown_memory_extractions(&self, session: &Arc<Mutex<Session>>) {
        if let Some(scheduler) = session.lock().await.runtime.memory_extraction.clone() {
            scheduler.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_agent::test_support::*;
    use crate::AgentConfig;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;

    fn user(id: &str, text: &str) -> Message {
        let mut message = Message::user_text(text);
        message.meta.id = Some(id.into());
        message
    }

    fn assistant(id: &str, blocks: Vec<ContentBlock>) -> Message {
        let mut message = Message::new(Role::Assistant, blocks);
        message.meta.id = Some(id.into());
        message
    }

    fn write_call(path: &str) -> ContentBlock {
        ContentBlock::ToolUse {
            id: "c".into(),
            name: "Write".into(),
            input: json!({"file_path": path}),
        }
    }

    fn snapshot(messages: Vec<Message>) -> MemoryExtractionSnapshot {
        MemoryExtractionSnapshot {
            boundary_message_id: messages
                .last()
                .and_then(|m| m.meta.id.clone())
                .unwrap_or_default(),
            messages,
            memory_root: PathBuf::from("/memory"),
            working_directory: PathBuf::from("/work"),
        }
    }

    fn prose(id: &str) -> Message {
        user(id, "please fix the bug")
    }

    #[test]
    fn a_turn_with_user_prose_runs() {
        let decision =
            evaluate_memory_extraction(&snapshot(vec![prose("u1"), assistant("a1", vec![])]), None);
        assert_eq!(decision, MemoryExtractionDecision::Run { message_count: 2 });
    }

    #[test]
    fn fewer_than_three_words_is_skipped() {
        let decision = evaluate_memory_extraction(
            &snapshot(vec![user("u1", "fix it"), assistant("a1", vec![])]),
            None,
        );
        assert_eq!(
            decision,
            MemoryExtractionDecision::Skip {
                message_count: 2,
                reason: MemoryExtractionSkipReason::NoUserProse
            }
        );
    }

    #[test]
    fn a_direct_write_into_memory_is_skipped() {
        let messages = vec![
            prose("u1"),
            assistant("a1", vec![write_call("/memory/fact.md")]),
        ];
        assert!(matches!(
            evaluate_memory_extraction(&snapshot(messages), None),
            MemoryExtractionDecision::Skip {
                reason: MemoryExtractionSkipReason::DirectMemoryWrite,
                ..
            }
        ));
    }

    #[test]
    fn writes_elsewhere_do_not_count_as_memory_writes() {
        let messages = vec![
            prose("u1"),
            assistant("a1", vec![write_call("/work/src.rs")]),
        ];
        assert!(matches!(
            evaluate_memory_extraction(&snapshot(messages), None),
            MemoryExtractionDecision::Run { .. }
        ));
    }

    #[test]
    fn the_legacy_memory_tool_counts_as_a_direct_write() {
        let call = ContentBlock::ToolUse {
            id: "c".into(),
            name: "memory".into(),
            input: json!({"action": "save", "name": "x"}),
        };
        let listing = ContentBlock::ToolUse {
            id: "d".into(),
            name: "memory".into(),
            input: json!({"action": "list"}),
        };
        let write = snapshot(vec![prose("u1"), assistant("a1", vec![call])]);
        let list = snapshot(vec![prose("u1"), assistant("a1", vec![listing])]);
        assert!(contains_direct_memory_write(&write, None));
        assert!(!contains_direct_memory_write(&list, None));
    }

    #[test]
    fn the_cursor_limits_what_is_looked_at() {
        let messages = vec![
            prose("u1"),
            assistant("a1", vec![write_call("/memory/old.md")]),
            user("u2", "ok"),
            assistant("a2", vec![]),
        ];
        // 游标之前的写入和长输入都不算
        assert!(matches!(
            evaluate_memory_extraction(&snapshot(messages), Some("a1")),
            MemoryExtractionDecision::Skip {
                message_count: 2,
                reason: MemoryExtractionSkipReason::NoUserProse
            }
        ));
    }

    #[test]
    fn a_lost_cursor_looks_at_every_message_but_finds_no_direct_write() {
        let messages = vec![
            prose("u2"),
            assistant("a2", vec![write_call("/memory/old.md")]),
        ];
        assert_eq!(
            evaluate_memory_extraction(&snapshot(messages), Some("gone")),
            MemoryExtractionDecision::Run { message_count: 2 }
        );
    }

    #[test]
    fn only_conversation_messages_are_counted() {
        let reminder = crate::reminders::reminder_message(crate::reminders::SOURCE_DATE, "date");
        let interrupt = Message::user_text("[interrupted]").with_source(message_source::INTERRUPT);
        let tool_result = Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: "c".into(),
            content: "x".into(),
            is_error: false,
            images: vec![],
        }]);
        let messages = vec![
            prose("u1"),
            reminder,
            interrupt,
            tool_result,
            assistant("a1", vec![]),
        ];
        assert_eq!(count_messages_after_cursor(&messages, None), 3);
    }

    #[test]
    fn hidden_reminders_never_count_as_user_prose() {
        let reminder = crate::reminders::reminder_message(
            crate::reminders::SOURCE_DATE,
            "many many words here",
        );
        assert!(!contains_eligible_user_prose(&[reminder], None));
    }

    #[test]
    fn the_prompt_lists_existing_files_only_when_there_are_some() {
        let empty = build_memory_extraction_prompt(&[], 7);
        assert!(empty.starts_with("You are now acting as the memory extraction subagent. Analyze the most recent ~7 messages above"));
        assert!(!empty.contains("## Existing memory files"));
        assert!(empty.contains("no git commands.\n\nIf nothing is worth saving, output only 'Nothing to save.' Do not explain why."));

        let entry = MemoryManifestEntry {
            description: Some("Fact".into()),
            file_path: PathBuf::from("/m/a.md"),
            filename: "a.md".into(),
            mtime_ms: 1_700_000_000_000,
            memory_type: Some("user".into()),
        };
        let listed = build_memory_extraction_prompt(&[entry], 7);
        assert!(listed.contains(
            "no git commands.\n\n## Existing memory files\n\n- [user] a.md (2023-11-14T22:13:20.000Z): Fact\n\nCheck this list before writing — update an existing file rather than creating a duplicate.\n\nIf nothing"
        ));
    }

    type Calls = Arc<std::sync::Mutex<Vec<(u32, usize)>>>;

    /// 记录调用，按脚本返回；`gate` 让测试控制它何时结束。
    fn recording_scheduler(
        statuses: Vec<MemoryExtractionStatus>,
        gate: Option<Arc<Notify>>,
    ) -> (Arc<MemoryExtractionScheduler<u32>>, Calls) {
        let calls: Calls = Arc::default();
        let log = calls.clone();
        let statuses = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
            statuses,
        )));
        let scheduler = MemoryExtractionScheduler::new(Arc::new(
            move |payload, count, cancel: CancellationToken| {
                let log = log.clone();
                let statuses = statuses.clone();
                let gate = gate.clone();
                async move {
                    log.lock().unwrap().push((payload, count));
                    if let Some(gate) = gate {
                        tokio::select! {
                            _ = gate.notified() => {}
                            _ = cancel.cancelled() => return MemoryExtractionStatus::Aborted,
                        }
                    }
                    statuses
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or(MemoryExtractionStatus::Success)
                }
                .boxed()
            },
        ));
        (Arc::new(scheduler), calls)
    }

    #[tokio::test]
    async fn success_moves_the_cursor_and_later_snapshots_see_only_new_messages() {
        let (scheduler, calls) = recording_scheduler(vec![], None);
        scheduler.schedule(snapshot(vec![prose("u1")]), 1);
        scheduler.drain().await;
        assert_eq!(scheduler.cursor().as_deref(), Some("u1"));
        scheduler.schedule(snapshot(vec![prose("u1"), prose("u2")]), 2);
        scheduler.drain().await;
        assert_eq!(*calls.lock().unwrap(), [(1, 1), (2, 1)]);
    }

    #[tokio::test]
    async fn a_failed_extraction_keeps_the_cursor_so_the_next_one_retries() {
        let (scheduler, calls) = recording_scheduler(vec![MemoryExtractionStatus::Error], None);
        scheduler.schedule(snapshot(vec![prose("u1")]), 1);
        scheduler.drain().await;
        assert_eq!(scheduler.cursor(), None);
        scheduler.schedule(snapshot(vec![prose("u1"), prose("u2")]), 2);
        scheduler.drain().await;
        assert_eq!(*calls.lock().unwrap(), [(1, 1), (2, 2)]);
        assert_eq!(scheduler.cursor().as_deref(), Some("u2"));
    }

    #[tokio::test]
    async fn a_skip_moves_the_cursor_without_running() {
        let (scheduler, calls) = recording_scheduler(vec![], None);
        scheduler.schedule(snapshot(vec![user("u1", "hi")]), 1);
        scheduler.drain().await;
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(scheduler.cursor().as_deref(), Some("u1"));
    }

    #[tokio::test]
    async fn snapshots_arriving_during_a_run_collapse_to_the_latest() {
        let gate = Arc::new(Notify::new());
        let (scheduler, calls) = recording_scheduler(vec![], Some(gate.clone()));
        scheduler.schedule(snapshot(vec![prose("u1")]), 1);
        while calls.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        scheduler.schedule(snapshot(vec![prose("u1"), prose("u2")]), 2);
        scheduler.schedule(snapshot(vec![prose("u1"), prose("u2"), prose("u3")]), 3);
        assert!(scheduler.has_pending_work());
        gate.notify_one();
        while calls.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
        gate.notify_one();
        scheduler.drain().await;
        assert_eq!(*calls.lock().unwrap(), [(1, 1), (3, 2)]);
        assert!(!scheduler.has_pending_work());
    }

    #[tokio::test]
    async fn shutdown_cancels_the_run_and_stops_scheduling() {
        let gate = Arc::new(Notify::new());
        let (scheduler, calls) = recording_scheduler(vec![], Some(gate));
        scheduler.schedule(snapshot(vec![prose("u1")]), 1);
        while calls.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        scheduler.schedule(snapshot(vec![prose("u1"), prose("u2")]), 2);
        scheduler.shutdown();
        scheduler.drain().await;
        scheduler.schedule(snapshot(vec![prose("u1"), prose("u3")]), 3);
        scheduler.drain().await;
        assert_eq!(*calls.lock().unwrap(), [(1, 1)]);
        assert_eq!(scheduler.cursor(), None);
    }

    #[tokio::test]
    async fn a_panicking_executor_does_not_wedge_the_scheduler() {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let scheduler: Arc<MemoryExtractionScheduler<u32>> =
            Arc::new(MemoryExtractionScheduler::new(Arc::new(move |_, _, _| {
                let first = seen.fetch_add(1, Ordering::SeqCst) == 0;
                async move {
                    assert!(!first, "scripted panic");
                    MemoryExtractionStatus::Success
                }
                .boxed()
            })));
        scheduler.schedule(snapshot(vec![prose("u1")]), 1);
        scheduler.drain().await;
        assert!(!scheduler.has_pending_work());
        scheduler.schedule(snapshot(vec![prose("u1")]), 2);
        scheduler.drain().await;
        assert_eq!(scheduler.cursor().as_deref(), Some("u1"));
    }

    const PROSE: &str = "remember that we deploy on fridays";

    #[tokio::test]
    async fn a_finished_turn_extracts_memories_into_the_memory_directory() {
        let h = harness(Vec::new());
        let fact = h.memory_root.join("deploys.md");
        let body = "---\nname: deploys\ndescription: Deploy day\nmetadata:\n  type: project\n---\nFridays.\n";
        h.client.replies.lock().await.extend([
            text("noted"),
            tool_calls(&[(
                "c1",
                "Write",
                json!({"file_path": path_text(&fact), "content": body}),
            )]),
            text("Saved."),
        ]);
        h.submit(PROSE).await;
        h.drain().await;
        assert_eq!(std::fs::read_to_string(&fact).unwrap(), body);

        let requests = h.client.requests.lock().await;
        assert_eq!(requests.len(), 3);
        let prompt = requests[1].messages.last().unwrap().text();
        assert!(
            prompt.contains("Analyze the most recent ~2 messages above"),
            "{prompt}"
        );
        assert_eq!(requests[1].system_blocks, requests[0].system_blocks);
        drop(requests);

        // 记忆 agent 的消息不进主历史
        let session = h.session.lock().await;
        assert_eq!(session.messages.last().unwrap().text(), "noted");
        assert!(!session.messages.iter().any(|m| m.text().contains("Saved.")));
    }

    #[tokio::test]
    async fn the_cursor_keeps_a_turn_from_being_extracted_twice() {
        let h = harness(Vec::new());
        h.client
            .replies
            .lock()
            .await
            .extend([text("ok"), text("Nothing to save.")]);
        h.submit(PROSE).await;
        h.drain().await;
        assert_eq!(h.request_count().await, 2);
        h.client.replies.lock().await.extend([text("ok")]);
        h.submit("ok").await;
        h.drain().await;
        assert_eq!(
            h.request_count().await,
            3,
            "a short second turn needs no extraction"
        );
    }

    #[tokio::test]
    async fn a_failed_extraction_does_not_touch_the_turn() {
        let h = harness(Vec::new());
        h.client
            .replies
            .lock()
            .await
            .extend([text("fine"), Vec::new()]);
        h.submit(PROSE).await;
        h.drain().await;
        assert_eq!(
            h.session.lock().await.messages.last().unwrap().text(),
            "fine"
        );
    }

    #[tokio::test]
    async fn the_write_of_the_main_agent_replaces_extraction_for_that_turn() {
        let h = harness(Vec::new());
        std::fs::create_dir_all(&h.memory_root).unwrap();
        let fact = path_text(&h.memory_root.join("fact.md"));
        h.client.replies.lock().await.extend([
            tool_calls(&[("c1", "Write", json!({"file_path": fact, "content": "x"}))]),
            text("saved it"),
        ]);
        h.submit(PROSE).await;
        h.drain().await;
        assert_eq!(h.request_count().await, 2);
    }

    #[tokio::test]
    async fn extraction_needs_configuration_a_memory_root_and_a_main_session() {
        let off = harness_with(Vec::new(), |config| AgentConfig {
            memory_extraction: false,
            ..config
        });
        off.submit(PROSE).await;
        off.drain().await;

        let rootless = harness_with(Vec::new(), |config| AgentConfig {
            context: None,
            ..config
        });
        rootless.submit(PROSE).await;
        rootless.drain().await;

        let child = harness_with(Vec::new(), |config| AgentConfig {
            subagent: true,
            ..config
        });
        child.submit(PROSE).await;
        child.drain().await;

        for h in [&off, &rootless, &child] {
            assert_eq!(h.request_count().await, 1);
        }
    }

    #[tokio::test]
    async fn a_failed_turn_schedules_nothing() {
        let h = harness(vec![Vec::new()]);
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        assert!(h.agent.submit(h.session.clone(), PROSE, tx).await.is_err());
        drain.await.unwrap();
        assert!(h.session.lock().await.runtime.memory_extraction.is_none());
    }

    #[tokio::test]
    async fn draining_waits_for_the_running_extraction() {
        let gate = Arc::new(Notify::new());
        let h = harness(Vec::new());
        let (scheduler, calls) = recording_scheduler(vec![], Some(gate.clone()));
        scheduler.schedule(snapshot(vec![prose("u1")]), 1);
        while calls.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        let waited = tokio::time::timeout(Duration::from_millis(5), scheduler.drain()).await;
        assert!(waited.is_err());
        gate.notify_one();
        scheduler.drain().await;
        // 没调度过的会话立刻返回
        h.agent.drain_memory_extractions(&h.session).await;
    }
}
