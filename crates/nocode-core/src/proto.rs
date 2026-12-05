//! 传输无关的协议服务器核心。
//!
//! 会话总线 [`SessionHub`]：会话在服务端运行，不依附连接。Web 的每条 WebSocket（桌面端经
//! IPC 桥接）都只是总线的一个客户端，所以同一进程可以并发跑多个会话，
//! 刷新页面后重新订阅就能接上在飞 turn，侧栏状态和系统通知也不必靠前端转述。
//!
//! 权限 / 提问 / 计划审批经通知协商，任一端都可以回答。`interrupt` 打断指定会话。
//! 协作模式、会话放行、模型与思考强度都按会话隔离（每会话一条 gate 链、一个 agent）；
//! `turn.started` 附当前 mode 与本 turn 的 provider/model，`turn.completed` 透传 usage。

mod automation;
mod conn;
mod gate;
mod hub;
mod notify;
mod tasks;
mod transcript;

use std::sync::Arc;

use nocode_protocol::{Envelope, PlanResponseParams, Question, QuestionResponseParams};
use tokio::sync::{broadcast, mpsc};

use crate::automation::scheduler::AutomationTurnHost;
use crate::automation::service::AutomationService;
use hub::Hub;

pub use hub::{HubEvent, HubOptions};
pub use transcript::read_transcript;

/// 会话总线句柄。
#[derive(Clone)]
pub struct SessionHub {
    inner: Arc<Hub>,
}

impl SessionHub {
    pub fn new(options: HubOptions) -> anyhow::Result<Self> {
        Ok(Self {
            inner: Hub::new(options)?,
        })
    }

    /// 服务一条共享连接（WebSocket）：连接断开时会话继续运行，返回时出站已排空。
    pub async fn serve_client(
        &self,
        outbound: mpsc::Sender<Envelope>,
        inbound: mpsc::Receiver<Envelope>,
    ) {
        conn::serve(self.inner.clone(), outbound, inbound).await;
    }

    /// 进程内事件：状态变化、需要用户处理的请求、turn 结束。
    pub fn subscribe_events(&self) -> broadcast::Receiver<HubEvent> {
        self.inner.subscribe_events()
    }

    /// 内存中各会话的状态（idle | running | waiting）。
    pub fn session_statuses(&self) -> Vec<(String, String)> {
        self.inner.statuses()
    }

    /// 广播 `session.title_updated` 给看着这个会话的连接和侧栏。
    pub fn notify_title(&self, session_id: &str, update: &nocode_protocol::SessionTitleUpdated) {
        self.inner.notify_title(session_id, update);
    }

    /// 打断并卸载会话。删除会话文件前调用，避免 turn 收尾时把文件写回来。
    pub async fn stop_session(&self, session_id: &str) {
        self.inner.forget_session(session_id).await;
    }

    /// MCP 配置变更后调用：缓存的连接与 agent 作废，下一轮重建。
    pub async fn invalidate_mcp(&self) {
        self.inner.invalidate_agents().await;
    }

    /// 工作区里每个 MCP server 的实时状态，含其它配置文件声明的。第一次查询会建立连接。
    pub async fn mcp_status(&self, cwd: &std::path::Path) -> crate::mcp::McpStatusMap {
        self.inner.mcp().await.manager_for(cwd).await.status()
    }

    /// 设置页「刷新」：现读配置，新声明的 server 连上、删掉的释放，连接已断的原地重连。
    pub async fn mcp_refresh(&self, cwd: &std::path::Path) -> crate::mcp::McpStatusMap {
        let connections = self.inner.mcp().await;
        let manager = connections.manager_for(cwd).await;
        manager.configure(&connections.load_config(cwd));
        manager.connect_configured().await;
        for name in manager.server_names() {
            manager.revalidate_server(&name).await;
        }
        manager.status()
    }

    /// 批准或撤销项目声明的 MCP server。`digest` 是用户看到的那份审阅摘要，声明变过就拒绝。
    /// 决定只在连接准入时生效，所以之后整体重连。
    pub async fn mcp_decide_trust(
        &self,
        cwd: &std::path::Path,
        name: &str,
        digest: &str,
        trusted: bool,
    ) -> Result<(), String> {
        self.inner
            .mcp()
            .await
            .decide_trust(cwd, name, digest, trusted)
            .await?;
        self.inner.invalidate_agents().await;
        Ok(())
    }

    /// 定时任务调度器开轮的入口：新建或取绑定的会话，带任务 id 发出 prompt。
    pub fn automation_host(&self) -> Arc<dyn AutomationTurnHost> {
        Arc::new(automation::HubTurnHost {
            hub: Arc::downgrade(&self.inner),
        })
    }

