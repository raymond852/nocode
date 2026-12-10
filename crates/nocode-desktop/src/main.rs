//! NoCode 桌面壳：进程内建好 `nocode-server`（不监听端口），
//! 窗口加载 Tauri 内嵌页面，页面经 IPC 复用同一套 Web UI 与协议。
//! 只有原生能力在这里：
//! - D1 原生应用菜单（src/menu.rs）
//! - D2 系统通知（src/notify.rs）：直接订阅进程内的会话总线
//! - D3 退出确认与关窗策略（src/close_behavior.rs）
//! - D4 工作区选择/启动恢复（src/workspace.rs，desktop.json）
//! - D5 窗口尺寸/缩放持久化（src/window_state.rs）
//! - 托盘与未读角标（src/tray.rs）
//! - `nocode://` 链接与单实例（src/deep_link.rs）
//! - 窗口导航策略（src/links.rs）、登录 shell 环境（src/shell_env.rs）
//! - 系统右键打开（src/finder_workflow.rs、src/explorer_menu.rs）、保持电脑运行（src/keep_awake.rs）
//!
//! 页面经 `window.__TAURI__` 调用命令、收事件，见 web/src/core/desktop.js；
//! RPC/终端/HTTP 的进程内桥在 src/bridge.rs。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bridge;
mod close_behavior;
mod deep_link;
#[cfg(any(windows, test))]
mod explorer_menu;
#[cfg(target_os = "macos")]
mod finder_workflow;
mod i18n;
mod keep_awake;
mod links;
mod logging;
mod menu;
mod notify;
mod pill;
mod shell_env;
mod tray;
mod window_state;
mod workspace;

use std::sync::Arc;

use nocode_core::runtime::AgentOptions;
use tauri::{Manager, RunEvent, WebviewUrl};

use notify::ActivityState;
use workspace::{DesktopStore, WindowStateFile};

/// 红绿灯位置（原版 MACOS_TRAFFIC_LIGHT_BASE_POSITION）。
#[cfg(target_os = "macos")]
const MACOS_TRAFFIC_LIGHT_X: f64 = 22.0;
#[cfg(target_os = "macos")]
const MACOS_TRAFFIC_LIGHT_Y: f64 = 23.0;

/// 调试用：`NOCODE_DEBUG_PORT=xxxx` 时额外监听回环端口，方便浏览器连同一个进程。
/// 正常启动（含 release）不绑定任何端口。
fn debug_port() -> Option<u16> {
    std::env::var("NOCODE_DEBUG_PORT")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|port| *port != 0)
}

