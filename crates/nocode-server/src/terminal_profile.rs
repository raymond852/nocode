//! 内置终端的字体和配色（原版 `terminal/terminalProfile.ts`、`terminalProfileMacOs.ts`）。
//!
//! 字体按「设置里的终端字体 → 系统终端 Profile → 页面自己的等宽字体」取，前两种后面补上兜底字体栈。
//! 系统终端按 Windows Terminal、VS Code、iTerm2、Terminal.app、kitty、alacritty 的顺序找，第一个有结果的算数。
//!
//! 和原版的出入：
//! - 不继承字号：这边设置里有「终端字号」。背景、前景、光标色原版界面拿到后也丢掉（跟着应用主题），
//!   这里干脆不读，只给 ANSI 16 色和选区色。
//! - plist 直接解析（原版走 `plutil -convert json`，文件里有 data、date 值时整份读不出来）；
//!   Terminal.app 的配置在 `Window Settings` 下按名字找（原版在顶层找）；
//!   Terminal.app 归档成 data 的字体和颜色按 NSKeyedArchiver 解开（原版只在字节里找像等宽字体的名字，颜色读不出来）；
//!   iTerm2 的默认 Profile 也认 `"Yes"` 和 `Default Bookmark Guid`。
//! - `alacritty.yml` 只认块写法和 `normal: { family: … }` 行内写法。
//! - 不是合法 CSS 标识符的字体名加上引号（原版原样拼接）。
//! - iTerm2、Terminal.app 的字体名除了原版的写法，再给家族名和 PostScript 名（原版那种写法浏览器认不出来）。

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// 字体后面补上的兜底字体栈（原版 `FONT_FAMILY_FALLBACKS`）。
const FONT_FAMILY_FALLBACKS: &[&str] = &[
    "ui-monospace",
    "SFMono-Regular",
    "SF Mono",
    "Menlo",
    "Monaco",
    "Consolas",
    "Cascadia Mono",
    "JetBrains Mono",
    "MesloLGS NF",
    "Hack Nerd Font",
    "Noto Sans Mono CJK SC",
    "monospace",
];

/// xterm 主题里跟系统终端走的键，和 iTerm2、Terminal.app 的 ANSI 色一一对应。
const ANSI_THEME_KEYS: [&str; 16] = [
    "black",
    "red",
    "green",
    "yellow",
    "blue",
    "magenta",
    "cyan",
    "white",
    "brightBlack",
    "brightRed",
    "brightGreen",
    "brightYellow",
    "brightBlue",
    "brightMagenta",
    "brightCyan",
    "brightWhite",
];

/// 新开终端用的字体和配色。
#[derive(Debug, Default, PartialEq)]
pub(crate) struct TerminalProfile {
    /// `None`：用页面自己的等宽字体。
    pub font_family: Option<String>,
    /// xterm `ITheme` 的键（ANSI 16 色、`selectionBackground`）；没有就是 `None`。
    pub theme: Option<Map<String, Value>>,
}

/// 照设置算出新开终端的字体和配色；每次开终端现读，改了设置对之后开的终端生效。
pub(crate) fn resolve() -> TerminalProfile {
    resolve_with(
        nocode_core::app_settings::terminal_font_family(),
        nocode_core::app_settings::terminal_inherit_system_profile(),
        &Env::from_process(),
    )
}

fn resolve_with(custom: Option<String>, inherit: bool, env: &Env) -> TerminalProfile {
    let detected = if inherit { detect(env) } else { None };
    let (detected_font, theme) = match detected {
        Some(found) => (
            found.font_family,
            Some(found.theme).filter(|t| !t.is_empty()),
        ),
        None => (None, None),
    };
    TerminalProfile {
        font_family: custom.or(detected_font).map(|font| font_stack(&font)),
        theme,
    }
}

/// 拆开逗号分隔的字体，补上没出现过的兜底字体（原版 `dedupeFontFamilyStack`）。
/// 不是合法 CSS 标识符的名字加上引号：原版不加，`3270 Nerd Font` 这种名字会让整个字体列表失效。
fn font_stack(primary: &str) -> String {
    let mut stack: Vec<String> = primary
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(css_family)
        .collect();
    for fallback in FONT_FAMILY_FALLBACKS {
        if !stack.iter().any(|name| name == fallback) {
            stack.push(fallback.to_string());
        }
    }
    stack.join(", ")
}

/// 已经加了引号的、每个词都是合法标识符的原样用，别的加上双引号。
fn css_family(name: &str) -> String {
    let bytes = name.as_bytes();
    let quoted =
        bytes.len() >= 2 && matches!(bytes[0], b'"' | b'\'') && bytes[bytes.len() - 1] == bytes[0];
    if quoted || name.split_whitespace().all(is_css_identifier) {
        return name.to_string();
    }
    format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
}

/// 字母、`_` 或非 ASCII 字符开头（前面可以有一个 `-`），后面是字母、数字、`-`、`_` 或非 ASCII 字符。
fn is_css_identifier(word: &str) -> bool {
    let mut chars = word.strip_prefix('-').unwrap_or(word).chars();
    let name_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || !c.is_ascii())
        && chars.all(name_char)
}

/// 检测要用到的目录（原版直接读 `process.env`）。
struct Env {
    home: PathBuf,
    xdg_config_home: Option<PathBuf>,
    app_data: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
}

