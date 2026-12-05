//! 项目管理：user 项目持久化 + 目录浏览。
//!
//! `projects.json` 为 **D4 桌面侧共享契约**：
//! `{"version":1,"projects":["/abs/canonical/path", ...]}`（数组按添加序）。
//! `--workspace` 注入项（startup）不写入该文件，仅运行时白名单持有。
//!
//! HTTP 契约（挂在 auth layer 之下）：
//! - `GET  /api/projects` → `[{path,label,source:"startup"|"user"}]`
//! - `POST /api/projects {path}` → 201（重复 200）；校验 is_dir + canonicalize + 去重
//! - `DELETE /api/projects {path|?path=}` → 200；startup 项 → 409；未知 → 404
//! - `GET /api/projects/children?path=` → `{"entries":[{path,label}],"truncated"}`
//!   （一级子目录，跳隐藏目录，≤200 条；越出允许项目 → 400）

use std::path::{Component, Path, PathBuf};

use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::AppState;

/// 子目录列表上限。
const CHILDREN_LIMIT: usize = 200;

#[derive(Debug, Serialize, Deserialize)]
struct ProjectsFile {
    version: u8,
    #[serde(default)]
    projects: Vec<String>,
}

pub(crate) fn path() -> PathBuf {
    nocode_providers::config::data_dir().join("projects.json")
}

fn leaf_of(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| p.to_string())
}

/// 读 user 项目列表（容错：缺失/损坏当空；旧格式裸数组也认）。根目录、家目录
/// 及其祖先写在文件里也不认（加入时的拦截之前的版本，或手改的文件）。
pub(crate) fn load_user() -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path()) else {
        return Vec::new();
    };
    let projects = match serde_json::from_str::<ProjectsFile>(&text) {
        Ok(file) => file.projects,
        Err(_) => serde_json::from_str::<Vec<String>>(&text).unwrap_or_default(),
    };
    projects
        .into_iter()
        .filter(|project| {
            let project = Path::new(project);
            !is_protected_root(&project.canonicalize().unwrap_or_else(|_| project.into()))
        })
        .collect()
}

fn save_user(list: &[String]) -> Result<(), String> {
    let p = path();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(&ProjectsFile {
        version: 1,
        projects: list.to_vec(),
    })
    .map_err(|e| e.to_string())?;
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

fn json_response(status: StatusCode, v: serde_json::Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&v).unwrap_or_default(),
    )
        .into_response()
}

/// 拒绝把文件系统根、家目录及其祖先加入白名单：这类目录一旦入列，
/// workspace 文件/git 接口即可读写整个家目录（含 `~/.ssh`），等于把 API 访问权
/// 升级为全盘访问。正常使用中用户也不会把根目录或家目录本身当项目打开。
/// 按目录身份比较而不是比字符串：macOS 上 `/System/Volumes/Data/Users/<u>`
/// 和 `/Users/<u>` 是同一个目录，Windows 上 canonicalize 会带 `\\?\` 前缀。
fn is_protected_root(path: &Path) -> bool {
    // 根目录（`/`、Windows 盘符 `C:\`）没有 parent
    if path.parent().is_none() {
        return true;
    }
    let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .and_then(|home| PathBuf::from(home).canonicalize().ok())
    else {
        return false;
    };
    if home.starts_with(path) {
        return true;
    }
    // path 是家目录或它的祖先 ⟺ path 接上家目录末尾的若干级之后就是家目录
    let names: Vec<&std::ffi::OsStr> = home
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    (0..=names.len()).any(|skip| {
        let candidate = names[skip..]
            .iter()
            .fold(path.to_path_buf(), |candidate, name| candidate.join(name));
        same_directory(&candidate, &home)
    })
}

/// 末级不跟随符号链接：`path/u` 恰好是指向家目录的链接不算。
#[cfg(unix)]
fn same_directory(candidate: &Path, home: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::symlink_metadata(candidate), std::fs::metadata(home)) {
        (Ok(candidate), Ok(home)) => {
            candidate.is_dir() && candidate.dev() == home.dev() && candidate.ino() == home.ino()
        }
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_directory(candidate: &Path, home: &Path) -> bool {
    candidate
        .canonicalize()
        .is_ok_and(|candidate| candidate == home)
}

/// GET /api/projects —— startup 项在前，user 项随后（与运行时白名单同序）。
pub(crate) async fn list(State(state): State<AppState>) -> Response {
    let mut out = Vec::new();
    for p in &state.startup_workspaces {
        out.push(json!({"path": p, "label": leaf_of(p), "source": "startup"}));
    }
    for p in load_user() {
        if state.startup_workspaces.contains(&p) || out.iter().any(|v| v["path"] == p) {
            continue;
        }
        let label = leaf_of(&p);
        out.push(json!({"path": p, "label": label, "source": "user"}));
    }
    json_response(StatusCode::OK, serde_json::Value::Array(out))
}

/// POST /api/projects {path} —— 校验 is_dir + canonicalize + 去重，持久化并热更新白名单。
pub(crate) async fn add(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Some(raw) = body["path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (StatusCode::BAD_REQUEST, "path required").into_response();
    };
    let pb = PathBuf::from(raw);
    if !pb.is_dir() {
        return (StatusCode::BAD_REQUEST, "not a directory").into_response();
    }
    let canonical_path = pb.canonicalize().unwrap_or(pb);
    if is_protected_root(&canonical_path) {
        return (
            StatusCode::FORBIDDEN,
            "refusing to add filesystem root or home directory as workspace",
        )
            .into_response();
    }
    let canonical = canonical_path.to_string_lossy().to_string();

    if state.startup_workspaces.contains(&canonical) {
        return json_response(
            StatusCode::OK,
            json!({"path": canonical, "label": leaf_of(&canonical), "source": "startup", "duplicate": true}),
        );
    }
    let mut user = load_user();
    if user.contains(&canonical) {
        return json_response(
            StatusCode::OK,
            json!({"path": canonical, "label": leaf_of(&canonical), "source": "user", "duplicate": true}),
        );
    }
    user.push(canonical.clone());
    if let Err(e) = save_user(&user) {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("persist: {e}")).into_response();
    }
    // 热更新白名单：新连接的 WS 立即可用（ws_loop 每连接读取）
    state
        .workspaces
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .push(canonical.clone());
    let label = leaf_of(&canonical);
    json_response(
        StatusCode::CREATED,
        json!({"path": canonical, "label": label, "source": "user"}),
    )
}