fn main() {
    // 改环境变量，必须在任何线程起来之前。.env 不覆盖已有变量，所以排在 shell 之后
    shell_env::apply();
    // 开发形态读 .env，打包形态不读
    if let Ok(cwd) = std::env::current_dir() {
        if let Err(message) = nocode_core::dotenv::load_for_protocol_server(&cwd) {
            eprintln!("Error: {message}");
        }
    }
    // .env 里的 RUST_LOG 也要生效，所以排在它后面；logging 段来自用户/项目配置
    let logging_config = nocode_core::config::load(&nocode_core::config::ConfigLoadOptions {
        working_directory: std::env::current_dir().ok(),
        ..Default::default()
    })
    .logging;
    logging::init(&workspace::data_dir(), &logging_config);
    tracing::info!("NoCode desktop {} starting", env!("CARGO_PKG_VERSION"));

    // D5：先读 desktop.json（窗口几何）
    let store = Arc::new(DesktopStore::load(workspace::desktop_json_path()));
    let saved_window = store.window_state();

    tauri::Builder::default()
        // 单实例要最先注册：第二次启动在其它插件初始化之前就转交给已有实例
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            deep_link::on_second_instance(app, &args);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .menu(menu::build)
        .on_menu_event(|app, event| menu::on_menu_event(app, &event))
        .on_window_event(|window, event| {
            close_behavior::on_window_event(window, event);
            window_state::on_window_event(window, event);
        })
        .manage(store)
        .manage(ActivityState::new())
        .manage(keep_awake::KeepAwake::default())
        .manage(deep_link::Pending::default())
        .invoke_handler(tauri::generate_handler![
            notify::desktop_sync_prefs,
            tray::desktop_set_unread,
            close_behavior::desktop_close_window,
            workspace::desktop_open_workspace,
            workspace::desktop_pick_folder,
            links::desktop_open_external,
            window_state::apply_zoom,
            window_state::reset_window,
            bridge::desktop_rpc_send,
            bridge::desktop_terminal_input,
            bridge::desktop_http,
            pill::desktop_browser_resume,
        ])
        .setup(move |app| {
            notify::register_click(app.handle());
            tray::create(app.handle());
            deep_link::queue_startup_args(app.handle());
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                // 调试端口只在显式要求时开；IPC 永远不需要 token
                let debug_port = debug_port();
                let token = debug_port.map(|_| uuid::Uuid::new_v4().to_string());
                let opts = nocode_server::ServerOptions {
                    agent: AgentOptions {
                        cwd: None,
                        provider: None,
                        model: None,
                        auto_approve: false,
                        workspaces: Vec::new(),
                    },
                    port: 0,
                    token: token.clone(),
                    workspaces: Vec::new(),
                    // 浏览器操作：按 [browser] 配置启用（gateway 随 Server::start 启动）
                    browser: nocode_server::browser_gateway::manager_from_config(),
                };
                let server = Arc::new(
                    nocode_server::Server::start(opts)
                        .await
                        .expect("server failed to start"),
                );
                notify::watch_hub(handle.clone(), &server.hub);
                handle.manage(server.hub.clone());
                handle.manage(server.clone());
                let bridge = bridge::start(&handle, &server);
                handle.manage(bridge);
                // 浏览器暂停浮窗：原生路线才装（扩展路线用页内胶囊）
                pill::launch(&handle, server.browser.clone());

                if let Some(port) = debug_port {
                    match server.listen(port).await {
                        Ok(listening) => {
                            eprintln!(
                                "NoCode debug server: http://{}?token={}",
                                listening.addr,
                                token.as_deref().unwrap_or_default()
                            );
                            tauri::async_runtime::spawn(async move {
                                let _keep_alive = listening;
                                std::future::pending::<()>().await;
                            });
                        }
                        Err(error) => {
                            tracing::warn!("debug server on port {port} failed: {error}");
                        }
                    }
                }

                // macOS 要求窗口创建在主线程
                let handle_for_window = handle.clone();
                handle
                    .run_on_main_thread(move || {
                        create_main_window(&handle_for_window, saved_window);
                    })
                    .expect("run_on_main_thread failed");
                deep_link::mark_ready(&handle);
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| match event {
            // D3：Cmd+Q（exit(0)）或最后一窗销毁 → 有进行中的任务时确认
            RunEvent::ExitRequested { api, .. } => close_behavior::on_exit_requested(app, api),
            // D3：macOS Dock 点图标恢复窗口
            #[cfg(target_os = "macos")]
            RunEvent::Reopen { .. } => close_behavior::on_reopen(app),
            #[cfg(target_os = "macos")]
            RunEvent::Opened { urls } => deep_link::on_opened(app, urls),
            _ => {}
        });
}

/// 创建主窗口：注入壳能力 + 恢复持久化几何/缩放（D5）。
fn create_main_window(
    handle: &tauri::AppHandle,
    saved: Option<WindowStateFile>,
) -> tauri::WebviewWindow {
    let zoom = window_state::zoom_factor(saved.map(|ws| ws.zoom_index).unwrap_or(0));
    let init_script = notify::init_script(tray::supported(), zoom);
    let mut builder =
        tauri::WebviewWindowBuilder::new(handle, "main", WebviewUrl::App("index.html".into()))
            .title("NoCode")
            .min_inner_size(window_state::MIN_WIDTH, window_state::MIN_HEIGHT)
            .initialization_script(init_script)
            .on_navigation(links::on_navigation)
            .on_new_window(links::on_new_window)
            // 默认处理器会吞掉拖放事件，页面的附件拖放靠 HTML5
            .disable_drag_drop_handler();

    // 内容铺到标题栏下面，顶部的拖动区由页面标出。Windows 留原生标题栏
    #[cfg(target_os = "macos")]
    {
        builder = builder
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true)
            .traffic_light_position(tauri::LogicalPosition::new(
                MACOS_TRAFFIC_LIGHT_X,
                MACOS_TRAFFIC_LIGHT_Y,
            ));
    }

    builder = match saved {
        Some(ws) => {
            builder = builder.inner_size(ws.width, ws.height);
            if let (Some(x), Some(y)) = (ws.x, ws.y) {
                builder = builder.position(x, y);
            }
            if ws.maximized {
                builder = builder.maximized(true);
            }
            builder
        }
        None => builder.inner_size(window_state::DEFAULT_WIDTH, window_state::DEFAULT_HEIGHT),
    };

    let window = builder.build().expect("failed to create window");
    // 原生菜单栏不贴窗口，纵向空间留给页面；快捷键仍靠菜单加速键表工作
    menu::hide_native_menu_bar(&window);
    let _ = window.set_zoom(zoom);
    let _ = window.set_focus();
    window
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    /// CSP3 的回退链：没写的指令按这个顺序找上级。
    fn fallback_chain(directive: &str) -> &'static [&'static str] {
        match directive {
            "worker-src" => &["worker-src", "child-src", "script-src", "default-src"],
            "frame-src" => &["frame-src", "child-src", "default-src"],
            "script-src" => &["script-src", "default-src"],
            "style-src" => &["style-src", "default-src"],
            "img-src" => &["img-src", "default-src"],
            "media-src" => &["media-src", "default-src"],
            "font-src" => &["font-src", "default-src"],
            "connect-src" => &["connect-src", "default-src"],
            "object-src" => &["object-src", "default-src"],
            _ => &[],
        }
    }

    /// Gen UI 的 srcdoc iframe 继承主窗口 CSP，两份策略取交集：iframe 自己那份
    /// 允许的每个来源，主窗口也必须允许，否则 CDN 脚本、字体、blob worker 全被拦。
    #[test]
    fn window_csp_allows_every_source_the_gen_ui_frame_needs() {
        let config: Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let window = &config["app"]["security"]["csp"];
        let sources = |directive: &str| -> Option<Vec<String>> {
            match &window[directive] {
                Value::String(text) => Some(text.split_whitespace().map(str::to_string).collect()),
                Value::Array(items) => Some(
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                ),
                _ => None,
            }
        };
        let frame = nocode_core::gen_ui::frame::content_security_policy();
        for rule in frame.split(';') {
            let mut words = rule.split_whitespace();
            let Some(directive) = words.next() else {
                continue;
            };
            let needed: Vec<&str> = words.filter(|source| *source != "'none'").collect();
            if needed.is_empty() {
                continue;
            }
            let allowed = fallback_chain(directive)
                .iter()
                .find_map(|candidate| sources(candidate))
                .unwrap_or_default();
            for source in needed {
                assert!(
                    allowed.iter().any(|item| item == source),
                    "主窗口 CSP 的 {directive} 缺 {source}（Gen UI iframe 继承后会被拦）"
                );
            }
        }
        // 远程图片不放开：回复里的图片地址不能自动把内容带到任意主机
        assert!(!sources("img-src").unwrap().iter().any(|s| s == "https:" || s == "*"));
    }
}
