//! 后台任务登记簿。对应原 `runtime-task/registry.ts`、`runtime-task/notification.ts` 与
//! `tool/executor/background-task*.ts`。
//!
//! 只认任务，不认任务来自哪个工具：后台 Bash 与后台子 agent 都在这里登记，TaskOutput
//! 和 TaskStop 对两者一视同仁。工具层到不了消息队列，完成通知先排在这里，由运行时在
//! 回合之间用 [`TaskRegistry::drain_notifications`] 取走；模型在此之前已经用 TaskOutput
//! 取到结果时，通知在取走时被去掉，不会重复。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::broadcast;

pub const TASK_TYPE_BASH: &str = "local_bash";
pub const TASK_TYPE_AGENT: &str = "local_agent";

/// 完成通知的总长度上限（字符）。
const TASK_NOTIFICATION_MAX_CHARS: usize = 120_000;
const EVENT_CHANNEL_CAPACITY: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Killed,
    /// 进程内状态丢失，无法再确定结果。
    Lost,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Killed => "killed",
            Self::Lost => "lost",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }
}

/// 子 agent 的用量：只有 completed 通知带 `<usage>`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskUsage {
    pub total_tokens: Option<u64>,
    pub tool_uses: Option<u64>,
    pub duration_ms: Option<u64>,
}

/// 停止发起方：模型（TaskStop）或用户（界面）。缺席表示系统停止。
pub const STOPPED_BY_MODEL: &str = "model";
pub const STOPPED_BY_USER: &str = "user";

/// 任务快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSnapshot {
    pub task_id: String,
    pub task_type: String,
    pub status: TaskStatus,
    pub description: String,
    /// Bash 任务的命令原文，TaskStop 的成功文案里要用。
    pub command: Option<String>,
    pub output_file: Option<PathBuf>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    /// 子 agent 的最终文本；TaskOutput 优先于输出文件。
    pub result: Option<String>,
    pub prompt: Option<String>,
    pub tool_use_id: Option<String>,
    pub session_id: Option<String>,
    pub started_at_ms: u64,
    pub completed_at_ms: Option<u64>,
    /// 模型已经拿到终态结果（通知已发或 TaskOutput 已取）。
    pub notified: bool,
    /// 终态通知里的 summary；缺省时按状态生成。
    pub summary: Option<String>,
    /// 子 agent 的类型（profile 名）。
    pub agent_type: Option<String>,
    /// 子 agent 的子会话 id。
    pub child_session_id: Option<String>,
    /// 子 agent 在后台运行（前台的不发完成通知）。
    pub background: bool,
    pub usage: Option<TaskUsage>,
    /// killed 时的停止发起方，见 [`STOPPED_BY_MODEL`]。
    pub stopped_by: Option<String>,
}

impl TaskSnapshot {
    pub fn new(
        task_id: impl Into<String>,
        task_type: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            task_id: task_id.into(),
            task_type: task_type.into(),
            status: TaskStatus::Running,
            description: description.into(),
            command: None,
            output_file: None,
            exit_code: None,
            error: None,
            result: None,
            prompt: None,
            tool_use_id: None,
            session_id: None,
            started_at_ms: now_ms(),
            completed_at_ms: None,
            notified: false,
            summary: None,
            agent_type: None,
            child_session_id: None,
            background: false,
            usage: None,
            stopped_by: None,
        }
    }

    /// 模型可读的 `<task-notification>`。
    pub fn notification_text(&self) -> String {
        format_task_notification(self)
    }
}

/// 任务的停止入口。登记方实现，登记簿不关心背后是进程还是 agent 循环。
pub trait TaskControl: Send + Sync {
    /// 请求停止。立即返回；终态由任务自己用 [`TaskRegistry::finish`] 写回。
    fn stop(&self);
}

/// 任务终态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCompletion {
    pub status: TaskStatus,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub result: Option<String>,
    pub summary: Option<String>,
    pub usage: Option<TaskUsage>,
    /// 结果已经直接交给模型（前台子 agent）：不排完成通知。
    pub quiet: bool,
}

impl TaskCompletion {
    pub fn new(status: TaskStatus) -> Self {
        Self {
            status,
            exit_code: None,
            error: None,
            result: None,
            summary: None,
            usage: None,
            quiet: false,
        }
    }
}

/// 生命周期事件，运行时据此发 BackgroundTask 通知给前端。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEvent {
    Started(TaskSnapshot),
    Completed(TaskSnapshot),
    /// 子 agent 给父会话排了一条回信（快照是发信的子 agent 任务）。
    Message(TaskSnapshot),
}