impl Env {
    fn from_process() -> Self {
        let var = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| !path.as_os_str().is_empty())
        };
        let app_data = var("APPDATA");
        Env {
            home: var("HOME")
                .or_else(|| var("USERPROFILE"))
                .unwrap_or_else(nocode_providers::config::default_base_dir),
            xdg_config_home: var("XDG_CONFIG_HOME"),
            local_app_data: var("LOCALAPPDATA").or_else(|| app_data.clone()),
            app_data,
        }
    }

    /// `XDG_CONFIG_HOME`，否则 `~/.config`。
    fn config_home(&self) -> PathBuf {
        self.xdg_config_home
            .clone()
            .unwrap_or_else(|| self.home.join(".config"))
    }
}

/// 从一个系统终端读到的东西。
#[derive(Debug, Default)]
struct Detected {
    font_family: Option<String>,
    theme: Map<String, Value>,
}

impl Detected {
    fn font(font_family: String) -> Self {
        Detected {
            font_family: Some(font_family),
            theme: Map::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.font_family.is_none() && self.theme.is_empty()
    }
}

type Detector = fn(&Env) -> Option<Detected>;

fn detect(env: &Env) -> Option<Detected> {
    let detectors: [(bool, Detector); 6] = [
        (cfg!(windows), windows_terminal),
        (true, vscode),
        (cfg!(target_os = "macos"), iterm2),
        (cfg!(target_os = "macos"), macos_terminal),
        (cfg!(unix), kitty),
        (cfg!(unix), alacritty),
    ];
    detectors
        .into_iter()
        .filter(|(enabled, _)| *enabled)
        .find_map(|(_, detector)| detector(env).filter(|found| !found.is_empty()))
}

/// 去掉首尾空白，空的不算。
fn non_empty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn nested_string(value: &Value, path: &[&str]) -> Option<String> {
    let mut current = value;
    for segment in path {
        current = current.as_object()?.get(*segment)?;
    }
    non_empty(current.as_str()?)
}

// ---------- JSONC（VS Code、Windows Terminal 的设置） ----------

fn read_jsonc(path: &Path) -> Option<Value> {
    parse_jsonc(&std::fs::read_to_string(path).ok()?)
}

/// 先按标准 JSON 解析，不行再去掉注释和尾逗号重试；只认对象。
fn parse_jsonc(raw: &str) -> Option<Value> {
    let object = |text: &str| match serde_json::from_str::<Value>(text) {
        Ok(value @ Value::Object(_)) => Some(value),
        _ => None,
    };
    object(raw).or_else(|| object(&remove_trailing_commas(&strip_json_comments(raw))))
}

fn strip_json_comments(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let (mut in_string, mut escaped) = (false, false);
    let mut index = 0;
    while index < chars.len() {
        let char = chars[index];
        let next = chars.get(index + 1).copied();
        if in_string {
            out.push(char);
            if escaped {
                escaped = false;
            } else if char == '\\' {
                escaped = true;
            } else if char == '"' {
                in_string = false;
            }
        } else if char == '"' {
            in_string = true;
            out.push(char);
        } else if char == '/' && next == Some('/') {
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            out.push('\n');
        } else if char == '/' && next == Some('*') {
            index += 2;
            while index < chars.len()
                && !(chars[index] == '*' && chars.get(index + 1) == Some(&'/'))
            {
                index += 1;
            }
            index += 1;
        } else {
            out.push(char);
        }
        index += 1;
    }
    out
}

fn remove_trailing_commas(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let (mut in_string, mut escaped) = (false, false);
    for (index, &char) in chars.iter().enumerate() {
        if in_string {
            out.push(char);
            if escaped {
                escaped = false;
            } else if char == '\\' {
                escaped = true;
            } else if char == '"' {
                in_string = false;
            }
            continue;
        }
        if char == '"' {
            in_string = true;
        }
        if char == ',' {
            let next = chars[index + 1..].iter().find(|c| !c.is_whitespace());
            if matches!(next, Some('}') | Some(']')) {
                continue;
            }
        }
        out.push(char);
    }
    out
}

// ---------- Windows Terminal、VS Code ----------

fn windows_terminal(env: &Env) -> Option<Detected> {
    let local = env.local_app_data.as_ref()?;
    [
        local.join("Packages/Microsoft.WindowsTerminal_8wekyb3d8bbwe/LocalState/settings.json"),
        local.join(
            "Packages/Microsoft.WindowsTerminalPreview_8wekyb3d8bbwe/LocalState/settings.json",
        ),
        local.join("Microsoft/Windows Terminal/settings.json"),
    ]
    .iter()
    .find_map(|path| windows_terminal_font(&read_jsonc(path)?))
    .map(Detected::font)
}

/// 默认 Profile 的字体 → `profiles.defaults` 的字体 → 第一个写了字体的 Profile。
fn windows_terminal_font(settings: &Value) -> Option<String> {
    let profiles = settings.get("profiles");
    let list = profiles
        .and_then(|profiles| profiles.get("list"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let face = |profile: &Value| nested_string(profile, &["font", "face"]);
    let default_id = nested_string(settings, &["defaultProfile"]);
    let from_default = default_id.and_then(|id| {
        list.iter()
            .filter(|profile| profile.get("guid").and_then(Value::as_str) == Some(id.as_str()))
            .find_map(face)
    });
    from_default
        .or_else(|| face(profiles?.get("defaults")?))
        .or_else(|| list.iter().find_map(face))
}

fn vscode(env: &Env) -> Option<Detected> {
    let mut bases: Vec<PathBuf> = [env.app_data.clone(), env.xdg_config_home.clone()]
        .into_iter()
        .flatten()
        .collect();
    bases.push(env.home.join(".config"));
    bases.push(env.home.join("Library/Application Support"));
    bases
        .iter()
        .flat_map(|base| {
            [
                base.join("Code/User/settings.json"),
                base.join("Code - Insiders/User/settings.json"),
            ]
        })
        .find_map(|path| {
            let settings = read_jsonc(&path)?;
            nested_string(&settings, &["terminal.integrated.fontFamily"])
        })
        .map(Detected::font)
}

// ---------- macOS：iTerm2、Terminal.app ----------

fn read_plist(path: &Path) -> Option<plist::Dictionary> {
    plist::Value::from_file(path).ok()?.into_dictionary()
}

fn iterm2(env: &Env) -> Option<Detected> {
    let prefs = read_plist(
        &env.home
            .join("Library/Preferences/com.googlecode.iterm2.plist"),
    )?;
    let profiles: Vec<&plist::Dictionary> = prefs
        .get("New Bookmarks")?
        .as_array()?
        .iter()
        .filter_map(plist::Value::as_dictionary)
        .collect();
    let default_guid = prefs
        .get("Default Bookmark Guid")
        .and_then(plist::Value::as_string);
    let is_default = |profile: &plist::Dictionary| {
        let flagged = match profile.get("Default Bookmark") {
            Some(plist::Value::Boolean(flag)) => *flag,
            Some(plist::Value::String(flag)) => flag.eq_ignore_ascii_case("yes"),
            _ => false,
        };
        flagged
            || default_guid.is_some()
                && profile.get("Guid").and_then(plist::Value::as_string) == default_guid
    };
    let default = profiles.iter().position(|profile| is_default(profile));
    let ordered = default.map(|index| profiles[index]).into_iter().chain(
        profiles
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != default)
            .map(|(_, profile)| *profile),
    );
    ordered
        .map(|profile| {
            let mut theme = Map::new();
            read_theme_color(
                profile,
                &mut theme,
                "selectionBackground",
                &["Selection Color"],
            );
            for (index, key) in ANSI_THEME_KEYS.iter().enumerate() {
                let names = [format!("Ansi {index} Color"), format!("ANSI {index} Color")];
                let names: Vec<&str> = names.iter().map(String::as_str).collect();
                read_theme_color(profile, &mut theme, key, &names);
            }
            Detected {
                font_family: profile
                    .get("Normal Font")
                    .and_then(plist::Value::as_string)
                    .and_then(mac_font_name),
                theme,
            }
        })
        .find(|found| !found.is_empty())
}

/// Terminal.app 的 ANSI 色键名，顺序同 `ANSI_THEME_KEYS`。
const TERMINAL_APP_ANSI_KEYS: [&str; 16] = [
    "ANSIBlackColor",
    "ANSIRedColor",
    "ANSIGreenColor",
    "ANSIYellowColor",
    "ANSIBlueColor",
    "ANSIMagentaColor",
    "ANSICyanColor",
    "ANSIWhiteColor",
    "ANSIBrightBlackColor",
    "ANSIBrightRedColor",
    "ANSIBrightGreenColor",
    "ANSIBrightYellowColor",
    "ANSIBrightBlueColor",
    "ANSIBrightMagentaColor",
    "ANSIBrightCyanColor",
    "ANSIBrightWhiteColor",
];

fn macos_terminal(env: &Env) -> Option<Detected> {
    let prefs = read_plist(
        &env.home
            .join("Library/Preferences/com.apple.Terminal.plist"),
    )?;
    let sets = prefs.get("Window Settings")?.as_dictionary()?;
    ["Startup Window Settings", "Default Window Settings"]
        .iter()
        .filter_map(|key| non_empty(prefs.get(key)?.as_string()?))
        .filter_map(|name| sets.get(&name)?.as_dictionary())
        .map(|settings| {
            let mut theme = Map::new();
            read_theme_color(
                settings,
                &mut theme,
                "selectionBackground",
                &["SelectionColor"],
            );
            for (key, name) in ANSI_THEME_KEYS.iter().zip(TERMINAL_APP_ANSI_KEYS) {
                read_theme_color(settings, &mut theme, key, &[name]);
            }
            Detected {
                font_family: terminal_app_font(settings),
                theme,
            }
        })
        .find(|found| !found.is_empty())
}

/// `FontName` → 字符串形式的 `Font` → 归档成 data 的 `Font` 里像等宽字体的名字。
fn terminal_app_font(settings: &plist::Dictionary) -> Option<String> {
    if let Some(name) = settings
        .get("FontName")
        .and_then(plist::Value::as_string)
        .and_then(non_empty)
    {
        return Some(name);
    }
    match settings.get("Font")? {
        plist::Value::String(font) => mac_font_name(font),
        plist::Value::Data(bytes) => archived_font_name(bytes),
        _ => None,
    }
}

/// 字体名末尾的这些字重、字形去掉后是家族名（`MesloLGS-NF-Regular` → `MesloLGS NF`）。
const FONT_STYLES: &[&str] = &[
    "Regular",
    "Book",
    "Roman",
    "Retina",
    "Thin",
    "ExtraLight",
    "Light",
    "Medium",
    "SemiBold",
    "Bold",
    "ExtraBold",
    "Heavy",
    "Black",
    "Italic",
    "Oblique",
    "LightItalic",
    "MediumItalic",
    "BoldItalic",
    "BoldOblique",
];

/// 字体描述（`MesloLGS-NF-Regular 13`）去掉末尾字号后的几种写法，逗号分开：原版的 `-` 换空格
/// （`MesloLGS NF Regular`）、去掉字重的家族名（`MesloLGS NF`）、原样的 PostScript 名。
/// 浏览器只认家族名和 PostScript 名，只给原版那种写法时通常对不上，落到兜底字体。
fn mac_font_name(raw: &str) -> Option<String> {
    let name = non_empty(raw)?;
    let postscript = match name.rsplit_once(char::is_whitespace) {
        Some((head, size)) if is_font_size(size) => head.trim_end(),
        _ => name.as_str(),
    };
    let mut names = vec![non_empty(&postscript.replace('-', " "))?];
    if let Some((family, style)) = postscript.rsplit_once('-') {
        if FONT_STYLES
            .iter()
            .any(|known| known.eq_ignore_ascii_case(style))
        {
            names.extend(non_empty(&family.replace('-', " ")));
        }
    }
    names.push(postscript.to_string());
    names.dedup();
    Some(names.join(", "))
}

fn is_font_size(text: &str) -> bool {
    let mut parts = text.splitn(2, '.');
    let whole = parts.next().unwrap_or_default();
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    digits(whole) && parts.next().is_none_or(digits)
}

/// 归档的 NSFont：按 NSKeyedArchiver 解开取 `NSName`，解不开再在字节里找。
fn archived_font_name(bytes: &[u8]) -> Option<String> {
    unarchive(bytes)
        .and_then(|(objects, root)| {
            mac_font_name(archived_field(&objects, root, "NSName")?.as_string()?)
        })
        .or_else(|| scanned_font_name(bytes))
}

/// NSKeyedArchiver 归档：对象表和根对象的下标。
fn unarchive(bytes: &[u8]) -> Option<(Vec<plist::Value>, usize)> {
    let mut archive = plist::Value::from_reader(std::io::Cursor::new(bytes))
        .ok()?
        .into_dictionary()?;
    let root = archive
        .get("$top")?
        .as_dictionary()?
        .get("root")?
        .as_uid()?
        .get();
    let plist::Value::Array(objects) = archive.remove("$objects")? else {
        return None;
    };
    let root = usize::try_from(root)
        .ok()
        .filter(|index| *index < objects.len())?;
    Some((objects, root))
}

/// 根对象的一个字段；UID 引用顺着对象表找到实际的值。
fn archived_field<'a>(
    objects: &'a [plist::Value],
    root: usize,
    key: &str,
) -> Option<&'a plist::Value> {
    let value = objects[root].as_dictionary()?.get(key)?;
    match value.as_uid() {
        Some(uid) => objects.get(usize::try_from(uid.get()).ok()?),
        None => Some(value),
    }
}

