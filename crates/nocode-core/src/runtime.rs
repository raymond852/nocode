//! 运行实例组装：provider 解析 → 模型客户端 → 工具集 → 权限闸门。
//!
//! 闸门注入式：交互走 Web 的 permission.request 协议协商。
//!
//! 多项目：[`build_agent_with`] 在指定工作区组装；MCP 连接经
//! [`McpConnections`] 跨工作区复用（避免每个项目重复 spawn server）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::de::DeserializeOwned;

use nocode_providers::config::{McpConfig, ProviderKind};
use nocode_providers::{build_client, ProviderRegistry};
use nocode_tools::ToolContext;

use crate::automation::ModelSelection;
use crate::config::{self, ConfigLoadOptions, LoadedConfig};
use crate::context::announcements::AgentListing;
use crate::extensions::ExtensionOptions;
use crate::mcp::{McpManager, McpOAuthRuntime, McpPool, McpPoolOptions, McpToolAdapter};
use crate::permission::{PermissionContext, PermissionGate};
use crate::{AgentConfig, AgentHandle};

/// 把闸门的用户通道交给工具：提问与计划审批和权限询问走同一条路。
fn bind_interaction(ctx: ToolContext, gate: &dyn PermissionGate) -> ToolContext {
    match gate.interaction() {
        Some(interaction) => ctx.with_interaction(interaction),
        None => ctx,
    }
}

/// 组装选项。
#[derive(Debug, Clone, Default)]
pub struct AgentOptions {
    pub cwd: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// 跳过一切工具确认（`-y`）。
    pub auto_approve: bool,
    /// 额外允许的工作区（多项目）。cwd 之外可被 `session.new {workspace}` 选用。
    pub workspaces: Vec<String>,
}

/// 组装完成的运行实例。
#[derive(Clone)]
pub struct BuiltAgent {
    pub handle: Arc<AgentHandle>,
    pub provider_name: String,
    pub model: String,
}

/// 组装的附加项（不进 [`AgentOptions`]：那是各前端都在用的字面量结构）。
#[derive(Debug, Clone, Default)]
pub struct AgentExtras {
    /// 覆盖模型目录的默认推理强度（`/effort`）。
    pub reasoning_level: Option<String>,
    /// 定时任务服务：有调度器的宿主才传，Cron 工具随它注册。
    pub automation: Option<crate::automation::service::AutomationService>,
    /// 会话的后台任务登记簿：宿主跨 agent 重建保留它，完成通知由宿主送达。
    pub tasks: Option<nocode_tools::TaskRegistry>,
    /// 浏览器操作管理器（Chrome 扩展桥接）；配置未启用时接线会把它剔除。
    pub browser: Option<Arc<nocode_tools::browser::BrowserManager>>,
}

/// 多工作区共用的 MCP：每个工作区一个 manager（配置和信任按工作区算），
/// 连接走同一个池，切项目不重复 spawn server。
pub struct McpConnections {
    pool: Arc<McpPool>,
    toml: Option<McpConfig>,
    managers: tokio::sync::Mutex<HashMap<PathBuf, Arc<McpManager>>>,
}

impl Default for McpConnections {
    fn default() -> Self {
        Self::with_pool(None, oauth_pool())
    }
}

/// 默认连接池：第三方 MCP OAuth 走用户级共享凭据文件。
fn oauth_pool() -> Arc<McpPool> {
    McpPool::new(McpPoolOptions {
        oauth: Some(Arc::new(McpOAuthRuntime::for_user())),
        ..Default::default()
    })
}

impl McpConnections {
    /// `cfg` 是 `config.toml` 里的声明；JSON 配置在用到工作区时才读。
    pub async fn connect(cfg: Option<&McpConfig>) -> Self {
        Self::with_pool(cfg, oauth_pool())
    }

