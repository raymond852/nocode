//! 一条连接的请求路由。
//!
//! 连接只持有「当前会话」和新会话的默认值，会话本身归 [`Hub`]。
//! `*.response` 与 `interrupt` 在读循环里立即处理（在飞 turn 正等着它们），
//! 其余请求按到达顺序处理；`turn.submit` 的响应在 turn 结束时才回，不阻塞后续请求。

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use nocode_protocol::{
    Envelope, ErrorCode, FileRewindParams, ModelEntry, ModelsListResult, PermissionResponseParams,
    PlanResponseParams, QuestionResponseParams, QuestionSnoozeParams, QuestionSnoozeResult,
    QueueItemParams, QueueOpResult, QueueReorderItemParams, QueueSetAutoDrainParams, Request,
    RpcError, RpcId, SessionCompactParams, SessionForkParams, SessionForkResult, SessionNewParams,
    SessionNewResult, SessionRestartParams, SessionSetEffortParams, SessionSetEffortResult,
    SessionSetModeParams, SessionSetModeResult, SessionSetModelParams, SessionSetModelResult,
    SessionSideChatParams, SessionSideChatResult, SessionSubscribeParams, SessionsWatchResult,
    SlashListParams, SlashRouteParams, TurnEditParams, TurnSubmitParams, TurnSubmitResult,
};
use nocode_providers::ProviderRegistry;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::hub::{agent_build_error, non_empty, Hub, LiveSession, Reply, TurnRequest};
use super::notify::to_params;
use crate::checkpoints::{apply_file_rewind, preview_file_rewind, FileRewindTarget};
use crate::extensions::ExtensionOptions;
use crate::goals::parse_goal_command;
use crate::input_queue::{
    CommandPriority, HeldDisposition, InputDelivery, InputKind, InputRejection, InputRoute,
    ModelPin, Promotion, SubmittedInput, TurnCommand,
};
use crate::rewind::{
    parse_rewind_command, turn_message_ids, EditRequest, ParsedRewindCommand, RewindOutcome,
    WorkspaceMode,
};
use crate::session_fork::{fork_conversation, selection_side_chat};
use crate::slash::{self, SlashAction, SlashEnv};
use crate::{config, CollabMode, Session};

/// 连接关闭时等出站队列排空的上限：对端已不读时不能无限等。
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// 新会话的默认值。
struct Defaults {
    mode: CollabMode,
    provider: String,
    model: String,
    effort: Option<String>,
}

struct Conn {
    hub: Arc<Hub>,
    client_id: u64,
    /// 未显式指定 `session_id` 的请求落到这个会话。
    active: StdMutex<Option<String>>,
    defaults: StdMutex<Defaults>,
}

fn parse<T: DeserializeOwned>(params: Value, message: &str) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|_| RpcError::new(ErrorCode::InvalidParams, message))
}

fn trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

