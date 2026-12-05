//! 会话的后台任务（后台 Bash、后台子 agent）在总线上的一面。对应原
//! `runtime/methods/background-notifications.ts` 与 `runtime-command-queue.ts` 的 task-notification。
//!
//! - 每个 [`LiveSession`] 一张任务登记簿，换模型重建 agent 也不丢任务。
//! - 任务启动、变化、结束都发 `task.updated`；子 agent 结束时补发 `subagent.finished`。
//! - 任务结束、子 agent 回信都排一条 `TaskNotification` 命令：会话空闲时整批开新一轮；
//!   在跑的一轮在下一个工具批次之后自己取走，这条命令到时取不到就什么都不做。

use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use nocode_protocol::{BackgroundTask, ErrorCode, RpcError};
use nocode_tools::{
    TaskEvent, TaskNotification, TaskSnapshot, TaskStatus, TaskStopError, STOPPED_BY_USER,
    TASK_TYPE_AGENT,
};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;

use super::hub::{Hub, LiveSession};
use super::notify::to_params;
use crate::input_queue::{CommandPriority, InputKind, TurnCommand};

/// 协议里的任务快照。
pub(super) fn wire(task: &TaskSnapshot) -> BackgroundTask {
    BackgroundTask {
        task_id: task.task_id.clone(),
        task_type: task.task_type.clone(),
        status: task.status.as_str().to_string(),
        description: task.description.clone(),
        tool_use_id: task.tool_use_id.clone(),
        command: task.command.clone(),
        agent_type: task.agent_type.clone(),
        output_file: task
            .output_file
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        background: task.background,
        started_at_ms: task.started_at_ms,
        completed_at_ms: task.completed_at_ms,
    }
}

/// 跟着会话的登记簿，直到登记簿没人持有或会话被卸载。
pub(super) async fn watch_tasks(
    hub: Weak<Hub>,
    live: Weak<LiveSession>,
    mut events: tokio::sync::broadcast::Receiver<TaskEvent>,
) {
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => return,
        };
        let (Some(hub), Some(live)) = (hub.upgrade(), live.upgrade()) else {
            return;
        };
        let (task, finished) = match event {
            TaskEvent::Started(task) => (task, false),
            TaskEvent::Completed(task) => (task, true),
            // 子 agent 的回信只给模型看：空闲时开一轮，在跑的一轮自己取走
            TaskEvent::Message(task) => {
                if task.session_id.as_deref() == Some(live.id.as_str()) {
                    hub.schedule_task_notification(&live);
                }
                continue;
            }
        };
        // 子 agent 自己会话里的任务不归这个会话
        if task.session_id.as_deref() != Some(live.id.as_str()) {
            continue;
        }
        hub.publish(
            &live,
            nocode_protocol::NOTIF_TASK_UPDATED,
            to_params(&wire(&task)),
        );
        if !finished {
            continue;
        }
        // 后台子 agent 的回执早已作为工具结果收尾，这里补上它真正的结束
        if task.task_type == TASK_TYPE_AGENT && task.background {
            if let Some(call_id) = &task.tool_use_id {
                let ok = task.status == TaskStatus::Completed;
                let output = if ok {
                    task.result.clone()
                } else {
                    task.error.clone()
                };
                hub.publish(
                    &live,
                    nocode_protocol::NOTIF_SUBAGENT_FINISHED,
                    to_params(&nocode_protocol::SubagentFinished {
                        call_id: call_id.clone(),
                        ok,
                        output: output.unwrap_or_default(),
                    }),
                );
            }
        }
        hub.schedule_task_notification(&live);
    }
}

impl Hub {
    /// 有待送达的通知时排一条通知命令；已经排着就不重复排。
    pub(super) fn schedule_task_notification(&self, live: &Arc<LiveSession>) {
        if !live.tasks.has_pending_notifications(Some(&live.id)) {
            return;
        }
        if live.notification_scheduled.swap(true, Ordering::SeqCst) {
            return;
        }
        let command = TurnCommand {
            text: String::new(),
            kind: InputKind::TaskNotification,
            attachments: Vec::new(),
            model: None,
            request: None,
            promotion: None,
        };
        live.pump
            .submit(live.target(), command, CommandPriority::Next);
    }

    /// 通知命令开跑：取走这个会话的全部待送达通知与回信。空表示在跑的一轮已经送达，什么都不做。
    pub(super) fn take_task_notifications(&self, live: &LiveSession) -> Vec<TaskNotification> {
        live.notification_scheduled.store(false, Ordering::SeqCst);
        live.tasks.drain_notifications(Some(&live.id))
    }

    /// `task.stop`：界面上停止一个后台任务。
    pub(super) fn stop_task(
        &self,
        params: &nocode_protocol::TaskStopParams,
    ) -> Result<Value, RpcError> {
        let live = self
            .live_if_loaded(&params.session_id)
            .ok_or_else(|| RpcError::new(ErrorCode::SessionNotFound, "session not loaded"))?;
        let owned = live
            .tasks
            .get(&params.task_id)
            .is_some_and(|task| task.session_id.as_deref() == Some(live.id.as_str()));
        if !owned {
            return Err(RpcError::new(ErrorCode::InvalidParams, "unknown task"));
        }
        match live.tasks.stop_by(&params.task_id, Some(STOPPED_BY_USER)) {
            Ok(_) => Ok(json!({"ok": true})),
            Err(TaskStopError::NotRunning(status)) => Err(RpcError::new(
                ErrorCode::InvalidRequest,
                format!("task is not running (status: {})", status.as_str()),
            )),
            Err(TaskStopError::NotSupported) => Err(RpcError::new(
                ErrorCode::InvalidRequest,
                "task cannot be stopped",
            )),
            Err(TaskStopError::NotFound) => {
                Err(RpcError::new(ErrorCode::InvalidParams, "unknown task"))
            }
        }
    }
}
