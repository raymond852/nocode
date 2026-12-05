//! 每会话一条 gate 链，以及挂起请求表（权限 / 提问 / 计划审批）。
//!
//! gate 链：ModeGate（规则引擎与模式）→ AllowlistGate（会话放行）→ [`AskGate`]（经总线询问）。
//! 按会话建链，模式、规则与「本会话总是允许」才不会串到别的会话，权限请求也才知道
//! 属于哪个会话。
//!
//! 挂起请求不依赖某条连接：刷新页面后经事件回放重新出现，任一端都可以回答。
//! 等待方被取消（用户停止 turn）时由 [`AskGuard`] 收尾，
//! 其它端随之收起卡片。
//!
//! 提问会自动继续（原版 `interaction-registry.ts`）：每个会话的挂起请求按登记顺序排队，
//! 只有排在队首的提问计时，5 分钟没人回答就按空答案继续；用户第一次操作（`question.snooze`）
//! 或关掉「提问自动继续」就永久停表。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use nocode_protocol::{
    PermissionResponseParams, PlanRequest, PlanResponseParams, QuestionAutoResolution,
    QuestionAutoResolutionUpdated, QuestionRequest, QuestionResponseParams, RequestResolved,
};
use nocode_tools::interaction::{
    PlanDecision, PlanModeTransition, Question, QuestionAnnotation, QuestionAnswers,
    UserInteraction,
};
use nocode_tools::PermissionKind;
use serde_json::Value;
use tokio::sync::oneshot;

use super::hub::{Hub, HubEvent, LiveSession};
use super::notify::to_params;
use crate::permission::{
    AllowlistGate, CollabMode, ModeGate, PermissionAnswer, PermissionDecision, PermissionGate,
    PermissionRequest, PermissionUpdate, PermissionVerdict, RuleBehavior,
};

pub(super) const OUTCOME_ANSWERED: &str = "answered";
pub(super) const OUTCOME_CANCELLED: &str = "cancelled";

const HUB_CLOSED: &str = "session is no longer available";

/// 会话的 gate 链。
pub(super) type SessionGate = ModeGate<AllowlistGate<AskGate>>;

pub(super) fn session_gate(hub: Weak<Hub>, session_id: &str, mode: CollabMode) -> SessionGate {
    let interaction = Arc::new(HubInteraction {
        hub: hub.clone(),
        session_id: session_id.to_string(),
        before_plan: StdMutex::new(None),
    });
    let ask = AskGate {
        hub,
        session_id: session_id.to_string(),
        interaction,
    };
    ModeGate::with_mode(AllowlistGate::new(ask), mode)
}

pub(super) enum AskReply {
    Permission(oneshot::Sender<PermissionAnswer>),
    Question(oneshot::Sender<QuestionResponseParams>),
    Plan(oneshot::Sender<PlanResponseParams>),
}

/// 一个等用户回答的请求。
pub(super) struct PendingAsk {
    pub session_id: String,
    pub reply: AskReply,
    /// 登记顺序：同一会话里号最小的是队首。
    seq: u64,
    /// 提问的自动继续；权限和计划审批没有。
    auto: Option<AutoContinue>,
}

static NEXT_ASK_SEQ: AtomicU64 = AtomicU64::new(0);

/// 一个提问的自动继续。
struct AutoContinue {
    /// 登记时「提问自动继续」开着。关掉设置后变成 false，重新打开也不追溯。
    eligible: bool,
    /// `None`：还没排到队首，没开始计时。
    state: Option<QuestionAutoResolution>,
    /// 到点按空答案继续的定时任务。
    timer: Option<tokio::task::AbortHandle>,
}

impl AutoContinue {
    fn counting(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.state == AUTO_COUNTDOWN)
    }

    /// 在计时就停表；返回是否停了。
    fn snooze(&mut self) -> bool {
        if !self.counting() {
            return false;
        }
        if let Some(timer) = self.timer.take() {
            timer.abort();
        }
        self.state = Some(snoozed());
        true
    }
}