impl Conn {
    fn defaults(&self) -> MutexGuard<'_, Defaults> {
        self.defaults.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn active_id(&self) -> Option<String> {
        self.active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn set_active(&self, id: Option<String>) {
        *self.active.lock().unwrap_or_else(|p| p.into_inner()) = id;
    }

    /// 请求的目标会话：显式 id 优先，否则当前会话。
    fn target(&self, session_id: Option<&str>) -> Option<Result<Arc<LiveSession>, RpcError>> {
        let id = trimmed(session_id)
            .map(str::to_string)
            .or_else(|| self.active_id())?;
        let mode = self.defaults().mode;
        Some(self.hub.load_session(&id, mode))
    }

    fn require_target(&self, session_id: Option<&str>) -> Result<Arc<LiveSession>, RpcError> {
        self.target(session_id).unwrap_or_else(|| {
            Err(RpcError::new(
                ErrorCode::SessionNotFound,
                "no session; call session.new first",
            ))
        })
    }

    /// 处理一个请求。
    async fn handle(&self, req: Request) {
        let id = req.id.clone();
        match self.route(req).await {
            Ok(Some(value)) => self.hub.respond(self.client_id, id, Ok(value)),
            // 响应由 turn 收尾或订阅流程发出
            Ok(None) => {}
            Err(error) => self.hub.respond(self.client_id, id, Err(error)),
        }
    }

    async fn route(&self, req: Request) -> Result<Option<Value>, RpcError> {
        let Request {
            id, method, params, ..
        } = req;
        let value = match method.as_str() {
            nocode_protocol::METHOD_SESSION_NEW => self.session_new(parse_or_default(params))?,
            nocode_protocol::METHOD_SESSION_SUBSCRIBE => {
                let params: SessionSubscribeParams = parse(params, "session_id required")?;
                let live = self.require_target(Some(&params.session_id))?;
                // 辅助对话和主任务同时开着：不带 session_id 的请求仍然落到主任务
                if !live.side_chat {
                    self.set_active(Some(live.id.clone()));
                }
                self.hub.subscribe(self.client_id, &live, id).await;
                return Ok(None);
            }
            nocode_protocol::METHOD_SESSION_UNSUBSCRIBE => {
                let params: SessionSubscribeParams = parse(params, "session_id required")?;
                self.hub
                    .set_subscribed(self.client_id, &params.session_id, false);
                if self.active_id().as_deref() == Some(params.session_id.as_str()) {
                    self.set_active(None);
                }
                json!({"ok": true})
            }
            nocode_protocol::METHOD_SESSIONS_WATCH => to_params(&SessionsWatchResult {
                sessions: self.hub.watch_index(self.client_id),
            }),
            nocode_protocol::METHOD_SESSION_SET_MODE => {
                self.set_mode(parse_or_default(params)).await?
            }
            nocode_protocol::METHOD_MODELS_LIST => self.models_list(&params)?,
            nocode_protocol::METHOD_SESSION_SET_MODEL => {
                self.set_model(parse_or_default(params)).await?
            }
            nocode_protocol::METHOD_SESSION_SET_EFFORT => {
                self.set_effort(parse_or_default(params))?
            }
            nocode_protocol::METHOD_TURN_SUBMIT => {
                let params: TurnSubmitParams = parse(params, "text required")?;
                return self.submit(id, params).await;
            }
            nocode_protocol::METHOD_SESSION_COMPACT => {
                let params: SessionCompactParams = parse_or_default(params);
                let live = self.require_target(params.session_id.as_deref())?;
                let instructions = trimmed(params.instructions.as_deref()).map(str::to_string);
                let reply = Reply {
                    client_id: self.client_id,
                    id,
                };
                self.hub.start_compact(&live, instructions, reply)?;
                return Ok(None);
            }
            nocode_protocol::METHOD_TURN_EDIT => {
                let params: TurnEditParams = parse(params, "target_message_id required")?;
                self.edit(id, params)?;
                return Ok(None);
            }
            nocode_protocol::METHOD_SESSION_FORK => {
                let params: SessionForkParams = parse(params, "target_message_id required")?;
                let live = self.require_target(params.session_id.as_deref())?;
                side_chat_guard(&live, &method)?;
                let forked =
                    fork_conversation(&*live.session.lock().await, &params.target_message_id)
                        .map_err(invalid_params)?;
                to_params(&SessionForkResult {
                    session_id: forked.session.id.clone(),
                    message: forked.response,
                })
            }
            nocode_protocol::METHOD_SESSION_SIDE_CHAT => {
                let params: SessionSideChatParams = parse(params, "parent_session_id required")?;
                let parent = self.require_target(Some(&params.parent_session_id))?;
                side_chat_guard(&parent, &method)?;
                // 父会话此刻选着的模型、强度和权限模式一起带过去
                let (provider, model) = parent.model();
                let model =
                    (!provider.is_empty() && !model.is_empty()).then_some((provider, model));
                let created = selection_side_chat(
                    &*parent.session.lock().await,
                    parent.turn_running(),
                    model,
                )
                .map_err(invalid_params)?;
                let child = self
                    .hub
                    .load_session(&created.session.id, parent.gate.mode())?;
                child.set_effort(parent.effort());
                to_params(&SessionSideChatResult {
                    session_id: child.id.clone(),
                })
            }
            nocode_protocol::METHOD_SESSION_RESTART => {
                let params: SessionRestartParams = parse(params, "session_id required")?;
                let live = self.require_target(Some(&params.session_id))?;
                let hub = self.hub.clone();
                let client_id = self.client_id;
                let mode = self.defaults().mode;
                // 等在跑的一轮停下可能要几秒：不占着这条连接的请求队列
                tokio::spawn(async move {
                    let result = hub.restart_session(live, mode).await;
                    hub.respond(client_id, id, result.map(|()| json!({"ok": true})));
                });
                return Ok(None);
            }
            nocode_protocol::METHOD_FILE_REWIND_PREVIEW => {
                let params: FileRewindParams = parse(params, "message_id required")?;
                let live = self.require_target(params.session_id.as_deref())?;
                let session = live.session.lock().await;
                let target = file_rewind_target(&session, &params.message_id)?;
                to_params(&preview_file_rewind(&session, &target))
            }
            nocode_protocol::METHOD_FILE_REWIND_APPLY => {
                let params: FileRewindParams = parse(params, "message_id required")?;
                let live = self.require_target(params.session_id.as_deref())?;
                if live.busy() {
                    return Err(RpcError::new(ErrorCode::AgentBusy, "agent is busy"));
                }
                let mut session = live.session.lock().await;
                let target = file_rewind_target(&session, &params.message_id)?;
                to_params(
                    &apply_file_rewind(&mut session, &target, |_| Ok(()))
                        .map_err(RpcError::internal)?,
                )
            }
            nocode_protocol::METHOD_SLASH_LIST => {
                let params: SlashListParams = parse_or_default(params);
                let live = self.target(params.session_id.as_deref()).transpose()?;
                let cwd = self.command_workspace(live.as_ref(), params.workspace.as_deref())?;
                let config = config::load_for_workspace(&cwd);
                let env = SlashEnv {
                    cwd,
                    commands: Some(ExtensionOptions::for_commands(&config)),
                    ..Default::default()
                };
                json!({"commands": slash::app_commands(&slash::custom_commands(&env))})
            }
            nocode_protocol::METHOD_SLASH_ROUTE => {
                let params: SlashRouteParams = parse(params, "text required")?;
                self.slash_route(id, params)?;
                return Ok(None);
            }
            nocode_protocol::METHOD_QUEUE_DELETE_ITEM
            | nocode_protocol::METHOD_QUEUE_REORDER_ITEM
            | nocode_protocol::METHOD_QUEUE_SEND_NOW
            | nocode_protocol::METHOD_QUEUE_SET_AUTO_DRAIN => {
                self.queue_request(&method, params)?
            }
            other => {
                return Err(RpcError::new(
                    ErrorCode::MethodNotFound,
                    format!("unknown method `{other}`"),
                ))
            }
        };
        Ok(Some(value))
    }

    fn requested_workspace(&self, requested: Option<&str>) -> Result<PathBuf, RpcError> {
        match trimmed(requested) {
            Some(requested) => self.hub.resolve_workspace(requested).ok_or_else(|| {
                RpcError::new(
                    ErrorCode::InvalidParams,
                    format!("workspace not allowed: {requested}"),
                )
            }),
            None => Ok(self.hub.default_cwd.clone()),
        }
    }

    /// 斜杠命令的工作区：有会话用会话的，新任务用它选的。
    fn command_workspace(
        &self,
        live: Option<&Arc<LiveSession>>,
        requested: Option<&str>,
    ) -> Result<PathBuf, RpcError> {
        match live {
            Some(live) => Ok(live.workspace.clone()),
            None => self.requested_workspace(requested),
        }
    }

    fn session_new(&self, params: SessionNewParams) -> Result<Value, RpcError> {
        let hub = &self.hub;
        let workspace = self.requested_workspace(params.workspace.as_deref())?;
        let mode = match trimmed(params.mode.as_deref()) {
            Some(mode) => mode
                .parse::<CollabMode>()
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e))?,
            None => self.defaults().mode,
        };
        let (provider, model, effort) = {
            let defaults = self.defaults();
            let provider_in = trimmed(params.provider.as_deref());
            let provider = provider_in
                .map(str::to_string)
                .or_else(|| non_empty(&defaults.provider).map(str::to_string));
            // 指定了别的 provider 时不沿用默认模型
            let same_provider = provider_in.is_none_or(|p| p == defaults.provider);
            let model = trimmed(params.model.as_deref())
                .map(str::to_string)
                .or_else(|| {
                    non_empty(&defaults.model)
                        .filter(|_| same_provider)
                        .map(str::to_string)
                });
            let effort = params.effort.clone().or_else(|| defaults.effort.clone());
            (provider, model, effort)
        };
        // 先解析后建会话：缺配置时不留下空转录
        let resolved = ProviderRegistry::load()
            .resolve(provider.as_deref(), model.as_deref())
            .map_err(|e| {
                RpcError::internal(format!(
                    "failed to init workspace {}: {}",
                    workspace.display(),
                    agent_build_error(anyhow::anyhow!("{e}"))
                ))
            })?;
        let live = hub.create_session(workspace, mode, resolved.name, resolved.model, effort);
        self.set_active(Some(live.id.clone()));
        hub.set_subscribed(self.client_id, &live.id, true);
        Ok(to_params(&SessionNewResult {
            session_id: live.id.clone(),
        }))
    }

    async fn set_mode(&self, params: SessionSetModeParams) -> Result<Value, RpcError> {
        let mode = params
            .mode
            .parse::<CollabMode>()
            .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e))?;
        if let Some(live) = self.target(params.session_id.as_deref()) {
            let live = live?;
            if mode == CollabMode::Plan {
                crate::goals::ensure_plan_allowed(live.session.lock().await.goal.as_ref())
                    .map_err(|message| RpcError::new(ErrorCode::InvalidParams, message))?;
            }
            self.hub.switch_mode(&live, mode).await;
        }
        // 下一个新会话沿用最后选择
        self.defaults().mode = mode;
        Ok(to_params(&SessionSetModeResult {
            mode: mode.as_str().into(),
        }))
    }

    fn current_model(&self, session_id: Option<&str>) -> (String, String) {
        match self.target(session_id) {
            Some(Ok(live)) => live.model(),
            _ => {
                let defaults = self.defaults();
                (defaults.provider.clone(), defaults.model.clone())
            }
        }
    }

    fn models_list(&self, params: &Value) -> Result<Value, RpcError> {
        let current = self.current_model(params["session_id"].as_str());
        // 现读盘：设置面板保存后（同一连接内）菜单立即能看到新模型
        let registry = ProviderRegistry::load();
        let mut listed = registry.list_models();
        // 当前 (provider, model) 不在配置清单（如 set_model 指定任意模型）时补一项，
        // 保证菜单始终有 current 可标
        if !current.0.is_empty()
            && !listed
                .iter()
                .any(|(p, m)| *p == current.0 && *m == current.1)
        {
            listed.push(current.clone());
        }
        let models = listed
            .into_iter()
            .map(|(provider, model)| {
                let config = registry
                    .resolve(Some(&provider), Some(&model))
                    .ok()
                    .map(|r| r.model_config);
                ModelEntry {
                    current: provider == current.0 && model == current.1,
                    reasoning_levels: config
                        .as_ref()
                        .map(|c| c.option_specs.reasoning_level.values.clone())
                        .unwrap_or_default(),
                    context_window: config.as_ref().map(|c| c.context_window()),
                    supports_image: config
                        .as_ref()
                        .map(|c| c.properties.input_format.supports_image),
                    provider,
                    model,
                }
            })
            .collect();
        Ok(to_params(&ModelsListResult { models }))
    }

    async fn set_model(&self, params: SessionSetModelParams) -> Result<Value, RpcError> {
        let provider_in = trimmed(params.provider.as_deref());
        let model_in = trimmed(params.model.as_deref());
        let registry = ProviderRegistry::load();
        if let Some(provider) = provider_in {
            if !registry.available().iter().any(|a| a == provider) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    format!("unknown or unconfigured provider: {provider}"),
                ));
            }
        }
        let current = self.current_model(params.session_id.as_deref());
        let target = provider_in.or(non_empty(&current.0));
        let resolved = registry
            .resolve(target, model_in)
            .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string()))?;
        if let Some(live) = self.target(params.session_id.as_deref()) {
            let live = live?;
            live.set_model(resolved.name.clone(), resolved.model.clone());
            live.session
                .lock()
                .await
                .set_model(Some(resolved.name.clone()), Some(resolved.model.clone()));
            let changed = nocode_protocol::ModelChanged {
                provider: resolved.name.clone(),
                model: resolved.model.clone(),
                effort: live.effort(),
            };
            self.hub.publish(
                &live,
                nocode_protocol::NOTIF_MODEL_CHANGED,
                to_params(&changed),
            );
        }
        let mut defaults = self.defaults();
        if defaults.provider != resolved.name || defaults.model != resolved.model {
            defaults.effort = None;
        }
        defaults.provider = resolved.name.clone();
        defaults.model = resolved.model.clone();
        Ok(to_params(&SessionSetModelResult {
            provider: resolved.name,
            model: resolved.model,
        }))
    }

    fn set_effort(&self, params: SessionSetEffortParams) -> Result<Value, RpcError> {
        let effort = trimmed(params.effort.as_deref()).map(str::to_string);
        let (provider, model) = self.current_model(params.session_id.as_deref());
        if let Some(level) = &effort {
            let supported = ProviderRegistry::load()
                .resolve(non_empty(&provider), non_empty(&model))
                .is_ok_and(|r| r.model_config.supports_reasoning_level(level));
            if !supported {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    format!("unsupported effort for {model}: {level}"),
                ));
            }
        }
        if let Some(live) = self.target(params.session_id.as_deref()) {
            live?.set_effort(effort.clone());
        }
        self.defaults().effort = effort.clone();
        Ok(to_params(&SessionSetEffortResult { effort }))
    }

    async fn submit(&self, id: RpcId, params: TurnSubmitParams) -> Result<Option<Value>, RpcError> {
        if params.text.trim().is_empty() && params.attachments.is_empty() {
            return Err(RpcError::new(ErrorCode::InvalidParams, "text required"));
        }
        let live = self.require_target(params.session_id.as_deref())?;
        if parse_goal_command(&params.text).is_some() {
            side_chat_guard(&live, "/goal")?;
        }
        // 发起方总能看到自己这一轮
        self.hub.set_subscribed(self.client_id, &live.id, true);
        // 模型在准入时固定：排队期间切模型不影响这条输入
        let (provider, model) = live.model();
        let pin = ModelPin { provider, model };
        let input = submitted_input(&params, pin.clone())?;
        let target = live.target();
        let command = TurnCommand {
            text: params.text.clone(),
            kind: InputKind::Prompt,
            attachments: params.attachments.clone(),
            model: Some(pin),
            request: Some(
                Reply {
                    client_id: self.client_id,
                    id,
                }
                .into(),
            ),
            promotion: None,
        };
        match live.queue.route(input, live.busy()) {
            Err(rejection) => Err(rejection_error(rejection)),
            Ok(InputRoute::Start) => {
                live.pump.submit(target, command, CommandPriority::Next);
                Ok(None)
            }
            Ok(InputRoute::Preempt) => {
                live.pump.submit_preempting(target, command);
                Ok(None)
            }
            Ok(InputRoute::Queued(receipt)) => {
                // 准入判定之后泵可能刚好退出，这里补一次唤醒
                live.pump.wake(target);
                Ok(Some(to_params(&TurnSubmitResult {
                    turn_id: receipt.turn_id,
                    stop_reason: "queued".into(),
                    delivery: Some(receipt.delivery.as_str().to_string()),
                    queue_item_id: Some(receipt.pending_input_id),
                    queue_length: Some(receipt.queue_length as u32),
                })))
            }
        }
    }

    /// 编辑最后一条用户输入：打断在跑的一轮，响应在新一轮结束时回。
    fn edit(&self, id: RpcId, params: TurnEditParams) -> Result<(), RpcError> {
        let workspace_mode = match trimmed(params.workspace_mode.as_deref()) {
            None | Some("preserve") => WorkspaceMode::Preserve,
            Some("rewind") => WorkspaceMode::Rewind,
            Some(other) => return Err(invalid_params(format!("unknown workspace_mode: {other}"))),
        };
        let live = self.require_target(params.session_id.as_deref())?;
        side_chat_guard(&live, nocode_protocol::METHOD_TURN_EDIT)?;
        self.hub.set_subscribed(self.client_id, &live.id, true);
        let (provider, model) = live.model();
        let request = TurnRequest {
            reply: Some(Reply {
                client_id: self.client_id,
                id,
            }),
            edit: Some(EditRequest {
                target_message_id: params.target_message_id,
                new_text: params.text.clone(),
                attachments: params.attachments,
                workspace_mode,
            }),
            automation: None,
        };
        let command = TurnCommand {
            text: params.text,
            kind: InputKind::Prompt,
            attachments: Vec::new(),
            model: Some(ModelPin { provider, model }),
            request: Some(request),
            promotion: None,
        };
        live.pump.submit_preempting(live.target(), command);
        Ok(())
    }

    /// 斜杠命令在服务端路由。自定义命令的 shell 展开和 MCP 连接可能很慢，不占读循环。
    fn slash_route(&self, id: RpcId, params: SlashRouteParams) -> Result<(), RpcError> {
        let live = self.target(params.session_id.as_deref()).transpose()?;
        let cwd = self.command_workspace(live.as_ref(), params.workspace.as_deref())?;
        let (provider, model) = self.current_model(params.session_id.as_deref());
        let (mode, effort) = match &live {
            Some(live) => (live.gate.mode(), live.effort()),
            None => {
                let defaults = self.defaults();
                (defaults.mode, defaults.effort.clone())
            }
        };
        let rewind = parse_rewind_command(&params.text);
        // `/rewind` 截断对话、`/fork` 分叉，辅助对话里都不行（同编辑和分叉）
        let changes_history = rewind
            .as_ref()
            .is_some_and(|command| !matches!(command, ParsedRewindCommand::Status));
        if let (Some(live), true) = (&live, changes_history) {
            side_chat_guard(
                live,
                params.text.split_whitespace().next().unwrap_or_default(),
            )?;
        }
        let hub = self.hub.clone();
        let client_id = self.client_id;
        tokio::spawn(async move {
            let result =
                match (&live, rewind) {
                    (Some(live), Some(command)) => run_rewind(&hub, live, command).await,
                    _ => {
                        let mcp = hub.mcp().await.manager_for(&cwd).await;
                        let session_id = live.as_ref().map(|live| live.id.as_str());
                        let mut env = SlashEnv::for_workspace(&cwd, &provider, &model)
                            .with_session(session_id, mode.as_str(), effort, mcp);
                        env.has_attachments = params.has_attachments;
                        let action = slash::route(&params.text, &env).await;
                        apply_slash_action(&hub, action.as_ref()).await;
                        Ok(json!({ "action": action }))
                    }
                };
            hub.respond(client_id, id, result);
        });
        Ok(())
    }

    /// `queue.*` 请求。
    fn queue_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let session_id = |params: &Value| params["session_id"].as_str().map(str::to_string);
        let live = self.require_target(session_id(&params).as_deref())?;
        let queue = &live.queue;
        let store_error = RpcError::internal;
        let result = match method {
            nocode_protocol::METHOD_QUEUE_DELETE_ITEM => {
                let params: QueueItemParams = queue_params(params)?;
                queue.remove(&params.queue_item_id).map_err(store_error)?
            }
            nocode_protocol::METHOD_QUEUE_REORDER_ITEM => {
                let params: QueueReorderItemParams = queue_params(params)?;
                queue
                    .reorder(
                        &params.queue_item_id,
                        params.before_queue_item_id.as_deref(),
                    )
                    .map_err(store_error)?
            }
            nocode_protocol::METHOD_QUEUE_SEND_NOW => {
                let params: QueueItemParams = queue_params(params)?;
                send_queued_now(&live, &params.queue_item_id)?;
                true
            }
            nocode_protocol::METHOD_QUEUE_SET_AUTO_DRAIN => {
                let params: QueueSetAutoDrainParams = queue_params(params)?;
                queue.set_auto_drain(params.auto_drain);
                // 空闲的暂停队列没有在跑的 turn 替它启动队首
                if params.auto_drain {
                    live.pump.wake(live.target());
                }
                true
            }
            other => {
                return Err(RpcError::new(
                    ErrorCode::MethodNotFound,
                    format!("unknown method `{other}`"),
                ))
            }
        };
        Ok(to_params(&QueueOpResult { ok: result }))
    }

    fn interrupt(&self, params: &Value) {
        let id = params["session_id"]
            .as_str()
            .map(str::to_string)
            .or_else(|| self.active_id());
        if let Some(live) = id.and_then(|id| self.hub.live_if_loaded(&id)) {
            self.hub.interrupt(&live);
        }
    }

    /// 读循环里立即处理的请求。未处理时把请求交还调用方。
    fn handle_immediate(&self, req: Request) -> Option<Request> {
        let result = match req.method.as_str() {
            nocode_protocol::METHOD_PERMISSION_RESPONSE => parse::<PermissionResponseParams>(
                req.params.clone(),
                "request_id/decision required",
            )
            .and_then(|params| answered(self.hub.answer_permission(params), "permission")),
            nocode_protocol::METHOD_QUESTION_RESPONSE => {
                parse::<QuestionResponseParams>(req.params.clone(), "request_id required")
                    .and_then(|params| answered(self.hub.answer_question(params), "question"))
            }
            // 重复、迟到的停表请求不算错：多端先到先得
            nocode_protocol::METHOD_QUESTION_SNOOZE => {
                parse::<QuestionSnoozeParams>(req.params.clone(), "request_id required")
                    .map(|params| self.hub.snooze_question(&params.request_id))
                    .map(|snoozed| to_params(&QuestionSnoozeResult { snoozed }))
            }
            nocode_protocol::METHOD_PLAN_RESPONSE => {
                parse::<PlanResponseParams>(req.params.clone(), "request_id/decision required")
                    .and_then(|params| answered(self.hub.answer_plan(params), "plan approval"))
            }
            nocode_protocol::METHOD_INTERRUPT => {
                self.interrupt(&req.params);
                Ok(json!({"ok": true}))
            }
            nocode_protocol::METHOD_TASK_STOP => parse::<nocode_protocol::TaskStopParams>(
                req.params.clone(),
                "session_id/task_id required",
            )
            .and_then(|params| self.hub.stop_task(&params)),
            nocode_protocol::METHOD_BROWSER_PAUSE => {
                Ok(self.hub.browser_control(false))
            }
            nocode_protocol::METHOD_BROWSER_RESUME => {
                Ok(self.hub.browser_control(true))
            }
            _ => return Some(req),
        };
        self.hub.respond(self.client_id, req.id, result);
        None
    }
}