    /// 自带连接池。
    pub fn with_pool(cfg: Option<&McpConfig>, pool: Arc<McpPool>) -> Self {
        Self {
            pool,
            toml: cfg.cloned(),
            managers: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    /// 读工作区配置（含 `config.toml` 的 MCP 声明）。
    pub fn load_config(&self, cwd: &Path) -> LoadedConfig {
        config::load(&ConfigLoadOptions {
            working_directory: Some(cwd.to_path_buf()),
            toml_mcp: self.toml.clone(),
            ..Default::default()
        })
    }

    /// 设置页批准或撤销一个工作区 MCP 声明：现读配置核对摘要，见
    /// [`McpManager::decide_trust`]。批准后 `connect_server` 才连得上，撤销后下一次准入时断开。
    pub async fn decide_trust(
        &self,
        cwd: &Path,
        name: &str,
        declaration_digest: &str,
        trusted: bool,
    ) -> Result<(), String> {
        let config = self.load_config(cwd);
        self.manager_for(cwd)
            .await
            .decide_trust(&config, name, declaration_digest, trusted)
    }

    /// 工作区的 manager；第一次用到时读配置并连接全部 server。
    pub async fn manager_for(&self, cwd: &Path) -> Arc<McpManager> {
        let mut managers = self.managers.lock().await;
        if let Some(manager) = managers.get(cwd) {
            return manager.clone();
        }
        let loaded = self.load_config(cwd);
        for item in &loaded.diagnostics {
            tracing::warn!(code = %item.code, path = ?item.file_path, "{}", item.message);
        }
        let manager = McpManager::from_config(&loaded, cwd, Some(self.pool.clone()));
        manager.connect_configured().await;
        managers.insert(cwd.to_path_buf(), manager.clone());
        manager
    }
}

/// 合并配置的一段。格式错误时按默认值处理，并记日志。
fn raw_section<T: DeserializeOwned + Default>(loaded: &LoadedConfig, key: &str) -> T {
    let Some(value) = loaded.raw.get(key) else {
        return T::default();
    };
    serde_json::from_value(value.clone())
        .map_err(|error| tracing::warn!("invalid {key} config ignored: {error}"))
        .unwrap_or_default()
}

/// 闸门的工作区信息：项目规则按此定位，权限设置来自用户配置。
pub fn permission_context(cwd: &Path) -> PermissionContext {
    let loaded = config::load_for_workspace(cwd);
    PermissionContext {
        project_dir: cwd.to_path_buf(),
        settings: raw_section(&loaded, "permission"),
        session_db_path: loaded.session_db_path(),
    }
}

/// profile 写了 `model` 的子 agent：按同一份注册表解析 provider 与模型，网络出口沿用工作区设置，
/// 模型相关的配置（窗口、输出上限、选项映射、档位）按子模型重算。provider 可以写原版的模板 id
/// （见 [`crate::subagent::local_provider`]）；解析不了就报错，不退回父会话的模型。错误文本对齐原版
/// `resolveSubagentSelection`。
fn child_model_resolver(loaded: LoadedConfig) -> crate::subagent::ModelResolver {
    Arc::new(move |choice, parent| {
        let selection = format!("{}/{}", choice.provider, choice.model);
        let failure = |message: &str, reason: &str| {
            format!("Cannot start subagent: {message} [reason={reason}; selection={selection}]")
        };
        let registry = ProviderRegistry::load();
        let account_unavailable = || {
            failure(
                "Account connection unavailable / 当前账号连接不可用",
                "account-connection-unavailable",
            )
        };
        let provider = crate::subagent::local_provider(&registry, &choice.provider)
            .ok_or_else(account_unavailable)?;
        let mut resolved = registry
            .resolve(Some(&provider), Some(&choice.model))
            .map_err(|error| match error {
                nocode_providers::ProviderError::MissingApiKey(_) => account_unavailable(),
                _ => failure(
                    "Provider unavailable / 供应商不存在或不可用",
                    "provider-not-found",
                ),
            })?;
        resolved.network = loaded.egress(&resolved.network);
        let model_config = &resolved.model_config;
        let reasoning_level = match &choice.reasoning_level {
            Some(level) if !model_config.supports_reasoning_level(level) => {
                return Err(failure(
                    "Reasoning level unsupported / 不支持所选思考档位",
                    "reasoning-level-not-supported",
                ));
            }
            Some(level) => Some(level.clone()),
            None => model_config.default_reasoning_level().map(str::to_string),
        };
        let option_maps = model_config
            .option_maps()
            .map_err(|_| failure("Model unavailable / 模型不存在或不可用", "model-not-found"))?;
        let max_output_tokens = model_config.default_max_output_tokens();
        let config = AgentConfig {
            model: resolved.model.clone(),
            max_tokens: u32::try_from(max_output_tokens).unwrap_or(u32::MAX),
            compact: crate::compact::CompactPolicy {
                enabled: true,
                context_window: model_config.context_window(),
                max_output_tokens: Some(max_output_tokens),
            },
            reasoning_level,
            option_maps: Some(Arc::new(option_maps)),
            mid_conversation_system: model_config.properties.supports_mid_conversation_system,
            fold_reminders: resolved.kind == ProviderKind::Anthropic,
            input_format: Some(model_config.properties.input_format.clone()),
            auxiliary: crate::AuxiliaryOptions::for_model(model_config),
            ..parent.clone()
        };
        Ok((build_client(&resolved), config))
    })
}

/// 子 agent 借用父 agent 的 MCP 连接：按配置名或工具名里的形式查 server 是否已连接。
fn mcp_status_probe(manager: Arc<McpManager>) -> crate::subagent::McpStatusProbe {
    Arc::new(move |name: &str| {
        manager.status().iter().any(|(server, status)| {
            status.status == crate::mcp::McpConnectionState::Connected
                && (server == name || crate::mcp::sanitize_part(server) == name)
        })
    })
}

/// 在指定工作区组装 agent（多项目用；MCP 连接可复用）。
///
/// 组装顺序：基础工具 → skill 工具（有 skills 时）→ MCP 工具 → agent 工具
/// （最后注册，且其子集过滤会排除自身）；skills 与 agent 类型列表经上下文公告发送。
pub async fn build_agent_with(
    opts: &AgentOptions,
    gate: Arc<dyn PermissionGate>,
    cwd: &Path,
    mcp: Option<&McpConnections>,
    extras: &AgentExtras,
) -> anyhow::Result<BuiltAgent> {
    if !cwd.is_dir() {
        anyhow::bail!("workspace is not a directory: {}", cwd.display());
    }
    let registry = ProviderRegistry::load();
    let mut resolved = registry
        .resolve(opts.provider.as_deref(), opts.model.as_deref())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    gate.attach(&permission_context(cwd));
    let loaded = config::load(&ConfigLoadOptions {
        working_directory: Some(cwd.to_path_buf()),
        toml_mcp: registry.mcp_config().cloned(),
        ..Default::default()
    });
    resolved.network = loaded.egress(&resolved.network);
    // 设置页「工作区记忆」开关 + features.memory + memory.use，建会话时读一次（新会话生效）
    let memory_enabled = crate::app_settings::memory_enabled() && memory_enabled(&loaded);
    let subagent_enabled = loaded.features.subagent;

    let properties = &resolved.model_config.properties;
    let mut tools: Vec<Arc<dyn nocode_tools::Tool>> =
        nocode_tools::tools_for_model(nocode_tools::ModelCapabilities {
            supports_image: properties.input_format.supports_image,
            supports_pdf: properties.input_format.supports_pdf,
            supports_native_web_search: properties.supports_native_web_search,
        });
    // 工具上下文：cwd 与允许根（workspace）初始相同；bash `cd` 只改 cwd
    let mut base_ctx = ToolContext::with_workspace(cwd.to_path_buf(), cwd.to_path_buf())
        .with_storage_dir(nocode_providers::config::data_dir())
        .with_network(resolved.network.clone());
    if memory_enabled {
        base_ctx = base_ctx.with_memory_root(crate::memories::ensure_project_memory_dir(cwd));
    }
    if let Some(tasks) = &extras.tasks {
        base_ctx.tasks = tasks.clone();
    }
    // 浏览器操作：config.toml 的 [browser] 启用且宿主接了 manager 才可用；否则整组工具剔除
    let browser_config = crate::config::browser_config();
    let browser = extras
        .browser
        .as_ref()
        .filter(|_| browser_config.enabled)
        .cloned();
    match &browser {
        Some(manager) => base_ctx = base_ctx.with_browser(manager.clone()),
        None => tools.retain(|tool| !nocode_tools::browser::is_browser_tool(tool.name())),
    }
    let tool_ctx = Arc::new(base_ctx);

    // skills（清单由上下文公告发给模型，这里只注册工具；工具每次调用重新发现，
    // 会话中途新建的 skill 也能加载）
    if let Some(options) = ExtensionOptions::for_skills(&loaded) {
        tools.push(Arc::new(crate::skills::SkillTool::live(options)));
    }

    // mcp（连接失败不致命；外部传入则跨工作区复用）
    let owned_mcp;
    let mcp_conns = match mcp {
        Some(conns) => conns,
        None => {
            owned_mcp = McpConnections::connect(registry.mcp_config()).await;
            &owned_mcp
        }
    };
    let manager = mcp_conns.manager_for(cwd).await;
    let descriptors = manager.list_tools().await;
    let tool_search_mode = crate::app_settings::tool_search_mode()
        .resolve(properties.supports_tool_call.unwrap_or(true));
    let mut deferred_tools = 0usize;
    for descriptor in crate::mcp::select_tools(descriptors, None, &[]) {
        let defer = tool_search_mode == crate::tool_search::ToolSearchMode::Local
            && !descriptor.always_load;
        if defer {
            deferred_tools += 1;
        }
        tools.push(Arc::new(
            McpToolAdapter::new(manager.clone(), descriptor).with_deferred(defer),
        ));
    }
    // MCP 全被 alwaysLoad 豁免时不注册控制工具（原版 controlsAvailable）。
    if deferred_tools > 0 {
        tools.push(Arc::new(crate::tool_search::ToolSearchTool));
        tools.push(Arc::new(crate::tool_search::DeferredToolCallTool));
    }

    // agent 类型（自定义覆盖内置）；要持久记忆、又写明了工具的 profile 补上 Write / Edit
    let profiles: Vec<_> = if subagent_enabled {
        crate::subagent::available_profiles(cwd)
            .into_iter()
            .map(crate::subagent::AgentProfile::with_memory_tools)
            .collect()
    } else {
        Vec::new()
    };
    let context = crate::context::announcements::ContextConfig {
        provider: resolved.name.clone(),
        memory_root: memory_enabled.then(|| crate::memories::ensure_project_memory_dir(cwd)),
        agents: profiles
            .iter()
            .map(|p| AgentListing::new(&p.name, &p.description, p.listing_tools().as_deref()))
            .collect(),
        skill_metadata_budget: loaded.skill_metadata_budget(),
        gen_ui_data_dir: Some(nocode_providers::config::data_dir()),
        ..Default::default()
    };

    // 模型目录决定窗口、输出上限与选项映射；映射写错时拒绝启动，不静默丢选项
    let model_config = &resolved.model_config;
    let max_output_tokens = model_config.default_max_output_tokens();
    let option_maps = model_config
        .option_maps()
        .map_err(|e| anyhow::anyhow!("invalid option map for {}: {e}", resolved.model))?;
    let config = AgentConfig {
        model: resolved.model.clone(),
        max_tokens: u32::try_from(max_output_tokens).unwrap_or(u32::MAX),
        compact: crate::compact::CompactPolicy {
            enabled: true,
            context_window: model_config.context_window(),
            max_output_tokens: Some(max_output_tokens),
        },
        workspace: Some(cwd.to_path_buf()),
        reasoning_level: extras
            .reasoning_level
            .as_deref()
            .filter(|level| model_config.supports_reasoning_level(level))
            .or_else(|| model_config.default_reasoning_level())
            .map(str::to_string),
        option_maps: Some(Arc::new(option_maps)),
        model_anomaly_guard: raw_section(&loaded, "modelAnomalyGuard"),
        context: Some(Arc::new(context)),
        mid_conversation_system: model_config.properties.supports_mid_conversation_system,
        fold_reminders: resolved.kind == ProviderKind::Anthropic,
        input_format: Some(model_config.properties.input_format.clone()),
        auxiliary: crate::AuxiliaryOptions::for_model(model_config),
        title_generation: Some(crate::session_title::TitleGeneration::default()),
        usage: Some(Arc::new(crate::usage_store::UsageStore::default_location())),
        stream_idle_timeout_ms: stream_idle_timeout(&loaded),
        max_tool_concurrency: tool_concurrency(&loaded),
        memory_extraction: memory_enabled,
        ..Default::default()
    };
    let client = build_client(&resolved);
    let client_for_subagent = client.clone();

    // agent 工具最后注册（base_tools 不含自身）；SendMessage 与它共用依赖，子 agent 也没有它
    if subagent_enabled {
        let profiles_for_tool = profiles.clone();
        let base_tools = tools.clone();
        let config_for_subagent = config.clone();
        let agent_tool = crate::subagent::AgentTool::new(
            client_for_subagent,
            base_tools,
            gate.clone(),
            profiles_for_tool,
            config_for_subagent,
        )
        .with_model_resolver(child_model_resolver(loaded.clone()))
        .with_mcp_status(mcp_status_probe(manager.clone()))
        .with_skill_catalog(ExtensionOptions::for_skills(&loaded));
        let send_message = agent_tool.send_message_tool();
        tools.push(Arc::new(agent_tool));
        tools.push(Arc::new(send_message));
    }

    // Cron 工具排在 agent 工具之后：子 agent 的工具集不含它们
    if let Some(service) = &extras.automation {
        let mut selection = ModelSelection::new(resolved.name.as_str(), resolved.model.as_str());
        if let Some(level) = &config.reasoning_level {
            selection = selection.with_reasoning_level(level.as_str());
        }
        tools.extend(crate::automation::tools::cron_tools(
            service.clone(),
            selection,
            gate.clone(),
        ));
    }

    // 工具的辅助模型调用跟随当前模型；子 agent 的上下文从这里继承
    let tool_ctx = Arc::new(bind_interaction(
        (*tool_ctx)
            .clone()
            .with_secondary(Arc::new(crate::secondary_model::ClientSecondaryModel::new(
                client.clone(),
                resolved.model.clone(),
                model_config,
                config.option_maps.clone(),
                config.stream_idle_timeout_ms,
            )))
            .with_session_history(Arc::new(crate::session_history::PersistedSessions {
                dir: crate::session::sessions_dir(),
            })),
        gate.as_ref(),
    ));

    Ok(BuiltAgent {
        handle: Arc::new(AgentHandle::new(client, tools, tool_ctx, gate, config)),
        provider_name: resolved.name,
        model: resolved.model,
    })
}

/// `features.memory` 与 `memory.use` 共同决定记忆目录、MEMORY.md 注入和自动提取
/// （模型用 Write / Edit 写记忆文件，免确认见 `permission::memory_file`）。
fn memory_enabled(loaded: &config::LoadedConfig) -> bool {
    loaded.features.memory && loaded.memory.use_memory.unwrap_or(true)
}

/// `toolConcurrency.maxConcurrency`；缺省 10，钳到 1..=1024。
fn tool_concurrency(loaded: &config::LoadedConfig) -> usize {
    loaded
        .tool_concurrency
        .max_concurrency
        .map(|value| value.0.clamp(1.0, 1024.0) as usize)
        .unwrap_or(crate::agent::DEFAULT_MAX_TOOL_CONCURRENCY)
}

/// `modelStream.idleTimeoutMs`；缺省 600000。
fn stream_idle_timeout(loaded: &config::LoadedConfig) -> u64 {
    loaded
        .model_stream
        .idle_timeout_ms
        .map(|value| value.0 as u64)
        .unwrap_or(crate::model_step::STREAM_IDLE_TIMEOUT_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::{
        AllowlistGate, AlwaysAllowGate, CollabMode, ModeGate, PermissionDecision,
    };
    use async_trait::async_trait;
    use nocode_tools::{
        PermissionKind, PlanDecision, PlanModeTransition, Question, QuestionAnswers,
        UserInteraction,
    };
    use serde_json::{json, Value};

    /// 前端替身：把每个问题答成第一个选项。
    struct FirstOption;

    #[async_trait]
    impl UserInteraction for FirstOption {
        async fn ask_questions(&self, questions: &[Question]) -> Result<QuestionAnswers, String> {
            let mut answers = QuestionAnswers::default();
            for question in questions {
                answers
                    .answers
                    .insert(question.question.clone(), question.options[0].label.clone());
            }
            Ok(answers)
        }

        async fn review_plan(&self, _plan: &str) -> Result<PlanDecision, String> {
            Ok(PlanDecision::Approved)
        }

        fn is_plan_mode(&self) -> bool {
            false
        }

        async fn enter_plan_mode(&self) -> Result<PlanModeTransition, String> {
            Err("not used".into())
        }

        async fn exit_plan_mode(&self) -> Result<PlanModeTransition, String> {
            Err("not used".into())
        }
    }

    struct FrontEndGate;

    #[async_trait]
    impl PermissionGate for FrontEndGate {
        async fn check(
            &self,
            _: &str,
            _: PermissionKind,
            _: &str,
            _: &Value,
        ) -> PermissionDecision {
            PermissionDecision::Deny
        }

        fn interaction(&self) -> Option<Arc<dyn UserInteraction>> {
            Some(Arc::new(FirstOption))
        }
    }

    async fn ask(ctx: &ToolContext) -> nocode_tools::ToolOutcome {
        let tools = nocode_tools::default_tools();
        let tool = tools
            .iter()
            .find(|tool| tool.name() == "AskUserQuestion")
            .unwrap();
        let input = json!({"questions": [{
            "question": "Which library?",
            "header": "Library",
            "options": [
                {"label": "dayjs", "description": "small"},
                {"label": "luxon", "description": "large"}
            ],
            "multiSelect": false
        }]});
        tool.execute(&input, ctx).await
    }

    /// 真实的闸门链：闸门最内层接前端，答案穿过 ModeGate 与 AllowlistGate 回到工具。
    #[tokio::test]
    async fn the_gate_chain_carries_answers_to_ask_user_question() {
        let gate = ModeGate::with_mode(AllowlistGate::new(FrontEndGate), CollabMode::Build);
        let ctx = bind_interaction(ToolContext::new(std::env::temp_dir()), &gate);
        let out = ask(&ctx).await;
        assert!(out.ok, "{}", out.output);
        assert!(
            out.output.contains("\"Which library?\"=\"dayjs\""),
            "{}",
            out.output
        );
    }

    /// 子 agent 继承父级的端口，提问回到发起它的会话。
    #[tokio::test]
    async fn subagents_reach_the_same_user() {
        let ctx = bind_interaction(ToolContext::new(std::env::temp_dir()), &FrontEndGate);
        assert!(ask(&ctx.isolated()).await.ok);
    }

    #[tokio::test]
    async fn gates_without_a_user_leave_the_port_empty() {
        let ctx = bind_interaction(ToolContext::new(std::env::temp_dir()), &AlwaysAllowGate);
        assert!(ctx.interaction.is_none());
        let out = ask(&ctx).await;
        assert!(!out.ok, "{}", out.output);
    }

    #[test]
    fn feature_switches_drive_memory_and_concurrency() {
        let mut loaded = config::LoadedConfig::default();
        assert!(memory_enabled(&loaded));
        assert_eq!(tool_concurrency(&loaded), 10);
        assert_eq!(stream_idle_timeout(&loaded), 600_000);

        loaded.features.memory = false;
        assert!(!memory_enabled(&loaded));
        loaded.features.memory = true;
        loaded.memory.use_memory = Some(false);
        assert!(!memory_enabled(&loaded));

        loaded.tool_concurrency.max_concurrency = Some(crate::config::PositiveNumber(0.5));
        assert_eq!(tool_concurrency(&loaded), 1);
        loaded.tool_concurrency.max_concurrency = Some(crate::config::PositiveNumber(3.0));
        assert_eq!(tool_concurrency(&loaded), 3);

        loaded.model_stream.idle_timeout_ms = Some(crate::config::PositiveNumber(1_234.0));
        assert_eq!(stream_idle_timeout(&loaded), 1_234);
    }
}
