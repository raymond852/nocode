//! Axum HTTP/WS 服务器：内嵌 Web UI + JSON-RPC WebSocket。
//!
//! 协议与 `nocode serve`（stdio）完全一致（`nocode-core::proto`），
//! 只是传输换成 WebSocket 文本帧。对齐原版 `packages/server/src/http.ts`
//! 的关键行为：server-info、静态 SPA 托管、可选 token 鉴权
//! （Bearer / `?token=` / cookie）。
//!
//! [`Server`] 只负责把 Router 建好，本身不监听端口：桌面壳用 [`Server::connect`]
//! 和 [`Server::http_request`] 走进程内 IPC；[`Server::listen`] 留给集成测试
//! 和桌面调试模式。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::Router;
use nocode_core::proto::{HubOptions, SessionHub};
use nocode_core::runtime::AgentOptions;

mod assets;
mod automations;
pub mod browser_gateway;
mod capabilities;
mod data_dir;
mod editors;
mod gen_ui;
mod git;
mod personalization;
mod projects;
mod session_meta;
mod sessions;
mod settings;
mod terminal;
mod terminal_profile;
mod workspace_fs;
mod workspace_watch;
mod ws;

pub use nocode_core::proto::HubEvent;
pub use sessions::session_title;

pub struct ServerOptions {
    pub agent: AgentOptions,
    /// `start` 便捷入口的监听端口（0 = 随机）；`Server::start` 本身不监听，忽略此值。
    pub port: u16,
    /// `NOCODE_SERVER_TOKEN` 对应的鉴权 token；None = 不鉴权。
    pub token: Option<String>,
    /// 允许的项目目录；第一个是默认主工作区。空 = 用 agent.cwd / 进程 cwd。
    pub workspaces: Vec<String>,
    /// 浏览器操作管理器（Chrome 扩展桥接）；Some 时开 gateway 并下发浏览器工具。
    pub browser: Option<Arc<nocode_tools::browser::BrowserManager>>,
}

pub struct RunningServer {
    pub addr: SocketAddr,
    /// 会话总线：桌面壳订阅事件做系统通知，退出前询问在飞 turn。
    pub hub: SessionHub,
    shutdown: tokio::sync::oneshot::Sender<()>,
}

impl RunningServer {
    pub fn shutdown(self) {
        let _ = self.shutdown.send(());
    }
}

/// 建好但未监听的服务器。所有状态都在进程内，`listen` 只是可选的传输出口。
pub struct Server {
    app: Router,
    state: AppState,
    /// 会话总线：桌面壳订阅事件做系统通知，退出前询问在飞 turn。
    pub hub: SessionHub,
    /// 浏览器管理器：桌面壳订阅事件弹暂停浮窗（原生路线）。
    pub browser: Option<Arc<nocode_tools::browser::BrowserManager>>,
    scheduler: Option<Arc<automations::Automations>>,
}

/// 进程内 RPC 客户端：语义与一条 WebSocket 连接相同。
///
/// `inbound` 收 JSON-RPC 请求，`outbound` 出发响应和通知；`terminal_input`
/// 是终端字节流（4 字节大端 id + 负载），`binary` 是终端输出。
pub struct InProcessClient {
    pub inbound: tokio::sync::mpsc::Sender<nocode_protocol::Envelope>,
    pub terminal_input: tokio::sync::mpsc::Sender<Vec<u8>>,
    pub outbound: tokio::sync::mpsc::Receiver<nocode_protocol::Envelope>,
    pub binary: tokio::sync::mpsc::Receiver<Vec<u8>>,
}

