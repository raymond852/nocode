//! 子 agent：`Agent` 工具 + profile 注册表 + 受限工具集子循环 + 后台任务。
//!
//! 对齐原版 `packages/core/src/tool/handlers/agent.ts` 与 `subagent/runner.ts`：
//! - 输入 `{description, prompt, subagent_type?, run_in_background?}`，缺省 `general-purpose`
//! - 每次运行一个 `agent_<uuid>`，在任务登记簿里登记（TaskStop / TaskOutput 可见），
//!   运行目录 `<cli>/agents/<父会话>/<agentId>/` 存 metadata.json、output.txt、task.output
//! - 前台：父轮等到子 agent 结束，结果包 `[Subagent hand-back]` 框架回传；
//!   连续 10 分钟没有任何事件判失败
//! - 后台（`run_in_background: true` 或 profile `background: true`）：立即回执
//!   `Async agent launched`，完成后由登记簿排 `<task-notification>` 给父会话
//! - 子循环：同一 ModelClient，受限工具注册表，**无 `Agent` 工具**（嵌套深度 1），
//!   另加 `RespondToCoordinator` 给父 agent 回信；cwd 独立。权限：profile 没声明模式就用父的闸门
//!   （父会话改模式子也跟着变），声明了就按声明的模式判定，规则和询问仍走父会话（[`declared_mode`]）。
//!   profile 写了 `skills` 时只能看到、加载这些技能
//! - `SendMessage`（见 [`messages`]）：给运行中的子 agent 捎话，或在后台恢复已结束的

mod agent_memory;
mod agents_state;
mod mcp_scope;
mod messages;
mod output;
mod profile_markdown;
mod profiles;
mod prompts;
mod run;

pub use agents_state::{
    builtin_model_override, local_provider, move_user_agent_state, set_builtin_model,
    set_user_agent_enabled, user_agent_enabled,
};
pub use mcp_scope::McpStatusProbe;
pub use messages::{RespondToCoordinatorTool, SendMessageTool};
pub use output::is_async_launch;
pub use profile_markdown::{
    parse_agent_markdown, tool_specs_in, ParsedProfile, ProfileDiagnostic, VALID_COLORS,
};
pub use profiles::*;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nocode_providers::ModelClient;
use nocode_tools::{
    TaskCompletion, TaskControl, TaskRegistry, TaskSnapshot, TaskStatus, TaskUsage, ToolContext,
    ToolOutcome, TASK_TYPE_AGENT,
};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::agent::{AgentConfig, AgentHandle};
use crate::extensions::ExtensionOptions;
use crate::permission::{FixedModeGate, PermissionGate};
use crate::session::Session;
use crate::skills::SkillTool;
use crate::CollabMode;
use output::{RunFiles, RunRecord, BACKGROUND_AGENT_STOPPED};
use run::{run_child, ChildReport, RunEnd};

/// Agent 结果进模型的上限（字节）。
const MAX_AGENT_MODEL_BYTES: usize = 120_000;

const AGENT_DESCRIPTION: &str = "Launch a new agent to handle complex, multi-step tasks. Each agent type has specific capabilities and tools available to it.

Available agent types are listed in <system-reminder> messages in the conversation.

When using the Agent tool, specify a subagent_type parameter to select which agent type to use. If omitted, the general-purpose agent is used.

## When to use

Reach for this when the task matches an available agent type, when you have independent work to run in parallel, or when answering would mean reading across several files — delegate it and you keep the conclusion, not the file dumps. For a single-fact lookup where you already know the file, symbol, or value, search directly. Once you've delegated a search, don't also run it yourself — wait for the result.

- The agent's final report is not shown to the user — relay what matters.
- Use SendMessage with the agent's ID to continue a previously spawned agent with its context intact; a new Agent call starts fresh.
- Each agent type's model, reasoning effort, and tools come from its definition (`.nocode/agents/*.md` frontmatter).
- `run_in_background: true` runs the agent asynchronously; you'll be notified when it completes. Never fabricate or predict a pending agent's results — the notification is never something you write yourself; if the user asks before it arrives, say it's still running.";

/// 停止入口：取消子循环，终态由运行方写回。
struct CancelControl(CancellationToken);

impl TaskControl for CancelControl {
    fn stop(&self) {
        self.0.cancel();
    }
}

