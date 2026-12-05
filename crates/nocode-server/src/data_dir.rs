//! 设置里的数据存储路径（原版 `setting/settingService.ts` 的 `dataBaseDir`、
//! `desktop/src/main/desktopDataBaseDirBootstrap.ts`）。
//!
//! 数据根是 `<数据存储路径>/.nocode`，数据存储路径默认是家目录。改路径时先把当前数据根复制过去
//! （已有的文件不覆盖，跳过 `setting.json*` 和符号链接，旧数据留着），复制成功才把新路径写进
//! 默认数据根下的 `v2/setting.json`。进程启动时读一次，所以重启后生效。
//!
//! 和原版的出入：整个数据根都复制（原版只复制 `.zcode/v2`，这边会话、配置不在 `v2` 下）；
//! `NOCODE_DATA_DIR` 指定了数据目录时不能改；不检查 Windows 安装目录。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use nocode_providers::config::{self, DATA_DIR_NAME};
use serde_json::json;

fn json_response(value: serde_json::Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// 规范化后比较；不存在的路径按原样比。
fn same_path(a: &Path, b: &Path) -> bool {
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(a) == canonical(b)
}

/// 设置里的数据存储路径和这个进程正在用的数据目录。
pub(crate) async fn settings_data_dir() -> Response {
    let default_base = config::default_base_dir();
    let base = config::data_base_dir_setting().unwrap_or_else(|| default_base.clone());
    let active = config::data_dir();
    let env_override = config::env_data_dir().is_some();
    json_response(json!({
        "base_dir": path_text(&base),
        "default_base_dir": path_text(&default_base),
        "data_dir": path_text(&active),
        "env_override": env_override,
        // 改了路径还没重启
        "restart_required": !env_override && !same_path(&base.join(DATA_DIR_NAME), &active),
    }))
}

/// 同一时间只做一次复制。
static COPYING: AtomicBool = AtomicBool::new(false);

struct CopyingGuard;

impl Drop for CopyingGuard {
    fn drop(&mut self) {
        COPYING.store(false, Ordering::SeqCst);
    }
}

/// 改数据存储路径：校验 → 复制当前数据根到 `<新路径>/.nocode` → 写设置。复制失败时设置不变。
pub(crate) async fn save_data_dir(axum::Json(body): axum::Json<serde_json::Value>) -> Response {
    if config::env_data_dir().is_some() {
        return (
            StatusCode::CONFLICT,
            "data directory is set by NOCODE_DATA_DIR",
        )
            .into_response();
    }
    let Some(base) = body["base_dir"]
        .as_str()
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
    else {
        return (StatusCode::BAD_REQUEST, "base_dir required").into_response();
    };
    let base = PathBuf::from(base);
    if COPYING.swap(true, Ordering::SeqCst) {
        return (StatusCode::CONFLICT, "data copy already in progress").into_response();
    }
    let _guard = CopyingGuard;
    let source = config::data_dir();
    let home = config::default_base_dir();
    let outcome = tokio::task::spawn_blocking(move || {
        let change = prepare(&base, &source, &home)?;
        nocode_core::app_settings::set_data_base_dir(change.setting.as_deref())
            .map_err(Rejected::Failed)?;
        Ok::<_, Rejected>((change, source))
    })
    .await;
    match outcome {
        Ok(Ok((change, source))) => json_response(json!({
            "ok": true,
            "base_dir": path_text(&change.base),
            "data_dir": path_text(&change.target),
            "copied": change.copied,
            "restart_required": !same_path(&change.target, &source),
        })),
        Ok(Err(Rejected::Invalid(reason))) => (StatusCode::BAD_REQUEST, reason).into_response(),
        Ok(Err(Rejected::Failed(reason))) => {
            tracing::warn!("data directory change failed: {reason}");
            (StatusCode::INTERNAL_SERVER_ERROR, reason).into_response()
        }
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

#[derive(Debug)]
enum Rejected {
    /// 选的目录不能用
    Invalid(String),
    /// 复制或写设置失败
    Failed(String),
}

#[derive(Debug)]
struct Change {
    /// 规范化后的数据存储路径
    base: PathBuf,
    /// 新的数据根
    target: PathBuf,
    /// 要写进设置的值：家目录写空
    setting: Option<PathBuf>,
    copied: usize,
}

/// 校验新的数据存储路径，把 `source` 复制到它下面的 `.nocode`。
fn prepare(base: &Path, source: &Path, home: &Path) -> Result<Change, Rejected> {
    if !base.is_absolute() {
        return Err(Rejected::Invalid(
            "base_dir must be an absolute path".into(),
        ));
    }
    let base = std::fs::canonicalize(base)
        .map_err(|error| Rejected::Invalid(format!("{}: {error}", base.display())))?;
    if !base.is_dir() {
        return Err(Rejected::Invalid(format!(
            "{} is not a directory",
            base.display()
        )));
    }
    let target = base.join(DATA_DIR_NAME);
    let mut copied = 0;
    // 还没有数据（第一次启动就改路径）时没什么要复制
    if let Ok(source) = std::fs::canonicalize(source) {
        let target = std::fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
        if target != source {
            if target.starts_with(&source) {
                return Err(Rejected::Invalid(
                    "the new data directory is inside the current one".into(),
                ));
            }
            copied = copy_tree(&source, &target)
                .map_err(|error| Rejected::Failed(format!("copy data: {error}")))?;
        }
    }
    let home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    Ok(Change {
        setting: (base != home).then(|| base.clone()),
        base,
        target,
        copied,
    })
}

/// 引导设置文件不跟着搬（原版跳过 `setting.json` 和 `setting.json.*`）。
fn is_bootstrap_setting(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name == "setting.json" || name.starts_with("setting.json."))
}

/// 把 `source` 下的目录和文件复制到 `target`，返回复制的文件数。已有的文件不覆盖，
/// 跳过引导设置文件、符号链接和别的特殊文件；新建的目录照搬原目录的权限。
fn copy_tree(source: &Path, target: &Path) -> std::io::Result<usize> {
    // 先列完再复制：目标在源目录旁边时不会把刚写的文件又列进来
    let (mut dirs, mut files) = (vec![PathBuf::new()], Vec::new());
    let mut index = 0;
    while index < dirs.len() {
        let relative = dirs[index].clone();
        index += 1;
        for entry in std::fs::read_dir(source.join(&relative))? {
            let entry = entry?;
            let name = entry.file_name();
            if is_bootstrap_setting(&name) {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(relative.join(&name));
            } else if kind.is_file() {
                files.push(relative.join(&name));
            }
        }
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    for relative in &dirs {
        let to = target.join(relative);
        if std::fs::symlink_metadata(&to).is_err() {
            std::fs::create_dir(&to)?;
            std::fs::set_permissions(&to, std::fs::metadata(source.join(relative))?.permissions())?;
        }
    }
    let mut copied = 0;
    for relative in &files {
        let to = target.join(relative);
        if std::fs::symlink_metadata(&to).is_ok() {
            continue;
        }
        std::fs::copy(source.join(relative), &to)?;
        copied += 1;
    }
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn copies_without_overwriting_and_skips_the_bootstrap_setting() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("home/.nocode");
        write(&source.join("config.toml"), "new");
        write(&source.join("v2/setting.json"), "{}");
        write(&source.join("v2/setting.json.tmp"), "{}");
        write(&source.join("v2/settings.json"), "kept");
        write(&source.join("sessions/a.jsonl"), "a");
        std::fs::create_dir_all(source.join("empty")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(source.join("config.toml"), source.join("link")).unwrap();
        let base = root.path().join("disk");
        write(&base.join(".nocode/config.toml"), "existing");

        let change = prepare(&base, &source, &root.path().join("home")).unwrap();
        let target = std::fs::canonicalize(&base).unwrap().join(".nocode");
        assert_eq!(change.target, target);
        assert_eq!(change.setting.as_deref(), Some(target.parent().unwrap()));
        assert_eq!(change.copied, 2, "settings.json and the session");
        assert_eq!(read(&target.join("config.toml")), "existing");
        assert_eq!(read(&target.join("sessions/a.jsonl")), "a");
        assert_eq!(read(&target.join("v2/settings.json")), "kept");
        assert!(!target.join("v2/setting.json").exists());
        assert!(!target.join("v2/setting.json.tmp").exists());
        assert!(target.join("empty").is_dir());
        assert!(std::fs::symlink_metadata(target.join("link")).is_err());
        assert_eq!(
            read(&source.join("sessions/a.jsonl")),
            "a",
            "old data stays"
        );
    }

    #[test]
    fn choosing_home_clears_the_setting_and_bad_targets_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let source = home.join(".nocode");
        write(&source.join("config.toml"), "x");

        let change = prepare(&home, &source, &home).unwrap();
        assert_eq!(
            (change.setting, change.copied),
            (None, 0),
            "same root: nothing to copy"
        );

        let invalid = |base: &Path| match prepare(base, &source, &home) {
            Err(Rejected::Invalid(reason)) => reason,
            other => panic!("{base:?}: {other:?}"),
        };
        assert!(invalid(Path::new("relative/dir")).contains("absolute"));
        invalid(&root.path().join("missing"));
        assert!(invalid(&source.join("config.toml")).contains("not a directory"));
        assert!(invalid(&source).contains("inside"));
        std::fs::create_dir_all(source.join("nested")).unwrap();
        assert!(invalid(&source.join("nested")).contains("inside"));

        // 还没有数据：直接写设置
        let fresh = root.path().join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        let change = prepare(&fresh, &root.path().join("none/.nocode"), &home).unwrap();
        assert_eq!(change.copied, 0);
        assert!(change.setting.is_some());
    }
}