fn rejection_error(rejection: InputRejection) -> RpcError {
    RpcError::new(ErrorCode::InvalidRequest, rejection.message)
        .with_data(json!({"reason_code": rejection.reason_code}))
}

/// 解析 `turn.submit` 的投递参数。
fn submitted_input(
    params: &TurnSubmitParams,
    model: ModelPin,
) -> Result<SubmittedInput<'_>, RpcError> {
    let invalid = |field: &str, value: &str| {
        RpcError::new(
            ErrorCode::InvalidParams,
            format!("invalid {field}: {value}"),
        )
    };
    let mut requested = params
        .delivery
        .as_deref()
        .map(|value| InputDelivery::parse(value).ok_or_else(|| invalid("delivery", value)))
        .transpose()?;
    // 目标命令只能在轮次之间执行，不能当引导插进在跑的一轮
    if parse_goal_command(&params.text).is_some() && requested != Some(InputDelivery::StartNow) {
        requested = Some(InputDelivery::Queue);
    }
    let disposition = params
        .held_queue_disposition
        .as_deref()
        .map(|value| {
            HeldDisposition::parse(value).ok_or_else(|| invalid("held_queue_disposition", value))
        })
        .transpose()?;
    Ok(SubmittedInput {
        text: &params.text,
        requested,
        disposition,
        expected_held_ids: params.expected_held_queue_item_ids.as_deref(),
        model: Some(model),
        attachments: &params.attachments,
    })
}