/// profile 指定了模型时，给子 agent 换客户端与模型相关的配置。参数是父 agent 的配置；
/// 解析不了时返回给模型看的错误文本。
pub type ModelResolver = Arc<
    dyn Fn(&ModelChoice, &AgentConfig) -> Result<(Arc<dyn ModelClient>, AgentConfig), String>
        + Send
        + Sync,
>;

/// 派生与恢复子 agent 共用的依赖。`Agent` 与 `SendMessage` 共享一份。
#[derive(Clone)]
struct Spawner {
    client: Arc<dyn ModelClient>,
    base_tools: Vec<Arc<dyn nocode_tools::Tool>>,
    gate: Arc<dyn PermissionGate>,
    profiles: Vec<AgentProfile>,
    config: AgentConfig,
    /// 子会话转录目录，不进主会话列表。
    sessions_dir: PathBuf,
    inactivity_timeout: Duration,
    models: Option<ModelResolver>,
    /// 父 agent 的 MCP 连接状态；None = 没有 MCP。
    mcp_status: Option<McpStatusProbe>,
    /// 技能目录的发现参数：profile 写了 `skills` 时给子 agent 换一个只认这些技能的 `Skill` 工具。
    skills: Option<ExtensionOptions>,
}

/// 子 agent 用的模型客户端与配置。
struct ChildModel {
    client: Arc<dyn ModelClient>,
    config: AgentConfig,
}

impl Spawner {
    /// 父 agent 有记忆系统时子 agent 才有持久记忆。
    fn memory_enabled(&self) -> bool {
        self.config
            .context
            .as_ref()
            .is_some_and(|context| context.memory_root.is_some())
    }

    /// 子 agent 的工具集：见 [`AgentProfile::tool_filter`]，`Agent` 永远不给（嵌套深度 1）；
    /// 持久记忆补上 Write / Edit。MCP 范围不满足时返回错误文本。
    fn filter_tools(
        &self,
        profile: &AgentProfile,
    ) -> Result<Vec<Arc<dyn nocode_tools::Tool>>, String> {
        let profile = if self.memory_enabled() {
            profile.clone().with_memory_tools()
        } else {
            profile.clone()
        };
        let admits = profile.tool_filter();
        let mut tools: Vec<Arc<dyn nocode_tools::Tool>> = self
            .base_tools
            .iter()
            .filter(|t| admits(t.name()))
            .cloned()
            .collect();
        // 有 ToolSearch 的子 agent 需要完整目录做 DeferredToolCall 的目标查找。
        if tools
            .iter()
            .any(|tool| tool.name() == crate::tool_search::TOOL_SEARCH_NAME)
        {
            let admits_deferred = profile.deferred_filter();
            for tool in &self.base_tools {
                if tool.deferred_spec().is_none()
                    || !admits_deferred(tool.name())
                    || tools.iter().any(|existing| existing.name() == tool.name())
                {
                    continue;
                }
                tools.push(tool.clone());
            }
        }
        if let (false, Some(options)) = (profile.skills.is_empty(), &self.skills) {
            if let Some(slot) = tools.iter_mut().find(|tool| tool.name() == "Skill") {
                *slot = Arc::new(SkillTool::live(options.clone()).allowing(profile.skills.clone()));
            }
        }
        let names: Vec<String> = tools.iter().map(|tool| tool.name().to_string()).collect();
        mcp_scope::check(&profile, self.mcp_status.as_ref(), &names)?;
        Ok(tools)
    }

    /// 子 agent 的模型：profile 没指定就沿用父 agent 的。指定了却解析不了是错误，不悄悄换回父模型。
    fn child_model(&self, profile: &AgentProfile) -> Result<ChildModel, String> {
        let Some(choice) = &profile.model else {
            return Ok(ChildModel {
                client: self.client.clone(),
                config: self.config.clone(),
            });
        };
        let Some(models) = &self.models else {
            return Err(format!(
                "Cannot start subagent: Provider unavailable / 供应商不存在或不可用 [reason=provider-not-found; selection={}/{}]",
                choice.provider, choice.model
            ));
        };
        let (client, config) = models(choice, &self.config)?;
        Ok(ChildModel { client, config })
    }

