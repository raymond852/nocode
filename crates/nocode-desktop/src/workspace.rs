//! 工作区选择（D4）+ `desktop.json` 持久化存储（D4/D5 共用）。
//!
//! `desktop.json` 位于 `data_dir()`（与 `nocode-providers::config::data_dir` 同源）。键名 schema：
//!
//! ```json
//! { "window": { "width": 1280.0, "height": 820.0,
//!   "x": null, "y": null, "maximized": false, "zoom_index": 0 } }
//! ```
//!
//! 整文件以 `serde_json::Value` 读改写，未知键原样保留。
//!
//! 项目列表归服务端管：`POST /api/projects` body `{"path": "<目录>"}` 添加项目，
//! 响应带规范化路径。这里不把项目当 startup 工作区传进去，否则重启后项目都删不掉。
//! 当前工作区由页面记住。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_dialog::{DialogExt, FilePath};

use crate::menu::menu_locale;

/// 页面事件：负载是项目路径，页面刷新项目列表并切过去。
const WORKSPACE_ADDED_EVENT: &str = "workspace-added";

/// 数据目录：就是 `nocode-providers::config::data_dir`（`NOCODE_DATA_DIR` 覆盖，
/// 否则设置里数据存储路径下的 `.nocode`，默认 `~/.nocode`）。
pub fn data_dir() -> PathBuf {
    nocode_providers::config::data_dir()
}

pub fn desktop_json_path() -> PathBuf {
    data_dir().join("desktop.json")
}

/// `desktop.json` 的 window 子对象（D5 schema，见模块注释）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct WindowStateFile {
    pub width: f64,
    pub height: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    #[serde(default)]
    pub maximized: bool,
    /// 缩放档位索引（factor = 1.1^index），clamp [-3, +5]。
    #[serde(default)]
    pub zoom_index: i32,
}

/// `desktop.json` 存储线程安全包装（内部 `Value` 保底，未知键不丢）。
pub struct DesktopStore {
    path: PathBuf,
    value: Mutex<Value>,
}

impl DesktopStore {
    /// 读取；文件缺失/坏 JSON 一律回落空对象（首次启动/手动删除可恢复）。
    pub fn load(path: PathBuf) -> Self {
        let value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        Self {
            path,
            value: Mutex::new(value),
        }
    }

    /// 上次的窗口几何与缩放档位。
    pub fn window_state(&self) -> Option<WindowStateFile> {
        let v = self.value.lock().expect("desktop.json poisoned");
        serde_json::from_value(v.get("window").cloned().unwrap_or(Value::Null)).ok()
    }

    pub fn set_window_state(&self, ws: WindowStateFile) {
        self.patch(|v| {
            v["window"] = serde_json::to_value(ws).expect("serialize window state");
        });
    }

    /// 读改写并原子落盘（tmp + rename）。
    fn patch(&self, f: impl FnOnce(&mut Value)) {
        let mut v = self.value.lock().expect("desktop.json poisoned");
        f(&mut v);
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = self.path.with_extension("json.tmp");
        let Ok(body) = serde_json::to_string_pretty(&*v) else {
            return;
        };
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }
}

/// 「打开工作区」：原生目录选择框 → POST `/api/projects` → 通知页面切到这个项目。
pub fn open_workspace_dialog<R: Runtime>(app: &AppHandle<R>) {
    let app = app.clone();
    let title = menu_locale(&app).pick("选择工作区目录", "Select a workspace folder");
    app.dialog()
        .file()
        .set_title(title)
        .pick_folder(move |picked| {
            let path = match picked {
                Some(FilePath::Path(p)) => p,
                // macOS 新版返回 Url 形态，尽力转回文件路径
                Some(FilePath::Url(u)) => match u.to_file_path() {
                    Ok(p) => p,
                    Err(_) => return,
                },
                _ => return, // 用户取消
            };
            let dir = path.to_string_lossy().to_string();
            let app = app.clone();
            tauri::async_runtime::spawn(async move { add_workspace(app, dir).await });
        });
}

/// 页面的「添加项目」在桌面端走原生目录框。
#[tauri::command]
pub fn desktop_open_workspace(app: AppHandle) {
    open_workspace_dialog(&app);
}

