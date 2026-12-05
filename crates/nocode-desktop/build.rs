fn main() {
    // 声明应用自有命令，tauri-build 据此生成 `allow-<command>` 权限，
    // 供 capabilities/default.json 授权内嵌页面调用。
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "desktop_sync_prefs",
            "desktop_set_unread",
            "desktop_close_window",
            "desktop_open_workspace",
            "desktop_pick_folder",
            "desktop_open_external",
            "apply_zoom",
            "reset_window",
            "desktop_rpc_send",
            "desktop_terminal_input",
            "desktop_http",
            "desktop_browser_resume",
        ]),
    ))
    .expect("failed to run tauri-build");
}