    /// 父 agent 能读文件时，后台回执里才给输出文件路径。
    fn caller_can_read_output_file(&self) -> bool {
        self.base_tools
            .iter()
            .any(|tool| matches!(tool.name(), "Read" | "Bash"))
    }

    /// 子 agent 的循环。回信通道不受 profile 的工具清单约束，总是追加。
    /// `injectAgentsMd: false`（内置 Explore）的子 agent 不带 AGENTS.md 指令；持久记忆的提示词
    /// 接在 agent prompt 之后，记忆目录成为子 agent 的记忆根（没有持久记忆就没有记忆根）。
    fn child_handle(
        &self,
        profile: &AgentProfile,
        model: ChildModel,
        mut tools: Vec<Arc<dyn nocode_tools::Tool>>,
        ctx: &ToolContext,
    ) -> Arc<AgentHandle> {
        tools.push(Arc::new(RespondToCoordinatorTool));
        let memory = if self.memory_enabled() {
            agent_memory::load(profile, &ctx.storage_root(), ctx.workspace())
        } else {
            None
        };
        let mut config = model.config;
        config.system_extras = [
            Some(profile.agent_prompt()),
            memory.as_ref().map(|memory| memory.prompt.clone()),
        ]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect();
        config.subagent = true;
        config.context = config.context.map(|context| {
            let mut context = (*context).clone();
            if !profile.injects_agents_md() {
                context.omit_agents_md = true;
            }
            if !profile.skills.is_empty() {
                context.allowed_skills = Some(profile.skills.clone());
            }
            Arc::new(context)
        });
        let parent_mode = self.gate.mode_name().parse().unwrap_or_default();
        let gate: Arc<dyn PermissionGate> =
            match declared_mode(profile.permission_mode.as_deref(), parent_mode) {
                Some(mode) => Arc::new(FixedModeGate::new(self.gate.clone(), mode)),
                None => self.gate.clone(),
            };
        let mut child_ctx = ctx.isolated();
        child_ctx.memory_root = memory.map(|memory| memory.root);
        Arc::new(AgentHandle::new(
            model.client,
            tools,
            Arc::new(child_ctx),
            gate,
            config,
        ))
    }

    /// 在后台跑到底，结束时排完成通知。
    fn spawn_background(
        slot: RunSlot,
        child: Arc<AgentHandle>,
        session: Arc<Mutex<Session>>,
        prompt: String,
        cancel: CancellationToken,
    ) {
        tokio::spawn(async move {
            slot.drive(child, session, prompt, cancel, None, false)
                .await;
        });
    }

