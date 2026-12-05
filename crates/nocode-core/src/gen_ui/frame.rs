//! 沙箱文档拼装：对齐原版 `services/src/gen-ui/adapters/service.ts` 的 prepareSandbox、
//! `desktop/src/main/pluginSandbox/protocol.ts` 里 gen-ui 文档的组装与 `csp.ts` 的策略。
//!
//! 原版把片段登记进自定义协议、由主进程按占位符逐步替换；这里一次拼好交给 `<iframe srcdoc>`：
//! 厂商脚本内联和套件占位符清除都在片段放进文档**之前**分别完成，之后不再做任何替换，
//! 片段里写了占位符字样也不会被展开。

use std::sync::OnceLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};

use super::state::WidgetState;
use super::GenUiError;

const VISUALIZE_CSS: &str = include_str!("../builtin_skills/visualize/assets/visualize.css");
const VISUALIZE_KIT: &str = include_str!("../builtin_skills/visualize/assets/visualize.html");
const CALENDAR_JS: &str = include_str!("../builtin_skills/visualize/assets/calendar.js");
const VENDOR_MANIFEST: &str =
    include_str!("../builtin_skills/visualize/assets/vendor/manifest.json");
const RUNTIME_JS: &str = include_str!("runtime.js");
const FRAGMENT_PLACEHOLDER: &str = "<!--__INLINE_VISUALIZATION_FRAGMENT__-->";

/// 片段可以引用的静态资源域（原版 `GEN_UI_STATIC_DOMAINS`，去掉了 ZCode 自有的 CDN）。
pub const STATIC_DOMAINS: [&str; 7] = [
    "https://cdnjs.cloudflare.com",
    "https://esm.sh",
    "https://cdn.jsdelivr.net",
    "https://unpkg.com",
    "https://fonts.googleapis.com",
    "https://fonts.gstatic.com",
    "https://fonts.bunny.net",
];

/// 宿主一次最多推多少个样式变量（原版 MCP 标准变量约 90 个，另有十几个 `--gen-ui-*`）。
pub const MAX_TOKENS: usize = 160;
const MAX_TOKEN_NAME_CHARS: usize = 64;
const MAX_TOKEN_VALUE_CHARS: usize = 200;
const TOKEN_PREFIXES: [&str; 6] = [
    "--color-",
    "--gen-ui-",
    "--font-",
    "--border-radius-",
    "--border-width-",
    "--shadow-",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    Light,
    Dark,
}

impl Theme {
    pub fn parse(value: &str) -> Result<Self, GenUiError> {
        match value {
            "light" => Ok(Self::Light),
            "dark" => Ok(Self::Dark),
            _ => Err(GenUiError::invalid("Theme must be light or dark")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

/// 拼文档要的宿主信息。tokens 必须先经过 [`validate_tokens`]。
#[derive(Debug, Clone)]
pub struct FrameOptions {
    pub theme: Theme,
    pub tokens: Vec<(String, String)>,
}

/// 宿主推来的样式变量：名字只许固定前缀下的小写 token，值不能跳出 CSS 声明。
pub fn validate_tokens(tokens: &Value) -> Result<Vec<(String, String)>, GenUiError> {
    let map = match tokens {
        Value::Null => return Ok(Vec::new()),
        Value::Object(map) => map,
        _ => return Err(GenUiError::invalid("Tokens must be an object")),
    };
    if map.len() > MAX_TOKENS {
        return Err(GenUiError::invalid("Too many style tokens"));
    }
    let mut result = Vec::with_capacity(map.len());
    for (name, value) in map {
        let Value::String(value) = value else {
            return Err(GenUiError::invalid(format!(
                "Style token {name} must be a string"
            )));
        };
        if !valid_token_name(name) {
            return Err(GenUiError::invalid(format!(
                "Unsupported style token: {name}"
            )));
        }
        let value = value.trim();
        if !valid_token_value(value) {
            return Err(GenUiError::invalid(format!(
                "Invalid value for style token {name}"
            )));
        }
        result.push((name.clone(), value.to_string()));
    }
    Ok(result)
}

fn valid_token_name(name: &str) -> bool {
    name.len() <= MAX_TOKEN_NAME_CHARS
        && TOKEN_PREFIXES.iter().any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|rest| {
                !rest.is_empty()
                    && rest
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            })
        })
}

fn valid_token_value(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_TOKEN_VALUE_CHARS
        && !value
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>' | '{' | '}' | ';' | '\\'))
        && !value.contains("/*")
        && !value.contains("*/")
        && value.matches('"').count() % 2 == 0
        && value.matches('\'').count() % 2 == 0
}

/// 打包进技能的厂商脚本（`assets/vendor/manifest.json`）。
#[derive(Debug, Clone, Deserialize)]
pub struct VendorResource {
    pub package: String,
    pub url: String,
    pub file: String,
    /// 只有测试拿它校验打包的文件。
    #[cfg(test)]
    pub sha256: String,
}

impl VendorResource {
    /// 随技能打包的代码（内置技能树里的那份）。
    pub fn code(&self) -> Option<&'static str> {
        crate::skills::builtin_skill_text(&format!("visualize/assets/vendor/{}", self.file))
    }
}

