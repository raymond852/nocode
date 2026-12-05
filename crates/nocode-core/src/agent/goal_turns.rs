//! 目标的运行时：运行记账、完成校验、自动续跑和目标命令。
//!
//! 对应原 `core/src/runtime/methods/{target,target-continuation-loop,
//! target-completion-verification,goal-state-reminder}.ts`、
//! `bootstrap/src/app/session-facade.ts` 与
//! `bootstrap/src/nocode-protocol-v4/commands/handlers/goal-compact.ts`。
//!
//! 整个续跑循环持有同一个 [`TurnGuard`]：停止随时生效，轮次之间不会插进别的提交。校验
//! 期间到达的引导输入不会送进下一轮，而是结束循环交还前端：用户的新输入优先于自动续跑。

use std::sync::Arc;
use std::time::Duration;

use nocode_providers::{CompletionRequest, ContentBlock, Message, Role, Usage};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{step_max_tokens, turn_queue, AgentHandle, TurnCx, TurnFailure, TurnGuard, TurnOutput};
use crate::event::AgentEvent;
use crate::goals::{
    flush_goal_state_change, format_goal_changed, format_goal_completion_verification_prompt,
    format_goal_continuation_prompt, format_goal_summary, next_goal_iteration,
    normalize_goal_objective, parse_goal_command, parse_goal_completion_verification_text,
    push_goal_state_change, restore_goal_state, GoalCommand, GoalOutcome, GoalStatus,
    GoalVerification, GoalVerificationEntry, GoalVerificationStatus, SessionGoal, SetGoal,
    GOAL_CLEARED_REMINDER, GOAL_COMPLETION_VERIFICATION_QUERY_SOURCE, GOAL_PAUSED_REMINDER,
    GOAL_PLAN_CONFLICT_ERROR, GOAL_RESUMED_REMINDER, GOAL_RUN_HEARTBEAT_MS,
    GOAL_TURN_CONFLICT_ERROR,
};
use crate::model_step::{self, StepOutcome};
use crate::reminders::{self, reminder_message};
use crate::request_messages;
use crate::session::Session;
use crate::session_title::{first_turn_text, GoalSummaryTarget};
use crate::usage_store::TokenCounts;
use crate::{compact, media};

const VERIFIER_CALLED_TOOLS: &str =
    "The completion verifier attempted to call tools instead of returning a verification result.";
const VERIFIER_CANCELLED: &str = "Completion verifier request was cancelled.";

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 一轮里的目标运行。任何退出路径都要停掉心跳，否则它会一直写转录。
pub(super) struct GoalRun {
    input_id: String,
    heartbeat: JoinHandle<()>,
}

impl Drop for GoalRun {
    fn drop(&mut self) {
        self.heartbeat.abort();
    }
}

pub(super) async fn beat_goal_run(
    session: Arc<Mutex<Session>>,
    input_id: String,
    period: Duration,
) {
    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        session
            .lock()
            .await
            .update_goal(|goal| goal.heartbeat_run(&input_id, now_ms()));
    }
}

async fn emit_goal_changed(
    tx: &mpsc::Sender<AgentEvent>,
    action: &str,
    source: &str,
    goal: Option<SessionGoal>,
) {
    let event = AgentEvent::GoalChanged {
        action: action.to_string(),
        source: source.to_string(),
        goal,
    };
    let _ = tx.send(event).await;
}

/// verifier 只看已经闭合的对话：末尾没有结果的工具调用发出去会被 provider 拒绝。
fn without_pending_tool_calls(messages: &[Message]) -> &[Message] {
    let pending = messages.last().is_some_and(|message| {
        message.role == Role::Assistant
            && message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
    });
    &messages[..messages.len() - usize::from(pending)]
}

fn last_assistant_id(messages: &[Message]) -> Option<String> {
    messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .and_then(|m| m.meta.id.clone())
}