fn queue_params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string()))
}

/// sendQueuedNow：预约这一项，排到最前并抢占在跑的一轮。
fn send_queued_now(live: &Arc<LiveSession>, id: &str) -> Result<(), RpcError> {
    if live.compacting.load(Ordering::SeqCst) {
        return Err(RpcError::new(ErrorCode::AgentBusy, "compact is running")
            .with_data(json!({"reason_code": "guard.compactOperationLock"})));
    }
    let Some(item) = live.queue.get(id) else {
        return Err(RpcError::new(
            ErrorCode::InvalidRequest,
            format!("v4 sendQueuedNow queue item text unavailable: {id}"),
        ));
    };
    let reservation_id = uuid::Uuid::new_v4().to_string();
    if !live.queue.reserve(id, &reservation_id) {
        return Err(RpcError::new(
            ErrorCode::InvalidRequest,
            format!("v4 sendQueuedNow queue item already reserved: {id}"),
        )
        .with_data(json!({"reason_code": "guard.queueItemReserved"})));
    }
    let command = TurnCommand {
        text: item.text,
        kind: item.kind,
        attachments: item.attachments,
        model: item.model,
        request: None,
        promotion: Some(Promotion {
            input_id: id.to_string(),
            reservation_id,
            auto_drain: false,
        }),
    };
    live.pump.submit_preempting(live.target(), command);
    Ok(())
}