/// `QuestionAutoResolution::state` 的两个值。
const AUTO_COUNTDOWN: &str = "countdown";
const AUTO_SNOOZED: &str = "snoozed";

fn snoozed() -> QuestionAutoResolution {
    QuestionAutoResolution {
        state: AUTO_SNOOZED.to_string(),
        deadline_at: None,
    }
}

/// 提问多久没人回答就自动继续（原版 `ASK_USER_QUESTION_AUTO_RESOLUTION_MS`）。
const AUTO_CONTINUE_MS: f64 = 300_000.0;

/// 测试用的时钟倍率（原版 `ASK_USER_QUESTION_E2E_CLOCK_SCALE_ENV`）：1–1000，计时按倍率缩短，
/// 其它值不认。
const CLOCK_SCALE_ENV: &str = "NOCODE_ASK_USER_QUESTION_CLOCK_SCALE";

fn auto_continue_ms() -> u64 {
    let scale = std::env::var(CLOCK_SCALE_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|scale| (1.0..=1000.0).contains(scale))
        .unwrap_or(1.0);
    ((AUTO_CONTINUE_MS / scale).round() as u64).max(1)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// 等待方退出（答复到达、超时、turn 被取消）时注销请求。
struct AskGuard {
    hub: Arc<Hub>,
    request_id: String,
}

impl Drop for AskGuard {
    fn drop(&mut self) {
        // 正常答复时表项已被取走，这里是空操作
        self.hub.close_ask(&self.request_id, OUTCOME_CANCELLED);
    }
}

/// 经总线询问的闸门底层。
pub(super) struct AskGate {
    hub: Weak<Hub>,
    session_id: String,
    interaction: Arc<HubInteraction>,
}

impl AskGate {
    async fn ask(
        &self,
        tool: &str,
        kind: PermissionKind,
        summary: &str,
        detail: &Value,
        once_only: bool,
        rule_prefixes: Vec<String>,
    ) -> PermissionAnswer {
        let Some(hub) = self.hub.upgrade() else {
            return PermissionDecision::Deny.into();
        };
        let Some(live) = hub.live_if_loaded(&self.session_id) else {
            return PermissionDecision::Deny.into();
        };
        let request_id = uuid::Uuid::new_v4().to_string();
        let (reply_tx, reply_rx) = oneshot::channel();
        let params = to_params(&nocode_protocol::PermissionRequest {
            request_id: request_id.clone(),
            tool: tool.to_string(),
            title: format!("{tool}: {summary}"),
            detail: Some(detail.clone()),
            kind: Some(kind_name(kind).to_string()),
            once_only,
            rule_prefixes,
        });
        hub.open_ask(
            &live,
            request_id.clone(),
            AskReply::Permission(reply_tx),
            nocode_protocol::NOTIF_PERMISSION_REQUEST,
            params,
            HubEvent::Ask {
                session_id: self.session_id.clone(),
                request_id: request_id.clone(),
                kind: "permission",
                title: format!("{tool}（{summary}）"),
            },
        );
        let _guard = AskGuard {
            hub: hub.clone(),
            request_id,
        };
        drop(hub);
        reply_rx
            .await
            .unwrap_or_else(|_| PermissionDecision::Deny.into())
    }
}

#[async_trait]
impl PermissionGate for AskGate {
    async fn check(
        &self,
        tool: &str,
        kind: PermissionKind,
        summary: &str,
        detail: &Value,
    ) -> PermissionDecision {
        self.ask(tool, kind, summary, detail, false, Vec::new())
            .await
            .decision
    }

    async fn prompt(
        &self,
        request: &PermissionRequest<'_>,
        verdict: &PermissionVerdict,
    ) -> PermissionAnswer {
        // 一次性确认与 alwaysAsk 记不住：不给「总是允许」的选项
        let once_only = verdict.user_once || verdict.always_ask;
        let prefixes = if once_only {
            Vec::new()
        } else {
            rule_prefixes(&verdict.suggested_updates)
        };
        self.ask(
            request.tool,
            request.kind,
            request.summary,
            request.input,
            once_only,
            prefixes,
        )
        .await
    }

    fn interaction(&self) -> Option<Arc<dyn UserInteraction>> {
        Some(self.interaction.clone())
    }
}

/// 卡片上最多列这么多条前缀（原版 `readPermissionRuleScopes` 的 `slice(0, 5)`）。
const MAX_RULE_PREFIXES: usize = 5;

/// 建议规则里 Bash 的 `前缀:*`，去掉 `:*`（原版 `readPermissionRuleScopes`）。整串命令的规则不列。
fn rule_prefixes(updates: &[PermissionUpdate]) -> Vec<String> {
    updates
        .iter()
        .filter(|update| update.kind == "addRules" && update.behavior == RuleBehavior::Allow)
        .flat_map(|update| &update.rules)
        .filter(|rule| rule.tool_name.eq_ignore_ascii_case("bash"))
        .filter_map(|rule| rule.rule_content.as_deref()?.trim().strip_suffix(":*"))
        .map(str::to_string)
        .take(MAX_RULE_PREFIXES)
        .collect()
}

fn kind_name(kind: PermissionKind) -> &'static str {
    match kind {
        PermissionKind::ReadOnly => "read_only",
        PermissionKind::Write => "write",
        PermissionKind::Execute => "execute",
    }
}