impl AgentHandle {
    /// 活跃目标的一轮开始记账。普通用户轮也算：它同样在推进目标、消耗预算。
    pub(super) async fn start_goal_run(
        &self,
        session: &Arc<Mutex<Session>>,
        input_id: &str,
        tx: &mpsc::Sender<AgentEvent>,
    ) -> Option<GoalRun> {
        let goal = {
            let mut locked = session.lock().await;
            if !locked.update_goal(|goal| goal.start_run(input_id, now_ms())) {
                return None;
            }
            locked.goal.clone()
        };
        emit_goal_changed(tx, "run_started", "runtime", goal).await;
        let period = Duration::from_millis(GOAL_RUN_HEARTBEAT_MS);
        let heartbeat = tokio::spawn(beat_goal_run(session.clone(), input_id.to_string(), period));
        Some(GoalRun {
            input_id: input_id.to_string(),
            heartbeat,
        })
    }

    /// 结算这一轮。成功才计 token；打断转暂停，等用户显式继续；失败不改状态。
    pub(super) async fn finish_goal_run(
        &self,
        session: &Arc<Mutex<Session>>,
        run: Option<GoalRun>,
        result: &Result<String, TurnFailure>,
        usage: Option<&Usage>,
        tx: &mpsc::Sender<AgentEvent>,
    ) {
        let (status, tokens) = match result {
            Ok(stop_reason) if stop_reason == "interrupted" => (Some(GoalStatus::Paused), 0),
            Ok(_) => (
                None,
                usage.map_or(0, |usage| TokenCounts::from(usage).total),
            ),
            Err(_) => (None, 0),
        };
        let finished = {
            let mut locked = session.lock().await;
            flush_goal_state_change(&mut locked);
            let Some(run) = &run else {
                return;
            };
            let input_id = &run.input_id;
            let changed =
                locked.update_goal(|goal| goal.finish_run(input_id, now_ms(), status, tokens));
            changed.then(|| locked.goal.clone())
        };
        if let Some(goal) = finished {
            emit_goal_changed(tx, "run_finished", "runtime", goal).await;
        }
    }

    /// 普通提交结束后接续目标：先校验这一轮的结果，没完成再续跑。
    pub(super) async fn continue_goal_after_turn(
        &self,
        session: &Arc<Mutex<Session>>,
        output: TurnOutput,
        cancel: &CancellationToken,
        guard: &TurnGuard,
        tx: &mpsc::Sender<AgentEvent>,
    ) -> Result<TurnOutput, String> {
        if self.config.subagent
            || output.stop_reason == "interrupted"
            || !output.pending_guides.is_empty()
        {
            return Ok(output);
        }
        let fallback = output.clone();
        let last = self
            .run_goal_loop(session, Some(output), true, cancel, guard, tx)
            .await?;
        Ok(last.unwrap_or(fallback))
    }

    /// `last` 是循环之前的最后一轮；`verify` 决定第一次续跑前要不要校验。
    async fn run_goal_loop(
        &self,
        session: &Arc<Mutex<Session>>,
        mut last: Option<TurnOutput>,
        mut verify: bool,
        cancel: &CancellationToken,
        guard: &TurnGuard,
        tx: &mpsc::Sender<AgentEvent>,
    ) -> Result<Option<TurnOutput>, String> {
        while !cancel.is_cancelled() {
            let Some(goal) = self.continuation_candidate(session).await else {
                break;
            };
            let mut verification = None;
            if verify {
                let verdict = self.verify_goal(session, &goal, cancel, tx).await;
                if cancel.is_cancelled() {
                    if let Some(output) = &mut last {
                        output.stop_reason = "interrupted".to_string();
                    }
                    break;
                }
                let guides = guard.take_guides();
                if !guides.is_empty() {
                    if let Some(output) = &mut last {
                        output.pending_guides = guides;
                    }
                    break;
                }
                if verdict.passed {
                    break;
                }
                // 没有下一步的失败来自校验器自身，不是模型确认的工作；继续只会把内部错误
                // 变成无限迭代
                if verdict
                    .next_action
                    .as_deref()
                    .is_none_or(|action| action.trim().is_empty())
                {
                    tracing::warn!(
                        "goal {}: continuation skipped, verifier gave no next action: {}",
                        goal.target_id,
                        verdict.reason
                    );
                    break;
                }
                verification = Some(verdict);
            }
            // 校验开始前读到的状态可能已经过期
            let current = session.lock().await.goal.clone();
            let Some(current) = current
                .filter(|current| current.status == GoalStatus::Active)
                .filter(|current| current.target_id == goal.target_id)
            else {
                break;
            };
            let prompt = format_goal_continuation_prompt(&current, verification.as_ref());
            let input = vec![reminder_message(
                reminders::SOURCE_TARGET_CONTINUATION,
                &prompt,
            )];
            let output = self
                .run_turn(session, input, None, None, cancel, guard, tx)
                .await?;
            let stopped = output.stop_reason == "interrupted" || !output.pending_guides.is_empty();
            last = Some(output);
            if stopped {
                break;
            }
            verify = true;
        }
        if cancel.is_cancelled() {
            self.pause_goal_after_cancel(session, tx).await;
        }
        flush_goal_state_change(&mut *session.lock().await);
        Ok(last)
    }

