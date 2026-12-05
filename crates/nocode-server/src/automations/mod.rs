//! 定时任务：按 cron 或自定义重复规则发送指令（原版 Automations）。
//!
//! 存储、计划和调度都在 `nocode_core::automation`，库结构与原版一致的 `tasks-index.sqlite`。
//! 这里只把调度器接到会话总线上，并为设置页提供 REST 接口。
//!
//! 不移植：模板（来自云端 Client Scenes）、闲时任务（依赖云端算力）、机器人回推、远程主机。

mod api;

use std::sync::Arc;

use nocode_core::automation::scheduler::{AutomationScheduler, SchedulerConfig};
use nocode_core::automation::service::AutomationService;
use nocode_core::automation::store::AutomationStore;
use nocode_core::automation::AutomationError;
use nocode_core::proto::SessionHub;

pub use api::routes;

pub struct Automations {
    service: AutomationService,
    scheduler: AutomationScheduler,
}

impl Automations {
    /// 打开任务库并启动调度循环；会话里的 agent 从此带上 Cron 工具。
    pub fn start(hub: &SessionHub) -> Result<Self, AutomationError> {
        let store = Arc::new(AutomationStore::open_default()?);
        let scheduler = AutomationScheduler::spawn(
            store.clone(),
            hub.automation_host(),
            SchedulerConfig::default(),
        );
        let service = AutomationService::new(store).with_dispatcher(Arc::new(scheduler.clone()));
        hub.set_automation(service.clone());
        Ok(Self { service, scheduler })
    }

    /// 停止调度，在途的派发按调度器的规则收口。
    pub async fn shutdown(&self) {
        self.scheduler.shutdown().await;
    }
}