/// 归档的 NSColor：`NSRGB`、`NSComponents`（红绿蓝和可选的透明度）或 `NSWhite`（灰度和可选的透明度），
/// 都是空格分开的小数。
fn archived_color(bytes: &[u8]) -> Option<String> {
    let (objects, root) = unarchive(bytes)?;
    let components = |key: &str| -> Option<Vec<f64>> {
        let text = std::str::from_utf8(archived_field(&objects, root, key)?.as_data()?).ok()?;
        text.trim_matches(char::from(0))
            .split_whitespace()
            .map(|part| part.parse::<f64>().ok().filter(|n| n.is_finite()))
            .collect()
    };
    let rgb = components("NSRGB")
        .filter(|parts| parts.len() >= 3)
        .or_else(|| components("NSComponents").filter(|parts| parts.len() >= 3));
    let (red, green, blue, alpha) = match rgb {
        Some(parts) => (parts[0], parts[1], parts[2], parts.get(3).copied()),
        None => {
            let parts = components("NSWhite").filter(|parts| !parts.is_empty())?;
            (parts[0], parts[0], parts[0], parts.get(1).copied())
        }
    };
    let unit = |part: f64| part.clamp(0.0, 1.0);
    Some(css_color(
        [unit(red), unit(green), unit(blue)],
        unit(alpha.unwrap_or(1.0)),
    ))
}