    async fn continuation_candidate(&self, session: &Arc<Mutex<Session>>) -> Option<SessionGoal> {
        if self.gate.plan_active() {
            return None;
        }
        let goal = session.lock().await.goal.clone()?;
        (goal.status == GoalStatus::Active).then_some(goal)
    }

    /// 停止落在轮次之外（校验中、两轮之间）时没有运行可以结算，目标要单独转暂停，
    /// 否则之后的普通输入会被当成目标续跑。
    async fn pause_goal_after_cancel(
        &self,
        session: &Arc<Mutex<Session>>,
        tx: &mpsc::Sender<AgentEvent>,
    ) {
        let paused = {
            let mut locked = session.lock().await;
            let changed = locked.update_goal(|goal| {
                let active = goal.status == GoalStatus::Active;
                if active {
                    goal.update_status(GoalStatus::Paused, now_ms());
                }
                active
            });
            changed.then(|| locked.goal.clone())
        };
        if let Some(goal) = paused {
            emit_goal_changed(tx, "status_updated", "runtime", goal).await;
        }
    }

    /// 跑一次完成校验并落盘结果；通过时目标转完成。
    pub(super) async fn verify_goal(
        &self,
        session: &Arc<Mutex<Session>>,
        goal: &SessionGoal,
        cancel: &CancellationToken,
        tx: &mpsc::Sender<AgentEvent>,
    ) -> GoalVerification {
        let (session_id, goal_iteration, anchor) = {
            let locked = session.lock().await;
            (
                locked.id.clone(),
                next_goal_iteration(&locked.goal_verifications, &goal.target_id),
                last_assistant_id(&locked.messages),
            )
        };
        let mut entry = GoalVerificationEntry {
            target_id: goal.target_id.clone(),
            verification_id: uuid::Uuid::new_v4().to_string(),
            goal_iteration,
            status: GoalVerificationStatus::Started,
            verification: None,
            anchor_assistant_message_id: anchor,
        };
        let _ = tx.send(AgentEvent::GoalVerification(entry.clone())).await;

        let cx = TurnCx {
            session,
            session_id: &session_id,
            tx,
            cancel,
            tool_ctx: self
                .tool_ctx
                .for_turn(cancel.clone(), Some(session_id.clone())),
            turn_context: None,
            queue: turn_queue(session, &session_id).await,
        };
        let (status, verdict) = self.request_goal_verdict(&cx, goal).await;
        entry.status = status;
        entry.verification = Some(verdict.clone());
        session.lock().await.record_goal_verification(entry.clone());
        let _ = tx.send(AgentEvent::GoalVerification(entry)).await;

        if verdict.passed {
            let completed = {
                let mut locked = session.lock().await;
                let changed = locked.update_goal(|current| {
                    let same = current.target_id == goal.target_id;
                    if same {
                        current.update_status(GoalStatus::Complete, now_ms());
                    }
                    same
                });
                changed.then(|| locked.goal.clone())
            };
            if let Some(goal) = completed {
                emit_goal_changed(tx, "status_updated", "runtime", goal).await;
            }
        }
        verdict
    }

