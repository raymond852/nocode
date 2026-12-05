//! 「在编辑器中打开」（原版 desktop/main/editors.ts + openInEditor.ts）。
//!
//! 探测本机装了哪些编辑器、终端和文件管理器，用选中的应用打开工作区里的路径。
//! 只启动这张表里的应用，路径必须在运行时工作区内。
//!
//! 文件的「打开方式」（原版 desktop/main/file-open-apps）：macOS 问 Launch Services 哪些应用能打开
//! 这个文件；其余平台先用编辑器表，再加系统默认应用。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::OnceCell;

use crate::AppState;

const PLIST_TIMEOUT: Duration = Duration::from_millis(3000);
const SIPS_TIMEOUT: Duration = Duration::from_millis(5000);
/// CLI 入口多半转交给已运行的应用后立刻退出，也有一直前台跑的：
/// 等这么久还没退就算打开了，留在后台回收。
const LAUNCH_WAIT: Duration = Duration::from_secs(5);
const ICON_SIZE: u32 = 32;
/// Launch Services 查询偶尔要一两秒（冷启动、应用多）。
#[cfg(target_os = "macos")]
const APPS_TIMEOUT: Duration = Duration::from_secs(8);
/// 「打开方式」里不列的条目：终端、文件管理器打开的是目录，不是文件。
#[cfg(not(target_os = "macos"))]
const NOT_FILE_APPS: &[&str] = &[
    "terminal",
    "iterm2",
    "ghostty",
    "warp",
    "finder",
    "qspace",
    "qspace-pro",
    "explorer",
];

/// 编辑器表：id、显示名、.app 路径、CLI 命令。
#[cfg(any(target_os = "macos", test))]
const MAC_EDITORS: &[(&str, &str, &str, Option<&str>)] = &[
    (
        "vscode",
        "VS Code",
        "/Applications/Visual Studio Code.app",
        Some("code"),
    ),
    (
        "vscode-insiders",
        "VS Code Insiders",
        "/Applications/Visual Studio Code - Insiders.app",
        Some("code-insiders"),
    ),
    (
        "cursor",
        "Cursor",
        "/Applications/Cursor.app",
        Some("cursor"),
    ),
    ("trae", "Trae", "/Applications/Trae.app", None),
    ("zed", "Zed", "/Applications/Zed.app", Some("zed")),
    (
        "sublime",
        "Sublime Text",
        "/Applications/Sublime Text.app",
        Some("subl"),
    ),
    (
        "codebuddy",
        "CodeBuddy",
        "/Applications/CodeBuddy.app",
        None,
    ),
    ("qoder", "Qoder", "/Applications/Qoder.app", None),
    (
        "idea",
        "IntelliJ IDEA",
        "/Applications/IntelliJ IDEA.app",
        Some("idea"),
    ),
    (
        "idea-ce",
        "IntelliJ IDEA CE",
        "/Applications/IntelliJ IDEA CE.app",
        Some("idea"),
    ),
    (
        "webstorm",
        "WebStorm",
        "/Applications/WebStorm.app",
        Some("webstorm"),
    ),
    (
        "pycharm",
        "PyCharm",
        "/Applications/PyCharm.app",
        Some("pycharm"),
    ),
    (
        "goland",
        "GoLand",
        "/Applications/GoLand.app",
        Some("goland"),
    ),
    (
        "phpstorm",
        "PhpStorm",
        "/Applications/PhpStorm.app",
        Some("phpstorm"),
    ),
    ("rider", "Rider", "/Applications/Rider.app", Some("rider")),
    ("clion", "CLion", "/Applications/CLion.app", Some("clion")),
    (
        "rubymine",
        "RubyMine",
        "/Applications/RubyMine.app",
        Some("rubymine"),
    ),
    (
        "datagrip",
        "DataGrip",
        "/Applications/DataGrip.app",
        Some("datagrip"),
    ),
    (
        "terminal",
        "Terminal",
        "/System/Applications/Utilities/Terminal.app",
        None,
    ),
    ("iterm2", "iTerm", "/Applications/iTerm.app", None),
    ("ghostty", "Ghostty", "/Applications/Ghostty.app", None),
    ("warp", "Warp", "/Applications/Warp.app", None),
    (
        "finder",
        "Finder",
        "/System/Library/CoreServices/Finder.app",
        None,
    ),
    ("qspace", "QSpace", "/Applications/QSpace.app", None),
    (
        "qspace-pro",
        "QSpace Pro",
        "/Applications/QSpace Pro.app",
        None,
    ),
];

/// 本机一个可用的打开目标。
struct EditorDef {
    id: &'static str,
    name: &'static str,
    /// macOS 是 .app 目录，Windows 是 exe；取第一个存在的。
    app_paths: Vec<String>,
    command: Option<&'static str>,
    /// Windows 上 PATH 里常是 `bin\code.cmd`，真实 exe 在它旁边。
    #[cfg(any(windows, test))]
    windows_apps: &'static [&'static str],
}

#[cfg(any(target_os = "macos", test))]
fn mac_defs() -> Vec<EditorDef> {
    MAC_EDITORS
        .iter()
        .map(|(id, name, app, command)| EditorDef {
            id,
            name,
            app_paths: vec![app.to_string()],
            command: *command,
            #[cfg(any(windows, test))]
            windows_apps: &[],
        })
        .collect()
}