fn wire_question(question: &Question) -> nocode_protocol::Question {
    nocode_protocol::Question {
        question: question.question.clone(),
        header: question.header.clone(),
        options: question
            .options
            .iter()
            .map(|option| nocode_protocol::QuestionOption {
                label: option.label.clone(),
                description: option.description.clone(),
                preview: option.preview.clone(),
            })
            .collect(),
        multi_select: question.multi_select,
    }
}

/// 工具到用户的通道：提问、计划审批、模式切换都走会话总线。
pub(super) struct HubInteraction {
    hub: Weak<Hub>,
    session_id: String,
    /// 进 plan 模式之前的模式，退出时回到它。
    before_plan: StdMutex<Option<CollabMode>>,
}

impl HubInteraction {
    fn live(&self) -> Result<(Arc<Hub>, Arc<LiveSession>), String> {
        let hub = self.hub.upgrade().ok_or(HUB_CLOSED)?;
        let live = hub.live_if_loaded(&self.session_id).ok_or(HUB_CLOSED)?;
        Ok((hub, live))
    }

    fn take_before_plan(&self) -> Option<CollabMode> {
        self.before_plan
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }
}

#[async_trait]
impl UserInteraction for HubInteraction {
    async fn ask_questions(&self, questions: &[Question]) -> Result<QuestionAnswers, String> {
        let (hub, _) = self.live()?;
        let wire = questions.iter().map(wire_question).collect();
        let Some(response) = hub.ask_question(&self.session_id, wire, None).await else {
            return Err(HUB_CLOSED.to_string());
        };
        // 用户关掉问题不算拒绝：空回答
        if response.dismissed {
            return Ok(QuestionAnswers::default());
        }
        Ok(QuestionAnswers {
            answers: response.answers,
            annotations: response
                .annotations
                .into_iter()
                .map(|(question, note)| {
                    let annotation = QuestionAnnotation {
                        preview: note.preview,
                        notes: note.notes,
                    };
                    (question, annotation)
                })
                .collect(),
        })
    }

    async fn review_plan(&self, plan: &str) -> Result<PlanDecision, String> {
        let (hub, _) = self.live()?;
        let Some(response) = hub
            .ask_plan_approval(&self.session_id, plan.to_string(), None)
            .await
        else {
            return Err(HUB_CLOSED.to_string());
        };
        Ok(if response.decision == "approve" {
            PlanDecision::Approved
        } else {
            PlanDecision::Rejected {
                feedback: response.feedback,
            }
        })
    }

    fn is_plan_mode(&self) -> bool {
        self.live()
            .is_ok_and(|(_, live)| live.gate.mode() == CollabMode::Plan)
    }

