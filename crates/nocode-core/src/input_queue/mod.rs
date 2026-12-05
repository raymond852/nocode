//! 运行中的用户输入：优先级命令队列、待投递输入、账本与 turn 泵。
//!
//! 对应原版 `runtime/command-queue.ts`、`methods/{steering,prompt-admission,
//! runtime-command-queue,turn-guide-drain}.ts` 与 v4 `commands/handlers/queue.ts`：
//! - [`RuntimeCommandQueue`]：now / next 两档优先级，同档 FIFO
//! - [`SessionInputQueue`]：运行中进来的输入（guide / queue），排序、删除、预约、
//!   autoDrain 都在这里
//! - [`SessionInputLedger`]：`session_input` 表，输入的持久生命周期
//! - [`TurnPump`]：串行跑 turn，空闲时按 autoDrain 提升队首；startNow 与 sendQueuedNow
//!   用 now 优先级抢占，打断旧轮到新轮之间没有别的输入能插进来
//!
//! 原版靠 promotion lease 把 Bootstrap 与 Core 两层的异步空窗串起来；这里只有一个泵，
//! now 命令本身就挡住了自动提升，所以不需要 lease。

mod command;
mod ledger;
mod pending;
mod pump;

pub use command::{CommandPriority, RuntimeCommand, RuntimeCommandQueue};
pub use ledger::{SessionInputLedger, SessionInputRecord, SessionInputStatus};
pub use pending::{
    DispatchState, HeldDisposition, InputDelivery, InputKind, InputRejection, InputRoute, ModelPin,
    PendingInput, QueuedReceipt, SessionInputQueue, SteerRejectReason, SubmittedInput, TurnEnd,
    GUIDE_NO_TOOL_BOUNDARY, GUIDE_TURN_INTERRUPTED, MAX_TURN_STEER_INPUT_BYTES,
};
pub use pump::{Promotion, PumpTarget, TurnCommand, TurnPump, TurnRunner};