    /// 恢复一个已结束的子 agent：从子会话转录接着跑，带着这条消息在后台再跑一轮。
    /// 返回本次运行的输出文件。
    fn resume(
        &self,
        task: &TaskSnapshot,
        message: &str,
        message_id: &str,
        ctx: &ToolContext,
    ) -> Result<PathBuf, ResumeError> {
        let agent_id = &task.task_id;
        let agent_type = task.agent_type.as_deref().unwrap_or_default();
        let Some(profile) = self
            .profiles
            .iter()
            .find(|profile| profile.name == agent_type)
        else {
            return Err(ResumeError::Failed(format!(
                "Cannot resume local agent {agent_id}: profile {agent_type} is unavailable."
            )));
        };
        let Some(child_session_id) = task.child_session_id.as_deref() else {
            return Err(ResumeError::Failed(format!(
                "Cannot resume local agent {agent_id}: missing child session id."
            )));
        };
        // 子会话 id 是自己生成的；仍按文件名校验，拼不出目录外的路径
        let session = is_plain_segment(child_session_id)
            .then(|| Session::load_from(self.sessions_dir.clone(), child_session_id).ok())
            .flatten()
            .filter(|session| !session.messages.is_empty())
            .ok_or_else(|| {
                ResumeError::Thrown(format!("No transcript found for agent {agent_id}"))
            })?;
        let tools = self.filter_tools(profile).map_err(ResumeError::Thrown)?;
        let model = self.child_model(profile).map_err(ResumeError::Thrown)?;

        let parent_session_id = ctx.session_id.clone().unwrap_or_default();
        let slot = RunSlot {
            tasks: ctx.tasks.clone(),
            agent_id: agent_id.clone(),
            record: RunRecord {
                agent_id: agent_id.clone(),
                child_session_id: child_session_id.to_string(),
                created_at: output::iso_now(),
                cwd: ctx.cwd(),
                // 描述沿用原任务：完成通知与卡片标题不变成这次消息
                description: task.description.clone(),
                parent_session_id: parent_session_id.clone(),
                parent_tool_use_id: ctx.tool_call_id.clone(),
                profile_id: profile.name.clone(),
                profile_snapshot: profile.snapshot(),
                prompt: message.to_string(),
                workspace_root: ctx.workspace().clone(),
            },
            files: run_files(&ctx.storage_root(), &parent_session_id, agent_id),
        };
        let resumed = json!({"resumedAt": output::iso_now(), "resumedFromMessageId": message_id});
        slot.files
            .write_metadata(&slot.record, "running", resumed)
            .map_err(|error| ResumeError::Thrown(format!("subagent failed: {error}")))?;

        let mut snapshot = TaskSnapshot::new(agent_id, TASK_TYPE_AGENT, &task.description);
        snapshot.prompt = Some(message.to_string());
        snapshot.tool_use_id = ctx.tool_call_id.clone();
        snapshot.session_id = ctx.session_id.clone();
        snapshot.output_file = Some(slot.files.output_file.clone());
        snapshot.agent_type = Some(profile.name.clone());
        snapshot.child_session_id = Some(child_session_id.to_string());
        snapshot.background = true;
        let cancel = CancellationToken::new();
        ctx.tasks
            .register(snapshot, Some(Arc::new(CancelControl(cancel.clone()))));

        let output_file = slot.files.output_file.clone();
        let child = self.child_handle(profile, model, tools, ctx);
        Self::spawn_background(
            slot,
            child,
            Arc::new(Mutex::new(session)),
            message.to_string(),
            cancel,
        );
        Ok(output_file)
    }
}

/// profile 声明的 `permissionMode` → 子 agent 的协作模式（原版 `resolveSubagentPermissionMode`）。
/// None（`default` 或没写）= 共用父会话的闸门。声明 bypass 的子 agent 遇到 guarded 的父会话
/// 仍是 guarded（原版 `inheritPermissionMode`）。项目来源的 profile 读进来时已经去掉了这个字段。
fn declared_mode(declared: Option<&str>, parent: CollabMode) -> Option<CollabMode> {
    Some(match declared? {
        "bypassPermissions" | "dontAsk" if parent == CollabMode::Guarded => CollabMode::Guarded,
        "bypassPermissions" | "dontAsk" => CollabMode::Yolo,
        "acceptEdits" => CollabMode::Edit,
        "auto" => CollabMode::Auto,
        "plan" => CollabMode::Plan,
        _ => return None,
    })
}

/// 恢复失败：`Failed` 是 SendMessage 的失败结果，`Thrown` 是工具错误。
#[derive(Debug)]
enum ResumeError {
    Failed(String),
    Thrown(String),
}

/// 子会话 id 只含字母数字、`-`、`_`。
fn is_plain_segment(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `Agent` 工具。
pub struct AgentTool {
    spawner: Arc<Spawner>,
}

impl AgentTool {
    /// `base_tools` 不应包含 `Agent` 自身（由组装方保证，运行时再过滤一次）。
    pub fn new(
        client: Arc<dyn ModelClient>,
        base_tools: Vec<Arc<dyn nocode_tools::Tool>>,
        gate: Arc<dyn PermissionGate>,
        profiles: Vec<AgentProfile>,
        config: AgentConfig,
    ) -> Self {
        Self {
            spawner: Arc::new(Spawner {
                client,
                base_tools,
                gate,
                profiles,
                config,
                sessions_dir: crate::session::sessions_dir().join("subagents"),
                inactivity_timeout: run::DEFAULT_INACTIVITY_TIMEOUT,
                models: None,
                mcp_status: None,
                skills: None,
            }),
        }
    }

    /// 技能目录的发现参数（与父 agent 的 `Skill` 工具同一份）：profile 写了 `skills` 的子 agent 按它过滤。
    pub fn with_skill_catalog(mut self, options: Option<ExtensionOptions>) -> Self {
        Arc::make_mut(&mut self.spawner).skills = options;
        self
    }

    /// 父 agent 的 MCP 连接状态：`mcpServers` 与点名的 MCP 工具按它检查。不设时这类 profile 启动即报错。
    pub fn with_mcp_status(mut self, probe: McpStatusProbe) -> Self {
        Arc::make_mut(&mut self.spawner).mcp_status = Some(probe);
        self
    }

    /// profile 写了 `model` 时怎样换模型；不设时这类 profile 启动即报错。
    pub fn with_model_resolver(mut self, models: ModelResolver) -> Self {
        Arc::make_mut(&mut self.spawner).models = Some(models);
        self
    }

    /// 子会话写到别的目录。
    #[cfg(test)]
    pub fn with_sessions_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        Arc::make_mut(&mut self.spawner).sessions_dir = dir.into();
        self
    }

    /// 前台子 agent 的不活动上限。
    #[cfg(test)]
    pub fn with_inactivity_timeout(mut self, timeout: Duration) -> Self {
        Arc::make_mut(&mut self.spawner).inactivity_timeout = timeout;
        self
    }

    /// 与本工具共用依赖的 `SendMessage`：给运行中的子 agent 捎话，在后台恢复已结束的。
    pub fn send_message_tool(&self) -> SendMessageTool {
        SendMessageTool::new(self.spawner.clone())
    }
}