    async fn enter_plan_mode(&self) -> Result<PlanModeTransition, String> {
        let (hub, live) = self.live()?;
        crate::goals::ensure_plan_allowed(live.session.lock().await.goal.as_ref())?;
        let previous = live.gate.mode();
        if previous != CollabMode::Plan {
            *self.before_plan.lock().unwrap_or_else(|p| p.into_inner()) = Some(previous);
            hub.switch_mode(&live, CollabMode::Plan).await;
        }
        Ok(PlanModeTransition {
            mode: CollabMode::Plan.as_str().to_string(),
            previous_mode: previous.as_str().to_string(),
        })
    }

    async fn exit_plan_mode(&self) -> Result<PlanModeTransition, String> {
        let (hub, live) = self.live()?;
        let current = live.gate.mode();
        let before = self.take_before_plan();
        // 审批时已经切到用户选的模式
        if current != CollabMode::Plan {
            return Ok(PlanModeTransition {
                mode: current.as_str().to_string(),
                previous_mode: CollabMode::Plan.as_str().to_string(),
            });
        }
        let next = before.unwrap_or_default();
        hub.switch_mode(&live, next).await;
        Ok(PlanModeTransition {
            mode: next.as_str().to_string(),
            previous_mode: current.as_str().to_string(),
        })
    }
}

impl Hub {
    /// 登记请求并通知订阅方。提问按设置决定会不会自动继续，排到队首就开始计时。
    pub(super) fn open_ask(
        self: &Arc<Self>,
        live: &Arc<LiveSession>,
        request_id: String,
        reply: AskReply,
        method: &'static str,
        params: Value,
        event: HubEvent,
    ) {
        let auto = matches!(reply, AskReply::Question(_)).then(|| AutoContinue {
            eligible: crate::app_settings::question_auto_continue(),
            state: None,
            timer: None,
        });
        self.lock_asks().insert(
            request_id,
            PendingAsk {
                session_id: live.id.clone(),
                reply,
                seq: NEXT_ASK_SEQ.fetch_add(1, Ordering::Relaxed),
                auto,
            },
        );
        self.publish(live, method, params);
        self.emit(event);
        self.refresh_status(live, None);
        self.activate_head(&live.id);
    }

    /// 取走请求并广播结束，下一个请求成为队首。已不在表中时无事发生。
    pub(super) fn close_ask(
        self: &Arc<Self>,
        request_id: &str,
        outcome: &str,
    ) -> Option<PendingAsk> {
        let mut pending = self.lock_asks().remove(request_id)?;
        if let Some(timer) = pending.auto.as_mut().and_then(|auto| auto.timer.take()) {
            timer.abort();
        }
        if let Some(live) = self.live_if_loaded(&pending.session_id) {
            self.publish(
                &live,
                nocode_protocol::NOTIF_REQUEST_RESOLVED,
                to_params(&RequestResolved {
                    request_id: request_id.to_string(),
                    outcome: outcome.to_string(),
                }),
            );
            self.refresh_status(&live, None);
        }
        self.activate_head(&pending.session_id);
        Some(pending)
    }

    /// 会话的队首是还没开始计时的提问时开始计时（原版 `activateHead`）。
    fn activate_head(self: &Arc<Self>, session_id: &str) {
        // 等待方退出时在 Drop 里收尾，那时不一定还在运行时里
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let started = {
            let mut asks = self.lock_asks();
            let Some((request_id, head)) = asks
                .iter_mut()
                .filter(|(_, ask)| ask.session_id == session_id)
                .min_by_key(|(_, ask)| ask.seq)
            else {
                return;
            };
            let Some(auto) = head
                .auto
                .as_mut()
                .filter(|auto| auto.eligible && auto.state.is_none())
            else {
                return;
            };
            let after = auto_continue_ms();
            let state = QuestionAutoResolution {
                state: AUTO_COUNTDOWN.to_string(),
                deadline_at: Some(now_ms() + after as i64),
            };
            let hub = Arc::downgrade(self);
            let id = request_id.clone();
            let timer = runtime.spawn(async move {
                tokio::time::sleep(Duration::from_millis(after)).await;
                if let Some(hub) = hub.upgrade() {
                    hub.auto_continue(&id);
                }
            });
            auto.state = Some(state.clone());
            auto.timer = Some(timer.abort_handle());
            (request_id.clone(), state)
        };
        self.publish_auto_resolution(session_id, &started.0, started.1);
    }

