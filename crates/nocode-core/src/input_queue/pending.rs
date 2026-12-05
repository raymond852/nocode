//! 会话的待投递输入（原版 `methods/steering.ts`、`prompt-admission.ts` 与
//! v4 `computeInputRouting`）。
//!
//! 所有状态在一把同步锁里：准入、回退、提升与 turn 收尾之间没有异步空窗。账本写入也在
//! 锁内，保证 `admitted_sequence` 与内存顺序一致；账本是留痕，写失败只告警，唯独用户
//! 删除与编辑要先落账本再改内存（失败时界面上的项不能先变）。

use nocode_protocol::TurnAttachment;
use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};

use nocode_protocol::{QueueItem, QueueState};
use serde_json::json;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::ledger::{SessionInputLedger, SessionInputPatch, SessionInputStatus};

/// 排队输入的正文上限，与原版一致。
pub const MAX_TURN_STEER_INPUT_BYTES: usize = 200_000;
/// guide 回退成 queue 的原因码：没有可续跑的边界。
pub const GUIDE_NO_TOOL_BOUNDARY: &str = "guide.noToolBoundary";
/// guide 回退成 queue 的原因码：本轮被打断。
pub const GUIDE_TURN_INTERRUPTED: &str = "guide.turnInterrupted";

const INPUT_KIND: &str = "sendText";
const REASON_USER_REMOVED: &str = "user_removed";
const REASON_PROMPT_BLOCKED: &str = "prompt_blocked";
const REASON_TURN_CANCELLED: &str = "turn_cancelled";
const REASON_TURN_FAILED: &str = "turn_failed";
/// 用户停止了当前轮，队列暂停。
const PAUSE_STOPPED: &str = "stopped";
/// 当前轮失败，队列暂停。
const PAUSE_ERROR: &str = "error";

/// 输入的投递方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDelivery {
    /// 立刻开始：运行中时抢占当前轮。
    StartNow,
    /// 插进当前轮：下一个工具批次或纯文本回复之后送达，同一轮继续。
    Guide,
    /// 排队：当前轮结束后作为新一轮提升。
    Queue,
}

impl InputDelivery {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StartNow => "startNow",
            Self::Guide => "guide",
            Self::Queue => "queue",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "startNow" => Some(Self::StartNow),
            "guide" => Some(Self::Guide),
            "queue" => Some(Self::Queue),
            _ => None,
        }
    }
}

/// 队列项的调度状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchState {
    Queued,
    /// 被 sendQueuedNow 或自动提升占用，普通 drain 与删除都不能动它。
    Reserved,
    /// 旧轮已结束，正在启动它的那一轮。
    Promoting,
}

impl DispatchState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Reserved => "reserved",
            Self::Promoting => "promoting",
        }
    }
}

/// 暂停队列的裁决。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldDisposition {
    ClearQueueAndSend,
    KeepQueueAndSend,
}

impl HeldDisposition {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "clearQueueAndSend" => Some(Self::ClearQueueAndSend),
            "keepQueueAndSend" => Some(Self::KeepQueueAndSend),
            _ => None,
        }
    }
}

/// 排队输入被拒的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerRejectReason {
    EmptyInput,
    InputTooLarge,
}

impl SteerRejectReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EmptyInput => "empty_input",
            Self::InputTooLarge => "input_too_large",
        }
    }

    fn reason_code(self) -> &'static str {
        match self {
            Self::EmptyInput => "proto.invalidPayload",
            Self::InputTooLarge => "proto.payloadTooLarge",
        }
    }
}

/// 一轮的收场方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEnd {
    Completed,
    Cancelled,
    Failed,
}

/// 准入时固定的模型：之后切换模型不改变已排队的输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPin {
    pub provider: String,
    pub model: String,
}

/// 输入的类型。手动压缩和提示词走同一条 FIFO，轮到时才分流。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InputKind {
    #[default]
    Prompt,
    Compact,
    /// 后台任务完成通知：只走泵命令，不进输入队列。
    TaskNotification,
}

impl InputKind {
    fn ledger_kind(self) -> &'static str {
        match self {
            Self::Prompt => INPUT_KIND,
            Self::Compact => "compact",
            Self::TaskNotification => "task_notification",
        }
    }
}

/// 一条待投递输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInput {
    pub id: String,
    pub text: String,
    pub kind: InputKind,
    pub delivery: InputDelivery,
    pub requested_delivery: InputDelivery,
    pub fallback_reason: Option<String>,
    pub dispatch: DispatchState,
    pub target_turn_id: String,
    pub model: Option<ModelPin>,
    /// 随消息提交的附件，提升成 turn 时才解析。
    pub attachments: Vec<TurnAttachment>,
    reservation: Option<String>,
}

impl PendingInput {
    fn to_item(&self) -> QueueItem {
        QueueItem {
            queue_item_id: self.id.clone(),
            text: self.text.clone(),
            delivery: self.delivery.as_str().to_string(),
            requested_delivery: self.requested_delivery.as_str().to_string(),
            fallback_reason_code: self.fallback_reason.clone(),
            dispatch_state: self.dispatch.as_str().to_string(),
            target_turn_id: self.target_turn_id.clone(),
            attachments: self.attachments.clone(),
            kind: (self.kind == InputKind::Compact).then(|| "compact".to_string()),
        }
    }
}

/// 一次提交。
#[derive(Debug, Clone, Default)]
pub struct SubmittedInput<'a> {
    pub text: &'a str,
    pub requested: Option<InputDelivery>,
    pub disposition: Option<HeldDisposition>,
    pub expected_held_ids: Option<&'a [String]>,
    pub model: Option<ModelPin>,
    pub attachments: &'a [TurnAttachment],
}