    /// 校验链路故障不是「目标没完成」，按通过放行，见 [`GoalVerification::fail_open`]。
    async fn request_goal_verdict(
        &self,
        cx: &TurnCx<'_>,
        goal: &SessionGoal,
    ) -> (GoalVerificationStatus, GoalVerification) {
        let reply = match self.goal_verification_request(cx, goal).await {
            Err(message) => Err(message),
            Ok(request) => {
                let idle = model_step::stream_idle_timeout(self.config.stream_idle_timeout_ms, 0);
                let source = GOAL_COMPLETION_VERIFICATION_QUERY_SOURCE;
                let meter = self.config.usage_meter(cx.session_id, source);
                match model_step::run_generate(&self.client, request, cx.cancel, cx.tx, idle, meter)
                    .await
                {
                    StepOutcome::Completed(reply) => Ok(reply),
                    StepOutcome::Interrupted(_) => Err(VERIFIER_CANCELLED.to_string()),
                    StepOutcome::Failed { error, .. } => Err(error.to_string()),
                }
            }
        };
        if cx.cancel.is_cancelled() {
            return (
                GoalVerificationStatus::Cancelled,
                GoalVerification::failed(VERIFIER_CANCELLED),
            );
        }
        match reply {
            Ok(reply) if !reply.calls.is_empty() => (
                GoalVerificationStatus::Completed,
                GoalVerification::fail_open(VERIFIER_CALLED_TOOLS),
            ),
            Ok(reply) => (
                GoalVerificationStatus::Completed,
                parse_goal_completion_verification_text(&reply.text()),
            ),
            Err(message) => {
                tracing::warn!(
                    "goal {}: completion verification failed open: {message}",
                    goal.target_id
                );
                (
                    GoalVerificationStatus::FailedClosed,
                    GoalVerification::fail_open(format!(
                        "Completion verifier request failed: {message}"
                    )),
                )
            }
        }
    }

    /// 和主循环同一份前缀才能命中缓存；不带工具，校验不继续干活。
    async fn goal_verification_request(
        &self,
        cx: &TurnCx<'_>,
        goal: &SessionGoal,
    ) -> Result<CompletionRequest, String> {
        let system_blocks = self.system_blocks(cx).await;
        let (mut messages, estimated) = {
            let session = cx.session.lock().await;
            (
                request_messages::project(
                    without_pending_tool_calls(&session.messages),
                    &self.projection(false),
                ),
                compact::context_tokens(&session.messages),
            )
        };
        messages.push(Message::user_text(
            format_goal_completion_verification_prompt(goal),
        ));
        media::project_for_model(&mut messages, self.config.input_format.as_ref())
            .map_err(|_| media::MEDIA_BUDGET_CURRENT_ATTACHMENT_TOO_LARGE_ERROR.to_string())?;
        let cache_breakpoints = messages
            .iter()
            .rposition(|message| message.role != Role::System)
            .into_iter()
            .collect();
        Ok(CompletionRequest {
            model: self.config.model.clone(),
            system_blocks,
            messages,
            max_tokens: step_max_tokens(
                self.config.max_tokens,
                self.config.compact.context_window,
                estimated,
            ),
            session_id: Some(cx.session_id.to_string()),
            cache_breakpoints,
            option_maps: self.config.option_maps.clone(),
            reasoning_level: self.config.reasoning_level.clone(),
            ..Default::default()
        })
    }

    /// 当前目标。没有在飞 turn 时先结算上次没收口的运行。
    pub async fn read_goal(&self, session: &Arc<Mutex<Session>>) -> Option<SessionGoal> {
        let mut locked = session.lock().await;
        if !self.has_active_turn(&locked.id) {
            locked.update_goal(SessionGoal::recover_interrupted_run);
        }
        locked.goal.clone()
    }