/// 各分量 0–1：不透明的写成 `#rrggbb`，否则 `rgba(…)`。
fn css_color(rgb: [f64; 3], alpha: f64) -> String {
    let [r, g, b] = rgb.map(|part| (part * 255.0).round() as u8);
    if alpha < 1.0 {
        format!("rgba({r}, {g}, {b}, {})", trim_decimal(alpha))
    } else {
        format!("#{r:02x}{g:02x}{b:02x}")
    }
}

/// 字节里找第一个像等宽字体的名字（原版按 latin1 解开再用正则找）。
fn scanned_font_name(bytes: &[u8]) -> Option<String> {
    const HINTS: &[&str] = &[
        "mono",
        "code",
        "nerd",
        "powerline",
        "console",
        "menlo",
        "monaco",
        "courier",
        "cascadia",
        "consolas",
        "hack",
        "meslo",
    ];
    let text: String = bytes.iter().map(|&b| char::from(b)).collect();
    let in_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-');
    text.split(|c: char| !in_name(c))
        .filter_map(|run| {
            // 名字从第一个字母开始
            let start = run.find(|c: char| c.is_ascii_alphabetic())?;
            Some(&run[start..])
        })
        .find(|run| {
            let lower = run.to_ascii_lowercase();
            HINTS.iter().any(|hint| lower.contains(hint))
        })
        .and_then(mac_font_name)
}