/// 排给父会话的消息种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationKind {
    /// 任务终态的 `<task-notification>`。
    Task,
    /// 子 agent 用 RespondToCoordinator 发来的 `<subagent-message>`。
    SubagentMessage,
}

/// 排队等待送给模型的完成通知或子 agent 回信。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskNotification {
    pub task_id: String,
    pub session_id: Option<String>,
    pub text: String,
    pub kind: NotificationKind,
}

/// 子 agent 收发消息失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentMessageError {
    /// 没有这个子 agent 任务。
    NotFound,
    /// 任务已经结束或正在收尾，收不到消息了。
    Closed,
}

/// 待送达队列里的一项。终态通知取走时才按快照成文；回信入队时已经成文。
enum PendingNotification {
    Task(String),
    Message(TaskNotification),
}

/// TaskStop 的失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskStopError {
    NotFound,
    NotRunning(TaskStatus),
    NotSupported,
}

struct TaskEntry {
    snapshot: TaskSnapshot,
    control: Option<Arc<dyn TaskControl>>,
    /// 父 agent 发给运行中子 agent 的消息（SendMessage），子循环在工具批次之后取走。
    inbox: Vec<String>,
}

#[derive(Default)]
struct RegistryInner {
    tasks: HashMap<String, TaskEntry>,
    pending_notifications: VecDeque<PendingNotification>,
}

/// 进程内任务表。Clone 共享同一张表。
#[derive(Clone)]
pub struct TaskRegistry {
    inner: Arc<Mutex<RegistryInner>>,
    events: broadcast::Sender<TaskEvent>,
}

impl std::fmt::Debug for TaskRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskRegistry").finish_non_exhaustive()
    }
}

impl Default for TaskRegistry {
    fn default() -> Self {
        Self {
            inner: Arc::default(),
            events: broadcast::channel(EVENT_CHANNEL_CAPACITY).0,
        }
    }
}