#[cfg(any(windows, test))]
fn windows_defs(
    env: &dyn Fn(&str) -> Option<String>,
    list_dir: &dyn Fn(&str) -> Vec<String>,
) -> Vec<EditorDef> {
    let drive = env("SystemDrive").unwrap_or_else(|| "C:".to_string());
    let mut program_files: Vec<String> = Vec::new();
    for root in [
        env("ProgramFiles"),
        env("ProgramFiles(x86)"),
        Some(format!("{drive}\\Program Files")),
        Some(format!("{drive}\\Program Files (x86)")),
    ]
    .into_iter()
    .flatten()
    {
        if !program_files.contains(&root) {
            program_files.push(root);
        }
    }
    let local_programs = format!(
        "{}\\Programs",
        env("LOCALAPPDATA").unwrap_or_else(|| format!("{drive}\\Users\\Default\\AppData\\Local"))
    );
    // 用户级安装优先，再看 Program Files
    let installed_at = |relative: &[&str]| -> Vec<String> {
        relative
            .iter()
            .map(|path| format!("{local_programs}\\{path}"))
            .chain(relative.iter().flat_map(|path| {
                program_files
                    .iter()
                    .map(move |root| format!("{root}\\{path}"))
            }))
            .collect()
    };
    // JetBrains 目录带版本号，名字倒序让新版本在前
    let jetbrains = |prefix: &str, exe: &str| -> Vec<String> {
        let mut roots: Vec<String> = program_files
            .iter()
            .map(|root| format!("{root}\\JetBrains"))
            .collect();
        roots.push(format!("{local_programs}\\JetBrains"));
        let prefix = prefix.to_lowercase();
        let mut found = Vec::new();
        for root in roots {
            let mut names: Vec<String> = list_dir(&root)
                .into_iter()
                .filter(|name| name.to_lowercase().starts_with(&prefix))
                .collect();
            names.sort_by(|left, right| right.cmp(left));
            found.extend(
                names
                    .into_iter()
                    .map(|name| format!("{root}\\{name}\\bin\\{exe}")),
            );
        }
        found
    };
    let windir = env("WINDIR").unwrap_or_else(|| "C:\\Windows".to_string());
    let def = |id, name, app_paths, command, windows_apps| EditorDef {
        id,
        name,
        app_paths,
        command,
        windows_apps,
    };
    vec![
        def(
            "explorer",
            "资源管理器",
            vec![format!("{windir}\\explorer.exe")],
            None,
            &[],
        ),
        def(
            "vscode",
            "VS Code",
            installed_at(&["Microsoft VS Code\\Code.exe"]),
            Some("code"),
            &["Code.exe"],
        ),
        def(
            "vscode-insiders",
            "VS Code Insiders",
            installed_at(&["Microsoft VS Code Insiders\\Code - Insiders.exe"]),
            Some("code-insiders"),
            &["Code - Insiders.exe"],
        ),
        def(
            "cursor",
            "Cursor",
            installed_at(&["Cursor\\Cursor.exe"]),
            Some("cursor"),
            &["Cursor.exe"],
        ),
        def(
            "trae",
            "Trae",
            installed_at(&[
                "Trae\\Trae.exe",
                "Trae CN\\Trae.exe",
                "Trae CN\\Trae CN.exe",
            ]),
            None,
            &[],
        ),
        def(
            "idea",
            "IntelliJ IDEA",
            jetbrains("IntelliJ IDEA", "idea64.exe"),
            None,
            &[],
        ),
        def(
            "webstorm",
            "WebStorm",
            jetbrains("WebStorm", "webstorm64.exe"),
            None,
            &[],
        ),
        def(
            "pycharm",
            "PyCharm",
            jetbrains("PyCharm", "pycharm64.exe"),
            None,
            &[],
        ),
        def(
            "goland",
            "GoLand",
            jetbrains("GoLand", "goland64.exe"),
            None,
            &[],
        ),
        def(
            "clion",
            "CLion",
            jetbrains("CLion", "clion64.exe"),
            None,
            &[],
        ),
    ]
}

#[cfg(windows)]
fn platform_defs() -> Vec<EditorDef> {
    let list_dir = |root: &str| -> Vec<String> {
        std::fs::read_dir(root)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().is_dir())
                    .map(|entry| entry.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    windows_defs(&|name| std::env::var(name).ok(), &list_dir)
}

#[cfg(target_os = "macos")]
fn platform_defs() -> Vec<EditorDef> {
    mac_defs()
}

/// 其余平台没有编辑器表（原版只覆盖 macOS 和 Windows），列表为空，页面不显示按钮。
#[cfg(not(any(windows, target_os = "macos")))]
fn platform_defs() -> Vec<EditorDef> {
    Vec::new()
}

/// `where.exe` 找到的 shim 旁边的真实 exe，表里的固定路径都不存在时用。
#[cfg(windows)]
async fn windows_command_app_paths(def: &EditorDef) -> Vec<String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const WHERE_TIMEOUT: Duration = Duration::from_millis(1000);
    let (Some(command), false) = (def.command, def.windows_apps.is_empty()) else {
        return Vec::new();
    };
    let mut query = Command::new("where.exe");
    query.arg(command).creation_flags(CREATE_NO_WINDOW);
    let Some(output) = run_for_output(query, WHERE_TIMEOUT).await else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for line in String::from_utf8_lossy(&output).lines() {
        let shim = Path::new(line.trim());
        let dirs = [shim.parent(), shim.parent().and_then(Path::parent)];
        for dir in dirs.into_iter().flatten() {
            for name in def.windows_apps {
                found.push(dir.join(name).to_string_lossy().to_string());
            }
        }
    }
    found
}