fn invalid_params(message: impl Into<String>) -> RpcError {
    RpcError::new(ErrorCode::InvalidParams, message)
}

/// 辅助对话里不能编辑、重试、分叉和设目标（原版 `SELECTION_SIDE_CHAT_RESTRICTED_COMMANDS`）。
fn side_chat_guard(live: &LiveSession, command: &str) -> Result<(), RpcError> {
    if live.side_chat {
        return Err(RpcError::new(
            ErrorCode::InvalidRequest,
            format!("selection_side_chat does not allow {command}"),
        ));
    }
    Ok(())
}

fn file_rewind_target(session: &Session, message_id: &str) -> Result<FileRewindTarget, RpcError> {
    Ok(FileRewindTarget {
        checkpoint_id: None,
        message_ids: turn_message_ids(session, message_id).map_err(invalid_params)?,
    })
}

/// `/rewind`、`/fork`。截断了活动分支要通知订阅方，分叉出的会话由客户端切过去。
async fn run_rewind(
    hub: &Arc<Hub>,
    live: &Arc<LiveSession>,
    command: ParsedRewindCommand,
) -> Result<Value, RpcError> {
    let agent = hub
        .ensure_agent(live, None)
        .await
        .map_err(RpcError::internal)?;
    let outcome = agent
        .handle
        .run_rewind_command(live.session.clone(), command)
        .await
        .map_err(RpcError::internal)?;
    let text = outcome.response();
    let action = match &outcome {
        RewindOutcome::Status(_) => json!({"kind": "reply", "text": text}),
        RewindOutcome::Rewound(_) => {
            hub.publish_rewound(live, None);
            json!({"kind": "rewound", "text": text})
        }
        RewindOutcome::Forked(forked) => {
            json!({"kind": "forked", "sessionId": forked.session.id, "text": text})
        }
    };
    Ok(json!({ "action": action }))
}