fn read_theme_color(
    profile: &plist::Dictionary,
    theme: &mut Map<String, Value>,
    key: &str,
    names: &[&str],
) {
    if let Some(color) = names.iter().find_map(|name| mac_color(profile.get(name)?)) {
        theme.insert(key.to_string(), Value::String(color));
    }
}

/// `#rgb`/`#rrggbb`/`rgba(…)` 字符串原样用；iTerm2 的颜色字典（各分量 0–1、0–255 或 0–65535）
/// 和 Terminal.app 归档的 NSColor 换成 CSS 颜色。
fn mac_color(value: &plist::Value) -> Option<String> {
    match value {
        plist::Value::String(text) => {
            let text = text.trim();
            let lower = text.to_ascii_lowercase();
            (is_hex_color(text) || lower.starts_with("rgb(") || lower.starts_with("rgba("))
                .then(|| text.to_string())
        }
        plist::Value::Dictionary(record) => {
            let component = |names: &[&str]| {
                names
                    .iter()
                    .find_map(|name| record.get(name))
                    .and_then(color_component)
            };
            let red = component(&["Red Component", "red", "Red"])?;
            let green = component(&["Green Component", "green", "Green"])?;
            let blue = component(&["Blue Component", "blue", "Blue"])?;
            let alpha = component(&["Alpha Component", "alpha", "Alpha", "Opacity"]).unwrap_or(1.0);
            Some(css_color([red, green, blue], alpha))
        }
        plist::Value::Data(bytes) => archived_color(bytes),
        _ => None,
    }
}