/// 一次运行的去处：登记簿、运行目录与 metadata 的固定部分。
struct RunSlot {
    tasks: TaskRegistry,
    agent_id: String,
    files: RunFiles,
    record: RunRecord,
}

impl RunSlot {
    fn write_artifacts(&self, content: &str, status: &str, extra: Value) {
        if let Err(error) = self
            .files
            .write_output(content)
            .and_then(|_| self.files.write_metadata(&self.record, status, extra))
        {
            tracing::warn!("subagent {} artifacts not written: {error}", self.agent_id);
        }
    }

    /// 跑到底并写终态。每轮跑完先试着收尾：收件箱里还有父 agent 的消息，就带着它们在同一个
    /// 子会话里再跑一轮，用量累加。前台的 `quiet`：结果已经直接交给模型，不再排通知。
    async fn drive(
        &self,
        child: Arc<AgentHandle>,
        session: Arc<Mutex<Session>>,
        prompt: String,
        cancel: CancellationToken,
        idle: Option<Duration>,
        quiet: bool,
    ) -> RunEnd {
        let mut prompt = prompt;
        let mut spent = TaskUsage::default();
        loop {
            let end = match run_child(child.clone(), session.clone(), prompt, cancel.clone(), idle)
                .await
            {
                RunEnd::Completed(report) => RunEnd::Completed(ChildReport {
                    usage: add_usage(&spent, &report.usage),
                    text: report.text,
                }),
                other => other,
            };
            match self.finish(&end, quiet) {
                Ok(()) => return end,
                // 没有结束：metadata 仍是 running，产物等真正结束时再写
                Err(messages) => {
                    if let RunEnd::Completed(report) = &end {
                        spent = report.usage;
                    }
                    prompt = messages.join("\n\n");
                }
            }
        }
    }

    /// 写终态。完成时收件箱里还有消息就不结束，把消息交回去。
    fn finish(&self, end: &RunEnd, quiet: bool) -> Result<(), Vec<String>> {
        let completed_at = output::iso_now();
        let mut completion = match end {
            RunEnd::Completed(report) => {
                let mut completion = TaskCompletion::new(TaskStatus::Completed);
                completion.result = Some(report.text.clone());
                completion.usage = Some(report.usage);
                completion.quiet = quiet;
                self.tasks
                    .finish_or_take_messages(&self.agent_id, completion)?;
                self.write_artifacts(
                    &report.text,
                    "completed",
                    json!({
                        "completedAt": completed_at,
                        "totalDurationMs": report.usage.duration_ms,
                        "totalTokens": report.usage.total_tokens,
                        "totalToolUseCount": report.usage.tool_uses,
                    }),
                );
                return Ok(());
            }
            RunEnd::Failed(error) => {
                self.write_artifacts(
                    error,
                    "failed",
                    json!({"completedAt": completed_at, "error": error}),
                );
                let mut completion = TaskCompletion::new(TaskStatus::Failed);
                completion.error = Some(error.clone());
                completion
            }
            RunEnd::Interrupted { duration_ms } => {
                self.write_artifacts(
                    &format!("{BACKGROUND_AGENT_STOPPED}\n"),
                    "stopped",
                    json!({"completedAt": completed_at, "error": BACKGROUND_AGENT_STOPPED}),
                );
                let mut completion = TaskCompletion::new(TaskStatus::Killed);
                completion.error = Some(BACKGROUND_AGENT_STOPPED.to_string());
                completion.usage = Some(TaskUsage {
                    duration_ms: Some(*duration_ms),
                    ..Default::default()
                });
                completion
            }
        };
        completion.quiet = quiet;
        self.tasks.finish(&self.agent_id, completion);
        Ok(())
    }
}