/// 排队回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedReceipt {
    pub pending_input_id: String,
    pub queue_length: usize,
    pub turn_id: String,
    pub delivery: InputDelivery,
}

/// 提交的去向。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputRoute {
    /// 空闲：直接开新一轮。
    Start,
    /// startNow：抢占当前轮后开新一轮。
    Preempt,
    Queued(QueuedReceipt),
}

/// 提交被拒。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputRejection {
    pub reason_code: &'static str,
    pub message: String,
}

impl From<SteerRejectReason> for InputRejection {
    fn from(reason: SteerRejectReason) -> Self {
        Self {
            reason_code: reason.reason_code(),
            message: format!("deferred input rejected: {}", reason.as_str()),
        }
    }
}

struct ActiveTurnRef {
    id: String,
    cancel: CancellationToken,
}

struct QueueInner {
    items: Vec<PendingInput>,
    sequence: u64,
    auto_drain: bool,
    /// autoDrain 从关到开之后为真：暂停项按 FIFO 提升完之前，行内 guide 不能插队。
    external_drain_active: bool,
    active: Option<ActiveTurnRef>,
    last_turn_id: Option<String>,
    /// 泵已取走下一条命令，agent 还没登记这一轮。
    starting: bool,
    /// 当前轮是被 startNow / sendQueuedNow 打断的，见 [`SessionInputQueue::preempt`]。
    preempting: bool,
    /// 队列被一轮的收场暂停的原因，恢复 autoDrain 时清掉。
    pause_reason: Option<&'static str>,
    revision: u64,
}

impl Default for QueueInner {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            sequence: 0,
            auto_drain: true,
            external_drain_active: false,
            active: None,
            last_turn_id: None,
            starting: false,
            preempting: false,
            pause_reason: None,
            revision: 0,
        }
    }
}

/// 一个会话的待投递输入。
pub struct SessionInputQueue {
    session_id: String,
    ledger: Option<Arc<SessionInputLedger>>,
    /// 没有泵驱动：引导只活这一轮，没送达的交还调用方。
    detached: bool,
    inner: StdMutex<QueueInner>,
    updates: watch::Sender<QueueState>,
}

impl std::fmt::Debug for SessionInputQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionInputQueue")
            .field("session_id", &self.session_id)
            .field("len", &self.len())
            .finish()
    }
}

fn validate(text: &str, has_attachments: bool) -> Result<(), SteerRejectReason> {
    if text.trim().is_empty() && !has_attachments {
        return Err(SteerRejectReason::EmptyInput);
    }
    if text.len() > MAX_TURN_STEER_INPUT_BYTES {
        return Err(SteerRejectReason::InputTooLarge);
    }
    Ok(())
}

impl SessionInputQueue {
    pub fn new(session_id: impl Into<String>, ledger: Option<Arc<SessionInputLedger>>) -> Self {
        Self::build(session_id.into(), ledger, false)
    }

    /// 没有泵驱动的队列：只承载这一轮的引导，不落账本。
    pub fn detached(session_id: impl Into<String>) -> Self {
        Self::build(session_id.into(), None, true)
    }

    fn build(session_id: String, ledger: Option<Arc<SessionInputLedger>>, detached: bool) -> Self {
        let inner = QueueInner::default();
        let (updates, _) = watch::channel(snapshot_of(&session_id, &inner));
        Self {
            session_id,
            ledger,
            detached,
            inner: StdMutex::new(inner),
            updates,
        }
    }