fn is_hex_color(text: &str) -> bool {
    let Some(hex) = text.strip_prefix('#') else {
        return false;
    };
    matches!(hex.len(), 3 | 6 | 5 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 0–1 原样；0–255、0–65535 按比例换算；别的不认。
fn color_component(value: &plist::Value) -> Option<f64> {
    let number = match value {
        plist::Value::Real(number) => *number,
        plist::Value::Integer(number) => number.as_signed().map(|n| n as f64)?,
        plist::Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    if number <= 1.0 {
        Some(number)
    } else if number <= 255.0 {
        Some(number / 255.0)
    } else if number <= 65_535.0 {
        Some(number / 65_535.0)
    } else {
        None
    }
}

/// 最多三位小数，去掉末尾的 0（同 JS `+x.toFixed(3)`）。
fn trim_decimal(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

// ---------- kitty、alacritty ----------

fn kitty(env: &Env) -> Option<Detected> {
    [
        env.config_home().join("kitty/kitty.conf"),
        env.home
            .join("Library/Application Support/kitty/kitty.conf"),
    ]
    .iter()
    .find_map(|path| kitty_font(&std::fs::read_to_string(path).ok()?))
    .map(Detected::font)
}

/// 第一行 `font_family <值>`，去掉两头的引号。
fn kitty_font(conf: &str) -> Option<String> {
    let value = conf.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("font_family")?;
        rest.starts_with(char::is_whitespace).then_some(rest)
    })?;
    let value = non_empty(value)?;
    let value = value.strip_prefix('"').unwrap_or(&value);
    let value = value.strip_suffix('"').unwrap_or(value);
    Some(value.to_string())
}

fn alacritty(env: &Env) -> Option<Detected> {
    let config = env.config_home();
    let from_toml = [
        config.join("alacritty/alacritty.toml"),
        env.home.join(".alacritty.toml"),
    ]
    .iter()
    .find_map(|path| {
        let value: toml::Value = toml::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
        non_empty(value.get("font")?.get("normal")?.get("family")?.as_str()?)
    });
    from_toml
        .or_else(|| {
            [
                config.join("alacritty/alacritty.yml"),
                config.join("alacritty/alacritty.yaml"),
            ]
            .iter()
            .find_map(|path| yaml_font_family(&std::fs::read_to_string(path).ok()?))
        })
        .map(Detected::font)
}

/// `alacritty.yml` 里的 `font.normal.family`：认缩进的块写法和 `normal: { family: … }`。
fn yaml_font_family(raw: &str) -> Option<String> {
    // (缩进, 键)：当前行之上还开着的映射
    let mut open: Vec<(usize, String)> = Vec::new();
    for line in raw.lines() {
        let content = strip_yaml_comment(line);
        let text = content.trim();
        if text.is_empty() || text.starts_with('-') {
            continue;
        }
        let indent = content.len() - content.trim_start().len();
        let Some((key, value)) = text.split_once(':') else {
            continue;
        };
        let key = unquote(key.trim());
        let value = value.trim();
        while open.last().is_some_and(|(level, _)| *level >= indent) {
            open.pop();
        }
        let parents: Vec<&str> = open.iter().map(|(_, key)| key.as_str()).collect();
        match (parents.as_slice(), key) {
            (["font", "normal"], "family") => return non_empty(unquote(value)),
            (["font"], "normal") if value.starts_with('{') => return flow_family(value),
            _ => {}
        }
        if value.is_empty() {
            open.push((indent, key.to_string()));
        }
    }
    None
}

/// `{ family: Menlo, style: Regular }` 里的 family。
fn flow_family(value: &str) -> Option<String> {
    let inner = value.strip_prefix('{')?.trim_end().strip_suffix('}')?;
    inner.split(',').find_map(|pair| {
        let (key, value) = pair.split_once(':')?;
        (unquote(key.trim()) == "family")
            .then(|| non_empty(unquote(value.trim())))
            .flatten()
    })
}

/// 去掉 `#` 开始的注释（引号里的不算）。
fn strip_yaml_comment(line: &str) -> &str {
    let mut quote = None;
    let mut previous = ' ';
    for (index, char) in line.char_indices() {
        match quote {
            Some(open) if char == open => quote = None,
            Some(_) => {}
            None if char == '"' || char == '\'' => quote = Some(char),
            None if char == '#' && previous.is_whitespace() => return &line[..index],
            None => {}
        }
        previous = char;
    }
    line
}

fn unquote(text: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = text
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_at(home: &Path) -> Env {
        Env {
            home: home.to_path_buf(),
            xdg_config_home: None,
            app_data: None,
            local_app_data: None,
        }
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn custom_font_wins_and_gets_the_fallback_stack() {
        let home = tempfile::tempdir().unwrap();
        let env = env_at(home.path());
        assert_eq!(resolve_with(None, true, &env), TerminalProfile::default());

        let custom = resolve_with(Some("MesloLGS NF, , Menlo".into()), true, &env);
        assert_eq!(
            custom.font_family.as_deref(),
            Some(
                "MesloLGS NF, Menlo, ui-monospace, SFMono-Regular, SF Mono, Monaco, Consolas, \
                 Cascadia Mono, JetBrains Mono, Hack Nerd Font, Noto Sans Mono CJK SC, monospace"
            )
        );

        write(
            &home.path().join(".config/Code/User/settings.json"),
            r#"{ "terminal.integrated.fontFamily": "Fira Code" }"#,
        );
        let inherited = resolve_with(None, true, &env);
        assert!(
            inherited
                .font_family
                .unwrap()
                .starts_with("Fira Code, ui-monospace"),
            "detected font gets the stack too"
        );
        assert_eq!(resolve_with(None, false, &env), TerminalProfile::default());
        let custom = resolve_with(Some("Hack".into()), true, &env)
            .font_family
            .unwrap();
        assert!(custom.starts_with("Hack, "), "{custom}");
    }

    #[test]
    fn font_names_that_are_not_css_identifiers_are_quoted() {
        let stack = font_stack(
            "3270 Nerd Font, 'My Font', \"Already\", Fira Code, -apple-system, Ö Mono, a\"b 1",
        );
        assert!(
            stack.starts_with(
                "\"3270 Nerd Font\", 'My Font', \"Already\", Fira Code, -apple-system, Ö Mono, \"a\\\"b 1\", ui-monospace, "
            ),
            "{stack}"
        );
        assert!(
            stack.ends_with(", monospace"),
            "generic names stay bare: {stack}"
        );
    }

    #[test]
    fn jsonc_comments_and_trailing_commas_are_tolerated() {
        let raw = r#"{
            // 行注释
            "terminal.integrated.fontFamily": "Menlo // not a comment", /* 块注释 */
            "list": [1, 2,],
        }"#;
        let value = parse_jsonc(raw).unwrap();
        assert_eq!(
            nested_string(&value, &["terminal.integrated.fontFamily"]).as_deref(),
            Some("Menlo // not a comment")
        );
        assert!(parse_jsonc("[1, 2]").is_none(), "only objects");
    }

    #[test]
    fn vscode_settings_are_found_in_each_location() {
        let home = tempfile::tempdir().unwrap();
        let mut env = env_at(home.path());
        assert!(vscode(&env).is_none());
        write(
            &home
                .path()
                .join("Library/Application Support/Code - Insiders/User/settings.json"),
            r#"{"terminal.integrated.fontFamily": "  Insiders Mono  "}"#,
        );
        assert_eq!(
            vscode(&env).unwrap().font_family.as_deref(),
            Some("Insiders Mono")
        );
        let xdg = home.path().join("xdg");
        write(
            &xdg.join("Code/User/settings.json"),
            r#"{"terminal.integrated.fontFamily": "XDG Mono"}"#,
        );
        env.xdg_config_home = Some(xdg);
        assert_eq!(
            vscode(&env).unwrap().font_family.as_deref(),
            Some("XDG Mono")
        );
    }

    #[test]
    fn windows_terminal_prefers_the_default_profile() {
        let settings = parse_jsonc(
            r#"{
                "defaultProfile": "{b}",
                "profiles": {
                    "defaults": { "font": { "face": "Defaults Mono" } },
                    "list": [
                        { "guid": "{a}", "font": { "face": "First Mono" } },
                        { "guid": "{b}", "font": { "face": "Chosen Mono" } },
                    ],
                },
            }"#,
        )
        .unwrap();
        assert_eq!(
            windows_terminal_font(&settings).as_deref(),
            Some("Chosen Mono")
        );

        let settings = parse_jsonc(
            r#"{"defaultProfile": "{c}", "profiles": {"defaults": {"font": {"face": "Defaults Mono"}},
                "list": [{"guid": "{a}", "font": {"face": "First Mono"}}]}}"#,
        )
        .unwrap();
        assert_eq!(
            windows_terminal_font(&settings).as_deref(),
            Some("Defaults Mono")
        );

        let settings = parse_jsonc(
            r#"{"profiles": {"list": [{"guid": "{a}"}, {"font": {"face": "Any Mono"}}]}}"#,
        )
        .unwrap();
        assert_eq!(
            windows_terminal_font(&settings).as_deref(),
            Some("Any Mono")
        );
        assert_eq!(
            windows_terminal_font(&parse_jsonc(r#"{"profiles": []}"#).unwrap()),
            None
        );

        let local = tempfile::tempdir().unwrap();
        write(
            &local
                .path()
                .join("Microsoft/Windows Terminal/settings.json"),
            r#"{"profiles": {"defaults": {"font": {"face": "Unpackaged Mono"}}}}"#,
        );
        let mut env = env_at(local.path());
        env.local_app_data = Some(local.path().to_path_buf());
        assert_eq!(
            windows_terminal(&env).unwrap().font_family.as_deref(),
            Some("Unpackaged Mono")
        );
    }

    fn color(red: f64, green: f64, blue: f64, alpha: Option<f64>) -> plist::Value {
        let mut record = plist::Dictionary::new();
        record.insert("Red Component".into(), plist::Value::Real(red));
        record.insert("Green Component".into(), plist::Value::Real(green));
        record.insert("Blue Component".into(), plist::Value::Real(blue));
        if let Some(alpha) = alpha {
            record.insert("Alpha Component".into(), plist::Value::Real(alpha));
        }
        plist::Value::Dictionary(record)
    }

    #[test]
    fn iterm2_default_profile_gives_font_and_ansi_colors() {
        let home = tempfile::tempdir().unwrap();
        let env = env_at(home.path());
        let mut other = plist::Dictionary::new();
        other.insert("Guid".into(), "other".into());
        other.insert("Normal Font".into(), "Other-Mono 11".into());
        let mut chosen = plist::Dictionary::new();
        chosen.insert("Guid".into(), "chosen".into());
        chosen.insert("Default Bookmark".into(), "Yes".into());
        chosen.insert("Normal Font".into(), "MesloLGS-NF-Regular 13".into());
        chosen.insert("Ansi 1 Color".into(), color(1.0, 0.0, 0.0, None));
        chosen.insert("Selection Color".into(), color(0.5, 0.5, 0.5, Some(0.25)));
        chosen.insert("Background Color".into(), color(0.0, 0.0, 0.0, None));
        let mut prefs = plist::Dictionary::new();
        prefs.insert(
            "New Bookmarks".into(),
            plist::Value::Array(vec![other.into(), chosen.into()]),
        );
        // 偏好里常有 date 值：原版的 plutil 转 JSON 会因此整份失败
        prefs.insert(
            "SULastCheckTime".into(),
            plist::Value::Date(std::time::SystemTime::UNIX_EPOCH.into()),
        );
        let path = home
            .path()
            .join("Library/Preferences/com.googlecode.iterm2.plist");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        plist::Value::Dictionary(prefs)
            .to_file_binary(&path)
            .unwrap();

        let found = iterm2(&env).unwrap();
        assert_eq!(
            found.font_family.as_deref(),
            Some("MesloLGS NF Regular, MesloLGS NF, MesloLGS-NF-Regular")
        );
        assert_eq!(found.theme["red"], "#ff0000");
        assert_eq!(
            found.theme["selectionBackground"],
            "rgba(128, 128, 128, 0.25)"
        );
        assert!(
            !found.theme.contains_key("background"),
            "app theme keeps background"
        );
    }

    /// 照 NSKeyedArchiver 的结构拼一份归档：`$objects[1]` 是根对象，`extra` 从下标 2 起接在后面。
    fn keyed_archive(root: plist::Dictionary, extra: Vec<plist::Value>) -> plist::Value {
        let mut objects = vec![plist::Value::from("$null"), root.into()];
        objects.extend(extra);
        let mut top = plist::Dictionary::new();
        top.insert("root".into(), plist::Value::Uid(plist::Uid::new(1)));
        let mut archive = plist::Dictionary::new();
        archive.insert("$archiver".into(), "NSKeyedArchiver".into());
        archive.insert("$version".into(), 100_000i64.into());
        archive.insert("$top".into(), top.into());
        archive.insert("$objects".into(), plist::Value::Array(objects));
        let mut bytes = Vec::new();
        plist::Value::Dictionary(archive)
            .to_writer_binary(&mut bytes)
            .unwrap();
        plist::Value::Data(bytes)
    }

    fn archived_color_value(key: &str, components: &[u8]) -> plist::Value {
        let mut color = plist::Dictionary::new();
        color.insert("NSColorSpace".into(), 1i64.into());
        color.insert(key.into(), plist::Value::Data(components.to_vec()));
        keyed_archive(color, Vec::new())
    }

    #[test]
    fn terminal_app_reads_the_named_window_settings() {
        let home = tempfile::tempdir().unwrap();
        let env = env_at(home.path());
        let mut font = plist::Dictionary::new();
        font.insert("NSName".into(), plist::Value::Uid(plist::Uid::new(2)));
        font.insert("NSSize".into(), plist::Value::Real(11.0));
        let mut pro = plist::Dictionary::new();
        pro.insert(
            "Font".into(),
            keyed_archive(font, vec!["MesloLGS-NF-Regular".into()]),
        );
        pro.insert(
            "ANSIGreenColor".into(),
            archived_color_value("NSRGB", b"0 1 0\0"),
        );
        pro.insert("ANSIBlueColor".into(), "#0000ff".into());
        pro.insert(
            "SelectionColor".into(),
            archived_color_value("NSWhite", b"0.5 0.25\0"),
        );
        pro.insert(
            "BackgroundColor".into(),
            archived_color_value("NSRGB", b"0 0 0"),
        );
        let mut sets = plist::Dictionary::new();
        sets.insert("Pro".into(), pro.into());
        let mut prefs = plist::Dictionary::new();
        prefs.insert("Startup Window Settings".into(), "Missing".into());
        prefs.insert("Default Window Settings".into(), "Pro".into());
        prefs.insert("Window Settings".into(), sets.into());
        let path = home
            .path()
            .join("Library/Preferences/com.apple.Terminal.plist");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        plist::Value::Dictionary(prefs)
            .to_file_binary(&path)
            .unwrap();

        let found = macos_terminal(&env).unwrap();
        assert_eq!(
            found.font_family.as_deref(),
            Some("MesloLGS NF Regular, MesloLGS NF, MesloLGS-NF-Regular")
        );
        assert_eq!(found.theme["green"], "#00ff00");
        assert_eq!(found.theme["blue"], "#0000ff");
        assert_eq!(
            found.theme["selectionBackground"],
            "rgba(128, 128, 128, 0.25)"
        );
        assert!(!found.theme.contains_key("background"));
        assert_eq!(
            archived_color_value("NSComponents", b"1 0.5 0 0.5")
                .as_data()
                .map(archived_color),
            Some(Some("rgba(255, 128, 0, 0.5)".into()))
        );
    }

    #[test]
    fn archived_fonts_fall_back_to_scanning_the_bytes() {
        // 不是归档：名字夹在别的字节中间
        let mut bytes = b"bplist00\x01\x02NSFontDescriptor\x00\x05".to_vec();
        bytes.extend_from_slice(b"SFMono-Regular\x00\x10NSFontNameAttribute");
        assert_eq!(
            archived_font_name(&bytes).as_deref(),
            Some("SFMono Regular, SFMono, SFMono-Regular")
        );
        assert_eq!(archived_font_name(b"\x00NSFont\x00Helvetica\x00"), None);
    }

    #[test]
    fn mac_font_names_and_colors() {
        assert_eq!(
            mac_font_name("Menlo-Regular 12.5").as_deref(),
            Some("Menlo Regular, Menlo, Menlo-Regular")
        );
        assert_eq!(
            mac_font_name("JetBrainsMono-Medium").as_deref(),
            Some("JetBrainsMono Medium, JetBrainsMono, JetBrainsMono-Medium")
        );
        assert_eq!(
            mac_font_name("Source-Code-Pro-Light2").as_deref(),
            Some("Source Code Pro Light2, Source-Code-Pro-Light2"),
            "no known style: no family guess"
        );
        assert_eq!(mac_font_name("Fira Code").as_deref(), Some("Fira Code"));
        assert_eq!(mac_font_name("Monaco 12").as_deref(), Some("Monaco"));
        assert_eq!(mac_font_name("  "), None);
        assert_eq!(
            mac_color(&color(0.0, 128.0, 65_535.0, None)).as_deref(),
            Some("#0080ff")
        );
        assert_eq!(mac_color(&color(0.0, 0.0, 70_000.0, None)), None);
        assert_eq!(
            mac_color(&"rgba(1, 2, 3, 0.5)".into()).as_deref(),
            Some("rgba(1, 2, 3, 0.5)")
        );
        assert_eq!(mac_color(&"teal".into()), None);
    }

    #[test]
    fn kitty_and_alacritty_fonts() {
        assert_eq!(
            kitty_font("# font_family Ignored\n  font_family   \"JetBrains Mono\"\nfont_size 12\n")
                .as_deref(),
            Some("JetBrains Mono")
        );
        assert_eq!(kitty_font("font_family_extra x\n"), None);

        let home = tempfile::tempdir().unwrap();
        let env = env_at(home.path());
        write(
            &home.path().join(".config/alacritty/alacritty.yml"),
            "font:\n  size: 12 # comment\n  normal:\n    family: \"Hack # Nerd\"\n    style: Regular\n",
        );
        assert_eq!(
            alacritty(&env).unwrap().font_family.as_deref(),
            Some("Hack # Nerd")
        );
        write(
            &home.path().join(".alacritty.toml"),
            "[font.normal]\nfamily = \"Iosevka\"\n",
        );
        assert_eq!(
            alacritty(&env).unwrap().font_family.as_deref(),
            Some("Iosevka"),
            "toml first"
        );

        assert_eq!(
            yaml_font_family("font:\n  normal: { family: 'Source Code Pro', style: Regular }\n")
                .as_deref(),
            Some("Source Code Pro")
        );
        assert_eq!(
            yaml_font_family("normal:\n  family: Top\nfont:\n  bold:\n    family: Bold\n"),
            None,
            "only font.normal.family"
        );
    }
}