/// 多轮运行的用量累加：只要有一轮报了 token 数就给总数。
fn add_usage(a: &TaskUsage, b: &TaskUsage) -> TaskUsage {
    let sum = |x: Option<u64>, y: Option<u64>| match (x, y) {
        (None, None) => None,
        (x, y) => Some(x.unwrap_or(0) + y.unwrap_or(0)),
    };
    TaskUsage {
        total_tokens: sum(a.total_tokens, b.total_tokens),
        tool_uses: sum(a.tool_uses, b.tool_uses),
        duration_ms: sum(a.duration_ms, b.duration_ms),
    }
}

#[async_trait::async_trait]
impl nocode_tools::Tool for AgentTool {
    fn name(&self) -> &str {
        "Agent"
    }

    /// `Task` 是 Claude Code 兼容别名：不进工具目录，插件指令点名时仍能调用。
    fn aliases(&self) -> &[&str] {
        &["Task"]
    }

    fn description(&self) -> &str {
        AGENT_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "description": {"type": "string", "description": "A short (3-5 word) description of the task"},
                "prompt": {"type": "string", "description": "The task for the agent to perform"},
                "subagent_type": {"type": "string", "description": "The type of specialized agent to use for this task"},
                "run_in_background": {
                    "type": "boolean",
                    "description": "Set to true to run this agent in the background. You will be notified when it completes."
                }
            },
            "required": ["description", "prompt"]
        })
    }

    fn permission(&self) -> nocode_tools::PermissionKind {
        nocode_tools::PermissionKind::Execute
    }

    /// 同一批的几个子代理同时跑（原版 `concurrentSafe: true`）：每个都有自己的子会话、运行目录和 agentId。
    fn concurrency_safe(&self, _input: &Value) -> bool {
        true
    }

    /// 超长的报告整份落盘，模型拿到和别的工具一样的 `<persisted-output>` 信封（原版 `strategy: "artifact"`）。
    fn result_budget(&self) -> nocode_tools::ResultBudget {
        nocode_tools::ResultBudget::artifact(MAX_AGENT_MODEL_BYTES, MAX_AGENT_MODEL_BYTES)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let spawner = &self.spawner;
        let Some(prompt) = input.get("prompt").and_then(|v| v.as_str()) else {
            return ToolOutcome::err("missing required string param `prompt`");
        };
        let description = input
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let subagent_type = input.get("subagent_type").and_then(|v| v.as_str());
        // 近似写法收敛到 profile 的正式名字：后面的任务、事件与 metadata 都用它
        let profile = match resolve_profile(&spawner.profiles, subagent_type) {
            Ok(profile) => profile,
            Err(message) => return ToolOutcome::err(message),
        };
        let tools = match spawner.filter_tools(profile) {
            Ok(tools) => tools,
            Err(message) => return ToolOutcome::err(message),
        };
        let model = match spawner.child_model(profile) {
            Ok(model) => model,
            Err(message) => return ToolOutcome::err(message),
        };
        let background = input.get("run_in_background").and_then(Value::as_bool) == Some(true)
            || profile.background;

        let child_session = Session::create_in(
            spawner.sessions_dir.clone(),
            None,
            format!("subagent:{}", profile.name),
            model.config.model.clone(),
        );
        let agent_id = format!("agent_{}", uuid::Uuid::new_v4());
        let parent_session_id = ctx.session_id.clone().unwrap_or_default();
        let slot = RunSlot {
            tasks: ctx.tasks.clone(),
            agent_id: agent_id.clone(),
            record: RunRecord {
                agent_id: agent_id.clone(),
                child_session_id: child_session.id.clone(),
                created_at: output::iso_now(),
                cwd: ctx.cwd(),
                description: description.to_string(),
                parent_session_id: parent_session_id.clone(),
                parent_tool_use_id: ctx.tool_call_id.clone(),
                profile_id: profile.name.clone(),
                profile_snapshot: profile.snapshot(),
                prompt: prompt.to_string(),
                workspace_root: ctx.workspace().clone(),
            },
            files: run_files(&ctx.storage_root(), &parent_session_id, &agent_id),
        };
        if let Err(error) = slot
            .files
            .write_metadata(&slot.record, "running", json!({}))
        {
            return ToolOutcome::err(format!("subagent failed: {error}"));
        }

        let mut snapshot = TaskSnapshot::new(&agent_id, TASK_TYPE_AGENT, description);
        snapshot.prompt = Some(prompt.to_string());
        snapshot.tool_use_id = ctx.tool_call_id.clone();
        snapshot.session_id = ctx.session_id.clone();
        snapshot.output_file = Some(slot.files.output_file.clone());
        snapshot.agent_type = Some(profile.name.clone());
        snapshot.child_session_id = Some(child_session.id.clone());
        snapshot.background = background;
        // 后台运行不随父轮取消；前台随父轮一起停
        let cancel = if background {
            CancellationToken::new()
        } else {
            ctx.cancel.child_token()
        };
        ctx.tasks
            .register(snapshot, Some(Arc::new(CancelControl(cancel.clone()))));

        let child = spawner.child_handle(profile, model, tools, ctx);
        let child_session = Arc::new(Mutex::new(child_session));

        if background {
            let receipt = output::format_async_launched(
                &agent_id,
                &slot.files.output_file,
                spawner.caller_can_read_output_file(),
            );
            Spawner::spawn_background(slot, child, child_session, prompt.to_string(), cancel);
            return ToolOutcome::ok(receipt);
        }

        let idle = Some(spawner.inactivity_timeout);
        match slot
            .drive(child, child_session, prompt.to_string(), cancel, idle, true)
            .await
        {
            RunEnd::Completed(report) => ToolOutcome::ok(output::format_completed(
                &agent_id,
                &report.text,
                &report.usage,
            )),
            RunEnd::Failed(error) => ToolOutcome::err(format!("subagent failed: {error}")),
            RunEnd::Interrupted { .. } => ToolOutcome::err("subagent was interrupted"),
        }
    }
}