impl TaskRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 订阅生命周期事件。
    pub fn subscribe(&self) -> broadcast::Receiver<TaskEvent> {
        self.events.subscribe()
    }

    /// 登记任务。同 id 再登记（SendMessage 恢复已结束的子 agent）整条替换，收件箱重开。
    pub fn register(&self, snapshot: TaskSnapshot, control: Option<Arc<dyn TaskControl>>) {
        let started = snapshot.clone();
        self.lock().tasks.insert(
            snapshot.task_id.clone(),
            TaskEntry {
                snapshot,
                control,
                inbox: Vec::new(),
            },
        );
        let _ = self.events.send(TaskEvent::Started(started));
    }

    pub fn get(&self, task_id: &str) -> Option<TaskSnapshot> {
        self.lock()
            .tasks
            .get(task_id)
            .map(|entry| entry.snapshot.clone())
    }

    /// 全部任务，按启动时间排序。
    pub fn list(&self) -> Vec<TaskSnapshot> {
        let mut tasks: Vec<TaskSnapshot> = self
            .lock()
            .tasks
            .values()
            .map(|entry| entry.snapshot.clone())
            .collect();
        tasks.sort_by(|a, b| {
            a.started_at_ms
                .cmp(&b.started_at_ms)
                .then_with(|| a.task_id.cmp(&b.task_id))
        });
        tasks
    }

    /// 写入终态并排队完成通知。第一次写入生效，重复调用返回既有快照。没送到的消息作废。
    pub fn finish(&self, task_id: &str, completion: TaskCompletion) -> Option<TaskSnapshot> {
        self.finish_inner(task_id, completion, false).ok().flatten()
    }

    /// 子 agent 一轮跑完时收尾：收件箱里还有父 agent 的消息就不结束，把消息交回去
    /// （调用方带着它们再跑一轮）。判断与写终态在同一把锁里，SendMessage 的消息不会落空：
    /// 它要么进了这里交回的消息，要么看到任务已结束、改走恢复。
    pub fn finish_or_take_messages(
        &self,
        task_id: &str,
        completion: TaskCompletion,
    ) -> Result<Option<TaskSnapshot>, Vec<String>> {
        self.finish_inner(task_id, completion, true)
    }

    fn finish_inner(
        &self,
        task_id: &str,
        completion: TaskCompletion,
        hand_back_messages: bool,
    ) -> Result<Option<TaskSnapshot>, Vec<String>> {
        let finished = {
            let mut inner = self.lock();
            let Some(entry) = inner.tasks.get_mut(task_id) else {
                return Ok(None);
            };
            if !entry.snapshot.status.is_active() {
                return Ok(Some(entry.snapshot.clone()));
            }
            if hand_back_messages && !entry.inbox.is_empty() {
                return Err(std::mem::take(&mut entry.inbox));
            }
            let snapshot = &mut entry.snapshot;
            snapshot.status = completion.status;
            snapshot.exit_code = completion.exit_code.or(snapshot.exit_code);
            snapshot.error = completion.error.or(snapshot.error.take());
            snapshot.result = completion.result.or(snapshot.result.take());
            snapshot.summary = completion.summary.or(snapshot.summary.take());
            snapshot.usage = completion.usage.or(snapshot.usage.take());
            snapshot.completed_at_ms = Some(now_ms());
            entry.control = None;
            entry.inbox.clear();
            if completion.quiet {
                snapshot.notified = true;
            }
            let finished = entry.snapshot.clone();
            if !completion.quiet {
                inner
                    .pending_notifications
                    .push_back(PendingNotification::Task(task_id.to_string()));
            }
            finished
        };
        let _ = self.events.send(TaskEvent::Completed(finished.clone()));
        Ok(Some(finished))
    }

    /// 请求停止任务。成功表示请求已发出；终态由任务写回。记下停止发起方
    /// （[`STOPPED_BY_MODEL`] / [`STOPPED_BY_USER`]），终态通知的措辞按它写。
    pub fn stop_by(
        &self,
        task_id: &str,
        initiator: Option<&str>,
    ) -> Result<TaskSnapshot, TaskStopError> {
        let (snapshot, control) = {
            let mut inner = self.lock();
            let entry = inner
                .tasks
                .get_mut(task_id)
                .ok_or(TaskStopError::NotFound)?;
            if !entry.snapshot.status.is_active() {
                return Err(TaskStopError::NotRunning(entry.snapshot.status));
            }
            let control = entry.control.clone().ok_or(TaskStopError::NotSupported)?;
            if let Some(initiator) = initiator {
                entry
                    .snapshot
                    .stopped_by
                    .get_or_insert_with(|| initiator.to_string());
            }
            (entry.snapshot.clone(), control)
        };
        control.stop();
        Ok(snapshot)
    }

    /// 某会话（或全部）还有运行中的任务。
    pub fn has_active(&self, session_id: Option<&str>) -> bool {
        self.lock().tasks.values().any(|entry| {
            entry.snapshot.status.is_active()
                && (session_id.is_none() || entry.snapshot.session_id.as_deref() == session_id)
        })
    }

    /// 某会话的任务，按启动时间排序。
    pub fn list_for(&self, session_id: &str) -> Vec<TaskSnapshot> {
        self.list()
            .into_iter()
            .filter(|task| task.session_id.as_deref() == Some(session_id))
            .collect()
    }

    /// 停掉属于某会话（或全部）的运行中任务，用于会话关闭和进程退出。
    pub fn stop_all(&self, session_id: Option<&str>) -> usize {
        let controls: Vec<Arc<dyn TaskControl>> = self
            .lock()
            .tasks
            .values()
            .filter(|entry| entry.snapshot.status.is_active())
            .filter(|entry| {
                session_id.is_none() || entry.snapshot.session_id.as_deref() == session_id
            })
            .filter_map(|entry| entry.control.clone())
            .collect();
        for control in &controls {
            control.stop();
        }
        controls.len()
    }

    /// 模型已经拿到结果，之后不再发完成通知。
    pub fn mark_notified(&self, task_id: &str) {
        if let Some(entry) = self.lock().tasks.get_mut(task_id) {
            entry.snapshot.notified = true;
        }
    }

    /// 取走待发通知与子 agent 回信，按入队顺序。`session_id` 给定时只取该会话的。
    pub fn drain_notifications(&self, session_id: Option<&str>) -> Vec<TaskNotification> {
        let mut inner = self.lock();
        let mut drained = Vec::new();
        let mut kept = VecDeque::new();
        while let Some(pending) = inner.pending_notifications.pop_front() {
            let task_id = match pending {
                PendingNotification::Message(message) => {
                    if session_id.is_some() && message.session_id.as_deref() != session_id {
                        kept.push_back(PendingNotification::Message(message));
                    } else {
                        drained.push(message);
                    }
                    continue;
                }
                PendingNotification::Task(task_id) => task_id,
            };
            let Some(entry) = inner.tasks.get_mut(&task_id) else {
                continue;
            };
            if session_id.is_some() && entry.snapshot.session_id.as_deref() != session_id {
                kept.push_back(PendingNotification::Task(task_id));
                continue;
            }
            if entry.snapshot.notified {
                continue;
            }
            entry.snapshot.notified = true;
            drained.push(TaskNotification {
                task_id,
                session_id: entry.snapshot.session_id.clone(),
                text: entry.snapshot.notification_text(),
                kind: NotificationKind::Task,
            });
        }
        inner.pending_notifications = kept;
        drained
    }

    pub fn has_pending_notifications(&self, session_id: Option<&str>) -> bool {
        let inner = self.lock();
        inner
            .pending_notifications
            .iter()
            .any(|pending| match pending {
                PendingNotification::Message(message) => {
                    session_id.is_none() || message.session_id.as_deref() == session_id
                }
                PendingNotification::Task(task_id) => {
                    inner.tasks.get(task_id).is_some_and(|entry| {
                        !entry.snapshot.notified
                            && (session_id.is_none()
                                || entry.snapshot.session_id.as_deref() == session_id)
                    })
                }
            })
    }

    /// 某个子会话所属的子 agent 任务。
    pub fn find_by_child_session(&self, child_session_id: &str) -> Option<TaskSnapshot> {
        self.lock()
            .tasks
            .values()
            .find(|entry| entry.snapshot.child_session_id.as_deref() == Some(child_session_id))
            .map(|entry| entry.snapshot.clone())
    }

    /// 子 agent 给父会话排一条回信（已成文的 `<subagent-message>`），和完成通知走同一条队列。
    pub fn queue_parent_message(
        &self,
        task_id: &str,
        text: String,
    ) -> Result<TaskSnapshot, AgentMessageError> {
        let snapshot = {
            let mut inner = self.lock();
            let entry = inner
                .tasks
                .get(task_id)
                .ok_or(AgentMessageError::NotFound)?;
            if !entry.snapshot.status.is_active() {
                return Err(AgentMessageError::Closed);
            }
            let snapshot = entry.snapshot.clone();
            inner
                .pending_notifications
                .push_back(PendingNotification::Message(TaskNotification {
                    task_id: task_id.to_string(),
                    session_id: snapshot.session_id.clone(),
                    text,
                    kind: NotificationKind::SubagentMessage,
                }));
            snapshot
        };
        let _ = self.events.send(TaskEvent::Message(snapshot.clone()));
        Ok(snapshot)
    }

    /// 父 agent 给运行中的子 agent 捎一条消息。子 agent 已结束时返回 `Closed`。
    pub fn deliver_to_agent(
        &self,
        task_id: &str,
        message: String,
    ) -> Result<TaskSnapshot, AgentMessageError> {
        let mut inner = self.lock();
        let entry = inner
            .tasks
            .get_mut(task_id)
            .ok_or(AgentMessageError::NotFound)?;
        if !entry.snapshot.status.is_active() {
            return Err(AgentMessageError::Closed);
        }
        entry.inbox.push(message);
        Ok(entry.snapshot.clone())
    }

    /// 子循环取走发给自己的消息（按子会话 id 找任务）。
    pub fn take_agent_messages(&self, child_session_id: &str) -> Vec<String> {
        let mut inner = self.lock();
        inner
            .tasks
            .values_mut()
            .find(|entry| {
                entry.snapshot.status.is_active()
                    && entry.snapshot.child_session_id.as_deref() == Some(child_session_id)
            })
            .map(|entry| std::mem::take(&mut entry.inbox))
            .unwrap_or_default()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 只转义 `& < >`，引号原样。
fn escape_xml_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 原版 `escapeXml`：`< > & ' "` 全部转义。
pub fn escape_xml(value: &str) -> String {
    escape_xml_text(value)
        .replace('\'', "&apos;")
        .replace('"', "&quot;")
}

fn bash_summary(task: &TaskSnapshot) -> String {
    let subject = if task.description.is_empty() {
        task.command.as_deref().unwrap_or("Bash background command")
    } else {
        task.description.as_str()
    };
    let prefix = format!("Background command \"{subject}\"");
    match task.status {
        TaskStatus::Lost => format!("{prefix} failed because its in-process state was lost"),
        TaskStatus::Completed => match task.exit_code {
            Some(code) => format!("{prefix} completed (exit code {code})"),
            None => format!("{prefix} completed"),
        },
        TaskStatus::Killed => format!("{prefix} was stopped"),
        _ => match task.exit_code {
            Some(code) => format!("{prefix} failed with exit code {code}"),
            None => format!("{prefix} failed"),
        },
    }
}

fn agent_summary(task: &TaskSnapshot) -> String {
    let prefix = format!("Agent \"{}\"", task.description);
    match task.status {
        TaskStatus::Completed => format!("{prefix} finished"),
        // TaskStop 是模型自己停的
        TaskStatus::Killed => match task.stopped_by.as_deref() {
            Some(STOPPED_BY_MODEL) => format!("{prefix} was stopped by NoCode"),
            Some(STOPPED_BY_USER) => format!("{prefix} was stopped by user"),
            _ => format!("{prefix} was stopped"),
        },
        _ => {
            // 只有空白的 error 也算未知原因，否则摘要会以空白结尾
            let reason = task
                .error
                .as_deref()
                .filter(|error| !error.trim().is_empty())
                .unwrap_or("Unknown error");
            format!("{prefix} failed: {reason}")
        }
    }
}

/// bash 通知的状态词只有三个：丢失算失败。
fn notification_status(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Completed => "completed",
        TaskStatus::Killed => "killed",
        _ => "failed",
    }
}

