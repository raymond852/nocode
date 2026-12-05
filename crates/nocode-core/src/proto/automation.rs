//! 定时任务开轮（原版 Host 侧的 `dispatchCronRun`）。
//!
//! 调度器认领到期任务后经 [`AutomationTurnHost`] 开轮：在任务的工作区新建会话（会话内创建的
//! 任务投递回原会话），把 prompt 作为一条带任务 id 的命令排进会话的泵。会话忙时排在在跑的一轮
//! 之后、队列之前，任务身份不会丢。结局由这条命令收尾时直接报告，不靠总线事件按会话 id 去对。

use std::path::Path;
use std::sync::{Arc, Weak};

use nocode_providers::ProviderRegistry;
use tokio::sync::oneshot;

use super::hub::{
    agent_build_error, non_empty, Hub, TurnRequest, HUB_CLOSED, OUTCOME_COMPLETED,
    OUTCOME_INTERRUPTED,
};
use crate::automation::scheduler::{
    AutomationTurnHost, StartedTurn, TurnEnd, TurnOutcome, TurnRequest as AutomationRequest,
    TurnStartError,
};
use crate::automation::{AutomationError, ModelSelection};
use crate::input_queue::{CommandPriority, InputKind, ModelPin, TurnCommand};
use crate::CollabMode;

/// 定时任务派发的一轮：输入带上任务 id，命令收尾时报告结局。
pub(super) struct AutomationTurn {
    pub automation_id: String,
    ended: oneshot::Sender<TurnEnd>,
}

impl AutomationTurn {
    /// `outcome` 是总线的 turn 结局（completed / failed / interrupted）。
    pub(super) fn finish(self, outcome: &str, error: Option<String>) {
        let outcome = match outcome {
            OUTCOME_COMPLETED => TurnOutcome::Succeeded,
            OUTCOME_INTERRUPTED => TurnOutcome::Stopped,
            _ => TurnOutcome::Failed,
        };
        // 调度器已经关机时没人在等
        let _ = self.ended.send(TurnEnd { outcome, error });
    }
}

/// 总线一侧的开轮入口。持弱引用：调度器不该延长总线的生命周期。
pub(super) struct HubTurnHost {
    pub hub: Weak<Hub>,
}

impl HubTurnHost {
    fn hub(&self) -> Result<Arc<Hub>, TurnStartError> {
        self.hub
            .upgrade()
            .ok_or_else(|| TurnStartError::transient(HUB_CLOSED))
    }
}

#[async_trait::async_trait]
impl AutomationTurnHost for HubTurnHost {
    // 全程同步：返回之前要么已经排进泵，要么什么都没做，被 drop 也不会开出半轮
    async fn start_turn(&self, request: AutomationRequest) -> Result<StartedTurn, TurnStartError> {
        start_turn(&self.hub()?, request)
    }

    /// 没有按工作区的首选模型，跟随总线默认模型；固定到 run 台账后重试不再解析。
    async fn resolve_model_selection(
        &self,
        _workspace_path: &str,
        selection: Option<ModelSelection>,
    ) -> Result<Option<ModelSelection>, TurnStartError> {
        match selection {
            Some(selection) => {
                ProviderRegistry::load()
                    .resolve(Some(&selection.provider_id), Some(&selection.model_id))
                    .map_err(|error| {
                        let unavailable = AutomationError::ModelSelectionUnavailable;
                        TurnStartError::transient(format!("{unavailable}: {error}"))
                    })?;
                Ok(Some(selection))
            }
            None => match self.hub()?.default_model() {
                (provider, _) if provider.is_empty() => Err(TurnStartError::transient(
                    agent_build_error(anyhow::anyhow!("missing api key")),
                )),
                (provider, model) => Ok(Some(ModelSelection::new(provider, model))),
            },
        }
    }
}

fn default_mode(hub: &Hub) -> CollabMode {
    if hub.opts.auto_approve {
        CollabMode::Yolo
    } else {
        CollabMode::Build
    }
}

fn start_turn(hub: &Arc<Hub>, request: AutomationRequest) -> Result<StartedTurn, TurnStartError> {
    let selection = request.model_selection.as_ref();
    let live = match request.session_id.as_deref().and_then(non_empty) {
        // 绑定的会话沿用它自己的工作区和权限模式
        Some(id) => hub.load_session(id, default_mode(hub)).map_err(|error| {
            TurnStartError::permanent(format!("bound session unavailable: {}", error.message))
        })?,
        None => {
            let requested = &request.workspace_path;
            if !Path::new(requested).is_dir() {
                return Err(TurnStartError::transient(format!(
                    "workspace not found: {requested}"
                )));
            }
            let workspace = hub.resolve_workspace(requested).ok_or_else(|| {
                TurnStartError::transient(format!("workspace not allowed: {requested}"))
            })?;
            let mode = match request.mode.as_deref().and_then(non_empty) {
                Some(mode) => mode
                    .parse::<CollabMode>()
                    .map_err(TurnStartError::permanent)?,
                None => default_mode(hub),
            };
            let (provider, model) = match selection {
                Some(selection) => (selection.provider_id.clone(), selection.model_id.clone()),
                None => hub.default_model(),
            };
            // 先解析后建会话：缺配置时不留下空会话
            let resolved = ProviderRegistry::load()
                .resolve(non_empty(&provider), non_empty(&model))
                .map_err(|error| {
                    TurnStartError::transient(agent_build_error(anyhow::anyhow!("{error}")))
                })?;
            let effort = selection
                .and_then(|selection| selection.options.as_ref())
                .and_then(|options| options.reasoning_level.clone());
            hub.create_session(workspace, mode, resolved.name, resolved.model, effort)
        }
    };
    // 这一轮固定用任务选的模型；跟随默认时就是会话当前的模型
    let (provider, model) = match selection {
        Some(selection) => (selection.provider_id.clone(), selection.model_id.clone()),
        None => live.model(),
    };
    let (ended, receiver) = oneshot::channel();
    let command = TurnCommand {
        text: request.prompt,
        kind: InputKind::Prompt,
        attachments: Vec::new(),
        model: Some(ModelPin { provider, model }),
        request: Some(TurnRequest {
            reply: None,
            edit: None,
            automation: Some(AutomationTurn {
                automation_id: request.automation_id,
                ended,
            }),
        }),
        promotion: None,
    };
    live.pump
        .submit(live.target(), command, CommandPriority::Next);
    Ok(StartedTurn {
        session_id: live.id.clone(),
        ended: receiver,
    })
}