/// 进程内 HTTP 响应（桌面 IPC 桥用）。
pub struct HttpResult {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// 建好非项目任务共用的工作目录（原版 getConversationWorkspaceDir）。UI 可以没有项目，
/// 但 agent 必须有真实 cwd；进程 cwd 不能用，从 Finder 启动时它是 `/`。
fn prepare_conversation_workspace() -> anyhow::Result<String> {
    let dir = nocode_providers::config::data_dir()
        .join("workspace")
        .join("default");
    std::fs::create_dir_all(&dir)
        .map_err(|error| anyhow::anyhow!("create {}: {error}", dir.display()))?;
    Ok(dir
        .canonicalize()
        .unwrap_or(dir)
        .to_string_lossy()
        .to_string())
}

impl Server {
    /// 建好 Router 与会话总线，但不绑定任何端口。
    pub async fn start(opts: ServerOptions) -> anyhow::Result<Self> {
        // 加密存储里的 provider Key 要能被 ProviderRegistry 读到
        nocode_core::credentials::install_provider_secret_resolver();
        // config.toml 可能存过明文 Key，权限收紧到 0600
        nocode_core::config::tighten_private_permissions(&nocode_providers::config::config_path());
        // 内置技能（skill-creator）随程序更新，设置页「新建技能」靠它
        let skills_root = nocode_providers::config::data_dir().join("skills");
        if let Err(error) = nocode_core::skills::install_builtin_skills(&skills_root) {
            tracing::warn!("skills: cannot install built-in skills: {error}");
        }
        let token = opts.token.clone();
        // 对外统一 canonical 路径（macOS /var → /private/var 等），与会话元数据一致
        let canonical_workspaces: Vec<String> = opts
            .workspaces
            .iter()
            .filter_map(|w| {
                let p = std::path::PathBuf::from(w);
                if !p.is_dir() {
                    return None;
                }
                Some(p.canonicalize().unwrap_or(p).to_string_lossy().to_string())
            })
            .collect();
        let default_workspace = canonical_workspaces.first().cloned();
        let conversation_workspace = prepare_conversation_workspace()?;
        // W1：user 项目（projects.json）并入运行时白名单 —— 重启后仍在
        let startup_workspaces = canonical_workspaces.clone();
        let mut live_workspaces = canonical_workspaces;
        for p in projects::load_user() {
            if !live_workspaces.contains(&p) && std::path::PathBuf::from(&p).is_dir() {
                live_workspaces.push(p);
            }
        }
        if !live_workspaces.contains(&conversation_workspace) {
            live_workspaces.push(conversation_workspace.clone());
        }
        let workspaces = Arc::new(std::sync::RwLock::new(live_workspaces));

        // 总线的工作区白名单 = 运行时白名单，项目增删后立即生效
        let mut agent_opts = opts.agent.clone();
        agent_opts.workspaces = Vec::new();
        if agent_opts.cwd.is_none() {
            agent_opts.cwd = Some(
                default_workspace
                    .clone()
                    .unwrap_or_else(|| conversation_workspace.clone()),
            );
        }
        let hub = SessionHub::new(HubOptions {
            agent: agent_opts.clone(),
            workspaces: workspaces.clone(),
            browser: opts.browser.clone(),
        })?;
        sessions::spawn_unread_tracker(&hub);
        sessions::spawn_title_relay(&hub);
        let automations = match automations::Automations::start(&hub) {
            Ok(automations) => Some(Arc::new(automations)),
            Err(error) => {
                tracing::error!(%error, "scheduled tasks unavailable");
                None
            }
        };
        let scheduler = automations.clone();
        let agent_opts = Arc::new(agent_opts);
        let state = AppState {
            agent_opts,
            token,
            default_workspace,
            startup_workspaces,
            conversation_workspace,
            workspaces,
            hub: hub.clone(),
            browser: opts.browser.clone(),
            terminals: Arc::default(),
            watchers: Arc::default(),
            automations,
        };

        // 浏览器 gateway：扩展路线才开（原生路线不经 WS，桌面壳直接拿 manager）
        if nocode_core::config::browser_config().backend
            == nocode_tools::browser::BrowserBackend::Extension
        {
            if let Some(manager) = opts.browser.clone() {
                browser_gateway::spawn_gateway(manager, browser_gateway::gateway_port());
            }
        }

        let app = Router::new()
            .route("/api/server-info", get(server_info))            .route("/api/sessions", get(sessions::sessions))
            .route("/api/sessions/search", get(sessions::session_search))
            .route(
                "/api/sessions/{id}",
                axum::routing::patch(sessions::session_patch).delete(sessions::session_delete),
            )
            .route("/api/sessions/{id}/paths", get(sessions::session_paths))
            .route(
                "/api/subagents/transcript",
                get(sessions::subagent_transcript),
            )
            .route(
                "/api/projects",
                get(projects::list)
                    .post(projects::add)
                    .delete(projects::remove),
            )
            .route("/api/projects/children", get(projects::children))
            .route("/api/workspace/files", get(workspace_fs::files))
            .route("/api/workspace/file", get(workspace_fs::file))
            .route("/api/workspace/tree", get(workspace_fs::tree))
            .route(
                "/api/workspace/attach",
                post(workspace_fs::attach)
                    .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024)),
            )
            .route("/api/editors", get(editors::list))
            .route("/api/editors/open", post(editors::open))
            .route("/api/editors/apps", get(editors::apps))
            .route("/api/editors/open-with", post(editors::open_with))
            .route("/api/git/status", get(git::status))
            .route("/api/git/diff", get(git::diff))
            .route("/api/git/compare", get(git::compare))
            .route("/api/git/stage", post(git::stage))
            .route("/api/git/unstage", post(git::unstage))
            .route("/api/git/discard", post(git::discard))
            .route("/api/git/commit", post(git::commit))
            .route("/api/git/push", post(git::push))
            .route("/api/git/branches", get(git::branches))
            .route("/api/git/checkout", post(git::checkout))
            .route("/api/git/commit-message", post(git::commit_message))
            .route(
                "/api/settings/provider",
                get(settings::settings_provider).post(settings::save_provider),
            )
            .route(
                "/api/settings/provider/test",
                post(settings::test_provider_model),
            )
            .route(
                "/api/capabilities/mcp",
                get(capabilities::mcp::list).post(capabilities::mcp::change),
            )
            .route(
                "/api/capabilities/mcp/status",
                get(capabilities::mcp::status),
            )
            .route(
                "/api/capabilities/mcp/trust",
                post(capabilities::mcp::trust),
            )
            .route(
                "/api/capabilities/skills",
                get(capabilities::skills::list).post(capabilities::skills::change),
            )
            .route(
                "/api/capabilities/import",
                get(capabilities::import::detect).post(capabilities::import::import),
            )
            .route(
                "/api/capabilities/memories",
                get(capabilities::memories::list).put(capabilities::memories::set_enabled),
            )
            .route(
                "/api/settings/agents-md",
                get(personalization::agents_md_get).put(personalization::agents_md_put),
            )
            .route(
                "/api/settings/commands",
                get(personalization::commands_list).put(personalization::commands_save),
            )
            .route(
                "/api/settings/commands/{name}",
                delete(personalization::commands_delete),
            )
            .route(
                "/api/settings/subagents",
                get(personalization::subagents_list).put(personalization::subagents_save),
            )
            .route(
                "/api/settings/subagents/enabled",
                put(personalization::subagents_set_enabled),
            )
            .route(
                "/api/settings/subagents/{name}",
                delete(personalization::subagents_delete),
            )
            .route("/api/settings/providers", get(settings::settings_providers))
            .route("/api/settings/presets", get(settings::settings_presets))
            .route(
                "/api/settings/tool-search",
                get(settings::settings_tool_search).post(settings::save_tool_search),
            )
            .route(
                "/api/settings/question-auto-continue",
                get(settings::settings_question_auto_continue)
                    .post(settings::save_question_auto_continue),
            )
            .route(
                "/api/settings/terminal",
                get(settings::settings_terminal).post(settings::save_terminal),
            )
            .route(
                "/api/settings/data-dir",
                get(data_dir::settings_data_dir).post(data_dir::save_data_dir),
            )
            .route(
                "/api/settings/network",
                get(settings::settings_network).post(settings::save_network),
            )
            .route(
                "/api/settings/browser",
                get(settings::settings_browser).post(settings::save_browser),
            )
            .route("/api/browser/status", get(browser_gateway::status))
            .route("/api/browser/token", post(browser_gateway::token_rotate))
            .route("/api/browser/extension.zip", get(browser_gateway::extension_zip))
            .route(
                "/api/settings/default",
                post(settings::set_default_provider),
            )
            .route(
                "/api/settings/providers/{name}",
                delete(settings::delete_provider),
            )
            .merge(automations::routes())
            .merge(gen_ui::routes())
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                auth_middleware,
            ))
            // 注意：axum 的 layer 只包住此前注册的路由。/ws 在这里注册 = 不走
            // auth_middleware，它自己在 ws_upgrade 里做 origin + token 双检；
            // fallback 静态文件有意公开。**之后新增的受保护路由必须加在
            // .layer(...) 之前**，否则会静默裸奔。
            .route("/ws", get(ws::ws_upgrade))
            .fallback(get(assets::static_files))
            .with_state(state.clone());

        Ok(Self {
            app,
            state,
            hub,
            browser: opts.browser.clone(),
            scheduler,
        })
    }

    /// 绑定回环端口并提供 HTTP/WS 服务：集成测试与桌面调试模式用。
    pub async fn listen(&self, port: u16) -> anyhow::Result<RunningServer> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let bound = listener.local_addr()?;
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let app = self.app.clone();
        let scheduler = self.scheduler.clone();

        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
                .ok();
            if let Some(automations) = scheduler {
                automations.shutdown().await;
            }
        });

        Ok(RunningServer {
            addr: bound,
            hub: self.hub.clone(),
            shutdown: shutdown_tx,
        })
    }

    /// 进程内执行一次请求，语义与打到回环端口完全相同。
    pub async fn dispatch(&self, request: axum::extract::Request) -> Response {
        use tower::ServiceExt;
        match self.app.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        }
    }

    /// 进程内 HTTP 请求（桌面 IPC 桥托管 `/api/*` 用）。
    ///
    /// 配了 token 时自动带上 Bearer：调用方是本进程的可信 UI，不是外部客户端。
    pub async fn http_request(
        &self,
        method: &str,
        path: &str,
        mut headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> anyhow::Result<HttpResult> {
        if let Some(token) = &self.state.token {
            if !headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            {
                headers.push(("authorization".to_string(), format!("Bearer {token}")));
            }
        }
        let method = axum::http::Method::from_bytes(method.as_bytes())?;
        let mut builder = axum::http::Request::builder().method(method).uri(path);
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        let request = builder.body(axum::body::Body::from(body))?;
        let response = self.dispatch(request).await;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.to_string(), value.to_string()))
            })
            .collect();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024 * 1024).await?;
        Ok(HttpResult {
            status,
            headers,
            body: body.to_vec(),
        })
    }

    /// 进程内调用 JSON API（桌面壳的原生命令用）。
    pub async fn api_json(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> anyhow::Result<(u16, serde_json::Value)> {
        let (headers, body) = match body {
            Some(value) => (
                vec![("content-type".to_string(), "application/json".to_string())],
                serde_json::to_vec(&value)?,
            ),
            None => (Vec::new(), Vec::new()),
        };
        let result = self.http_request(method, path, headers, body).await?;
        let value = serde_json::from_slice(&result.body).unwrap_or(serde_json::Value::Null);
        Ok((result.status, value))
    }

    /// 进程内 RPC 客户端：与一条 WebSocket 连接等价（JSON-RPC + 终端字节流）。
    /// 需要在 Tokio 运行时内调用（会起两个转发任务）。
    pub fn connect(&self) -> InProcessClient {
        let (outbound_tx, outbound_rx) = tokio::sync::mpsc::channel(256);
        let (inbound_tx, mut inbound_rx) = tokio::sync::mpsc::channel(64);
        let (input_tx, mut input_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        let (binary_tx, binary_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(256);
        let (forward_tx, forward_rx) = tokio::sync::mpsc::channel(64);

        let terminals =
            terminal::TerminalClient::new(self.state.clone(), outbound_tx.clone(), binary_tx);
        let watches = workspace_watch::WatchClient::new(self.state.clone(), outbound_tx.clone());
        tokio::spawn(async move {
            // 和 ws.rs 的读循环一样：terminal.*、workspace.watch 就地处理，其余进总线
            let (mut inbound_open, mut input_open) = (true, true);
            while inbound_open || input_open {
                tokio::select! {
                    envelope = inbound_rx.recv(), if inbound_open => match envelope {
                        Some(envelope) => {
                            let Some(envelope) = terminals.intercept(envelope).await else {
                                continue;
                            };
                            let Some(envelope) = watches.intercept(envelope).await else {
                                continue;
                            };
                            if forward_tx.send(envelope).await.is_err() {
                                break;
                            }
                        }
                        None => inbound_open = false,
                    },
                    bytes = input_rx.recv(), if input_open => match bytes {
                        Some(bytes) => terminals.write_frame(&bytes),
                        None => input_open = false,
                    },
                }
            }
            terminals.detach();
        });

        let hub = self.hub.clone();
        tokio::spawn(async move {
            hub.serve_client(outbound_tx, forward_rx).await;
        });

        InProcessClient {
            inbound: inbound_tx,
            terminal_input: input_tx,
            outbound: outbound_rx,
            binary: binary_rx,
        }
    }
}

/// 便捷入口：起服务并监听 `opts.port`（集成测试用；0 = 随机端口）。
pub async fn start(opts: ServerOptions) -> anyhow::Result<RunningServer> {
    let port = opts.port;
    let server = Server::start(opts).await?;
    server.listen(port).await
}

/// `/api/*` 鉴权中间件（静态文件不保护，对齐原版）。
async fn auth_middleware(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // 跨站防护与 /ws 一致，覆盖全部 /api/*（含免鉴权的 server-info）：
    // 浏览器跨源请求必带 Origin，DNS rebinding 下 Origin(攻击者域) ≠ Host 或
    // Host 不是本机；进程内桥与 curl 不带 Origin，放行。
    if !ws::origin_allowed(&headers, state.token.is_some()) {
        return (StatusCode::FORBIDDEN, "cross-origin request rejected").into_response();
    }
    // server-info 免鉴权：其职责即告知 authRequired
    if req.uri().path() == "/api/server-info" {
        return next.run(req).await;
    }
    if !authorized(&state, &headers, q.get("token").map(|s| s.as_str())) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    next.run(req).await
}

#[derive(Clone)]
struct AppState {
    /// 基础 agent 选项（workspaces 为空，白名单在 `workspaces`）。
    agent_opts: Arc<AgentOptions>,
    token: Option<String>,
    default_workspace: Option<String>,
    /// `--workspace` 注入项（canonical，启动后固定）。
    startup_workspaces: Vec<String>,
    /// 非项目任务的工作目录：在运行时白名单里，但不算项目。
    conversation_workspace: String,
    /// 运行时白名单（startup ∪ user 项目，W1 可热增删）。
    workspaces: Arc<std::sync::RwLock<Vec<String>>>,
    hub: SessionHub,
    /// 浏览器操作管理器（status / gateway 用）。
    pub(crate) browser: Option<Arc<nocode_tools::browser::BrowserManager>>,
    /// 终端活在服务端：切换工作区、刷新页面都不影响。
    terminals: Arc<terminal::Terminals>,
    /// 各连接在看的工作区的文件监听。
    watchers: Arc<workspace_watch::Watchers>,
    /// 任务库打不开时为空：定时任务不可用，其余照常。
    automations: Option<Arc<automations::Automations>>,
}

#[derive(serde::Serialize)]
struct ServerInfo {
    name: &'static str,
    version: String,
    protocol_version: u32,
    auth_required: bool,
    workspaces: Vec<String>,
    conversation_workspace: String,
    /// 每个工作区最近一个会话的权限模式：在这个工作区新建任务时沿用它。
    workspace_modes: HashMap<String, String>,
    provider: String,
    model: String,
    /// 解析失败原因（provider/model 为 unknown 时给出，供 setup 卡显示）。
    #[serde(skip_serializing_if = "Option::is_none")]
    resolve_error: Option<String>,
    /// 数据目录（设置页只读展示）。
    data_dir: String,
    /// 家目录：标题栏浮层里的路径缩写成 `~/…`（原版 systemService.info().homedir）。
    #[serde(skip_serializing_if = "Option::is_none")]
    home_dir: Option<String>,
    capabilities: serde_json::Value,
}

async fn server_info(State(state): State<AppState>) -> Response {
    // 供 UI 的模型胶囊展示（与 WS 连接实际解析一致：命令行 > config.toml > env）
    let resolved = nocode_providers::ProviderRegistry::load().resolve(
        state.agent_opts.provider.as_deref(),
        state.agent_opts.model.as_deref(),
    );
    let (provider, model, resolve_error) = match &resolved {
        Ok(r) => (r.name.clone(), r.model.clone(), None),
        Err(e) => (
            "unknown".to_string(),
            "unknown".to_string(),
            Some(settings::friendly_resolve_error(e)),
        ),
    };
    let projects: Vec<String> = state
        .workspaces
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|path| **path != state.conversation_workspace)
        .cloned()
        .collect();
    let info = ServerInfo {
        name: "nocode-rust",
        version: env!("CARGO_PKG_VERSION").to_string(),
        protocol_version: nocode_protocol::PROTOCOL_VERSION,
        auth_required: state.token.is_some(),
        workspaces: projects,
        conversation_workspace: state.conversation_workspace.clone(),
        workspace_modes: sessions::workspace_modes(),
        provider,
        model,
        resolve_error,
        data_dir: nocode_providers::config::data_dir()
            .to_string_lossy()
            .to_string(),
        home_dir: std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|home| home.to_string_lossy().into_owned())
            .filter(|home| !home.is_empty()),
        capabilities: serde_json::json!({
            "websocketRpc": true,
            "sessions": true,
        }),
    };
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&info).unwrap(),
    )
        .into_response()
}