#[derive(Deserialize)]
struct VendorManifest {
    resources: Vec<VendorResource>,
}

pub fn vendor_resources() -> &'static [VendorResource] {
    static RESOURCES: OnceLock<Vec<VendorResource>> = OnceLock::new();
    RESOURCES.get_or_init(|| {
        serde_json::from_str::<VendorManifest>(VENDOR_MANIFEST)
            .map(|manifest| manifest.resources)
            .unwrap_or_else(|e| {
                tracing::error!("[gen-ui] bundled vendor manifest is invalid: {e}");
                Vec::new()
            })
    })
}

/// 引用打包脚本的 `<script src="…"></script>`：只认 manifest 里的确切 URL，其余属性不管。
fn vendor_script_pattern() -> Option<&'static Regex> {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            let urls: Vec<String> = vendor_resources()
                .iter()
                .map(|resource| regex::escape(&resource.url))
                .collect();
            if urls.is_empty() {
                return None;
            }
            Regex::new(&format!(
                r#"(?is)<script\b[^>]*?\bsrc\s*=\s*["']({})["'][^>]*>\s*</script\s*>"#,
                urls.join("|")
            ))
            .ok()
        })
        .as_ref()
}

/// 每个打包脚本内联后的 `<script>` 元素，和 manifest 逐条对应；文件缺了是 None。
fn vendor_elements() -> &'static [Option<String>] {
    static ELEMENTS: OnceLock<Vec<Option<String>>> = OnceLock::new();
    ELEMENTS.get_or_init(|| {
        vendor_resources()
            .iter()
            .map(|resource| {
                resource
                    .code()
                    .map(|code| format!("<script>{}</script>", escape_script_close(code)))
            })
            .collect()
    })
}

/// 片段用到 Lucide 图标（`data-lucide`、直接调 `lucide`，或套件里带图标按钮的轮播）。
fn uses_icons(fragment: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| Regex::new(r"(?i)lucide|viz-carousel").expect("valid icon pattern"))
        .is_match(fragment)
}

/// 把引用打包脚本的 `<script src>` 换成内联代码。
///
/// 沙箱页面是不透明源，Chromium 内核（浏览器调试模式、Windows 的 WebView2）不让它从本机地址
/// 加载脚本，所以不指向应用自己的副本，直接把代码放进文档（原版靠 Electron 把这些 CDN 请求
/// 重定向到自定义协议）。`inlined` 跨片段和套件记着放过的文件，同一个文件只放第一次；
/// `icons` 为假时去掉 Lucide。文件缺了就保留原来的 CDN 地址。
fn inline_vendor_scripts(text: &str, inlined: &mut [bool], icons: bool) -> String {
    let Some(pattern) = vendor_script_pattern() else {
        return text.to_string();
    };
    pattern
        .replace_all(text, |captures: &regex::Captures| {
            let resources = vendor_resources();
            let Some(index) = resources
                .iter()
                .position(|resource| resource.url.eq_ignore_ascii_case(&captures[1]))
            else {
                return captures[0].to_string();
            };
            if resources[index].package == "lucide" && !icons {
                return String::new();
            }
            let Some(element) = vendor_elements()[index].as_deref() else {
                return captures[0].to_string();
            };
            if std::mem::replace(&mut inlined[index], true) {
                String::new()
            } else {
                element.to_string()
            }
        })
        .into_owned()
}

