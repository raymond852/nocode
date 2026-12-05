//! 子 agent 的一次运行：跑子循环、收集最终报告与用量，前台运行带不活动看门狗。
//! 对应原 `subagent/runner.ts` 的 `runAgentToCompletion` 与 `createSubagentActivityWatchdog`。

use std::sync::Arc;
use std::time::{Duration, Instant};

use nocode_tools::TaskUsage;
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;

use crate::agent::AgentHandle;
use crate::session::Session;
use crate::AgentEvent;

/// 原版 `DEFAULT_MODEL_STREAM_IDLE_TIMEOUT_MS`：前台子 agent 这么久没有任何事件就判失败。
pub(super) const DEFAULT_INACTIVITY_TIMEOUT: Duration = Duration::from_millis(600_000);

/// 跑完的子 agent。
#[derive(Debug, Clone)]
pub(super) struct ChildReport {
    pub text: String,
    pub usage: TaskUsage,
}

#[derive(Debug, Clone)]
pub(super) enum RunEnd {
    Completed(ChildReport),
    Failed(String),
    /// 被取消（父轮打断、TaskStop、界面停止）。
    Interrupted {
        duration_ms: u64,
    },
}

/// 跑一轮子 agent。`cancel` 取消时本轮收尾；`idle` 给定时，连续这么久没有事件就取消并判失败。
pub(super) async fn run_child(
    child: Arc<AgentHandle>,
    session: Arc<Mutex<Session>>,
    prompt: String,
    cancel: CancellationToken,
    idle: Option<Duration>,
) -> RunEnd {
    let started = Instant::now();
    let (tx, mut rx) = mpsc::channel::<AgentEvent>(512);
    let task = {
        let cancel = cancel.clone();
        tokio::spawn(async move { child.submit_child(session, &prompt, &cancel, tx).await })
    };
    let mut final_text = String::new();
    let mut tool_uses = 0u64;
    let mut inactive = None;
    loop {
        let event = match idle.filter(|_| inactive.is_none()) {
            Some(limit) => match tokio::time::timeout(limit, rx.recv()).await {
                Ok(event) => event,
                Err(_) => {
                    // 看门狗：取消子循环，继续收完剩下的事件
                    inactive = Some(limit);
                    cancel.cancel();
                    continue;
                }
            },
            None => rx.recv().await,
        };
        match event {
            Some(AgentEvent::MessageCompleted { text }) => final_text = text,
            Some(AgentEvent::ToolFinished { .. }) => tool_uses += 1,
            Some(_) => {}
            None => break,
        }
    }
    let duration_ms = started.elapsed().as_millis() as u64;
    let submitted = task
        .await
        .unwrap_or_else(|error| Err(format!("subagent task panicked: {error}")));
    if let Some(limit) = inactive {
        return RunEnd::Failed(format!("Subagent was inactive for {}ms", limit.as_millis()));
    }
    match submitted {
        Ok(output) if output.stop_reason == "interrupted" || cancel.is_cancelled() => {
            RunEnd::Interrupted { duration_ms }
        }
        Ok(output) => RunEnd::Completed(ChildReport {
            text: final_text.trim().to_string(),
            usage: TaskUsage {
                total_tokens: output
                    .usage
                    .map(|usage| usage.input_tokens + usage.output_tokens),
                tool_uses: Some(tool_uses),
                duration_ms: Some(duration_ms),
            },
        }),
        Err(error) => RunEnd::Failed(error),
    }
}