    /// 设置目标并开始推进，已有目标时直接替换。第一轮不校验：这时还没做任何事。
    pub async fn set_goal(
        &self,
        session: &Arc<Mutex<Session>>,
        request: SetGoal,
        tx: &mpsc::Sender<AgentEvent>,
    ) -> Result<GoalOutcome, String> {
        if request.objective.trim().is_empty() {
            return Err("Usage: /goal <objective>".to_string());
        }
        let objective = normalize_goal_objective(&request.objective)?;
        if request.token_budget == Some(0) {
            return Err("goal token budget must be positive".to_string());
        }
        if self.gate.plan_active() {
            return Err(GOAL_PLAN_CONFLICT_ERROR.to_string());
        }
        let cancel = CancellationToken::new();
        let guard = self.begin_goal_command(session, &cancel).await?;
        let goal = {
            let mut locked = session.lock().await;
            restore_goal_state(&mut locked);
            let goal = SessionGoal::new(
                &locked.id,
                objective.clone(),
                GoalStatus::Active,
                request.token_budget,
                now_ms(),
            );
            locked.store_goal(Some(goal.clone()));
            let visible = request
                .display_text
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty());
            // 目标存规范化后的 objective，可见消息保留用户原文
            let message = Message::user_text(visible.unwrap_or(&objective));
            let first_turn = first_turn_text(&locked, std::slice::from_ref(&message)).is_some();
            locked.push(message);
            let summary = GoalSummaryTarget {
                target_id: goal.target_id.clone(),
                events: tx.downgrade(),
            };
            self.start_goal_titles(session, &mut locked, first_turn, objective, summary);
            goal
        };
        emit_goal_changed(tx, "set", "command", Some(goal.clone())).await;
        let output = self
            .run_goal_loop(session, None, false, &cancel, &guard, tx)
            .await?;
        let response = format_goal_changed("Goal active", &goal);
        Ok(GoalOutcome {
            response,
            goal: Some(goal),
            output,
        })
    }

    /// 暂停活跃目标并打断在飞的 turn 或校验。唯一能在运行中执行的目标命令。
    pub async fn pause_goal(
        &self,
        session: &Arc<Mutex<Session>>,
        tx: &mpsc::Sender<AgentEvent>,
    ) -> Result<GoalOutcome, String> {
        let (session_id, changed, goal) = {
            let mut locked = session.lock().await;
            let turn_active = self.has_active_turn(&locked.id);
            if !turn_active {
                restore_goal_state(&mut locked);
            }
            let changed = locked.update_goal(|goal| {
                let active = goal.status == GoalStatus::Active;
                if active {
                    goal.update_status(GoalStatus::Paused, now_ms());
                }
                active
            });
            if changed {
                push_goal_state_change(&mut locked, GOAL_PAUSED_REMINDER, turn_active);
            }
            (locked.id.clone(), changed, locked.goal.clone())
        };
        if changed {
            emit_goal_changed(tx, "status_updated", "command", goal.clone()).await;
            self.interrupt_session(&session_id);
        }
        let response = if goal.is_some() {
            ""
        } else {
            "No goal to pause."
        };
        Ok(GoalOutcome {
            response: response.to_string(),
            goal,
            output: None,
        })
    }

    /// 恢复目标并继续推进。
    pub async fn resume_goal(
        &self,
        session: &Arc<Mutex<Session>>,
        tx: &mpsc::Sender<AgentEvent>,
    ) -> Result<GoalOutcome, String> {
        let cancel = CancellationToken::new();
        let guard = self.begin_goal_command(session, &cancel).await?;
        let goal = {
            let mut locked = session.lock().await;
            restore_goal_state(&mut locked);
            let Some(previous) = locked.goal.as_ref().map(|goal| goal.status) else {
                return Ok(GoalOutcome {
                    response: "No goal to resume.".to_string(),
                    goal: None,
                    output: None,
                });
            };
            // 恢复前就检查：不能先写入 active 再拒绝
            if self.gate.plan_active() {
                return Err(GOAL_PLAN_CONFLICT_ERROR.to_string());
            }
            locked.update_goal(|goal| {
                goal.update_status(GoalStatus::Active, now_ms());
                true
            });
            if previous == GoalStatus::Paused {
                push_goal_state_change(&mut locked, GOAL_RESUMED_REMINDER, false);
            }
            locked.goal.clone()
        };
        emit_goal_changed(tx, "status_updated", "command", goal.clone()).await;
        let output = self
            .run_goal_loop(session, None, false, &cancel, &guard, tx)
            .await?;
        let response = goal.as_ref().map_or_else(String::new, |goal| {
            format_goal_changed("Goal resumed", goal)
        });
        Ok(GoalOutcome {
            response,
            goal,
            output,
        })
    }

    /// 清除目标。没有目标时也下发事件：客户端可能还缓存着旧目标。
    pub async fn clear_goal(
        &self,
        session: &Arc<Mutex<Session>>,
        tx: &mpsc::Sender<AgentEvent>,
    ) -> Result<GoalOutcome, String> {
        let cancel = CancellationToken::new();
        let _guard = self.begin_goal_command(session, &cancel).await?;
        let cleared = {
            let mut locked = session.lock().await;
            let cleared = locked.goal.is_some();
            if cleared {
                locked.store_goal(None);
                push_goal_state_change(&mut locked, GOAL_CLEARED_REMINDER, false);
            }
            cleared
        };
        emit_goal_changed(tx, "cleared", "command", None).await;
        let response = if cleared {
            "Goal cleared."
        } else {
            "No goal to clear."
        };
        Ok(GoalOutcome {
            response: response.to_string(),
            goal: None,
            output: None,
        })
    }

    /// 执行 `/goal` 或 `/target`。不是目标命令时返回 `None`。
    pub async fn run_goal_command(
        &self,
        session: &Arc<Mutex<Session>>,
        text: &str,
        tx: &mpsc::Sender<AgentEvent>,
    ) -> Result<Option<GoalOutcome>, String> {
        let Some(command) = parse_goal_command(text) else {
            return Ok(None);
        };
        let outcome = match command {
            GoalCommand::Pause => self.pause_goal(session, tx).await?,
            GoalCommand::Resume => self.resume_goal(session, tx).await?,
            GoalCommand::Clear => self.clear_goal(session, tx).await?,
            GoalCommand::Set { objective } => {
                let display_text = Some(text.trim().to_string());
                let request = SetGoal {
                    objective,
                    display_text,
                    token_budget: None,
                };
                self.set_goal(session, request, tx).await?
            }
            GoalCommand::Show => {
                self.ensure_no_goal_turn(session).await?;
                let goal = self.read_goal(session).await;
                let response = format_goal_summary(goal.as_ref());
                GoalOutcome {
                    response,
                    goal,
                    output: None,
                }
            }
            GoalCommand::Usage(usage) => {
                self.ensure_no_goal_turn(session).await?;
                let goal = self.read_goal(session).await;
                GoalOutcome {
                    response: usage.to_string(),
                    goal,
                    output: None,
                }
            }
        };
        Ok(Some(outcome))
    }

    async fn ensure_no_goal_turn(&self, session: &Arc<Mutex<Session>>) -> Result<(), String> {
        let session_id = session.lock().await.id.clone();
        if self.has_active_turn(&session_id) {
            return Err(GOAL_TURN_CONFLICT_ERROR.to_string());
        }
        Ok(())
    }

    /// 目标命令和 turn 互斥：运行中直接改目标会污染当前 turn。
    async fn begin_goal_command(
        &self,
        session: &Arc<Mutex<Session>>,
        cancel: &CancellationToken,
    ) -> Result<TurnGuard, String> {
        self.begin_exclusive(session, cancel.clone())
            .await
            .ok_or_else(|| GOAL_TURN_CONFLICT_ERROR.to_string())
    }
}