/// 设置里的「选择文件夹」：原生目录选择框，从 `directory` 开始；返回选中的目录，取消时为空。
#[tauri::command]
pub async fn desktop_pick_folder(app: AppHandle, directory: Option<String>) -> Option<String> {
    let mut dialog = app.dialog().file().set_can_create_directories(true);
    if let Some(directory) = directory.filter(|dir| std::path::Path::new(dir).is_dir()) {
        dialog = dialog.set_directory(directory);
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    dialog.pick_folder(move |picked| {
        let _ = tx.send(picked);
    });
    let path = match rx.await.ok().flatten()? {
        FilePath::Path(path) => path,
        FilePath::Url(url) => url.to_file_path().ok()?,
    };
    Some(path.to_string_lossy().into_owned())
}

/// 加入项目列表。页面还没加载时事件会丢，但项目已经在服务端，启动后能看到。
pub async fn add_workspace<R: Runtime>(app: AppHandle<R>, dir: String) {
    let Some(server) = app.try_state::<Arc<nocode_server::Server>>() else {
        return;
    };
    match add_project(&server, &dir).await {
        Ok(path) => {
            let _ = app.emit(WORKSPACE_ADDED_EVENT, path);
        }
        Err(e) => {
            let locale = menu_locale(&app);
            app.dialog()
                .message(format!(
                    "{}{e}",
                    locale.pick("添加项目失败：", "Failed to add project: ")
                ))
                .title("NoCode")
                .show(|_| {});
        }
    }
}

/// 进程内 POST `/api/projects`，返回服务端规范化后的路径。
async fn add_project(server: &nocode_server::Server, path: &str) -> anyhow::Result<String> {
    let headers = vec![("content-type".to_string(), "application/json".to_string())];
    let body = serde_json::to_vec(&serde_json::json!({ "path": path }))?;
    let result = server
        .http_request("POST", "/api/projects", headers, body)
        .await?;
    match result.status {
        200..=299 => {
            let value: serde_json::Value =
                serde_json::from_slice(&result.body).unwrap_or_default();
            Ok(value["path"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| path.to_string()))
        }
        401 => Err(anyhow::anyhow!("鉴权失败（token 不匹配）")),
        // 服务端给的原因（不是目录、不能把家目录加为项目……）原样带给用户
        code => {
            let reason = String::from_utf8_lossy(&result.body).trim().to_string();
            if reason.is_empty() {
                Err(anyhow::anyhow!("HTTP {code}"))
            } else {
                Err(anyhow::anyhow!("HTTP {code}: {reason}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store(name: &str) -> (tempdir_like::TempDir, DesktopStore) {
        let dir = tempdir_like::new(name);
        let store = DesktopStore::load(dir.path().join("desktop.json"));
        (dir, store)
    }

    #[test]
    fn desktop_json_roundtrip() {
        let (_d, store) = tmp_store("roundtrip");
        assert!(store.window_state().is_none());

        store.set_window_state(WindowStateFile {
            width: 1024.0,
            height: 768.0,
            x: Some(10.0),
            y: Some(20.0),
            maximized: true,
            zoom_index: 2,
        });
        let ws = store.window_state().expect("window state persisted");
        assert_eq!((ws.width, ws.height, ws.zoom_index), (1024.0, 768.0, 2));
        assert!(ws.maximized);

        // 重新加载同一文件，键还在
        let store2 = DesktopStore::load(store.path.clone());
        assert_eq!(store2.window_state().unwrap().zoom_index, 2);
    }

    #[test]
    fn desktop_json_corrupt_file_falls_back() {
        let dir = tempdir_like::new("corrupt");
        let path = dir.path().join("desktop.json");
        std::fs::write(&path, "{ not json").unwrap();
        let store = DesktopStore::load(path.clone());
        assert!(store.window_state().is_none());
        store.set_window_state(WindowStateFile {
            width: 800.0,
            height: 600.0,
            x: None,
            y: None,
            maximized: false,
            zoom_index: 0,
        }); // 覆写恢复可用
        assert!(store.window_state().is_some());
    }

    /// 极简临时目录包装（避免引入 tempfile 依赖）。
    mod tempdir_like {
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);

        pub struct TempDir(PathBuf);
        impl TempDir {
            pub fn path(&self) -> &Path {
                &self.0
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        pub fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!(
                "nocode-desktop-test-{name}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }
}
