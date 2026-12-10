//! 原生应用菜单（D1）：文件/编辑/视图/窗口/帮助（macOS 另加标准 App 菜单）。
//!
//! 文案按原版 shared/desktopMenu，跟随页面语言，语言变了整棵重建。快捷键为内置默认值。
//! 事件落点：
//! - 新建任务：发 `desktop-command` 给页面，侧栏收起时也能用；
//! - 关闭窗口（Cmd+W）：同样先交给页面。原版不用 close role 也是这个原因：
//!   右侧面板有活动标签时关的是标签，没有可关的才回到 `desktop_close_window`；
//! - 打开工作区：走 D4（tauri-plugin-dialog 原生目录框 → POST /api/projects）；
//! - 放大/缩小/实际大小：走 D5 的 apply_zoom/reset_window；
//! - 编辑/窗口使用 PredefinedMenuItem。
//!
//! Windows/Linux 不显示窗口菜单栏（页面有自己的命令面板与快捷键），
//! 菜单仍挂在应用上供加速键与托盘使用。

use tauri::menu::{MenuBuilder, MenuItemBuilder, PredefinedMenuItem, SubmenuBuilder};
use tauri::{AppHandle, Emitter, Manager, Runtime, Wry};

use crate::close_behavior::show_main_window;
use crate::i18n::Locale;
use crate::notify::ActivityState;
use crate::{window_state, workspace};

/// 页面事件：负载是命令 id，与页面快捷键表同名。
const COMMAND_EVENT: &str = "desktop-command";

/// 菜单项 id（`on_menu_event` 匹配用）；托盘菜单共用。
pub mod ids {
    pub const SHOW: &str = "show";
    pub const NEW_TASK: &str = "new-task";
    pub const OPEN_WORKSPACE: &str = "open-workspace";
    pub const CLOSE_CONTEXT: &str = "close-active-context";
    pub const ZOOM_IN: &str = "zoom-in";
    pub const ZOOM_OUT: &str = "zoom-out";
    pub const ZOOM_RESET: &str = "zoom-reset";
    pub const TOGGLE_FULLSCREEN: &str = "toggle-fullscreen";
    pub const ABOUT: &str = "about";
    #[cfg(any(debug_assertions, feature = "devtools"))]
    pub const TOGGLE_DEVTOOLS: &str = "toggle-devtools";
    pub const OPEN_DATA_DIR: &str = "open-data-dir";
    pub const QUIT: &str = "quit";
}

/// 菜单、托盘、确认框共用的语言。
pub fn menu_locale<R: Runtime>(app: &AppHandle<R>) -> Locale {
    app.try_state::<ActivityState>()
        .map(|state| state.locale())
        .unwrap_or_else(Locale::system)
}