async fn resolve_app_path(def: &EditorDef) -> Option<String> {
    #[allow(unused_mut)]
    let mut candidates = def.app_paths.clone();
    #[cfg(windows)]
    candidates.extend(windows_command_app_paths(def).await);
    candidates.into_iter().find(|path| Path::new(path).exists())
}

#[derive(Debug, Clone, Serialize)]
struct EditorInfo {
    id: &'static str,
    name: &'static str,
    /// PNG data URL；取不到图标时为空，页面用通用图标。
    icon: Option<String>,
}

struct Installed {
    info: EditorInfo,
    app_path: String,
    command: Option<&'static str>,
}

/// 探测一次，应用生命周期内不变。
async fn installed() -> &'static [Installed] {
    static CACHE: OnceCell<Vec<Installed>> = OnceCell::const_new();
    CACHE
        .get_or_init(|| async {
            let probes = platform_defs().into_iter().map(|def| async move {
                let app_path = resolve_app_path(&def).await?;
                let icon = icon_data_url(&app_path).await;
                Some(Installed {
                    info: EditorInfo {
                        id: def.id,
                        name: def.name,
                        icon,
                    },
                    app_path,
                    command: def.command,
                })
            });
            futures::future::join_all(probes)
                .await
                .into_iter()
                .flatten()
                .collect()
        })
        .await
}

async fn run_for_output(mut command: Command, timeout: Duration) -> Option<Vec<u8>> {
    command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .ok()?
        .ok()?;
    output.status.success().then_some(output.stdout)
}

async fn icon_data_url(app_path: &str) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let app = Path::new(app_path);
    let mut plutil = Command::new("plutil");
    plutil
        .args(["-convert", "json", "-o", "-"])
        .arg(app.join("Contents").join("Info.plist"));
    let raw = run_for_output(plutil, PLIST_TIMEOUT).await?;
    let plist: Value = serde_json::from_slice(&raw).ok()?;
    let icns = resolve_icon_file(&app.join("Contents").join("Resources"), &icon_names(&plist))?;
    let png = convert_icns(&icns).await?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(png);
    Some(format!("data:image/png;base64,{encoded}"))
}