/// 服务端要做的那部分：连接变了要重建工具集，语言要落盘。其余动作由界面执行。
async fn apply_slash_action(hub: &Hub, action: Option<&SlashAction>) {
    match action {
        Some(SlashAction::McpChanged { .. }) => hub.invalidate_agents().await,
        Some(SlashAction::SetLocale { locale }) => {
            let path = nocode_providers::config::config_path();
            if let Err(error) = slash::apply_locale(*locale, &path) {
                tracing::warn!("failed to save ui locale: {error}");
            }
        }
        _ => {}
    }
}

fn parse_or_default<T: DeserializeOwned + Default>(params: Value) -> T {
    serde_json::from_value(params).unwrap_or_default()
}

fn answered(found: bool, what: &str) -> Result<Value, RpcError> {
    if found {
        Ok(json!({"ok": true}))
    } else {
        Err(RpcError::new(
            ErrorCode::InvalidRequest,
            format!("no pending {what} with that id"),
        ))
    }
}

async fn forward(
    mut rx: mpsc::UnboundedReceiver<Envelope>,
    queued: Arc<AtomicUsize>,
    outbound: mpsc::Sender<Envelope>,
) {
    while let Some(env) = rx.recv().await {
        queued.fetch_sub(1, Ordering::SeqCst);
        if outbound.send(env).await.is_err() {
            break;
        }
    }
}