    fn lock(&self) -> MutexGuard<'_, QueueInner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn publish(&self, inner: &mut QueueInner) {
        inner.revision += 1;
        self.updates
            .send_replace(snapshot_of(&self.session_id, inner));
    }

    fn write_ledger(
        &self,
        op: impl FnOnce(&SessionInputLedger, &str) -> Result<(), String>,
    ) -> Result<(), String> {
        match &self.ledger {
            Some(ledger) => op(ledger, &self.session_id),
            None => Ok(()),
        }
    }

    fn warn_on_failure(&self, action: &str, result: Result<(), String>) {
        if let Err(error) = result {
            tracing::warn!(session_id = %self.session_id, "{action} failed: {error}");
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn len(&self) -> usize {
        self.lock().items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().items.is_empty()
    }

    pub fn snapshot(&self) -> QueueState {
        snapshot_of(&self.session_id, &self.lock())
    }

    /// 队列变化的订阅：连续变化会合并，收到的永远是最新一份。
    pub fn subscribe(&self) -> watch::Receiver<QueueState> {
        self.updates.subscribe()
    }

    pub fn get(&self, id: &str) -> Option<PendingInput> {
        self.lock().items.iter().find(|item| item.id == id).cloned()
    }

    pub fn auto_drain(&self) -> bool {
        self.lock().auto_drain
    }

    /// 翻转 autoDrain。从关到开时进入外部 drain：暂停项提升完之前行内 guide 不插队。
    pub fn set_auto_drain(&self, auto_drain: bool) {
        let mut inner = self.lock();
        if auto_drain && !inner.auto_drain {
            inner.external_drain_active = true;
        } else if !auto_drain {
            inner.external_drain_active = false;
        }
        inner.auto_drain = auto_drain;
        inner.pause_reason = None;
        self.publish(&mut inner);
    }

    /// 给一次提交选路。`busy` 表示这个会话有 turn 在跑或正要开始；运行中没指定投递方式的
    /// 输入排队。
    pub fn route(
        &self,
        input: SubmittedInput<'_>,
        busy: bool,
    ) -> Result<InputRoute, InputRejection> {
        if !busy {
            self.apply_held_disposition(input.disposition, input.expected_held_ids)?;
            return Ok(InputRoute::Start);
        }
        let delivery = match input.requested {
            Some(InputDelivery::StartNow) => return Ok(InputRoute::Preempt),
            Some(delivery) => delivery,
            None => InputDelivery::Queue,
        };
        self.enqueue_with(input.text, input.attachments, delivery, input.model)
            .map(InputRoute::Queued)
            .map_err(InputRejection::from)
    }

    /// 暂停队列不静默接收新输入：缺裁决就拒绝，确认后队列变了也拒绝。
    fn apply_held_disposition(
        &self,
        disposition: Option<HeldDisposition>,
        expected_ids: Option<&[String]>,
    ) -> Result<(), InputRejection> {
        let mut inner = self.lock();
        if inner.items.is_empty() || inner.auto_drain {
            return Ok(());
        }
        let Some(disposition) = disposition else {
            return Err(InputRejection {
                reason_code: "heldQueueDispositionRequired",
                message: "held queue requires heldQueueDisposition (clearQueueAndSend | keepQueueAndSend)"
                    .to_string(),
            });
        };
        if let Some(expected) = expected_ids {
            let distinct: HashSet<&String> = expected.iter().collect();
            let same = distinct.len() == expected.len()
                && expected.len() == inner.items.len()
                && inner.items.iter().all(|item| distinct.contains(&item.id));
            if !same {
                return Err(InputRejection {
                    reason_code: "guard.heldQueueConfirmationStale",
                    message: "paused queue changed after send confirmation opened".to_string(),
                });
            }
        }
        if disposition == HeldDisposition::ClearQueueAndSend {
            self.clear_locked(&mut inner)
                .map_err(|message| InputRejection {
                    reason_code: "fault.command.inputRejected",
                    message,
                })?;
        }
        Ok(())
    }

    /// 排进队列。guide 也进同一张表，普通项不挡 guide。
    pub fn enqueue(
        &self,
        text: &str,
        delivery: InputDelivery,
        model: Option<ModelPin>,
    ) -> Result<QueuedReceipt, SteerRejectReason> {
        self.enqueue_with(text, &[], delivery, model)
    }

    /// 同 [`Self::enqueue`]，可带附件。行内引导只有文本通道，带附件的走排队。
    pub fn enqueue_with(
        &self,
        text: &str,
        attachments: &[TurnAttachment],
        delivery: InputDelivery,
        model: Option<ModelPin>,
    ) -> Result<QueuedReceipt, SteerRejectReason> {
        self.admit(text, attachments, delivery, model, InputKind::Prompt)
    }

    /// 手动压缩排到队尾。`text` 是 `/compact [指令]`。
    pub fn enqueue_compact(
        &self,
        text: &str,
        model: Option<ModelPin>,
    ) -> Result<QueuedReceipt, SteerRejectReason> {
        self.admit(text, &[], InputDelivery::Queue, model, InputKind::Compact)
    }

    /// 队列里已有手动压缩。
    pub fn has_compact(&self) -> bool {
        self.lock()
            .items
            .iter()
            .any(|item| item.kind == InputKind::Compact)
    }

    fn admit(
        &self,
        text: &str,
        attachments: &[TurnAttachment],
        delivery: InputDelivery,
        model: Option<ModelPin>,
        kind: InputKind,
    ) -> Result<QueuedReceipt, SteerRejectReason> {
        validate(text, !attachments.is_empty())?;
        let delivery = match delivery {
            InputDelivery::Guide if attachments.is_empty() => InputDelivery::Guide,
            _ => InputDelivery::Queue,
        };
        let mut inner = self.lock();
        inner.sequence += 1;
        let target_turn_id = inner
            .active
            .as_ref()
            .map(|turn| turn.id.clone())
            .or_else(|| inner.last_turn_id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let id = format!("pending_{target_turn_id}_{}", inner.sequence);
        let position = inner.items.len();
        let result = self.write_ledger(|ledger, session_id| {
            ledger.admit(
                &id,
                session_id,
                kind.ledger_kind(),
                delivery.as_str(),
                &json!({
                    "text": text,
                    "intent": {
                        "kind": kind.ledger_kind(),
                        "text": text,
                        "requestedDelivery": delivery.as_str(),
                        "admittedDelivery": delivery.as_str(),
                        "queuePosition": position,
                    },
                }),
            )
        });
        self.warn_on_failure("session input admission", result);
        inner.items.push(PendingInput {
            id: id.clone(),
            text: text.to_string(),
            kind,
            delivery,
            requested_delivery: delivery,
            fallback_reason: None,
            dispatch: DispatchState::Queued,
            target_turn_id: target_turn_id.clone(),
            model,
            attachments: attachments.to_vec(),
            reservation: None,
        });
        let queue_length = inner.items.len();
        self.publish(&mut inner);
        Ok(QueuedReceipt {
            pending_input_id: id,
            queue_length,
            turn_id: target_turn_id,
            delivery,
        })
    }

    /// 用户删除：被预约的项不能动。账本写失败时项保留。
    pub fn remove(&self, id: &str) -> Result<bool, String> {
        let mut inner = self.lock();
        let Some(index) = inner.items.iter().position(|item| item.id == id) else {
            return Ok(false);
        };
        if inner.items[index].reservation.is_some() {
            return Ok(false);
        }
        self.write_ledger(|ledger, session_id| {
            ledger.settle(
                id,
                session_id,
                SessionInputStatus::Cancelled,
                REASON_USER_REMOVED,
            )
        })?;
        inner.items.remove(index);
        self.publish(&mut inner);
        Ok(true)
    }

    /// 移到 `before` 之前；`before` 缺省或找不到时移到队尾。
    pub fn reorder(&self, id: &str, before: Option<&str>) -> Result<bool, String> {
        let mut inner = self.lock();
        let Some(from) = inner.items.iter().position(|item| item.id == id) else {
            return Ok(false);
        };
        let mut items = inner.items.clone();
        let moved = items.remove(from);
        let to = before
            .filter(|anchor| *anchor != id)
            .and_then(|anchor| items.iter().position(|item| item.id == anchor))
            .unwrap_or(items.len());
        items.insert(to, moved);
        let updates: Vec<(String, SessionInputPatch<'_>)> = items
            .iter()
            .enumerate()
            .map(|(position, item)| {
                (
                    item.id.clone(),
                    SessionInputPatch {
                        queue_position: Some(position),
                        ..Default::default()
                    },
                )
            })
            .collect();
        self.write_ledger(|ledger, session_id| ledger.update(session_id, &updates))?;
        inner.items = items;
        self.publish(&mut inner);
        Ok(true)
    }

    /// 清空未被预约的项，返回丢弃条数。
    fn clear_locked(&self, inner: &mut QueueInner) -> Result<usize, String> {
        let ids: Vec<String> = inner
            .items
            .iter()
            .filter(|item| item.reservation.is_none())
            .map(|item| item.id.clone())
            .collect();
        let mut cleared = 0;
        let mut failure = None;
        for id in ids {
            let settled = self.write_ledger(|ledger, session_id| {
                ledger.settle(
                    &id,
                    session_id,
                    SessionInputStatus::Cancelled,
                    REASON_USER_REMOVED,
                )
            });
            if let Err(error) = settled {
                failure = Some(error);
                break;
            }
            inner.items.retain(|item| item.id != id);
            cleared += 1;
        }
        self.publish(inner);
        failure.map_or(Ok(cleared), Err)
    }

    /// 预约一项：之后普通 drain、删除、编辑都不能动它。
    pub fn reserve(&self, id: &str, reservation: &str) -> bool {
        let mut inner = self.lock();
        let Some(item) = inner.items.iter_mut().find(|item| item.id == id) else {
            return false;
        };
        if item.reservation.is_some() {
            return false;
        }
        item.reservation = Some(reservation.to_string());
        item.dispatch = DispatchState::Reserved;
        self.publish(&mut inner);
        true
    }

    /// 预约方开始启动它的那一轮。
    pub fn mark_promoting(&self, id: &str, reservation: &str) -> bool {
        let mut inner = self.lock();
        let Some(item) = owned_item(&mut inner.items, id, reservation) else {
            return false;
        };
        item.dispatch = DispatchState::Promoting;
        self.publish(&mut inner);
        true
    }

    /// 启动前失败：回到原位继续排队。
    pub fn release_reservation(&self, id: &str, reservation: &str) -> bool {
        let mut inner = self.lock();
        let Some(item) = owned_item(&mut inner.items, id, reservation) else {
            return false;
        };
        item.reservation = None;
        item.dispatch = DispatchState::Queued;
        self.publish(&mut inner);
        true
    }

    /// 启动成功：摘掉这一项。账本保持 admitted，等用户消息写入后才转 promoted。
    pub fn commit_promotion(&self, id: &str, reservation: &str) -> bool {
        let mut inner = self.lock();
        if owned_item(&mut inner.items, id, reservation).is_none() {
            return false;
        }
        inner.items.retain(|item| item.id != id);
        self.publish(&mut inner);
        true
    }

    /// 队首能否自动提升。
    pub fn can_auto_drain(&self) -> bool {
        let inner = self.lock();
        inner.auto_drain
            && inner
                .items
                .first()
                .is_some_and(|item| item.dispatch == DispatchState::Queued)
    }

    /// 预约可自动提升的队首。队列空了也意味着外部 drain 结束。
    pub fn reserve_auto_drain_head(&self, reservation: &str) -> Option<PendingInput> {
        let mut inner = self.lock();
        if inner.items.is_empty() {
            inner.external_drain_active = false;
            return None;
        }
        if !inner.auto_drain {
            return None;
        }
        let head = inner.items.first_mut()?;
        if head.dispatch != DispatchState::Queued {
            return None;
        }
        head.reservation = Some(reservation.to_string());
        head.dispatch = DispatchState::Reserved;
        let item = head.clone();
        self.publish(&mut inner);
        Some(item)
    }

    /// 取走本边界能行内送达的 guide：FIFO，普通队列项留在原位，碰到被预约的 guide 就停。
    pub fn take_inline_guides(&self) -> Vec<PendingInput> {
        let mut inner = self.lock();
        if inner.external_drain_active {
            return Vec::new();
        }
        let mut taken = Vec::new();
        while let Some(index) = inner
            .items
            .iter()
            .position(|item| item.delivery == InputDelivery::Guide)
        {
            if inner.items[index].reservation.is_some() {
                break;
            }
            taken.push(inner.items.remove(index));
        }
        if !taken.is_empty() {
            self.publish(&mut inner);
        }
        taken
    }

    /// 用户消息已进历史：账本转 promoted。
    pub fn mark_promoted(&self, id: &str, message_id: &str) {
        let result =
            self.write_ledger(|ledger, session_id| ledger.promote(id, session_id, message_id));
        self.warn_on_failure("session input promotion", result);
    }

    /// 提升出去的项没有变成用户消息时收口。已 promoted 的行不受影响。
    pub fn settle_unpromoted(&self, id: &str, end: TurnEnd) {
        let (status, reason) = match end {
            // 正常结束却没写用户消息：这一项没有真正进入本轮
            TurnEnd::Completed => (SessionInputStatus::Discarded, REASON_PROMPT_BLOCKED),
            TurnEnd::Cancelled => (SessionInputStatus::Cancelled, REASON_TURN_CANCELLED),
            TurnEnd::Failed => (SessionInputStatus::Failed, REASON_TURN_FAILED),
        };
        let result =
            self.write_ledger(|ledger, session_id| ledger.settle(id, session_id, status, reason));
        self.warn_on_failure("session input settlement", result);
    }

    /// 没送达的 guide 改投队列，留下回退原因。
    fn fallback_locked(&self, inner: &mut QueueInner, reason: &str) {
        let mut updates = Vec::new();
        for item in inner
            .items
            .iter_mut()
            .filter(|item| item.delivery == InputDelivery::Guide)
        {
            item.delivery = InputDelivery::Queue;
            item.fallback_reason = Some(reason.to_string());
            updates.push((
                item.id.clone(),
                SessionInputPatch {
                    delivery: Some(InputDelivery::Queue.as_str()),
                    fallback_reason: Some(reason),
                    ..Default::default()
                },
            ));
        }
        if updates.is_empty() {
            return;
        }
        let result = self.write_ledger(|ledger, session_id| ledger.update(session_id, &updates));
        self.warn_on_failure("session input delivery fallback", result);
        self.publish(inner);
    }

    /// 泵取走了下一条命令；agent 登记这一轮之前的打断要记下来。
    pub(super) fn mark_turn_starting(&self) {
        self.lock().starting = true;
    }

    /// agent 登记这一轮。启动期间已被抢占的话立刻取消。
    pub(crate) fn begin_turn(&self, turn_id: &str, cancel: CancellationToken) {
        let mut inner = self.lock();
        inner.starting = false;
        if inner.preempting {
            cancel.cancel();
        }
        inner.active = Some(ActiveTurnRef {
            id: turn_id.to_string(),
            cancel,
        });
    }

    /// startNow / sendQueuedNow 抢占：打断在跑的一轮，并记下这不是用户停止。
    /// 这样收尾时不暂停队列，也不给模型留中断标记。返回有没有东西可打断。
    pub(crate) fn preempt(&self) -> bool {
        let mut inner = self.lock();
        if let Some(turn) = &inner.active {
            turn.cancel.cancel();
            inner.preempting = true;
            return true;
        }
        if inner.starting {
            inner.preempting = true;
            return true;
        }
        false
    }

    /// 当前轮是否正被抢占。
    pub(crate) fn is_preempting(&self) -> bool {
        self.lock().preempting
    }

    /// 这一轮结束：guide 回退，停止或失败时暂停队列等用户裁决。
    pub fn on_turn_finished(&self, end: TurnEnd) {
        let mut inner = self.lock();
        let preempted = std::mem::take(&mut inner.preempting);
        inner.starting = false;
        if let Some(turn) = inner.active.take() {
            inner.last_turn_id = Some(turn.id);
        }
        let reason = match end {
            TurnEnd::Cancelled => GUIDE_TURN_INTERRUPTED,
            TurnEnd::Completed | TurnEnd::Failed => GUIDE_NO_TOOL_BOUNDARY,
        };
        self.fallback_locked(&mut inner, reason);
        let pause = match end {
            TurnEnd::Completed => None,
            TurnEnd::Cancelled if preempted => None,
            TurnEnd::Cancelled => Some(PAUSE_STOPPED),
            TurnEnd::Failed => Some(PAUSE_ERROR),
        };
        if let Some(reason) = pause.filter(|_| !inner.items.is_empty()) {
            inner.auto_drain = false;
            inner.external_drain_active = false;
            inner.pause_reason = Some(reason);
        }
        self.publish(&mut inner);
    }

    /// 这一轮没能开始。
    pub(super) fn on_turn_aborted(&self) {
        let mut inner = self.lock();
        inner.starting = false;
        inner.preempting = false;
    }

    /// 无人驱动的队列在一轮结束时交还没送达的 guide；有泵的队列由泵回退，这里返回空。
    pub(crate) fn take_detached_guides(&self) -> Vec<String> {
        if !self.detached {
            return Vec::new();
        }
        let mut inner = self.lock();
        let (guides, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut inner.items)
            .into_iter()
            .partition(|item| item.delivery == InputDelivery::Guide);
        inner.items = rest;
        guides.into_iter().map(|item| item.text).collect()
    }
}

fn owned_item<'a>(
    items: &'a mut [PendingInput],
    id: &str,
    reservation: &str,
) -> Option<&'a mut PendingInput> {
    items
        .iter_mut()
        .find(|item| item.id == id && item.reservation.as_deref() == Some(reservation))
}

fn snapshot_of(session_id: &str, inner: &QueueInner) -> QueueState {
    QueueState {
        session_id: session_id.to_string(),
        items: inner.items.iter().map(PendingInput::to_item).collect(),
        auto_drain: inner.auto_drain,
        revision: inner.revision,
        pause_reason: inner.pause_reason.map(str::to_string),
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;

    #[test]
    fn a_queued_compact_is_typed() {
        let queue = SessionInputQueue::detached("s");
        assert!(!queue.has_compact());
        let receipt = queue
            .enqueue_compact("/compact keep the plan", None)
            .unwrap();
        assert!(queue.has_compact());
        let item = queue.get(&receipt.pending_input_id).unwrap();
        assert_eq!(item.kind, InputKind::Compact);
        assert_eq!(queue.snapshot().items[0].kind.as_deref(), Some("compact"));
        assert!(queue.remove(&receipt.pending_input_id).unwrap());
        assert!(!queue.has_compact());
    }

    #[test]
    fn ordinary_input_stays_a_prompt() {
        let queue = SessionInputQueue::detached("s");
        queue
            .enqueue("/compact", InputDelivery::Queue, None)
            .unwrap();
        assert!(!queue.has_compact());
        assert_eq!(queue.snapshot().items[0].kind, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_queue::SessionInputRecord;

    fn queue() -> SessionInputQueue {
        SessionInputQueue::new("s1", None)
    }

    fn with_ledger() -> (
        tempfile::TempDir,
        Arc<SessionInputLedger>,
        SessionInputQueue,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Arc::new(SessionInputLedger::new(dir.path().join("db.sqlite")));
        let queue = SessionInputQueue::new("s1", Some(ledger.clone()));
        (dir, ledger, queue)
    }

    fn push(queue: &SessionInputQueue, text: &str, delivery: InputDelivery) -> String {
        queue
            .enqueue(text, delivery, None)
            .unwrap()
            .pending_input_id
    }

    fn texts(queue: &SessionInputQueue) -> Vec<String> {
        queue.snapshot().items.into_iter().map(|i| i.text).collect()
    }

    fn rows(ledger: &SessionInputLedger) -> Vec<SessionInputRecord> {
        ledger.list("s1", None).unwrap()
    }

    fn submitted(text: &str) -> SubmittedInput<'_> {
        SubmittedInput {
            text,
            ..Default::default()
        }
    }

    #[test]
    fn idle_input_starts_and_busy_input_queues() {
        let queue = queue();
        assert_eq!(
            queue.route(submitted("a"), false).unwrap(),
            InputRoute::Start
        );

        let InputRoute::Queued(receipt) = queue.route(submitted("b"), true).unwrap() else {
            panic!("expected queued");
        };
        assert_eq!(receipt.delivery, InputDelivery::Queue);
        assert_eq!(receipt.queue_length, 1);
    }

    #[test]
    fn explicit_delivery_overrides_the_default() {
        let queue = queue();
        let input = SubmittedInput {
            requested: Some(InputDelivery::Guide),
            ..submitted("x")
        };
        let InputRoute::Queued(receipt) = queue.route(input, true).unwrap() else {
            panic!("expected queued");
        };
        assert_eq!(receipt.delivery, InputDelivery::Guide);
        let input = SubmittedInput {
            requested: Some(InputDelivery::StartNow),
            ..submitted("y")
        };
        assert_eq!(queue.route(input, true).unwrap(), InputRoute::Preempt);
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn rejects_empty_and_oversized_input() {
        let queue = queue();
        let rejected = queue.route(submitted("   "), true).unwrap_err();
        assert_eq!(rejected.reason_code, "proto.invalidPayload");
        assert_eq!(rejected.message, "deferred input rejected: empty_input");
        let large = "x".repeat(MAX_TURN_STEER_INPUT_BYTES + 1);
        let rejected = queue.route(submitted(&large), true).unwrap_err();
        assert_eq!(rejected.reason_code, "proto.payloadTooLarge");
        let exact = "x".repeat(MAX_TURN_STEER_INPUT_BYTES);
        assert!(queue.route(submitted(&exact), true).is_ok());
    }

    #[test]
    fn guides_drain_fifo_past_ordinary_queue_items() {
        let queue = queue();
        push(&queue, "q1", InputDelivery::Queue);
        push(&queue, "g1", InputDelivery::Guide);
        push(&queue, "q2", InputDelivery::Queue);
        push(&queue, "g2", InputDelivery::Guide);
        let taken: Vec<String> = queue
            .take_inline_guides()
            .into_iter()
            .map(|g| g.text)
            .collect();
        assert_eq!(taken, ["g1", "g2"]);
        assert_eq!(texts(&queue), ["q1", "q2"]);
        assert!(queue.take_inline_guides().is_empty());
    }

    #[test]
    fn drain_stops_at_a_reserved_guide() {
        let queue = queue();
        push(&queue, "g1", InputDelivery::Guide);
        let reserved = push(&queue, "g2", InputDelivery::Guide);
        push(&queue, "g3", InputDelivery::Guide);
        assert!(queue.reserve(&reserved, "r"));
        let taken: Vec<String> = queue
            .take_inline_guides()
            .into_iter()
            .map(|g| g.text)
            .collect();
        assert_eq!(taken, ["g1"]);
        assert_eq!(texts(&queue), ["g2", "g3"]);
    }

    #[test]
    fn resuming_a_paused_queue_keeps_guides_behind_the_fifo() {
        let queue = queue();
        push(&queue, "g", InputDelivery::Guide);
        queue.set_auto_drain(false);
        queue.set_auto_drain(true);
        assert!(queue.take_inline_guides().is_empty());
        // 暂停项全部提升后外部 drain 结束，guide 恢复行内
        let reservation = "r";
        let head = queue.reserve_auto_drain_head(reservation).unwrap();
        assert!(queue.commit_promotion(&head.id, reservation));
        assert!(queue.reserve_auto_drain_head(reservation).is_none());
        push(&queue, "g2", InputDelivery::Guide);
        assert_eq!(queue.take_inline_guides().len(), 1);
    }

    #[test]
    fn undelivered_guides_fall_back_with_a_reason() {
        let (_dir, ledger, queue) = with_ledger();
        let id = push(&queue, "g", InputDelivery::Guide);
        queue.on_turn_finished(TurnEnd::Completed);
        let item = &queue.snapshot().items[0];
        assert_eq!(item.delivery, "queue");
        assert_eq!(item.requested_delivery, "guide");
        assert_eq!(
            item.fallback_reason_code.as_deref(),
            Some(GUIDE_NO_TOOL_BOUNDARY)
        );
        assert!(queue.auto_drain(), "a clean end leaves the queue running");
        let row = &rows(&ledger)[0];
        assert_eq!(row.id, id);
        assert_eq!(row.delivery, "queue");
        assert_eq!(
            row.payload["intent"]["fallbackReasonCode"],
            GUIDE_NO_TOOL_BOUNDARY
        );
    }

    #[test]
    fn a_user_stop_pauses_a_non_empty_queue() {
        let queue = queue();
        push(&queue, "g", InputDelivery::Guide);
        queue.on_turn_finished(TurnEnd::Cancelled);
        assert!(!queue.auto_drain());
        assert_eq!(
            queue.snapshot().items[0].fallback_reason_code.as_deref(),
            Some(GUIDE_TURN_INTERRUPTED)
        );
    }

    #[test]
    fn a_user_stop_leaves_an_empty_queue_running() {
        let queue = queue();
        queue.on_turn_finished(TurnEnd::Cancelled);
        assert!(queue.auto_drain());
    }

    #[test]
    fn a_preempted_turn_keeps_the_queue_running() {
        let queue = queue();
        let cancel = CancellationToken::new();
        queue.begin_turn("t1", cancel.clone());
        push(&queue, "q", InputDelivery::Queue);
        assert!(queue.preempt());
        assert!(cancel.is_cancelled());
        assert!(queue.is_preempting());
        queue.on_turn_finished(TurnEnd::Cancelled);
        assert!(queue.auto_drain());
        assert!(!queue.is_preempting());
    }

    #[test]
    fn a_preempt_during_startup_cancels_the_turn_when_it_registers() {
        let queue = queue();
        assert!(!queue.preempt(), "nothing to interrupt while idle");
        queue.mark_turn_starting();
        assert!(queue.preempt());
        let cancel = CancellationToken::new();
        queue.begin_turn("t1", cancel.clone());
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn a_failed_turn_pauses_even_when_preempted() {
        let queue = queue();
        push(&queue, "q", InputDelivery::Queue);
        queue.mark_turn_starting();
        queue.preempt();
        queue.on_turn_finished(TurnEnd::Failed);
        assert!(!queue.auto_drain());
    }

    #[test]
    fn held_queue_requires_a_disposition() {
        let queue = queue();
        let id = push(&queue, "held", InputDelivery::Queue);
        queue.set_auto_drain(false);

        let rejected = queue.route(submitted("new"), false).unwrap_err();
        assert_eq!(rejected.reason_code, "heldQueueDispositionRequired");
        assert_eq!(
            rejected.message,
            "held queue requires heldQueueDisposition (clearQueueAndSend | keepQueueAndSend)"
        );

        let stale = [format!("{id}-other")];
        let input = SubmittedInput {
            disposition: Some(HeldDisposition::ClearQueueAndSend),
            expected_held_ids: Some(&stale),
            ..submitted("new")
        };
        let rejected = queue.route(input, false).unwrap_err();
        assert_eq!(rejected.reason_code, "guard.heldQueueConfirmationStale");
        assert_eq!(queue.len(), 1);

        let duplicated = [id.clone(), id.clone()];
        let input = SubmittedInput {
            disposition: Some(HeldDisposition::KeepQueueAndSend),
            expected_held_ids: Some(&duplicated),
            ..submitted("new")
        };
        assert!(queue.route(input, false).is_err());

        let input = SubmittedInput {
            disposition: Some(HeldDisposition::KeepQueueAndSend),
            expected_held_ids: Some(std::slice::from_ref(&id)),
            ..submitted("new")
        };
        assert_eq!(queue.route(input, false).unwrap(), InputRoute::Start);
        assert_eq!(queue.len(), 1);

        let input = SubmittedInput {
            disposition: Some(HeldDisposition::ClearQueueAndSend),
            ..submitted("new")
        };
        assert_eq!(queue.route(input, false).unwrap(), InputRoute::Start);
        assert!(queue.is_empty());
    }

    #[test]
    fn reorder_moves_before_the_anchor_or_to_the_end() {
        let (_dir, ledger, queue) = with_ledger();
        let a = push(&queue, "a", InputDelivery::Queue);
        let b = push(&queue, "b", InputDelivery::Queue);
        let c = push(&queue, "c", InputDelivery::Queue);
        assert!(queue.reorder(&c, Some(&a)).unwrap());
        assert_eq!(texts(&queue), ["c", "a", "b"]);
        assert_eq!(rows(&ledger)[2].payload["intent"]["queuePosition"], 0);
        assert!(queue.reorder(&c, None).unwrap());
        assert_eq!(texts(&queue), ["a", "b", "c"]);
        assert!(queue.reorder(&a, Some("missing")).unwrap());
        assert_eq!(texts(&queue), ["b", "c", "a"]);
        assert!(
            queue.reorder(&b, Some(&b)).unwrap(),
            "self anchor means the end"
        );
        assert_eq!(texts(&queue), ["c", "a", "b"]);
        assert!(!queue.reorder("missing", None).unwrap());
    }

    #[test]
    fn delete_cancels_in_the_ledger_and_respects_reservations() {
        let (_dir, ledger, queue) = with_ledger();
        let a = push(&queue, "a", InputDelivery::Queue);
        let b = push(&queue, "b", InputDelivery::Queue);
        assert!(queue.remove(&a).unwrap());
        assert!(!queue.remove(&a).unwrap(), "second delete is a miss");
        let first = &rows(&ledger)[0];
        assert_eq!(first.status, SessionInputStatus::Cancelled);
        assert_eq!(first.status_reason.as_deref(), Some("user_removed"));

        assert!(queue.reserve(&b, "r"));
        assert!(!queue.remove(&b).unwrap());
        assert!(!queue.reserve(&b, "other"), "one owner at a time");
        assert!(!queue.release_reservation(&b, "other"));
        assert!(queue.release_reservation(&b, "r"));
        assert!(queue.remove(&b).unwrap());
    }

    #[test]
    fn a_failed_delete_keeps_the_item() {
        let dir = tempfile::tempdir().unwrap();
        // 账本路径是目录：写入必失败
        let ledger = Arc::new(SessionInputLedger::new(dir.path()));
        let queue = SessionInputQueue::new("s1", Some(ledger));
        let id = push(&queue, "a", InputDelivery::Queue);
        assert!(queue.remove(&id).is_err());
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn ledger_follows_each_lifecycle() {
        let (_dir, ledger, queue) = with_ledger();
        let promoted = push(&queue, "p", InputDelivery::Queue);
        let blocked = push(&queue, "b", InputDelivery::Queue);
        let failed = push(&queue, "f", InputDelivery::Queue);
        let cancelled = push(&queue, "c", InputDelivery::Queue);
        queue.mark_promoted(&promoted, "msg-1");
        queue.settle_unpromoted(&promoted, TurnEnd::Failed);
        queue.settle_unpromoted(&blocked, TurnEnd::Completed);
        queue.settle_unpromoted(&failed, TurnEnd::Failed);
        queue.settle_unpromoted(&cancelled, TurnEnd::Cancelled);
        let summary: Vec<(SessionInputStatus, Option<String>)> = rows(&ledger)
            .into_iter()
            .map(|row| (row.status, row.status_reason))
            .collect();
        assert_eq!(
            summary,
            [
                (SessionInputStatus::Promoted, None),
                (
                    SessionInputStatus::Discarded,
                    Some("prompt_blocked".to_string())
                ),
                (SessionInputStatus::Failed, Some("turn_failed".to_string())),
                (
                    SessionInputStatus::Cancelled,
                    Some("turn_cancelled".to_string())
                ),
            ]
        );
    }

    #[test]
    fn auto_drain_head_respects_the_gate_and_reservations() {
        let queue = queue();
        let id = push(&queue, "a", InputDelivery::Queue);
        queue.set_auto_drain(false);
        assert!(!queue.can_auto_drain());
        assert!(queue.reserve_auto_drain_head("r").is_none());
        queue.set_auto_drain(true);
        assert!(queue.can_auto_drain());
        assert!(queue.reserve(&id, "manual"));
        assert!(!queue.can_auto_drain());
        assert!(queue.reserve_auto_drain_head("r").is_none());
    }

    #[test]
    fn promotion_states_follow_the_reservation() {
        let queue = queue();
        let id = push(&queue, "a", InputDelivery::Queue);
        assert!(queue.reserve(&id, "r"));
        assert_eq!(queue.snapshot().items[0].dispatch_state, "reserved");
        assert!(!queue.mark_promoting(&id, "other"));
        assert!(queue.mark_promoting(&id, "r"));
        assert_eq!(queue.snapshot().items[0].dispatch_state, "promoting");
        assert!(!queue.commit_promotion(&id, "other"));
        assert!(queue.commit_promotion(&id, "r"));
        assert!(queue.is_empty());
    }

    #[test]
    fn a_detached_queue_hands_guides_back_and_a_driven_queue_does_not() {
        let detached = SessionInputQueue::detached("s1");
        push(&detached, "g", InputDelivery::Guide);
        assert_eq!(detached.take_detached_guides(), ["g"]);
        let driven = queue();
        push(&driven, "g", InputDelivery::Guide);
        assert!(driven.take_detached_guides().is_empty());
        assert_eq!(driven.len(), 1);
    }

    #[test]
    fn subscribers_see_the_latest_state() {
        let queue = queue();
        let mut updates = queue.subscribe();
        push(&queue, "a", InputDelivery::Queue);
        push(&queue, "b", InputDelivery::Queue);
        assert!(updates.has_changed().unwrap());
        let state = updates.borrow_and_update().clone();
        assert_eq!(state.items.len(), 2);
        assert_eq!(state.revision, 2);
        assert!(state.auto_drain);
    }

    #[test]
    fn pending_ids_name_the_target_turn() {
        let queue = queue();
        queue.begin_turn("t1", CancellationToken::new());
        let receipt = queue.enqueue("a", InputDelivery::Queue, None).unwrap();
        assert_eq!(receipt.pending_input_id, "pending_t1_1");
        assert_eq!(receipt.turn_id, "t1");
        queue.on_turn_finished(TurnEnd::Completed);
        let receipt = queue.enqueue("b", InputDelivery::Queue, None).unwrap();
        assert_eq!(receipt.pending_input_id, "pending_t1_2");
    }
}