/// Info.plist 里可能写图标的字段，按优先级。
fn icon_names(plist: &Value) -> Vec<String> {
    let primary = &plist["CFBundleIcons"]["CFBundlePrimaryIcon"];
    let as_list = |value: &Value| -> Vec<Value> { value.as_array().cloned().unwrap_or_default() };
    [plist["CFBundleIconFile"].clone()]
        .into_iter()
        .chain(as_list(&plist["CFBundleIconFiles"]))
        .chain(as_list(&primary["CFBundleIconFiles"]))
        .chain([
            primary["CFBundleIconName"].clone(),
            plist["CFBundleIconName"].clone(),
        ])
        .filter_map(|value| {
            value
                .as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .collect()
}

/// 必须是文件：Ghostty 这类应用有同名资源目录。
fn resolve_icon_file(resources: &Path, names: &[String]) -> Option<PathBuf> {
    names
        .iter()
        .flat_map(|name| {
            let with_suffix = (!name.ends_with(".icns")).then(|| format!("{name}.icns"));
            [Some(name.clone()), with_suffix].into_iter().flatten()
        })
        .map(|file| resources.join(file))
        .find(|path| path.is_file())
}

async fn convert_icns(icns: &Path) -> Option<Vec<u8>> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = nocode_providers::config::data_dir()
        .join("editor-icon")
        .join(format!(
            "icon-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
    std::fs::create_dir_all(&dir).ok()?;
    let target = dir.join("icon.png");
    let mut sips = Command::new("sips");
    sips.args(["-s", "format", "png", "--resampleHeightWidthMax"])
        .arg(ICON_SIZE.to_string())
        .arg(icns)
        .arg("--out")
        .arg(&target)
        .stdout(Stdio::null());
    let converted = run_for_output(sips, SIPS_TIMEOUT).await;
    let png = converted.and_then(|_| std::fs::read(&target).ok());
    let _ = std::fs::remove_dir_all(&dir);
    png.filter(|bytes| !bytes.is_empty())
}

#[derive(Debug, PartialEq, Eq)]
struct Launch {
    program: String,
    args: Vec<String>,
    /// explorer.exe 把请求转给已运行的进程后可能以 1 退出，退出码不算数。
    ignore_status: bool,
}

impl Launch {
    fn new(program: &str, args: &[&str]) -> Self {
        Self {
            program: program.to_string(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            ignore_status: false,
        }
    }

    fn lenient(mut self) -> Self {
        self.ignore_status = true;
        self
    }
}

/// 依次尝试的启动方式：先 CLI，再回落到应用本身。
fn launch_plan(
    editor: &str,
    app_path: &str,
    command: Option<&str>,
    path: &str,
    is_file: bool,
    windows: bool,
) -> Vec<Launch> {
    match editor {
        "finder" if is_file => vec![Launch::new("open", &["-R", path])],
        "finder" => vec![Launch::new("open", &[path])],
        "explorer" if is_file => vec![Launch::new(app_path, &["/select,", path]).lenient()],
        "explorer" => vec![Launch::new(app_path, &[path]).lenient()],
        _ => {
            let direct = if windows {
                Launch::new(app_path, &[path])
            } else {
                Launch::new("open", &["-a", app_path, path])
            };
            let cli = command.map(|command| Launch::new(command, &[path]));
            cli.into_iter().chain([direct]).collect()
        }
    }
}

async fn run_launch(launch: &Launch) -> Result<(), String> {
    let mut child = Command::new(&launch.program)
        .args(&launch.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    match tokio::time::timeout(LAUNCH_WAIT, child.wait()).await {
        Err(_) => {
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
            Ok(())
        }
        Ok(Err(error)) => Err(error.to_string()),
        Ok(Ok(status)) if status.success() || launch.ignore_status => Ok(()),
        Ok(Ok(status)) => Err(format!("{} exited with {status}", launch.program)),
    }
}

/// 路径必须在运行时工作区内，或在设置页会打开的数据目录里（canonical 比较）。
fn allowed_target(state: &AppState, raw: &str) -> Option<PathBuf> {
    let canonical = Path::new(raw).canonicalize().ok()?;
    let workspaces: Vec<PathBuf> = {
        let list = state.workspaces.read().unwrap_or_else(|e| e.into_inner());
        list.iter().map(PathBuf::from).collect()
    };
    let allowed = workspaces.iter().any(|root| canonical.starts_with(root))
        || settings_roots().iter().any(|root| canonical.starts_with(root))
        // 软链导入的技能，真实路径在所有根之外
        || nocode_core::skill_settings::is_listed_skill_file(
            &workspaces,
            &canonical,
            &nocode_core::skill_settings::SkillPaths::current(),
        );
    allowed.then_some(canonical)
}

/// 设置页「打开」的文件所在目录：工作区记忆、用户级技能。
fn settings_roots() -> Vec<PathBuf> {
    let skills = nocode_core::skill_settings::SkillPaths::current();
    [
        nocode_core::memories::projects_root(),
        skills.user_root,
        skills.agents_root,
    ]
    .into_iter()
    .filter_map(|root| root.canonicalize().ok())
    .collect()
}

/// `canonicalize` 在 Windows 上给 `\\?\C:\…`，应用不认这种写法。
fn launch_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => rest.to_string(),
        _ => text.to_string(),
    }
}

/// GET /api/editors
pub(crate) async fn list() -> Response {
    let editors: Vec<&EditorInfo> = installed().await.iter().map(|entry| &entry.info).collect();
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&editors).unwrap_or_else(|_| "[]".into()),
    )
        .into_response()
}

/// NSWorkspace 直接读 Launch Services 的文件关联，不维护应用白名单（原版 mac.ts 原样）。
#[cfg(target_os = "macos")]
const MAC_APPLICATION_QUERY: &str = r#"
ObjC.import('AppKit');
function run(argv) {
  var file = $.NSURL.fileURLWithPath(argv[0]);
  var workspace = $.NSWorkspace.sharedWorkspace;
  var urls = workspace.URLsForApplicationsToOpenURL(file);
  var defaultUrl = workspace.URLForApplicationToOpenURL(file);
  var defaultPath = defaultUrl ? ObjC.unwrap(defaultUrl.URLByResolvingSymlinksInPath.path) : '';
  var result = [];
  for (var i = 0; i < urls.count; i++) {
    var url = urls.objectAtIndex(i);
    var bundle = $.NSBundle.bundleWithURL(url);
    var path = ObjC.unwrap(url.URLByResolvingSymlinksInPath.path);
    var bundleId = ObjC.unwrap(bundle.bundleIdentifier);
    var version = bundle.objectForInfoDictionaryKey('CFBundleShortVersionString');
    var name = bundle.objectForInfoDictionaryKey('CFBundleDisplayName');
    if (!name) name = bundle.objectForInfoDictionaryKey('CFBundleName');
    result.push({
      key: path,
      iconPath: path,
      identity: bundleId ? 'darwin-bundle:' + bundleId.toLowerCase() : 'darwin-path:' + path,
      version: version ? ObjC.unwrap(version) : '',
      name: name ? ObjC.unwrap(name) : ObjC.unwrap($.NSFileManager.defaultManager.displayNameAtPath(url.path)),
      isDefault: path === defaultPath
    });
  }
  return JSON.stringify(result);
}"#;

/// 逐项解析查询结果：缺路径、缺名字、`isDefault` 不是布尔值的那一项跳过，不连累整张表
/// （原版 `parseNativeApplicationList`；比如 Xcode 里带的 Instruments 读不出名字）。
#[cfg(any(target_os = "macos", test))]
fn parse_native_apps(raw: &[u8]) -> Vec<NativeApp> {
    let text = String::from_utf8_lossy(raw);
    let Ok(serde_json::Value::Array(items)) =
        serde_json::from_str(text.trim_start_matches('\u{feff}'))
    else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| serde_json::from_value::<NativeApp>(item).ok())
        .filter(|app| !app.key.is_empty() && !app.name.is_empty())
        .collect()
}

