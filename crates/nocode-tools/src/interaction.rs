//! 前端交互端口。
//!
//! 原版里 AskUserQuestion 的答案由权限组件收集、ExitPlanMode 的批准走权限弹窗、模式
//! 切换走 `SessionModePort`。工具层不依赖任何前端，这三件事收在同一个 trait 里；实现方
//! 只碰下面这些可序列化的类型，桌面端转成自己的协议消息即可。
//!
//! 接入点在 nocode-core 的 `PermissionGate::interaction`：闸门本来就是通向用户的通道，
//! `build_agent` 从它取端口挂到 [`crate::ToolContext::interaction`]。每个闸门绑定一个会话，
//! 所以这里的方法不带会话 id：子 agent 的提问也该回到发起它的会话。没挂时相关工具返回
//! 明确的错误。

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// 一个备选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
    /// 聚焦时渲染的预览（Markdown，等宽）。仅单选题支持。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// 一个问题。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub question: String,
    /// 芯片标签，最多 12 字符。
    pub header: String,
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
}

/// 用户对某题的附加信息。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnnotation {
    /// 选中项的预览内容。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// 用户写的备注。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// 用户的回答。键都是问题全文；可以只答一部分，也可以一题不答。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswers {
    #[serde(default)]
    pub answers: BTreeMap<String, String>,
    #[serde(default)]
    pub annotations: BTreeMap<String, QuestionAnnotation>,
}

/// 用户对计划的决定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanDecision {
    Approved,
    /// 拒绝。`feedback` 是用户写的修改意见。
    Rejected {
        feedback: Option<String>,
    },
}

/// 模式切换的结果（模式名与 `CollabMode` 的小写形式一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanModeTransition {
    pub mode: String,
    pub previous_mode: String,
}

/// 前端交互。错误用 `Err(message)` 返回，工具原样转给模型。
///
/// 等待中的 future 可能被直接丢弃（用户打断 turn），实现方要在 drop 时清掉挂起的请求。
#[async_trait]
pub trait UserInteraction: Send + Sync {
    /// 向用户提问并等待回答。不设超时：等的是人。用户关掉问题不算拒绝，返回空回答。
    async fn ask_questions(&self, questions: &[Question]) -> Result<QuestionAnswers, String>;

    /// 展示计划并等待用户决定。
    async fn review_plan(&self, plan: &str) -> Result<PlanDecision, String>;

    /// 当前是否处于 plan 模式。
    fn is_plan_mode(&self) -> bool;

    /// 切到 plan 模式。
    async fn enter_plan_mode(&self) -> Result<PlanModeTransition, String>;

    /// 退出 plan 模式，回到进入之前的模式。[`Self::review_plan`] 批准后调用；前端在审批时
    /// 已经切到用户选的模式的话，这里什么也不做，不能再改一次。
    async fn exit_plan_mode(&self) -> Result<PlanModeTransition, String>;
}