/// 服务一条连接直至入站关闭或被总线踢掉。会话不依附连接，断开后照常运行。
pub(super) async fn serve(
    hub: Arc<Hub>,
    outbound: mpsc::Sender<Envelope>,
    mut inbound: mpsc::Receiver<Envelope>,
) {
    let (client_id, rx, queued) = hub.add_client();
    let mut forwarder = tokio::spawn(forward(rx, queued, outbound));
    let (provider, model) = hub.default_model();
    let mode = if hub.opts.auto_approve {
        CollabMode::Yolo
    } else {
        CollabMode::Build
    };
    let conn = Arc::new(Conn {
        hub: hub.clone(),
        client_id,
        active: StdMutex::new(None),
        defaults: StdMutex::new(Defaults {
            mode,
            provider,
            model,
            effort: None,
        }),
    });

    let (cmd_tx, mut cmd_rx) = mpsc::channel::<Request>(64);
    let worker_conn = conn.clone();
    let mut worker = tokio::spawn(async move {
        while let Some(req) = cmd_rx.recv().await {
            worker_conn.handle(req).await;
        }
    });

    let mut kicked = false;
    loop {
        tokio::select! {
            env = inbound.recv() => match env {
                Some(Envelope::Request(req)) => {
                    if let Some(req) = conn.handle_immediate(req) {
                        if cmd_tx.send(req).await.is_err() {
                            break;
                        }
                    }
                }
                Some(Envelope::Notification(notif)) => {
                    if notif.method == nocode_protocol::METHOD_INTERRUPT {
                        conn.interrupt(&notif.params);
                    }
                }
                Some(Envelope::Response(_)) => {}
                None => break,
            },
            _ = &mut worker => break,
            // 对端写不动了，或积压超限被总线踢掉
            _ = &mut forwarder => {
                kicked = true;
                break;
            }
        }
    }
    drop(cmd_tx);
    worker.abort();
    hub.remove_client(client_id);
    if !kicked {
        let _ = tokio::time::timeout(DRAIN_TIMEOUT, forwarder).await;
    }
}