/// 系统查出的一个能打开文件的应用。
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct NativeApp {
    /// 应用路径。
    key: String,
    name: String,
    /// bundle id；同一个应用的多份安装共用。
    #[serde(default)]
    identity: String,
    #[serde(default)]
    version: String,
    #[serde(rename = "isDefault")]
    is_default: bool,
}

#[cfg(any(target_os = "macos", test))]
impl NativeApp {
    fn identity(&self) -> String {
        let identity = self.identity.trim();
        if identity.is_empty() {
            format!("path:{}", self.key)
        } else {
            identity.to_string()
        }
    }
}

/// 系统目录里的安装优先于用户目录，其余最后。
#[cfg(any(target_os = "macos", test))]
fn installation_rank(key: &str) -> u8 {
    let path = key.to_lowercase();
    let system = [
        "/applications/",
        "/system/applications/",
        "/system/library/coreservices/",
    ];
    if system.iter().any(|root| path.starts_with(root)) {
        return 0;
    }
    let mut parts = path.splitn(4, '/');
    let user_apps = (parts.next(), parts.next(), parts.next(), parts.next());
    match user_apps {
        (Some(""), Some("users"), Some(_), Some(rest)) if rest.starts_with("applications/") => 1,
        _ => 2,
    }
}

/// 数字按数值比（`localeCompare` 的 `numeric: true`）：`10.2` 比 `9.1` 新。
#[cfg(any(target_os = "macos", test))]
fn natural_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    fn chunks(value: &str) -> Vec<(bool, &str)> {
        let mut out = Vec::new();
        let mut start = 0;
        let bytes = value.as_bytes();
        for index in 1..=bytes.len() {
            let boundary = index == bytes.len()
                || bytes[index].is_ascii_digit() != bytes[index - 1].is_ascii_digit();
            if boundary {
                out.push((bytes[start].is_ascii_digit(), &value[start..index]));
                start = index;
            }
        }
        out
    }
    let (a, b) = (chunks(left), chunks(right));
    for ((a_digit, a_text), (b_digit, b_text)) in a.iter().zip(b.iter()) {
        let order = if *a_digit && *b_digit {
            let (x, y) = (
                a_text.trim_start_matches('0'),
                b_text.trim_start_matches('0'),
            );
            x.len().cmp(&y.len()).then_with(|| x.cmp(y))
        } else {
            a_text.cmp(b_text)
        };
        if order.is_ne() {
            return order;
        }
    }
    a.len().cmp(&b.len())
}

/// 同一个应用留一份（默认的、系统目录的、版本新的优先），重名的后面加上身份，默认应用排最前
/// （原版 deduplicateApplications）。
#[cfg(any(target_os = "macos", test))]
fn dedupe_apps(apps: Vec<NativeApp>) -> Vec<NativeApp> {
    let prefer = |left: &NativeApp, right: &NativeApp| {
        right
            .is_default
            .cmp(&left.is_default)
            .then_with(|| installation_rank(&left.key).cmp(&installation_rank(&right.key)))
            .then_with(|| natural_cmp(&right.version, &left.version))
            .then_with(|| left.key.cmp(&right.key))
    };
    let mut unique: Vec<NativeApp> = Vec::new();
    for app in apps {
        if app.key.is_empty() || app.name.trim().is_empty() {
            continue;
        }
        match unique
            .iter_mut()
            .find(|kept| kept.identity() == app.identity())
        {
            Some(kept) if prefer(&app, kept).is_lt() => *kept = app,
            Some(_) => {}
            None => unique.push(app),
        }
    }
    let mut names: HashMap<String, usize> = HashMap::new();
    for app in &unique {
        *names.entry(app.name.trim().to_lowercase()).or_default() += 1;
    }
    for app in &mut unique {
        if names[&app.name.trim().to_lowercase()] > 1 {
            let identity = app.identity();
            let shown = identity
                .split_once(':')
                .map_or(identity.as_str(), |(_, rest)| rest);
            app.name = format!("{} ({shown})", app.name);
        }
    }
    unique.sort_by_key(|app| !app.is_default);
    unique
}

/// macOS：问 Launch Services。查不出来就是空列表，界面只给「默认应用」。
#[cfg(target_os = "macos")]
async fn native_apps(path: &Path) -> Vec<NativeApp> {
    let mut query = Command::new("/usr/bin/osascript");
    query
        .args(["-l", "JavaScript", "-e", MAC_APPLICATION_QUERY])
        .arg(path);
    let Some(raw) = run_for_output(query, APPS_TIMEOUT).await else {
        return Vec::new();
    };
    dedupe_apps(parse_native_apps(&raw))
}

/// 应用图标转一次就记住：同一个应用在不同文件的菜单里反复出现。
#[cfg(target_os = "macos")]
async fn cached_icon(app_path: &str) -> Option<String> {
    use std::sync::{Mutex, OnceLock};
    static ICONS: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    let cache = ICONS.get_or_init(Default::default);
    if let Some(icon) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(app_path)
    {
        return icon.clone();
    }
    let icon = icon_data_url(app_path).await;
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(app_path.to_string(), icon.clone());
    icon
}

/// 「打开方式」里的一个应用。
#[derive(Debug, Clone, PartialEq, Serialize)]
struct FileApp {
    /// macOS 是应用路径，其余平台是编辑器 id。打开时原样传回，服务端按重新查出的列表核对。
    id: String,
    name: String,
    is_default: bool,
    /// PNG data URL；取不到时界面用通用图标。
    icon: Option<String>,
}

