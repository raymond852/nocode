//! NoCode Rust coding agent — Agent 运行时。
//!
//! 对应原 `apps/zcode-cli/packages/core/src/agent/`（turn-machine）+
//! `packages/bootstrap` 的最小子集：
//! - [`AgentHandle`]：turn 循环（模型流 → 工具调度 → 结果回填 → 循环）
//! - [`Session`]：JSONL 会话持久化（`~/.nocode/sessions/<id>.jsonl`，
//!   支持 `NOCODE_DATA_DIR`）
//! - [`PermissionGate`]：工具审批 trait（CLI / serve 各自实现交互）
//! - [`build_system_blocks`]：系统提示词组装
//!
//! 远程登录 / OAuth 相关能力不存在：模型接入仅 API Key。

pub mod agent_import;
pub mod app_settings;
pub mod attachments;
pub mod automation;
pub mod commands;
pub mod compact;
pub mod config;
pub mod context;
pub mod context_usage;
pub mod credentials;
pub mod dotenv;
pub mod extensions;
pub mod frontmatter;
pub mod gen_ui;
pub mod goals;
pub mod incoming;
pub mod input_queue;
pub mod locale;
pub mod logs;
pub mod mcp;
pub mod memories;
pub mod proto;
pub mod runtime;
pub mod session_refs;
pub mod skill_settings;
pub mod skills;
pub mod slash;
pub mod subagent;

mod agent;
pub mod auxiliary;
pub mod checkpoints;
mod event;
mod file_diff;
pub mod media;
pub mod memory_agent;
pub mod memory_extraction;
mod model_anomaly;
mod model_step;
mod permission;
pub mod post_compact;
mod prompt;
pub mod reminders;
pub mod request_messages;
pub mod rewind;
mod secondary_model;
pub mod session;
pub mod session_fork;
mod session_history;
pub mod session_title;
mod tool_batch;
mod tool_input;
pub mod tool_search;
pub mod usage_store;

pub use agent::{
    AgentConfig, AgentHandle, CompactOutcome, CompactTrigger, TurnOutput, UserInput,
    COMPACT_DONE_MESSAGE, COMPACT_SKIPPED_MESSAGE,
};
pub use auxiliary::AuxiliaryOptions;
pub use event::AgentEvent;
pub use model_anomaly::ModelAnomalyGuardConfig;
pub use permission::{
    default_permission_updates, default_session_db_path, permission_denied_content, project_id_for,
    AllowlistGate, AlwaysAllowGate, CollabMode, ModeGate, PermissionAnswer, PermissionContext,
    PermissionDecision, PermissionGate, PermissionRequest, PermissionRule, PermissionRuleset,
    PermissionSettings, PermissionUpdate, PermissionVerdict, ProjectRuleStore, RiskLevel,
    RuleBehavior, SideEffectScope, SqliteRuleStore, ToolCapability,
    PERMISSION_DENIED_BY_USER_CONTENT,
};
pub use prompt::{build_subagent_system_blocks, build_system_blocks, PromptOptions};
pub use runtime::{AgentOptions, BuiltAgent};
pub use session::{Session, SessionRecord};
pub use tool_batch::USER_STOPPED_TOOL_RESULT_CONTENT;

use nocode_providers::ToolDefinition;

/// 本轮模型可见的工具定义。
pub(crate) fn turn_tool_definitions(
    tools: &[std::sync::Arc<dyn nocode_tools::Tool>],
    ctx: &nocode_tools::ToolContext,
) -> Vec<ToolDefinition> {
    let visible: Vec<_> = tools
        .iter()
        .filter(|t| t.available_in_turn(ctx))
        .cloned()
        .collect();
    tool_definitions(&visible)
}

/// 工具集 → 提供商工具定义。
pub fn tool_definitions(tools: &[std::sync::Arc<dyn nocode_tools::Tool>]) -> Vec<ToolDefinition> {
    nocode_tools::order_provider_visible(tools.iter(), |t| t.name())
        .into_iter()
        .map(|t| ToolDefinition {
            name: t.name().to_string(),
            description: t.description().to_string(),
            input_schema: t.input_schema(),
        })
        .collect()
}

/// 契约声明 strict 的工具：入参由 provider 的约束解码保证。
const STRICT_TOOLS: &[&str] = &["TaskStop"];

pub(crate) fn strict_tool_names(tools: &[std::sync::Arc<dyn nocode_tools::Tool>]) -> Vec<String> {
    tools
        .iter()
        .map(|tool| tool.name())
        .filter(|name| {
            STRICT_TOOLS
                .iter()
                .any(|strict| strict.eq_ignore_ascii_case(name))
        })
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
pub(crate) mod test_env {
    use std::sync::{Mutex, MutexGuard};

    /// 测试环境串行化 env 修改（`NOCODE_DATA_DIR` 影响进程级数据目录）。
    pub(crate) static LOCK: Mutex<()> = Mutex::new(());

    /// 持锁期间数据目录指向临时目录，测试不碰真实的 `~/.nocode`。
    pub(crate) struct DataDir {
        _guard: MutexGuard<'static, ()>,
        _dir: tempfile::TempDir,
    }

    impl DataDir {
        pub(crate) fn new() -> Self {
            let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let dir = tempfile::tempdir().unwrap();
            std::env::set_var("NOCODE_DATA_DIR", dir.path());
            Self {
                _guard: guard,
                _dir: dir,
            }
        }
    }

    impl Drop for DataDir {
        fn drop(&mut self) {
            std::env::remove_var("NOCODE_DATA_DIR");
        }
    }
}