fn authorized(state: &AppState, headers: &HeaderMap, query_token: Option<&str>) -> bool {
    let Some(expected) = &state.token else {
        return true;
    };
    // Bearer 头
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(bearer) = v.strip_prefix("Bearer ") {
            if constant_eq(bearer, expected) {
                return true;
            }
        }
    }
    // cookie（原版 zcode_lite_token）
    if let Some(v) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for pair in v.split(';') {
            if let Some((k, val)) = pair.split_once('=') {
                if k.trim() == "nocode_lite_token" && constant_eq(val.trim(), expected) {
                    return true;
                }
            }
        }
    }
    // ?token=
    if let Some(t) = query_token {
        if constant_eq(t, expected) {
            return true;
        }
    }
    false
}

pub(crate) fn constant_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// 便捷构造：以当前 provider 配置起服务器并监听端口。仓库里没有调用方，留给仓库外的
/// Web UI 调试服务器用（桌面端单实例，不能为调试再开一个）。
/// `workspaces`：允许的项目目录，第一个为默认主工作区；空 = 进程 cwd。
pub async fn start_simple(
    agent: AgentOptions,
    port: u16,
    workspaces: Vec<String>,
) -> anyhow::Result<RunningServer> {
    let token = std::env::var("NOCODE_SERVER_TOKEN")
        .ok()
        .filter(|v| !v.trim().is_empty());
    start(ServerOptions {
        agent,
        port,
        token,
        workspaces,
        browser: browser_gateway::manager_from_config(),
    })
    .await
}