/// DELETE /api/projects {path} —— 仅 user 项可删；startup 项 409。
pub(crate) async fn remove(
    State(state): State<AppState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Some(raw) = body["path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (StatusCode::BAD_REQUEST, "path required").into_response();
    };
    // 目录已被外部删除时按原串匹配（canonical 失败不致命）
    let pb = PathBuf::from(raw);
    let canonical = if pb.is_dir() {
        pb.canonicalize()
            .unwrap_or(pb)
            .to_string_lossy()
            .to_string()
    } else {
        raw.to_string()
    };

    if state.startup_workspaces.contains(&canonical) {
        return json_response(
            StatusCode::CONFLICT,
            json!({"error": "startup 项目不可在此删除（由 --workspace 注入）"}),
        );
    }
    let mut user = load_user();
    let Some(pos) = user.iter().position(|p| *p == canonical) else {
        return (StatusCode::NOT_FOUND, "project not found").into_response();
    };
    user.remove(pos);
    if let Err(e) = save_user(&user) {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("persist: {e}")).into_response();
    }
    state
        .workspaces
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|w| *w != canonical);
    json_response(StatusCode::OK, json!({"ok": true}))
}

/// GET /api/projects/children?path= —— 一级子目录（跳隐藏目录，≤200 条）。
/// path 必须位于允许的项目（或其子目录）内，越界 → 400。
pub(crate) async fn children(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(raw) = q.get("path").map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "path required").into_response();
    };
    let pb = PathBuf::from(raw);
    if !pb.is_dir() {
        return (StatusCode::BAD_REQUEST, "not a directory").into_response();
    }
    let canonical = pb.canonicalize().unwrap_or(pb);
    let live = state.workspaces.read().unwrap_or_else(|e| e.into_inner());
    let within = live.iter().any(|w| {
        let w = PathBuf::from(w);
        canonical == w || canonical.starts_with(&w)
    });
    drop(live);
    if !within {
        return (StatusCode::BAD_REQUEST, "path outside allowed workspaces").into_response();
    }

    let Ok(entries) = std::fs::read_dir(&canonical) else {
        return (StatusCode::BAD_REQUEST, "cannot read directory").into_response();
    };
    let mut dirs: Vec<(String, String)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                return false;
            }
            e.path().is_dir()
        })
        .map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            (name.clone(), e.path().to_string_lossy().to_string())
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    let truncated = dirs.len() > CHILDREN_LIMIT;
    dirs.truncate(CHILDREN_LIMIT);
    let entries: Vec<serde_json::Value> = dirs
        .into_iter()
        .map(|(label, path)| json!({"path": path, "label": label}))
        .collect();
    json_response(
        StatusCode::OK,
        json!({"entries": entries, "truncated": truncated}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_file_roundtrip_and_legacy() {
        // data_dir() 读进程级 env，独占串行（对齐 tests/ws.rs 的做法）
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("NOCODE_DATA_DIR", dir.path());
        assert!(load_user().is_empty());
        save_user(&["/tmp/a".into(), "/tmp/b".into()]).unwrap();
        assert_eq!(
            load_user(),
            vec!["/tmp/a".to_string(), "/tmp/b".to_string()]
        );
        // 旧格式（裸数组）
        std::fs::write(path(), r#"["/tmp/c"]"#).unwrap();
        assert_eq!(load_user(), vec!["/tmp/c".to_string()]);
    }

    #[test]
    fn protected_roots_cover_filesystem_root_home_and_ancestors() {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .expect("home directory known in tests");
        assert!(is_protected_root(Path::new("/")));
        assert!(is_protected_root(Path::new(&home)));
        let parent = Path::new(&home).parent().unwrap();
        assert!(is_protected_root(parent), "{parent:?} 是 home 的祖先");
        // 家目录之下、无关目录不受限
        assert!(!is_protected_root(Path::new(&format!("{home}/git"))));
        assert!(!is_protected_root(Path::new("/tmp")));
        assert!(!is_protected_root(Path::new("/Volumes/x/proj")));
    }

    /// macOS 的 firmlink：`/System/Volumes/Data/Users/<u>` 就是家目录本身，
    /// canonicalize 也不会把它改写回 `/Users/<u>`，只比字符串拦不住。
    #[cfg(target_os = "macos")]
    #[test]
    fn firmlinked_aliases_of_home_are_protected() {
        let home = PathBuf::from(std::env::var("HOME").unwrap())
            .canonicalize()
            .unwrap();
        let data = Path::new("/System/Volumes/Data");
        let Ok(alias) = data.join(home.strip_prefix("/").unwrap()).canonicalize() else {
            return;
        };
        assert!(!alias.starts_with(&home), "{alias:?}");
        assert!(is_protected_root(&alias));
        assert!(is_protected_root(alias.parent().unwrap()));
        assert!(is_protected_root(data));
        assert!(!is_protected_root(&alias.join("git")));
    }
}