    fn publish_auto_resolution(
        &self,
        session_id: &str,
        request_id: &str,
        auto_resolution: QuestionAutoResolution,
    ) {
        if let Some(live) = self.live_if_loaded(session_id) {
            self.publish(
                &live,
                nocode_protocol::NOTIF_QUESTION_AUTO_RESOLUTION,
                to_params(&QuestionAutoResolutionUpdated {
                    request_id: request_id.to_string(),
                    auto_resolution,
                }),
            );
        }
    }

    /// 倒计时到点：还在计时就按空答案继续，和用户什么都没选就提交一样。
    fn auto_continue(self: &Arc<Self>, request_id: &str) {
        let counting = self
            .lock_asks()
            .get_mut(request_id)
            .and_then(|ask| ask.auto.as_mut())
            .is_some_and(|auto| {
                // 就是这个定时任务在跑，不用再停它
                auto.timer = None;
                auto.counting()
            });
        if !counting {
            return;
        }
        if let Some(AskReply::Question(tx)) = self
            .close_ask(request_id, OUTCOME_ANSWERED)
            .map(|ask| ask.reply)
        {
            let _ = tx.send(QuestionResponseParams {
                request_id: request_id.to_string(),
                ..Default::default()
            });
        }
    }

    /// 用户第一次操作提问卡片：停表（原版 `snoozeAutoResolution`）。
    /// 还没开始计时、已经停过或请求不在了返回 false，什么都不做。
    pub(super) fn snooze_question(&self, request_id: &str) -> bool {
        let session_id = {
            let mut asks = self.lock_asks();
            let Some(ask) = asks.get_mut(request_id) else {
                return false;
            };
            if !ask.auto.as_mut().is_some_and(AutoContinue::snooze) {
                return false;
            }
            ask.session_id.clone()
        };
        self.publish_auto_resolution(&session_id, request_id, snoozed());
        true
    }

    /// 「提问自动继续」开关变了（原版 `setAskUserQuestionAutoResolutionEnabled`）：关掉时挂起的提问
    /// 都不再计时，在计时的停表；打开只对之后登记的提问生效。返回停了表的个数。
    pub(super) fn set_question_auto_continue(&self, enabled: bool) -> usize {
        if enabled {
            return 0;
        }
        let snoozed_asks: Vec<(String, String)> = self
            .lock_asks()
            .iter_mut()
            .filter_map(|(request_id, ask)| {
                let auto = ask.auto.as_mut()?;
                auto.eligible = false;
                auto.snooze()
                    .then(|| (ask.session_id.clone(), request_id.clone()))
            })
            .collect();
        for (session_id, request_id) in &snoozed_asks {
            self.publish_auto_resolution(session_id, request_id, snoozed());
        }
        snoozed_asks.len()
    }

    /// 答复权限请求。id 不存在或不是权限请求时返回 false，请求保持挂起。
    pub(super) fn answer_permission(self: &Arc<Self>, params: PermissionResponseParams) -> bool {
        let decision = match params.decision.as_str() {
            "allow_always" => PermissionDecision::AllowAlways,
            "allow_project" => PermissionDecision::AllowProject,
            "allow" => PermissionDecision::Allow,
            _ => PermissionDecision::Deny,
        };
        let is_kind = |ask: &PendingAsk| matches!(ask.reply, AskReply::Permission(_));
        match self.take_ask(&params.request_id, is_kind) {
            Some(AskReply::Permission(tx)) => {
                let _ = tx.send(PermissionAnswer {
                    decision,
                    feedback: params.feedback.filter(|f| !f.trim().is_empty()),
                });
                true
            }
            _ => false,
        }
    }