fn format_task_notification(task: &TaskSnapshot) -> String {
    let mut lines = vec![
        "<task-notification>".to_string(),
        format!("<task-id>{}</task-id>", escape_xml_text(&task.task_id)),
    ];
    if let Some(id) = &task.tool_use_id {
        lines.push(format!(
            "<tool-use-id>{}</tool-use-id>",
            escape_xml_text(id)
        ));
    }
    if let Some(file) = &task.output_file {
        lines.push(format!(
            "<output-file>{}</output-file>",
            escape_xml_text(&file.to_string_lossy())
        ));
    }
    if task.task_type == TASK_TYPE_BASH {
        let summary = task.summary.clone().unwrap_or_else(|| bash_summary(task));
        lines.push(format!(
            "<status>{}</status>",
            notification_status(task.status)
        ));
        lines.push(format!("<summary>{}</summary>", escape_xml_text(&summary)));
        lines.push("</task-notification>".to_string());
        return lines.join("\n");
    }
    if task.task_type == TASK_TYPE_AGENT {
        let summary = task.summary.clone().unwrap_or_else(|| agent_summary(task));
        lines.push(format!(
            "<status>{}</status>",
            notification_status(task.status)
        ));
        lines.push(format!("<summary>{}</summary>", escape_xml_text(&summary)));
        lines.push("<note>A task-notification fires each time this agent stops with no live background children of its own. The user can send it another message and resume it, so the same task-id may notify more than once.</note>".to_string());
        if let Some(result) = &task.result {
            lines.push(format!("<result>{}</result>", escape_xml_text(result)));
        }
        // 只有 completed 通知带 <usage>；failed / killed 不带
        if task.status == TaskStatus::Completed {
            lines.extend(task.usage.as_ref().and_then(format_agent_usage));
        }
        lines.push("</task-notification>".to_string());
        return truncate_notification(lines.join("\n"));
    }

    let summary = task
        .summary
        .clone()
        .unwrap_or_else(|| format!("Task {}", task.status.as_str()));
    let mut lines = vec![
        "<task-notification>".to_string(),
        format!("  <task-id>{}</task-id>", escape_xml(&task.task_id)),
    ];
    if let Some(id) = &task.tool_use_id {
        lines.push(format!("  <tool-use-id>{}</tool-use-id>", escape_xml(id)));
    }
    lines.push(format!(
        "  <task-type>{}</task-type>",
        escape_xml(&task.task_type)
    ));
    if let Some(file) = &task.output_file {
        lines.push(format!(
            "  <output-file>{}</output-file>",
            escape_xml(&file.to_string_lossy())
        ));
    }
    lines.push(format!("  <status>{}</status>", task.status.as_str()));
    if !task.description.is_empty() {
        lines.push(format!(
            "  <description>{}</description>",
            escape_xml(&task.description)
        ));
    }
    lines.push(format!("  <summary>{}</summary>", escape_xml(&summary)));
    if let Some(result) = &task.result {
        lines.push(format!("  <result>{}</result>", escape_xml(result)));
    }
    if let Some(error) = &task.error {
        lines.push(format!("  <error>{}</error>", escape_xml(error)));
    }
    lines.push("</task-notification>".to_string());
    truncate_notification(lines.join("\n"))
}