/// 改自原版 `buildPluginSandboxCsp`：不放行任何连接、子框架、表单和 base。
/// 打包的厂商脚本已经内联，不必放行应用自己的地址。
pub fn content_security_policy() -> String {
    let resources = STATIC_DOMAINS.join(" ");
    [
        "default-src 'none'".to_string(),
        format!("script-src 'unsafe-inline' blob: data: {resources}"),
        format!("style-src 'unsafe-inline' {resources}"),
        format!("img-src data: blob: {resources}"),
        format!("media-src data: blob: {resources}"),
        format!("font-src data: {resources}"),
        "connect-src 'none'".to_string(),
        "frame-src 'none'".to_string(),
        "worker-src blob:".to_string(),
        "object-src 'none'".to_string(),
        "base-uri 'none'".to_string(),
        "form-action 'none'".to_string(),
    ]
    .join("; ")
}

/// 内联脚本里出现 `</script`（不分大小写）会提前结束元素。
fn escape_script_close(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut result = String::with_capacity(text.len());
    let mut last = 0;
    for (index, _) in lower.match_indices("</script") {
        result.push_str(&text[last..index]);
        result.push_str("<\\/");
        last = index + 2;
    }
    result.push_str(&text[last..]);
    result
}

fn escape_attribute(text: &str) -> String {
    text.replace('&', "&amp;").replace('"', "&quot;")
}

fn uses_calendar(fragment: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| Regex::new(r"(?i)\bviz-calendar\b").expect("valid calendar pattern"))
        .is_match(fragment)
}