    pub(super) fn answer_question(self: &Arc<Self>, params: QuestionResponseParams) -> bool {
        let is_kind = |ask: &PendingAsk| matches!(ask.reply, AskReply::Question(_));
        match self.take_ask(&params.request_id, is_kind) {
            Some(AskReply::Question(tx)) => {
                let _ = tx.send(params);
                true
            }
            _ => false,
        }
    }

    pub(super) fn answer_plan(self: &Arc<Self>, params: PlanResponseParams) -> bool {
        let is_kind = |ask: &PendingAsk| matches!(ask.reply, AskReply::Plan(_));
        match self.take_ask(&params.request_id, is_kind) {
            Some(AskReply::Plan(tx)) => {
                let _ = tx.send(params);
                true
            }
            _ => false,
        }
    }

    fn take_ask(
        self: &Arc<Self>,
        request_id: &str,
        is_kind: impl Fn(&PendingAsk) -> bool,
    ) -> Option<AskReply> {
        if !self.lock_asks().get(request_id).is_some_and(is_kind) {
            return None;
        }
        self.close_ask(request_id, OUTCOME_ANSWERED)
            .map(|ask| ask.reply)
    }

    pub(super) fn has_ask(&self, session_id: &str) -> bool {
        self.lock_asks()
            .values()
            .any(|a| a.session_id == session_id)
    }

    pub(super) async fn ask_question(
        self: &Arc<Self>,
        session_id: &str,
        questions: Vec<nocode_protocol::Question>,
        timeout_ms: Option<u64>,
    ) -> Option<QuestionResponseParams> {
        let live = self.live_if_loaded(session_id)?;
        let request_id = uuid::Uuid::new_v4().to_string();
        let (reply_tx, reply_rx) = oneshot::channel();
        let title = questions
            .first()
            .map(|q| q.question.clone())
            .unwrap_or_default();
        let params = to_params(&QuestionRequest {
            request_id: request_id.clone(),
            questions,
            timeout_ms,
        });
        self.open_ask(
            &live,
            request_id.clone(),
            AskReply::Question(reply_tx),
            nocode_protocol::NOTIF_QUESTION_REQUEST,
            params,
            HubEvent::Ask {
                session_id: session_id.to_string(),
                request_id: request_id.clone(),
                kind: "question",
                title,
            },
        );
        let _guard = AskGuard {
            hub: self.clone(),
            request_id,
        };
        match timeout_ms {
            Some(ms) => tokio::time::timeout(std::time::Duration::from_millis(ms), reply_rx)
                .await
                .ok()?
                .ok(),
            None => reply_rx.await.ok(),
        }
    }

    pub(super) async fn ask_plan_approval(
        self: &Arc<Self>,
        session_id: &str,
        plan: String,
        plan_path: Option<String>,
    ) -> Option<PlanResponseParams> {
        let live = self.live_if_loaded(session_id)?;
        let request_id = uuid::Uuid::new_v4().to_string();
        let (reply_tx, reply_rx) = oneshot::channel();
        let params = to_params(&PlanRequest {
            request_id: request_id.clone(),
            plan,
            plan_path,
        });
        self.open_ask(
            &live,
            request_id.clone(),
            AskReply::Plan(reply_tx),
            nocode_protocol::NOTIF_PLAN_REQUEST,
            params,
            HubEvent::Ask {
                session_id: session_id.to_string(),
                request_id: request_id.clone(),
                kind: "plan",
                title: String::new(),
            },
        );
        let _guard = AskGuard {
            hub: self.clone(),
            request_id,
        };
        let response = reply_rx.await.ok()?;
        if response.decision == "approve" {
            if let Some(mode) = response.mode.as_deref().and_then(|m| m.parse().ok()) {
                self.switch_mode(&live, mode).await;
            }
        }
        Some(response)
    }
}