fn format_agent_usage(usage: &TaskUsage) -> Option<String> {
    let mut segments = String::new();
    if let Some(tokens) = usage.total_tokens {
        segments.push_str(&format!("<subagent_tokens>{tokens}</subagent_tokens>"));
    }
    if let Some(count) = usage.tool_uses {
        segments.push_str(&format!("<tool_uses>{count}</tool_uses>"));
    }
    if let Some(ms) = usage.duration_ms {
        segments.push_str(&format!("<duration_ms>{ms}</duration_ms>"));
    }
    (!segments.is_empty()).then(|| format!("<usage>{segments}</usage>"))
}

fn truncate_notification(text: String) -> String {
    if text.chars().count() <= TASK_NOTIFICATION_MAX_CHARS {
        return text;
    }
    let keep: String = text.chars().take(TASK_NOTIFICATION_MAX_CHARS).collect();
    format!("{keep}\n[truncated]")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct CountingControl(AtomicUsize);

    impl TaskControl for CountingControl {
        fn stop(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn bash_task(id: &str) -> TaskSnapshot {
        let mut task = TaskSnapshot::new(id, TASK_TYPE_BASH, "build it");
        task.command = Some("make".to_string());
        task.output_file = Some(PathBuf::from("/tmp/out.log"));
        task.tool_use_id = Some("call_1".to_string());
        task
    }

    #[test]
    fn finish_is_once_only_and_queues_a_notification() {
        let registry = TaskRegistry::default();
        registry.register(bash_task("exec_1"), None);
        let mut completion = TaskCompletion::new(TaskStatus::Completed);
        completion.exit_code = Some(0);
        assert_eq!(
            registry.finish("exec_1", completion).unwrap().status,
            TaskStatus::Completed
        );
        let second = registry
            .finish("exec_1", TaskCompletion::new(TaskStatus::Failed))
            .unwrap();
        assert_eq!(second.status, TaskStatus::Completed);

        let drained = registry.drain_notifications(None);
        assert_eq!(drained.len(), 1);
        assert_eq!(
            drained[0].text,
            "<task-notification>\n<task-id>exec_1</task-id>\n<tool-use-id>call_1</tool-use-id>\n<output-file>/tmp/out.log</output-file>\n<status>completed</status>\n<summary>Background command \"build it\" completed (exit code 0)</summary>\n</task-notification>"
        );
        assert!(registry.drain_notifications(None).is_empty());
    }

    #[test]
    fn a_task_output_read_suppresses_the_notification() {
        let registry = TaskRegistry::default();
        registry.register(bash_task("exec_1"), None);
        registry.finish("exec_1", TaskCompletion::new(TaskStatus::Failed));
        assert!(registry.has_pending_notifications(None));
        registry.mark_notified("exec_1");
        assert!(!registry.has_pending_notifications(None));
        assert!(registry.drain_notifications(None).is_empty());
    }

    #[test]
    fn notifications_are_scoped_to_their_session() {
        let registry = TaskRegistry::default();
        let mut one = bash_task("exec_1");
        one.session_id = Some("s1".to_string());
        let mut two = bash_task("exec_2");
        two.session_id = Some("s2".to_string());
        registry.register(one, None);
        registry.register(two, None);
        registry.finish("exec_1", TaskCompletion::new(TaskStatus::Completed));
        registry.finish("exec_2", TaskCompletion::new(TaskStatus::Completed));
        let drained = registry.drain_notifications(Some("s2"));
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].task_id, "exec_2");
        assert_eq!(registry.drain_notifications(Some("s1")).len(), 1);
    }

    #[test]
    fn stop_reports_each_failure_kind() {
        let registry = TaskRegistry::default();
        assert_eq!(
            registry.stop_by("nope", None).unwrap_err(),
            TaskStopError::NotFound
        );

        let control = Arc::new(CountingControl::default());
        registry.register(bash_task("exec_1"), Some(control.clone()));
        assert!(registry.stop_by("exec_1", None).is_ok());
        assert_eq!(control.0.load(Ordering::SeqCst), 1);

        registry.finish("exec_1", TaskCompletion::new(TaskStatus::Killed));
        assert_eq!(
            registry.stop_by("exec_1", None).unwrap_err(),
            TaskStopError::NotRunning(TaskStatus::Killed)
        );

        registry.register(bash_task("exec_2"), None);
        assert_eq!(
            registry.stop_by("exec_2", None).unwrap_err(),
            TaskStopError::NotSupported
        );
    }

    #[test]
    fn stop_all_only_touches_the_requested_session() {
        let registry = TaskRegistry::default();
        let control = Arc::new(CountingControl::default());
        let mut task = bash_task("exec_1");
        task.session_id = Some("s1".to_string());
        registry.register(task, Some(control.clone()));
        assert_eq!(registry.stop_all(Some("other")), 0);
        assert_eq!(registry.stop_all(Some("s1")), 1);
        assert_eq!(control.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn events_follow_the_lifecycle() {
        let registry = TaskRegistry::default();
        let mut events = registry.subscribe();
        registry.register(bash_task("exec_1"), None);
        registry.finish(
            "exec_1",
            TaskCompletion {
                exit_code: Some(3),
                ..TaskCompletion::new(TaskStatus::Failed)
            },
        );
        assert!(matches!(events.try_recv(), Ok(TaskEvent::Started(_))));
        match events.try_recv() {
            Ok(TaskEvent::Completed(task)) => assert_eq!(task.exit_code, Some(3)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn summaries_cover_every_terminal_state() {
        let mut task = bash_task("x");
        task.status = TaskStatus::Failed;
        task.exit_code = Some(2);
        assert_eq!(
            bash_summary(&task),
            "Background command \"build it\" failed with exit code 2"
        );
        task.status = TaskStatus::Killed;
        assert_eq!(
            bash_summary(&task),
            "Background command \"build it\" was stopped"
        );
        task.status = TaskStatus::Lost;
        assert_eq!(
            bash_summary(&task),
            "Background command \"build it\" failed because its in-process state was lost"
        );
        task.description.clear();
        task.status = TaskStatus::Completed;
        task.exit_code = None;
        assert_eq!(bash_summary(&task), "Background command \"make\" completed");
    }

    #[test]
    fn xml_special_characters_are_escaped() {
        let mut task = bash_task("x");
        task.description = "a < b & c".to_string();
        task.status = TaskStatus::Completed;
        assert!(task.notification_text().contains("a &lt; b &amp; c"));
    }

    #[test]
    fn agent_notifications_carry_the_result_and_note() {
        let mut task = TaskSnapshot::new("agent_1", TASK_TYPE_AGENT, "research");
        task.status = TaskStatus::Completed;
        task.result = Some("done".to_string());
        let text = task.notification_text();
        assert!(
            text.contains("<summary>Agent \"research\" finished</summary>"),
            "{text}"
        );
        assert!(text.contains("<note>A task-notification fires"), "{text}");
        assert!(text.contains("<result>done</result>"), "{text}");
    }

    #[test]
    fn completed_agent_notifications_carry_usage_and_stopped_ones_name_the_initiator() {
        let registry = TaskRegistry::default();
        let control = Arc::new(CountingControl::default());
        let mut task = TaskSnapshot::new("agent_1", TASK_TYPE_AGENT, "research");
        task.tool_use_id = Some("call_9".to_string());
        task.output_file = Some(PathBuf::from("/tmp/agent/output.txt"));
        registry.register(task, Some(control.clone()));
        let mut completion = TaskCompletion::new(TaskStatus::Completed);
        completion.result = Some("all done".to_string());
        completion.usage = Some(TaskUsage {
            total_tokens: Some(1200),
            tool_uses: Some(3),
            duration_ms: Some(4500),
        });
        registry.finish("agent_1", completion);
        let text = registry.drain_notifications(None).remove(0).text;
        assert_eq!(
            text,
            "<task-notification>\n<task-id>agent_1</task-id>\n<tool-use-id>call_9</tool-use-id>\n<output-file>/tmp/agent/output.txt</output-file>\n<status>completed</status>\n<summary>Agent \"research\" finished</summary>\n<note>A task-notification fires each time this agent stops with no live background children of its own. The user can send it another message and resume it, so the same task-id may notify more than once.</note>\n<result>all done</result>\n<usage><subagent_tokens>1200</subagent_tokens><tool_uses>3</tool_uses><duration_ms>4500</duration_ms></usage>\n</task-notification>"
        );

        let stopped = TaskSnapshot::new("agent_2", TASK_TYPE_AGENT, "research");
        registry.register(stopped, Some(control.clone()));
        registry.stop_by("agent_2", Some(STOPPED_BY_MODEL)).unwrap();
        let mut killed = TaskCompletion::new(TaskStatus::Killed);
        killed.usage = Some(TaskUsage {
            duration_ms: Some(10),
            ..Default::default()
        });
        registry.finish("agent_2", killed);
        let text = registry.drain_notifications(None).remove(0).text;
        assert!(
            text.contains("<summary>Agent \"research\" was stopped by NoCode</summary>"),
            "{text}"
        );
        assert!(!text.contains("<usage>"), "{text}");

        let by_user = TaskSnapshot::new("agent_3", TASK_TYPE_AGENT, "research");
        registry.register(by_user, Some(control));
        registry.stop_by("agent_3", Some(STOPPED_BY_USER)).unwrap();
        registry.finish("agent_3", TaskCompletion::new(TaskStatus::Killed));
        let text = registry.drain_notifications(None).remove(0).text;
        assert!(text.contains("was stopped by user"), "{text}");
    }

    #[test]
    fn quiet_completions_queue_nothing_and_count_as_delivered() {
        let registry = TaskRegistry::default();
        let mut task = TaskSnapshot::new("agent_1", TASK_TYPE_AGENT, "foreground");
        task.session_id = Some("s1".to_string());
        registry.register(task, None);
        assert!(registry.has_active(Some("s1")));
        assert!(!registry.has_active(Some("s2")));
        let mut completion = TaskCompletion::new(TaskStatus::Completed);
        completion.quiet = true;
        let finished = registry.finish("agent_1", completion).unwrap();
        assert!(finished.notified);
        assert!(!registry.has_active(None));
        assert!(!registry.has_pending_notifications(None));
        assert_eq!(registry.list_for("s1").len(), 1);
        assert!(registry.list_for("s2").is_empty());
    }

    fn agent_task(id: &str, session: &str, child_session: &str) -> TaskSnapshot {
        let mut task = TaskSnapshot::new(id, TASK_TYPE_AGENT, "research");
        task.session_id = Some(session.to_string());
        task.child_session_id = Some(child_session.to_string());
        task
    }

    #[test]
    fn replies_share_the_notification_queue_in_order() {
        let registry = TaskRegistry::default();
        let mut events = registry.subscribe();
        registry.register(
            agent_task("agent_1", "s1", "c1"),
            Some(Arc::new(CountingControl::default())),
        );
        let _ = events.try_recv();
        registry
            .queue_parent_message("agent_1", "<subagent-message>hi</subagent-message>".into())
            .unwrap();
        assert!(
            matches!(events.try_recv(), Ok(TaskEvent::Message(task)) if task.task_id == "agent_1")
        );
        assert!(registry.has_pending_notifications(Some("s1")));
        assert!(!registry.has_pending_notifications(Some("s2")));
        assert!(registry.drain_notifications(Some("s2")).is_empty());
        registry.finish("agent_1", TaskCompletion::new(TaskStatus::Completed));

        let drained = registry.drain_notifications(Some("s1"));
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].kind, NotificationKind::SubagentMessage);
        assert_eq!(drained[0].text, "<subagent-message>hi</subagent-message>");
        assert_eq!(drained[1].kind, NotificationKind::Task);
        // 结束的子 agent 不能再回信
        assert_eq!(
            registry.queue_parent_message("agent_1", "late".into()),
            Err(AgentMessageError::Closed)
        );
        assert_eq!(
            registry.queue_parent_message("nope", "x".into()),
            Err(AgentMessageError::NotFound)
        );
    }

    #[test]
    fn the_inbox_hands_over_or_closes_atomically() {
        let registry = TaskRegistry::default();
        registry.register(agent_task("agent_1", "s1", "c1"), None);
        assert_eq!(
            registry.find_by_child_session("c1").unwrap().task_id,
            "agent_1"
        );
        assert!(registry.find_by_child_session("c2").is_none());

        registry
            .deliver_to_agent("agent_1", "first".into())
            .unwrap();
        registry
            .deliver_to_agent("agent_1", "second".into())
            .unwrap();
        assert_eq!(registry.take_agent_messages("c1"), vec!["first", "second"]);
        assert!(registry.take_agent_messages("c1").is_empty());

        // 收尾时还有消息：不结束，消息交回去
        registry.deliver_to_agent("agent_1", "late".into()).unwrap();
        let done = TaskCompletion::new(TaskStatus::Completed);
        assert_eq!(
            registry.finish_or_take_messages("agent_1", done.clone()),
            Err(vec!["late".to_string()])
        );
        assert_eq!(registry.get("agent_1").unwrap().status, TaskStatus::Running);
        assert!(!registry.has_pending_notifications(None));
        // 空了才真正结束，之后的消息改走恢复
        let finished = registry
            .finish_or_take_messages("agent_1", done)
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, TaskStatus::Completed);
        assert_eq!(
            registry.deliver_to_agent("agent_1", "x".into()),
            Err(AgentMessageError::Closed)
        );
        assert_eq!(
            registry.deliver_to_agent("nope", "x".into()),
            Err(AgentMessageError::NotFound)
        );

        // 恢复：同 id 再登记，收件箱重开；失败收尾时没送到的消息作废
        registry.register(agent_task("agent_1", "s1", "c1"), None);
        registry
            .deliver_to_agent("agent_1", "again".into())
            .unwrap();
        registry.finish("agent_1", TaskCompletion::new(TaskStatus::Failed));
        assert!(registry.take_agent_messages("c1").is_empty());
        assert_eq!(
            registry.deliver_to_agent("agent_1", "x".into()),
            Err(AgentMessageError::Closed)
        );
    }

    #[test]
    fn agent_failure_summary_falls_back_on_blank_error() {
        let mut task = TaskSnapshot::new("agent_2", TASK_TYPE_AGENT, "research");
        task.status = TaskStatus::Failed;
        task.error = Some("   ".to_string());
        let text = task.notification_text();
        assert!(
            text.contains("<summary>Agent \"research\" failed: Unknown error</summary>"),
            "{text}"
        );
    }
}