/// 能打开这个文件的应用。`icons` 为 false 时不取图标（打开前的核对用不着）。
async fn file_apps(path: &Path, icons: bool) -> Vec<FileApp> {
    #[cfg(target_os = "macos")]
    {
        let apps = native_apps(path).await;
        let icon_list = futures::future::join_all(apps.iter().map(|app| async move {
            if icons {
                cached_icon(&app.key).await
            } else {
                None
            }
        }))
        .await;
        apps.into_iter()
            .zip(icon_list)
            .map(|(app, icon)| FileApp {
                id: app.key,
                name: app.name,
                is_default: app.is_default,
                icon,
            })
            .collect()
    }
    // 其余平台还没有系统关联查询：列编辑器，界面另给「使用默认应用打开」
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (path, icons);
        installed()
            .await
            .iter()
            .filter(|entry| !NOT_FILE_APPS.contains(&entry.info.id))
            .map(|entry| FileApp {
                id: entry.info.id.to_string(),
                name: entry.info.name.to_string(),
                is_default: false,
                icon: entry.info.icon.clone(),
            })
            .collect()
    }
}

/// 用系统默认应用打开文件。
fn default_open_plan(path: &str, os: &str) -> Launch {
    match os {
        "macos" => Launch::new("open", &["--", path]),
        "windows" => Launch::new("explorer", &[path]).lenient(),
        _ => Launch::new("xdg-open", &[path]),
    }
}

/// 用「打开方式」里选的应用打开文件。
async fn app_open_plan(app: &str, path: &str) -> Vec<Launch> {
    if cfg!(target_os = "macos") {
        return vec![Launch::new("open", &["-a", app, "--", path])];
    }
    let Some(entry) = installed().await.iter().find(|entry| entry.info.id == app) else {
        return Vec::new();
    };
    launch_plan(
        entry.info.id,
        &entry.app_path,
        entry.command,
        path,
        true,
        cfg!(windows),
    )
}

/// 依次试，第一个成功的算数。
async fn run_plan(plan: &[Launch]) -> Result<(), String> {
    let mut failure = String::from("no way to open this file");
    for launch in plan {
        match run_launch(launch).await {
            Ok(()) => return Ok(()),
            Err(error) => failure = error,
        }
    }
    Err(failure)
}

/// GET /api/editors/apps?path=：能打开这个文件的应用，默认应用在最前。
pub(crate) async fn apps(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(target) = q.get("path").and_then(|raw| allowed_target(&state, raw)) else {
        return (StatusCode::BAD_REQUEST, "path is not in an open workspace").into_response();
    };
    let apps = if target.is_file() {
        file_apps(&target, true).await
    } else {
        Vec::new()
    };
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&apps).unwrap_or_else(|_| "[]".into()),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub(crate) struct OpenWithRequest {
    path: String,
    /// `GET /api/editors/apps` 给的 id；不给就用系统默认应用打开。
    #[serde(default)]
    app: Option<String>,
}