/// 拼出交给 `<iframe sandbox="allow-scripts" srcdoc>` 的完整文档。
/// 顺序与原版一致：样式 → 初始状态 → 运行时（含 Tweak）→ 用到时的 calendar.js；
/// body 里片段在前，visualize.html 套件（占位符置空）在后，最后隐藏根滚动条。
pub fn compose_frame(
    fragment: &str,
    state: Option<&WidgetState>,
    options: &FrameOptions,
) -> String {
    let theme = options.theme.as_str();
    let tokens: String = options
        .tokens
        .iter()
        .map(|(name, value)| format!("\n  {name}: {value};"))
        .collect();
    let initial = json!({ "state": state, "theme": theme })
        .to_string()
        .replace('<', "\\u003c");
    let icons = uses_icons(fragment);
    let calendar = uses_calendar(fragment);
    // 文档里片段在套件前面：同一个厂商文件先在片段里放
    let mut inlined = vec![false; vendor_resources().len()];
    let fragment = inline_vendor_scripts(fragment, &mut inlined, icons);
    let kit = inline_vendor_scripts(
        &VISUALIZE_KIT.replacen(FRAGMENT_PLACEHOLDER, "", 1),
        &mut inlined,
        icons,
    );
    let calendar = if calendar {
        format!("<script>{}</script>", escape_script_close(CALENDAR_JS))
    } else {
        String::new()
    };
    let mut html = String::with_capacity(
        VISUALIZE_CSS.len() + RUNTIME_JS.len() + kit.len() + fragment.len() + calendar.len() + 4096,
    );
    html.push_str(&format!(
        "<!doctype html><html data-theme=\"{theme}\" style=\"color-scheme: {theme}\"><head><meta charset=\"utf-8\">"
    ));
    html.push_str(&format!(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"{}\">",
        escape_attribute(&content_security_policy())
    ));
    html.push_str("<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">");
    html.push_str("<style>");
    html.push_str(VISUALIZE_CSS);
    html.push_str("\n:root { --visualize-paint-gutter: 5px; --viz-fg: var(--foreground); }");
    if !tokens.is_empty() {
        html.push_str(&format!("\n:root {{{tokens}\n}}"));
    }
    html.push_str("</style>");
    html.push_str(&format!(
        "<script type=\"application/json\" id=\"nocode-gen-ui-initial\">{initial}</script>"
    ));
    html.push_str(&format!(
        "<script>{}</script>",
        escape_script_close(RUNTIME_JS)
    ));
    html.push_str(&calendar);
    html.push_str("</head><body>");
    html.push_str(&fragment);
    html.push_str(&kit);
    html.push_str(
        "<style id=\"zcode-gen-ui-document-scrollbar\">html,body{scrollbar-width:none!important}html::-webkit-scrollbar,body::-webkit-scrollbar{display:none!important}</style>",
    );
    html.push_str("</body></html>");
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    const D3: &str = "https://cdn.jsdelivr.net/npm/d3@7.9.0/dist/d3.min.js";
    const D3_MARKER: &str = "// https://d3js.org v7.9.0";
    const LUCIDE_MARKER: &str = "@license lucide v1.17.0";

    fn options() -> FrameOptions {
        FrameOptions {
            theme: Theme::Dark,
            tokens: vec![("--color-text-primary".into(), "rgb(1 2 3)".into())],
        }
    }

    #[test]
    fn tokens_must_stay_inside_their_declaration() {
        let ok = validate_tokens(&json!({
            "--color-background-primary": " #fff ",
            "--font-sans": "ui-sans-serif, \"PingFang SC\", sans-serif",
            "--gen-ui-primary": "color-mix(in srgb, red 20%, transparent)",
            "--border-radius-md": "6px",
            "--shadow-sm": "0 1px 2px rgba(0, 0, 0, 0.05)",
        }))
        .unwrap();
        assert!(ok.contains(&("--color-background-primary".into(), "#fff".into())));
        assert!(validate_tokens(&Value::Null).unwrap().is_empty());
        for bad in [
            json!([]),
            json!({ "--color-x": 1 }),
            json!({ "--other": "1px" }),
            json!({ "--color-": "red" }),
            json!({ "--color-X": "red" }),
            json!({ "color-x": "red" }),
            json!({ "--color-x": "red; } body { display: none" }),
            json!({ "--color-x": "</style><script>" }),
            json!({ "--color-x": "\"unterminated" }),
            json!({ "--color-x": "red /* x" }),
            json!({ "--color-x": "a\nb" }),
            json!({ "--color-x": "" }),
            json!({ "--color-x": "x".repeat(201) }),
        ] {
            assert!(validate_tokens(&bad).is_err(), "{bad}");
        }
        let many: serde_json::Map<String, Value> = (0..=MAX_TOKENS)
            .map(|index| (format!("--color-t{index}"), json!("red")))
            .collect();
        assert!(validate_tokens(&Value::Object(many)).is_err());
    }

    #[test]
    fn embedded_vendor_scripts_match_their_manifest_hashes() {
        use sha2::{Digest, Sha256};
        let files: Vec<&str> = vendor_resources()
            .iter()
            .map(|resource| resource.file.as_str())
            .collect();
        assert_eq!(
            files,
            [
                "floating-ui-core-1.7.3.min.js",
                "floating-ui-dom-1.7.4.min.js",
                "lucide-1.17.0.js",
                "d3-7.9.0.min.js",
            ]
        );
        for resource in vendor_resources() {
            let code = resource.code().expect("embedded vendor script");
            let digest: String = Sha256::digest(code.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            assert_eq!(digest, resource.sha256, "{}", resource.file);
            assert!(!code.to_ascii_lowercase().contains("</script"));
            assert!(!code.contains("<!--"));
        }
    }

    #[test]
    fn vendor_scripts_are_inlined_once_and_icons_only_when_used() {
        let mut inlined = vec![false; vendor_resources().len()];
        let fragment = format!(
            "<script src=\"{D3}\"></script><p>x</p><SCRIPT defer SRC='{D3}' crossorigin>\n</SCRIPT>\
             <script src=\"https://cdn.jsdelivr.net/npm/d3@7.8.0/dist/d3.min.js\"></script>"
        );
        let html = inline_vendor_scripts(&fragment, &mut inlined, false);
        assert_eq!(html.matches(D3_MARKER).count(), 1);
        assert!(html.starts_with("<script>// https://d3js.org v7.9.0"));
        assert!(
            html.contains("</script><p>x</p><script src=\"https://cdn.jsdelivr.net/npm/d3@7.8.0/")
        );
        assert!(!html.contains(&format!("src=\"{D3}\"")));
        // 已经放过的文件，后面（套件里）再引用就去掉
        assert_eq!(
            inline_vendor_scripts(
                &format!("<script src=\"{D3}\"></script>"),
                &mut inlined,
                false
            ),
            ""
        );

        // 没用图标：套件里的 Lucide 去掉，floating-ui 照放
        let kit = VISUALIZE_KIT.replacen(FRAGMENT_PLACEHOLDER, "", 1);
        let without = inline_vendor_scripts(&kit, &mut vec![false; inlined.len()], false);
        assert!(!without.contains(LUCIDE_MARKER) && !without.contains("unpkg.com/lucide@"));
        assert!(!without.contains("unpkg.com/@floating-ui/") && without.contains("FloatingUICore"));
        let with = inline_vendor_scripts(&kit, &mut vec![false; inlined.len()], true);
        assert_eq!(with.matches(LUCIDE_MARKER).count(), 1);
        assert!(uses_icons("<i data-lucide=\"search\"></i>"));
        assert!(uses_icons("<div class=\"viz-carousel\"></div>"));
        assert!(!uses_icons("<div class=\"chart\"></div>"));
    }

    #[test]
    fn csp_blocks_connections_and_app_addresses() {
        let csp = content_security_policy();
        assert!(csp.starts_with(
            "default-src 'none'; script-src 'unsafe-inline' blob: data: https://cdnjs.cloudflare.com "
        ));
        assert!(!csp.contains("tauri:") && !csp.contains("localhost") && !csp.contains("/vendor/"));
        assert!(!csp.contains("zcode.z.ai"));
        for directive in [
            "connect-src 'none'",
            "frame-src 'none'",
            "object-src 'none'",
            "base-uri 'none'",
            "form-action 'none'",
            "worker-src blob:",
        ] {
            assert!(csp.contains(directive), "{directive}");
        }
    }

    #[test]
    fn composes_the_document_in_order() {
        let state = WidgetState {
            model_content: json!({ "note": "</script><b>" }),
            private_content: Value::Null,
        };
        let fragment = format!("<div id=\"chart\"></div>\n<script src=\"{D3}\"></script>");
        let html = compose_frame(&fragment, Some(&state), &options());
        assert!(html.starts_with("<!doctype html><html data-theme=\"dark\" style=\"color-scheme: dark\"><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; "));
        let position = |needle: &str| {
            html.find(needle)
                .unwrap_or_else(|| panic!("missing {needle}"))
        };
        let style = position("<style>:root {");
        let gutter = position("--visualize-paint-gutter: 5px");
        let token = position("--color-text-primary: rgb(1 2 3);");
        let initial = position("id=\"nocode-gen-ui-initial\"");
        let runtime = position("NoCode Gen UI 页内运行时");
        let body = position("</head><body><div id=\"chart\">");
        let kit = position("zcode-visualization-tabs");
        let scrollbar = position("zcode-gen-ui-document-scrollbar");
        assert!(style < gutter && gutter < token && token < initial && initial < runtime);
        assert!(runtime < body && body < kit && kit < scrollbar);
        assert!(html.ends_with("</style></body></html>"));
        // 片段和套件引用的厂商脚本都内联了（片段在前）；片段没用图标，Lucide 不放
        let d3 = position(D3_MARKER);
        assert!(body < d3 && d3 < kit);
        assert!(!html.contains("<script src="));
        assert!(!html.contains("async src="));
        assert!(!html.contains(LUCIDE_MARKER));
        assert!(!html.contains(FRAGMENT_PLACEHOLDER));
        // 初始状态里的 `<` 已转义，不会提前结束脚本
        assert!(html.contains("{\"state\":{\"modelContent\":{\"note\":\"\\u003c/script>\\u003cb>\"},\"privateContent\":null},\"theme\":\"dark\"}"));
        // 没用日历就不注入 calendar.js
        assert!(!html.contains("customElements.define(\"viz-calendar\""));
    }

    #[test]
    fn calendar_is_injected_only_when_used() {
        let html = compose_frame("<viz-calendar></viz-calendar>", None, &options());
        let calendar = html.find("customElements.define(\"viz-calendar\"").unwrap();
        assert!(html.find("NoCode Gen UI 页内运行时").unwrap() < calendar);
        assert!(calendar < html.find("</head>").unwrap());
        assert!(html.contains("{\"state\":null,\"theme\":\"dark\"}"));
        assert!(uses_calendar("<VIZ-CALENDAR>"));
        assert!(!uses_calendar("<viz-calendars>"));
    }

    #[test]
    fn placeholder_text_inside_the_fragment_is_left_alone() {
        let fragment = format!("<p>{FRAGMENT_PLACEHOLDER}</p><p>__ZCODE_GEN_UI_RUNTIME__</p>");
        let html = compose_frame(&fragment, None, &options());
        assert_eq!(html.matches(FRAGMENT_PLACEHOLDER).count(), 1);
        assert!(html.contains(&fragment));
        // 套件只出现一次
        assert_eq!(html.matches("id=\"zcode-visualization-tabs\"").count(), 1);
    }

    #[test]
    fn embedded_scripts_cannot_close_their_element() {
        assert_eq!(
            escape_script_close("a</script>b</SCRIPT c"),
            "a<\\/script>b<\\/SCRIPT c"
        );
        for script in [RUNTIME_JS, CALENDAR_JS] {
            assert!(!script.to_ascii_lowercase().contains("</script"));
            assert!(!script.contains("<!--"));
        }
    }
}