    /// 启用 Cron 工具：之后新建的 agent 都带上它们。只能设置一次，应在服务开始接连接之前。
    pub fn set_automation(&self, service: AutomationService) {
        self.inner.set_automation(service);
    }

    /// 向用户提问（AskUserQuestion）。`None` = 超时、turn 被取消或会话不在内存。
    pub async fn ask_question(
        &self,
        session_id: &str,
        questions: Vec<Question>,
        timeout_ms: Option<u64>,
    ) -> Option<QuestionResponseParams> {
        self.inner
            .ask_question(session_id, questions, timeout_ms)
            .await
    }

    /// 「提问自动继续」开关变了：关掉时挂起的提问一律停表，打开只管之后的提问。
    /// 返回停了表的个数。
    pub fn set_question_auto_continue(&self, enabled: bool) -> usize {
        self.inner.set_question_auto_continue(enabled)
    }

    /// 请用户审批计划（ExitPlanMode）。批准时会话切到用户选的模式。
    pub async fn ask_plan_approval(
        &self,
        session_id: &str,
        plan: String,
        plan_path: Option<String>,
    ) -> Option<PlanResponseParams> {
        self.inner
            .ask_plan_approval(session_id, plan, plan_path)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::AgentOptions;
    use crate::Session;
    use nocode_protocol::{ErrorCode, RpcError, RpcId};
    use serde_json::json;

    use crate::test_env::LOCK as ENV_LOCK;

    fn spawn_serve(opts: AgentOptions) -> (mpsc::Sender<Envelope>, mpsc::Receiver<Envelope>) {
        let (outbound_tx, outbound_rx) = mpsc::channel::<Envelope>(64);
        let (inbound_tx, inbound_rx) = mpsc::channel::<Envelope>(64);
        let hub = SessionHub::new(HubOptions { browser: None,
            agent: opts,
            workspaces: Arc::default(),
        })
        .unwrap();
        tokio::spawn(async move { hub.serve_client(outbound_tx, inbound_rx).await });
        (inbound_tx, outbound_rx)
    }

    async fn request(
        inbound: &mpsc::Sender<Envelope>,
        outbound: &mut mpsc::Receiver<Envelope>,
        id: i64,
        method: &str,
        params: serde_json::Value,
    ) -> (RpcId, Result<serde_json::Value, RpcError>) {
        inbound
            .send(Envelope::request(RpcId::Number(id), method, params))
            .await
            .unwrap();
        // 只取 Response（跳过可能的通知）
        for _ in 0..20 {
            let env = tokio::time::timeout(std::time::Duration::from_secs(5), outbound.recv())
                .await
                .expect("response within 5s")
                .expect("serve alive");
            if let Envelope::Response(resp) = env {
                assert_eq!(resp.id, RpcId::Number(id), "response id mismatch");
                let result = match resp.error {
                    Some(e) => Err(e),
                    None => Ok(resp.result.unwrap_or(json!({}))),
                };
                return (resp.id, result);
            }
        }
        panic!("no response for id {id}");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
    async fn set_mode_models_and_set_model_flow() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("NOCODE_DATA_DIR", home.path());
        // 写入 config.toml：让 ollama provider 进入 available()（has_key 需 entry.api_key）
        std::fs::write(
            home.path().join("config.toml"),
            "[providers.ollama]\napi_key = \"test\"\nmodel = \"test-model\"\n",
        )
        .unwrap();
        let opts = AgentOptions {
            cwd: Some("/tmp".into()),
            provider: Some("ollama".into()),
            model: Some("test-model".into()),
            auto_approve: false,
            workspaces: Vec::new(),
        };
        let (inbound, mut outbound) = spawn_serve(opts);

        // session.set_mode：合法值回显
        let (_, r) = request(
            &inbound,
            &mut outbound,
            1,
            "session.set_mode",
            json!({"mode": "plan"}),
        )
        .await;
        let r = r.expect("set_mode ok");
        assert_eq!(r["mode"], "plan");

        // session.set_mode：非法值报错
        let (_, r) = request(
            &inbound,
            &mut outbound,
            2,
            "session.set_mode",
            json!({"mode": "bogus"}),
        )
        .await;
        assert!(r.is_err(), "bogus mode should be rejected");

        // models.list：含 ollama（无需 API key），且当前项被标记
        let (_, r) = request(&inbound, &mut outbound, 3, "models.list", json!({})).await;
        let r = r.expect("models.list ok");
        let models = r["models"].as_array().expect("models array");
        assert!(
            models.iter().any(|m| m["provider"] == "ollama"
                && m["model"] == "test-model"
                && m["current"] == true),
            "current (ollama, test-model) should be marked: {r}"
        );

        // session.set_model：切 provider + model
        let (_, r) = request(
            &inbound,
            &mut outbound,
            4,
            "session.set_model",
            json!({"provider": "ollama", "model": "other-model"}),
        )
        .await;
        let r = r.expect("set_model ok");
        assert_eq!(r["provider"], "ollama");
        assert_eq!(r["model"], "other-model");

        // models.list：current 跟随切换
        let (_, r) = request(&inbound, &mut outbound, 5, "models.list", json!({})).await;
        let r = r.expect("models.list ok");
        assert!(
            r["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["current"] == true && m["model"] == "other-model"),
            "current should follow set_model: {r}"
        );

        // session.set_model：未知 provider 报错
        let (_, r) = request(
            &inbound,
            &mut outbound,
            6,
            "session.set_model",
            json!({"provider": "no-such-provider"}),
        )
        .await;
        assert!(r.is_err(), "unknown provider should be rejected");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
    async fn queue_requests_and_delivery_validation() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("NOCODE_DATA_DIR", home.path());
        std::fs::write(
            home.path().join("config.toml"),
            "[providers.ollama]\napi_key = \"test\"\nmodel = \"test-model\"\n",
        )
        .unwrap();
        let opts = AgentOptions {
            cwd: Some("/tmp".into()),
            provider: Some("ollama".into()),
            model: Some("test-model".into()),
            auto_approve: false,
            workspaces: Vec::new(),
        };
        let (inbound, mut outbound) = spawn_serve(opts);

        let (_, r) = request(
            &inbound,
            &mut outbound,
            1,
            "queue.delete_item",
            json!({"queue_item_id": "missing"}),
        )
        .await;
        assert_eq!(r.unwrap_err().code, i64::from(ErrorCode::SessionNotFound));

        let (_, r) = request(&inbound, &mut outbound, 2, "session.new", json!({})).await;
        r.expect("session.new ok");

        let (_, r) = request(
            &inbound,
            &mut outbound,
            6,
            "queue.set_auto_drain",
            json!({"auto_drain": false}),
        )
        .await;
        assert_eq!(r.unwrap()["ok"], true);

        // 未命中不算错误：客户端靠 ok 回滚乐观更新
        for (id, method, params) in [
            (8, "queue.delete_item", json!({"queue_item_id": "missing"})),
            (
                10,
                "queue.reorder_item",
                json!({"queue_item_id": "missing"}),
            ),
        ] {
            let (_, r) = request(&inbound, &mut outbound, id, method, params).await;
            assert_eq!(r.unwrap()["ok"], false, "{method}");
        }

        let (_, r) = request(
            &inbound,
            &mut outbound,
            12,
            "queue.send_now",
            json!({"queue_item_id": "missing"}),
        )
        .await;
        assert_eq!(
            r.unwrap_err().message,
            "v4 sendQueuedNow queue item text unavailable: missing"
        );

        let (_, r) = request(
            &inbound,
            &mut outbound,
            13,
            "turn.submit",
            json!({"text": "x", "delivery": "soon"}),
        )
        .await;
        let error = r.unwrap_err();
        assert_eq!(error.code, i64::from(ErrorCode::InvalidParams));
        assert_eq!(error.message, "invalid delivery: soon");

        let (_, r) = request(
            &inbound,
            &mut outbound,
            14,
            "turn.submit",
            json!({"text": "x", "held_queue_disposition": "maybe"}),
        )
        .await;
        assert_eq!(r.unwrap_err().code, i64::from(ErrorCode::InvalidParams));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // ENV_LOCK 故意跨 await 串行化
    async fn the_session_keeps_its_mode_and_model() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("NOCODE_DATA_DIR", home.path());
        std::fs::write(
            home.path().join("config.toml"),
            "[providers.ollama]\napi_key = \"test\"\nmodel = \"test-model\"\n",
        )
        .unwrap();
        let options = || AgentOptions {
            cwd: Some("/tmp".into()),
            provider: Some("ollama".into()),
            model: Some("test-model".into()),
            auto_approve: false,
            workspaces: Vec::new(),
        };

        let (inbound, mut outbound) = spawn_serve(options());
        let (_, r) = request(&inbound, &mut outbound, 1, "session.new", json!({})).await;
        let session_id = r.expect("session.new ok")["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let (_, r) = request(
            &inbound,
            &mut outbound,
            2,
            "session.set_mode",
            json!({"mode": "plan"}),
        )
        .await;
        assert!(r.is_ok());
        let params = json!({"provider": "ollama", "model": "other-model"});
        let (_, r) = request(&inbound, &mut outbound, 3, "session.set_model", params).await;
        assert!(r.is_ok());

        let saved = Session::load(&session_id).unwrap();
        assert_eq!(saved.mode.as_deref(), Some("plan"));
        assert_eq!(saved.model.as_deref(), Some("other-model"));
    }
}