/// 构建三平台菜单（macOS 额外前置标准 App 菜单：关于/服务/隐藏/退出）。
pub fn build(handle: &AppHandle<Wry>) -> tauri::Result<tauri::menu::Menu<Wry>> {
    let locale = menu_locale(handle);
    let about = MenuItemBuilder::with_id(ids::ABOUT, locale.pick("关于 NoCode", "About NoCode"))
        .build(handle)?;

    // macOS：首个子菜单即 App 菜单（标题显示为应用名）
    #[cfg(target_os = "macos")]
    let app_menu = {
        let quit = MenuItemBuilder::with_id(ids::QUIT, locale.pick("退出 NoCode", "Quit NoCode"))
            .accelerator("CmdOrCtrl+Q")
            .build(handle)?;
        SubmenuBuilder::new(handle, "NoCode")
            .item(&about)
            .separator()
            .services_with_text(locale.pick("服务", "Services"))
            .separator()
            .hide_with_text(locale.pick("隐藏 NoCode", "Hide NoCode"))
            .hide_others_with_text(locale.pick("隐藏其他", "Hide others"))
            .show_all_with_text(locale.pick("全部显示", "Show all"))
            .separator()
            .item(&quit)
            .build()?
    };

    // 文件：新建任务 / 打开工作区 / 关闭窗口
    let new_task = MenuItemBuilder::with_id(ids::NEW_TASK, locale.pick("新建任务", "New task"))
        .accelerator("CmdOrCtrl+N")
        .build(handle)?;
    let open_workspace = MenuItemBuilder::with_id(
        ids::OPEN_WORKSPACE,
        locale.pick("打开工作区", "Open workspace"),
    )
    .accelerator("CmdOrCtrl+O")
    .build(handle)?;
    let close =
        MenuItemBuilder::with_id(ids::CLOSE_CONTEXT, locale.pick("关闭窗口", "Close window"))
            .accelerator("CmdOrCtrl+W")
            .build(handle)?;
    let file_menu = SubmenuBuilder::new(handle, locale.pick("文件", "File"))
        .item(&new_task)
        .item(&open_workspace)
        .separator()
        .item(&close)
        .build()?;

    // 编辑：撤销/重做/剪切/复制/粘贴/全选（PredefinedMenuItem）
    let edit_menu = SubmenuBuilder::new(handle, locale.pick("编辑", "Edit"))
        .undo_with_text(locale.pick("撤销", "Undo"))
        .redo_with_text(locale.pick("重做", "Redo"))
        .separator()
        .cut_with_text(locale.pick("剪切", "Cut"))
        .copy_with_text(locale.pick("复制", "Copy"))
        .paste_with_text(locale.pick("粘贴", "Paste"))
        .separator()
        .select_all_with_text(locale.pick("全选", "Select all"))
        .build()?;

    // 视图：切换全屏 + 放大/缩小/实际大小
    let fullscreen_accel = if cfg!(target_os = "macos") {
        "Ctrl+Cmd+F"
    } else {
        "F11"
    };
    let fullscreen = MenuItemBuilder::with_id(
        ids::TOGGLE_FULLSCREEN,
        locale.pick("切换全屏", "Toggle full screen"),
    )
    .accelerator(fullscreen_accel)
    .build(handle)?;
    let zoom_in = MenuItemBuilder::with_id(ids::ZOOM_IN, locale.pick("放大", "Zoom in"))
        .accelerator("CmdOrCtrl+=")
        .build(handle)?;
    let zoom_out = MenuItemBuilder::with_id(ids::ZOOM_OUT, locale.pick("缩小", "Zoom out"))
        .accelerator("CmdOrCtrl+-")
        .build(handle)?;
    let zoom_reset =
        MenuItemBuilder::with_id(ids::ZOOM_RESET, locale.pick("实际大小", "Actual size"))
            .accelerator("CmdOrCtrl+0")
            .build(handle)?;
    let view_menu = SubmenuBuilder::new(handle, locale.pick("视图", "View"))
        .item(&fullscreen)
        .separator()
        .item(&zoom_in)
        .item(&zoom_out)
        .item(&zoom_reset)
        .build()?;

    // 窗口：最小化；macOS 另有缩放和全部置于前台
    let window_builder = SubmenuBuilder::new(handle, locale.pick("窗口", "Window"))
        .minimize_with_text(locale.pick("最小化", "Minimize"));
    #[cfg(target_os = "macos")]
    let window_builder = {
        let front = PredefinedMenuItem::bring_all_to_front(
            handle,
            Some(locale.pick("全部置于前台", "Bring all to front")),
        )?;
        window_builder
            .maximize_with_text(locale.pick("缩放", "Zoom"))
            .separator()
            .item(&front)
    };
    let window_menu = window_builder.build()?;

    // 帮助：非 macOS 的关于放这里；开发者工具 / 打开数据目录
    // devtools 只在 debug 构建（或显式 devtools feature）出现：release 不带 Inspector
    #[cfg(any(debug_assertions, feature = "devtools"))]
    let devtools = MenuItemBuilder::with_id(
        ids::TOGGLE_DEVTOOLS,
        locale.pick("切换开发者工具", "Toggle developer tools"),
    )
    .build(handle)?;
    let data_dir = MenuItemBuilder::with_id(
        ids::OPEN_DATA_DIR,
        locale.pick("打开数据目录", "Open data folder"),
    )
    .build(handle)?;
    let mut help_builder = SubmenuBuilder::new(handle, locale.pick("帮助", "Help"));
    if !cfg!(target_os = "macos") {
        help_builder = help_builder.item(&about).separator();
    }
    #[cfg(any(debug_assertions, feature = "devtools"))]
    {
        help_builder = help_builder.item(&devtools).separator();
    }
    let help_menu = help_builder.item(&data_dir).build()?;

    let mut builder = MenuBuilder::new(handle);
    #[cfg(target_os = "macos")]
    {
        builder = builder.item(&app_menu);
    }
    builder
        .item(&file_menu)
        .item(&edit_menu)
        .item(&view_menu)
        .item(&window_menu)
        .item(&help_menu)
        .build()
}