/// POST /api/editors/open-with {path, app?}：要用的应用必须在这次给这个文件重新查出的列表里。
pub(crate) async fn open_with(
    State(state): State<AppState>,
    axum::Json(request): axum::Json<OpenWithRequest>,
) -> Response {
    let Some(target) = allowed_target(&state, &request.path).filter(|path| path.is_file()) else {
        return (
            StatusCode::BAD_REQUEST,
            "path is not a file in an open workspace",
        )
            .into_response();
    };
    let path = launch_path(&target);
    let plan = match request.app.as_deref() {
        None => vec![default_open_plan(&path, std::env::consts::OS)],
        Some(app) => {
            if !file_apps(&target, false)
                .await
                .iter()
                .any(|known| known.id == app)
            {
                return (
                    StatusCode::NOT_FOUND,
                    format!("application not available: {app}"),
                )
                    .into_response();
            }
            app_open_plan(app, &path).await
        }
    };
    match run_plan(&plan).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            tracing::warn!(app = ?request.app, %error, "open with failed");
            (StatusCode::INTERNAL_SERVER_ERROR, error).into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct OpenRequest {
    editor: String,
    path: String,
}

/// POST /api/editors/open {editor, path}
pub(crate) async fn open(
    State(state): State<AppState>,
    axum::Json(request): axum::Json<OpenRequest>,
) -> Response {
    let Some(target) = allowed_target(&state, &request.path) else {
        return (StatusCode::BAD_REQUEST, "path is not in an open workspace").into_response();
    };
    let Some(entry) = installed()
        .await
        .iter()
        .find(|entry| entry.info.id == request.editor)
    else {
        return (
            StatusCode::NOT_FOUND,
            format!("unknown editor: {}", request.editor),
        )
            .into_response();
    };
    let plan = launch_plan(
        entry.info.id,
        &entry.app_path,
        entry.command,
        &launch_path(&target),
        target.is_file(),
        cfg!(windows),
    );
    match run_plan(&plan).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(failure) => {
            tracing::warn!(editor = %request.editor, error = %failure, "open in editor failed");
            (StatusCode::INTERNAL_SERVER_ERROR, failure).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mac_table_keeps_the_original_ids_and_clis() {
        let defs = mac_defs();
        assert_eq!(defs.len(), 25);
        let vscode = defs.iter().find(|def| def.id == "vscode").unwrap();
        assert_eq!(vscode.command, Some("code"));
        assert_eq!(vscode.app_paths, ["/Applications/Visual Studio Code.app"]);
        let finder = defs.iter().find(|def| def.id == "finder").unwrap();
        assert_eq!(finder.command, None);
    }

    #[test]
    fn windows_candidates_prefer_user_installs_and_newest_jetbrains() {
        let env = |name: &str| -> Option<String> {
            match name {
                "ProgramFiles" => Some("D:\\PF".into()),
                "LOCALAPPDATA" => Some("C:\\Users\\me\\AppData\\Local".into()),
                _ => None,
            }
        };
        let list_dir = |root: &str| -> Vec<String> {
            if root == "D:\\PF\\JetBrains" {
                vec![
                    "WebStorm 2023.1".into(),
                    "WebStorm 2024.2".into(),
                    "CLion 2024.1".into(),
                ]
            } else {
                Vec::new()
            }
        };
        let defs = windows_defs(&env, &list_dir);
        assert_eq!(defs[0].id, "explorer");
        assert_eq!(defs[0].app_paths, ["C:\\Windows\\explorer.exe"]);
        let vscode = defs.iter().find(|def| def.id == "vscode").unwrap();
        assert_eq!(
            vscode.app_paths[0],
            "C:\\Users\\me\\AppData\\Local\\Programs\\Microsoft VS Code\\Code.exe"
        );
        assert_eq!(vscode.app_paths[1], "D:\\PF\\Microsoft VS Code\\Code.exe");
        assert_eq!(vscode.windows_apps, ["Code.exe"]);
        let webstorm = defs.iter().find(|def| def.id == "webstorm").unwrap();
        assert_eq!(
            webstorm.app_paths,
            [
                "D:\\PF\\JetBrains\\WebStorm 2024.2\\bin\\webstorm64.exe",
                "D:\\PF\\JetBrains\\WebStorm 2023.1\\bin\\webstorm64.exe"
            ]
        );
    }

    #[test]
    fn plist_names_come_in_priority_order_and_skip_blanks() {
        let plist = json!({
            "CFBundleIconFile": "app",
            "CFBundleIconFiles": ["  ", "old"],
            "CFBundleIcons": {"CFBundlePrimaryIcon": {"CFBundleIconFiles": ["primary"], "CFBundleIconName": "named"}},
            "CFBundleIconName": "top"
        });
        assert_eq!(
            icon_names(&plist),
            ["app", "old", "primary", "named", "top"]
        );
        assert!(icon_names(&json!({})).is_empty());
    }

    #[test]
    fn icon_lookup_needs_a_real_file() {
        let dir = tempfile::tempdir().unwrap();
        // 同名目录排在前面也不能命中
        std::fs::create_dir(dir.path().join("Ghostty")).unwrap();
        std::fs::write(dir.path().join("Ghostty.icns"), "x").unwrap();
        std::fs::write(dir.path().join("exact.icns"), "x").unwrap();
        let found = resolve_icon_file(dir.path(), &["Ghostty".into()]).unwrap();
        assert_eq!(found, dir.path().join("Ghostty.icns"));
        let found =
            resolve_icon_file(dir.path(), &["missing".into(), "exact.icns".into()]).unwrap();
        assert_eq!(found, dir.path().join("exact.icns"));
        assert!(resolve_icon_file(dir.path(), &["missing".into()]).is_none());
    }

    #[test]
    fn file_managers_reveal_files_and_open_folders() {
        let plan = launch_plan("finder", "/F.app", None, "/w/a.txt", true, false);
        assert_eq!(plan, [Launch::new("open", &["-R", "/w/a.txt"])]);
        let plan = launch_plan("finder", "/F.app", None, "/w", false, false);
        assert_eq!(plan, [Launch::new("open", &["/w"])]);
        let plan = launch_plan(
            "explorer",
            "C:\\explorer.exe",
            None,
            "C:\\w\\a.txt",
            true,
            true,
        );
        assert_eq!(
            plan,
            [Launch::new("C:\\explorer.exe", &["/select,", "C:\\w\\a.txt"]).lenient()]
        );
        assert!(launch_plan("explorer", "e", None, "C:\\w", false, true)[0].ignore_status);
    }

    #[test]
    fn editors_try_the_cli_then_the_app() {
        let plan = launch_plan("vscode", "/V.app", Some("code"), "/w", false, false);
        assert_eq!(
            plan,
            [
                Launch::new("code", &["/w"]),
                Launch::new("open", &["-a", "/V.app", "/w"])
            ]
        );
        let plan = launch_plan("trae", "/T.app", None, "/w", false, false);
        assert_eq!(plan, [Launch::new("open", &["-a", "/T.app", "/w"])]);
        let plan = launch_plan("vscode", "C:\\Code.exe", Some("code"), "C:\\w", false, true);
        assert_eq!(
            plan,
            [
                Launch::new("code", &["C:\\w"]),
                Launch::new("C:\\Code.exe", &["C:\\w"])
            ]
        );
    }

    #[test]
    fn windows_verbatim_prefix_is_removed_except_for_unc() {
        assert_eq!(launch_path(Path::new(r"\\?\C:\work")), r"C:\work");
        assert_eq!(
            launch_path(Path::new(r"\\?\UNC\host\share")),
            r"\\?\UNC\host\share"
        );
        assert_eq!(launch_path(Path::new("/work")), "/work");
    }

    #[tokio::test]
    async fn launch_reports_spawn_failure_and_exit_status() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-program");
        let launch = Launch::new(missing.to_str().unwrap(), &[]);
        assert!(run_launch(&launch).await.is_err());
        let failing = Launch::new("sh", &["-c", "exit 3"]);
        assert!(run_launch(&failing).await.unwrap_err().contains("exited"));
        assert!(run_launch(&failing.lenient()).await.is_ok());
        assert!(run_launch(&Launch::new("sh", &["-c", "exit 0"]))
            .await
            .is_ok());
    }

    fn native(key: &str, name: &str, identity: &str, version: &str, is_default: bool) -> NativeApp {
        NativeApp {
            key: key.into(),
            name: name.into(),
            identity: identity.into(),
            version: version.into(),
            is_default,
        }
    }

    #[test]
    fn one_unreadable_app_does_not_hide_the_others() {
        let raw = concat!(
            "\u{feff}[",
            r#"{"key":"/System/Applications/TextEdit.app","identity":"darwin-bundle:com.apple.textedit","version":"1.21","name":"TextEdit","isDefault":true},"#,
            r#"{"key":"/Applications/Xcode.app/Contents/Applications/Instruments.app","identity":"darwin-bundle:com.apple.dt.instruments","version":"27.2","isDefault":false},"#,
            r#"{"key":"","name":"Blank","isDefault":false},"#,
            r#"{"key":"/Applications/Odd.app","name":"Odd","isDefault":"yes"},"#,
            r#"{"key":"/Applications/Plain.app","name":"Plain","isDefault":false}"#,
            "]"
        );
        let names: Vec<String> = parse_native_apps(raw.as_bytes())
            .into_iter()
            .map(|app| app.name)
            .collect();
        assert_eq!(names, ["TextEdit", "Plain"]);
        assert!(parse_native_apps(b"not json").is_empty());
        assert!(parse_native_apps(b"{}").is_empty());
    }

    #[test]
    fn duplicate_installs_keep_the_preferred_copy() {
        let apps = dedupe_apps(vec![
            native(
                "/Users/me/Applications/Code.app",
                "Code",
                "darwin-bundle:vscode",
                "1.90.0",
                false,
            ),
            native(
                "/Applications/Code.app",
                "Code",
                "darwin-bundle:vscode",
                "1.89.0",
                false,
            ),
            native(
                "/Applications/Old Zed.app",
                "Zed",
                "darwin-bundle:zed",
                "0.9.0",
                false,
            ),
            native(
                "/Volumes/x/Zed.app",
                "Zed",
                "darwin-bundle:zed",
                "0.10.0",
                false,
            ),
            native(
                "/Applications/TextEdit.app",
                "TextEdit",
                "darwin-bundle:textedit",
                "",
                true,
            ),
            native("", "Broken", "", "", false),
        ]);
        let kept: Vec<_> = apps
            .iter()
            .map(|app| (app.key.as_str(), app.name.as_str()))
            .collect();
        assert_eq!(
            kept,
            [
                // 默认应用排最前；系统目录胜过用户目录，即便版本旧
                ("/Applications/TextEdit.app", "TextEdit"),
                ("/Applications/Code.app", "Code"),
                ("/Applications/Old Zed.app", "Zed"),
            ]
        );
        // 默认的那份胜过其他副本
        let apps = dedupe_apps(vec![
            native("/Applications/A.app", "A", "darwin-bundle:a", "2", false),
            native("/Volumes/A.app", "A", "darwin-bundle:a", "1", true),
        ]);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].key, "/Volumes/A.app");
    }

    #[test]
    fn different_apps_with_one_name_show_their_identity() {
        let apps = dedupe_apps(vec![
            native(
                "/Applications/Preview.app",
                "Preview",
                "darwin-bundle:com.apple.preview",
                "",
                false,
            ),
            native("/Applications/Other.app", "preview", "", "", false),
        ]);
        let names: Vec<_> = apps.iter().map(|app| app.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Preview (com.apple.preview)",
                "preview (/Applications/Other.app)"
            ]
        );
    }

    #[test]
    fn versions_compare_numerically_and_installs_rank_by_location() {
        assert!(natural_cmp("10.2", "9.1").is_gt());
        assert!(natural_cmp("1.10", "1.9").is_gt());
        assert!(natural_cmp("2.0", "2.0.1").is_lt());
        assert!(natural_cmp("", "1").is_lt());
        assert_eq!(
            installation_rank("/System/Library/CoreServices/Finder.app"),
            0
        );
        assert_eq!(installation_rank("/Users/me/Applications/A.app"), 1);
        assert_eq!(installation_rank("/opt/A.app"), 2);
    }

    #[test]
    fn default_app_launch_per_platform() {
        assert_eq!(
            default_open_plan("/w/a.pdf", "macos"),
            Launch::new("open", &["--", "/w/a.pdf"])
        );
        assert_eq!(
            default_open_plan("C:\\w\\a.pdf", "windows"),
            Launch::new("explorer", &["C:\\w\\a.pdf"]).lenient()
        );
        assert_eq!(
            default_open_plan("/w/a.pdf", "linux"),
            Launch::new("xdg-open", &["/w/a.pdf"])
        );
    }
}