/// 运行目录：`<存储根>/cli/agents/<父会话>/<agentId>`。
fn run_files(storage_root: &Path, parent_session_id: &str, agent_id: &str) -> RunFiles {
    RunFiles::new(&runs_root(storage_root), parent_session_id, agent_id)
}

fn runs_root(storage_root: &Path) -> PathBuf {
    storage_root.join("cli").join("agents")
}

/// 找一次子 agent 运行：`Agent` 是运行的 agentId（Agent 工具结果和后台任务都带着）；
/// `ToolUse` 是启动它的工具调用 id，给还在跑、结果里还没有 agentId 的前台子 agent 用。
pub enum RunRef<'a> {
    Agent(&'a str),
    ToolUse(&'a str),
}

/// 父会话 `parent` 名下一次运行的子会话 id。只读这个父会话的运行目录，metadata.json 里记的
/// 父会话必须对得上；id 都只认单段名字，拼不出目录外的路径。
pub fn child_session_for(storage_root: &Path, parent: &str, run: RunRef<'_>) -> Option<String> {
    let read = |path: &Path| -> Option<Value> {
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
    };
    let metadata = match run {
        RunRef::Agent(agent_id) => {
            if !is_plain_segment(agent_id) {
                return None;
            }
            read(&run_files(storage_root, parent, agent_id).metadata_file)?
        }
        RunRef::ToolUse(call_id) => RunFiles::parent_runs(&runs_root(storage_root), parent)
            .iter()
            .filter_map(|path| read(path))
            .find(|metadata| metadata["parentToolUseId"] == call_id)?,
    };
    if metadata["parentSessionId"] != parent {
        return None;
    }
    let child = metadata["childSessionId"].as_str()?;
    is_plain_segment(child).then(|| child.to_string())
}

#[cfg(test)]
mod tests;