/// 语言变了重建。重建会把菜单栏重新贴回窗口，所以再藏一次。
pub fn rebuild(app: &AppHandle<Wry>) {
    if let Ok(menu) = build(app) {
        let _ = app.set_menu(menu);
        if let Some(window) = app.get_webview_window("main") {
            hide_native_menu_bar(&window);
        }
    }
}

/// Windows/Linux：窗口不显示原生菜单栏。菜单仍挂在应用上，
/// 快捷键由菜单的加速键表翻译，不受影响；macOS 的菜单在系统栏，不适用。
pub fn hide_native_menu_bar<R: Runtime>(window: &tauri::WebviewWindow<R>) {
    #[cfg(not(target_os = "macos"))]
    let _ = window.hide_menu();
    #[cfg(target_os = "macos")]
    let _ = window;
}

/// 菜单事件分发。全局处理器也会收到托盘菜单的事件。
pub fn on_menu_event<R: Runtime>(app: &AppHandle<R>, event: &tauri::menu::MenuEvent) {
    match event.id().0.as_str() {
        ids::SHOW => show_main_window(app),
        ids::NEW_TASK => {
            show_main_window(app);
            let _ = app.emit(COMMAND_EVENT, "newTask");
        }
        ids::OPEN_WORKSPACE => {
            show_main_window(app);
            workspace::open_workspace_dialog(app);
        }
        ids::CLOSE_CONTEXT => {
            let _ = app.emit(COMMAND_EVENT, "closeActiveContext");
        }
        ids::ZOOM_IN => window_state::apply_zoom_steps(app, 1),
        ids::ZOOM_OUT => window_state::apply_zoom_steps(app, -1),
        ids::ZOOM_RESET => window_state::reset_window_inner(app),
        ids::TOGGLE_FULLSCREEN => toggle_fullscreen(app),
        ids::ABOUT => {
            show_main_window(app);
            show_about(app);
        }
        #[cfg(any(debug_assertions, feature = "devtools"))]
        ids::TOGGLE_DEVTOOLS => toggle_devtools(app),
        ids::OPEN_DATA_DIR => open_data_dir(),
        ids::QUIT => app.exit(0),
        _ => {}
    }
}

fn toggle_fullscreen<R: Runtime>(app: &AppHandle<R>) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let next = match window.is_fullscreen() {
        Ok(current) => !current,
        Err(_) => false,
    };
    let _ = window.set_fullscreen(next);
}

#[cfg(any(debug_assertions, feature = "devtools"))]
fn toggle_devtools<R: Runtime>(app: &AppHandle<R>) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if window.is_devtools_open() {
        window.close_devtools();
    } else {
        window.open_devtools();
    }
}

fn show_about<R: Runtime>(app: &AppHandle<R>) {
    use tauri_plugin_dialog::DialogExt;
    let locale = menu_locale(app);
    let version = env!("CARGO_PKG_VERSION");
    let text = match locale {
        Locale::ZhCn => format!("NoCode 桌面版\n\n版本 {version}"),
        Locale::EnUs => format!("NoCode for desktop\n\nVersion {version}"),
    };
    app.dialog()
        .message(text)
        .title(locale.pick("关于 NoCode", "About NoCode"))
        .show(|_| {});
}

/// 用系统文件管理器打开数据目录（~/.nocode）。
fn open_data_dir() {
    let dir = crate::workspace::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    crate::links::open_with_system(&dir);
}
