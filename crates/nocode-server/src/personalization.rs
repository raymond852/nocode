//! 用户指令、自定义命令、子代理配置。三者都是文件：用户级在数据目录，项目级在 `.nocode/`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use nocode_core::frontmatter;
use nocode_core::subagent::{self as subagents, AgentProfile, ModelChoice};
use serde_json::{json, Value};

use crate::workspace_fs::resolve_allowed;
use crate::AppState;

/// 用户 AGENTS.md 上限（原版 `USER_INSTRUCTIONS_MAX_BYTES`）。
const USER_INSTRUCTIONS_MAX_BYTES: usize = 100 * 1024;

const SCOPE_USER: &str = "user";
const SCOPE_PROJECT: &str = "project";
const SCOPE_BUILTIN: &str = "builtin";

fn json_response(value: &Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

fn err(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, msg.to_string()).into_response()
}

/// GET /api/settings/agents-md
pub(crate) async fn agents_md_get() -> Response {
    let path = nocode_core::context::agents_md::user_agents_path();
    let content = std::fs::read_to_string(&path).unwrap_or_default();
    json_response(&json!({
        "path": path.to_string_lossy(),
        "content": content,
        "max_bytes": USER_INSTRUCTIONS_MAX_BYTES,
    }))
}

/// PUT /api/settings/agents-md `{content}`。超限拒绝，不截断。
pub(crate) async fn agents_md_put(Json(body): Json<Value>) -> Response {
    let content = body["content"].as_str().unwrap_or_default();
    if content.len() > USER_INSTRUCTIONS_MAX_BYTES {
        return err(StatusCode::PAYLOAD_TOO_LARGE, "AGENTS.md is too large");
    }
    let path = nocode_core::context::agents_md::user_agents_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(&path, content) {
        Ok(()) => json_response(&json!({"ok": true})),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// 命令名即文件名：小写字母数字开头，其余可含 `_` `-`。
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// frontmatter 只支持单行值。
fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `kind` 目录的根：用户级或项目级。
fn scope_root(
    state: &AppState,
    q: &HashMap<String, String>,
    scope: &str,
    kind: &str,
) -> Option<PathBuf> {
    match scope {
        SCOPE_USER => Some(nocode_providers::config::data_dir().join(kind)),
        SCOPE_PROJECT => {
            let workspace = q.get("workspace").map(String::as_str).unwrap_or_default();
            resolve_allowed(state, workspace).map(|root| root.join(".nocode").join(kind))
        }
        _ => None,
    }
}

fn body_query(body: &Value) -> HashMap<String, String> {
    ["workspace", "scope"]
        .into_iter()
        .filter_map(|key| Some((key.to_string(), body[key].as_str()?.to_string())))
        .collect()
}

fn render_command(body: &Value) -> String {
    let mut text = String::from("---\n");
    text.push_str(&format!(
        "description: {}\n",
        one_line(body["description"].as_str().unwrap_or_default())
    ));
    let hint = one_line(body["argument_hint"].as_str().unwrap_or_default());
    if !hint.is_empty() {
        text.push_str(&format!("argument-hint: {hint}\n"));
    }
    text.push_str("---\n\n");
    text.push_str(body["body"].as_str().unwrap_or_default());
    text.push('\n');
    text
}

/// 子代理名字（原版 `SubagentsSection.tsx` 的校验）：3–50 个字母、数字或 `-`。
fn valid_subagent_name(name: &str) -> bool {
    (3..=50).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// 引号包住的单行值。原版和这边的解析器读的时候只去掉两头的引号、不反转义，
/// 所以值里有双引号时改用单引号；两种都有时只能照原版写转义。
fn quoted(value: &str) -> String {
    if !value.contains('"') {
        format!("\"{value}\"")
    } else if !value.contains('\'') {
        format!("'{value}'")
    } else {
        format!("\"{}\"", value.replace('"', "\\\""))
    }
}

/// 原版 `formatYamlScalar`：安全的写成裸值，否则加引号（`*`、`: ` 在 YAML 里另有含义）。
fn yaml_scalar(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    let first = value.chars().next();
    let safe = !value.is_empty()
        && value.trim() == value
        && !matches!(lower.as_str(), "true" | "false" | "null" | "~")
        && value.parse::<f64>().is_err()
        && first.is_some_and(|c| c.is_ascii_alphanumeric() || "_./@*".contains(c))
        && !value.contains('#')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c.is_whitespace() || "_./@*()-".contains(c));
    if safe {
        value.to_string()
    } else {
        quoted(value)
    }
}

/// `encodeURIComponent`。
fn uri_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// frontmatter 里的 `model` 值（原版 `formatSubagentMarkdownModel`）：
/// provider 带 `/` 或模型名带 `$` 时写成 `custom:<编码的 provider>:<编码的模型>`。
fn model_value(choice: &ModelChoice) -> String {
    if choice.provider.starts_with("custom:")
        || choice.provider.contains('/')
        || choice.model.contains('$')
    {
        format!(
            "custom:{}:{}",
            uri_component(&choice.provider),
            uri_component(&choice.model)
        )
    } else {
        format!("{}/{}", choice.provider, choice.model)
    }
}

/// 表单里的工具串：逗号或空白分隔，括号里的不拆（`Bash(git push:*)`）。对齐原版 `parseToolSpecList`。
fn tool_specs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && (c == ',' || c.is_whitespace()) {
            if !current.trim().is_empty() {
                out.push(current.trim().to_string());
            }
            current.clear();
        } else {
            current.push(c);
        }
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_string());
    }
    out
}

/// 表单管的字段。其余 frontmatter（权限模式、最大轮数、技能、MCP……）保存时原样保留。
struct SubagentForm {
    name: String,
    description: String,
    color: Option<String>,
    model: Option<ModelChoice>,
    tools: Vec<String>,
    prompt: String,
}

impl SubagentForm {
    /// 每个键写成的行；None 表示删掉这个键。顺序照原版 `serializeSubagentMarkdown`。
    fn rendered(&self) -> Vec<(&'static str, Option<String>)> {
        // 原版读 description 时把字面的 `\n` 换回换行
        let description = self
            .description
            .trim()
            .replace("\r\n", "\n")
            .replace('\n', "\\n");
        let tools = (!self.tools.is_empty()).then(|| {
            let items: Vec<String> = self
                .tools
                .iter()
                .map(|tool| format!("  - {}", yaml_scalar(tool)))
                .collect();
            format!("tools:\n{}", items.join("\n"))
        });
        vec![
            ("name", Some(format!("name: {}", quoted(&self.name)))),
            (
                "description",
                Some(format!("description: {}", quoted(&description))),
            ),
            (
                "color",
                self.color.as_ref().map(|color| format!("color: {color}")),
            ),
            (
                "model",
                self.model
                    .as_ref()
                    .map(|choice| format!("model: {}", yaml_scalar(&model_value(choice)))),
            ),
            (
                "thoughtLevel",
                self.model
                    .as_ref()
                    .and_then(|choice| choice.reasoning_level.as_deref())
                    .map(|level| format!("thoughtLevel: {}", yaml_scalar(level))),
            ),
            ("tools", tools),
        ]
    }
}

/// frontmatter 的一项：顶层键（空行、注释没有键）和它占的行，列表项、缩进的续行都算它的。
struct FrontmatterEntry {
    key: Option<String>,
    lines: Vec<String>,
}

/// 顶层 `key:`：键以字母开头，只含字母数字、`_`、`-`（同运行时的解析器）。
fn top_level_key(line: &str) -> Option<&str> {
    if !line.chars().next()?.is_ascii_alphabetic() {
        return None;
    }
    let end = line
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(line.len());
    line[end..]
        .trim_start()
        .starts_with(':')
        .then(|| &line[..end])
}

fn frontmatter_entries(frontmatter: &str) -> Vec<FrontmatterEntry> {
    let mut entries: Vec<FrontmatterEntry> = Vec::new();
    if frontmatter.is_empty() {
        return entries;
    }
    for line in frontmatter.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(key) = top_level_key(line) {
            entries.push(FrontmatterEntry {
                key: Some(key.to_string()),
                lines: vec![line.to_string()],
            });
            continue;
        }
        let continuation = !line.trim().is_empty()
            && (line.starts_with(char::is_whitespace) || line.starts_with('-'));
        if continuation {
            if let Some(index) = entries.iter().rposition(|entry| entry.key.is_some()) {
                // 中间隔着的空行、注释也归这一项
                let between: Vec<String> = entries
                    .drain(index + 1..)
                    .flat_map(|entry| entry.lines)
                    .collect();
                entries[index].lines.extend(between);
                entries[index].lines.push(line.to_string());
                continue;
            }
        }
        entries.push(FrontmatterEntry {
            key: None,
            lines: vec![line.to_string()],
        });
    }
    entries
}

/// 只换掉表单管的键，别的行原样留着。重复的键只留第一处；原来没有的键插在前一个表单键后面。
fn merge_frontmatter(frontmatter: &str, fields: &[(&'static str, Option<String>)]) -> String {
    let mut entries = frontmatter_entries(frontmatter);
    // 上一个表单键所在的位置：新加的键跟在它后面
    let mut anchor: Option<usize> = None;
    for (key, rendered) in fields {
        let positions: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.key.as_deref() == Some(*key))
            .map(|(index, _)| index)
            .collect();
        let lines = rendered
            .as_ref()
            .map(|text| text.split('\n').map(str::to_string).collect::<Vec<_>>());
        let Some((&first, later)) = positions.split_first() else {
            if let Some(lines) = lines {
                let at = anchor.map_or(0, |index| index + 1);
                entries.insert(
                    at,
                    FrontmatterEntry {
                        key: Some(key.to_string()),
                        lines,
                    },
                );
                anchor = Some(at);
            }
            continue;
        };
        for &index in later.iter().rev() {
            entries.remove(index);
        }
        match lines {
            Some(lines) => {
                entries[first].lines = lines;
                anchor = Some(first);
            }
            None => {
                entries.remove(first);
                anchor = first.checked_sub(1);
            }
        }
    }
    entries
        .into_iter()
        .flat_map(|entry| entry.lines)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 保存后的整个文件：已有文件只改表单的字段，正文换成提示词。
fn render_subagent(existing: Option<&str>, form: &SubagentForm) -> String {
    let frontmatter = existing.and_then(frontmatter::extract).unwrap_or_default();
    let merged = merge_frontmatter(&frontmatter, &form.rendered());
    let prompt = form.prompt.trim();
    if prompt.is_empty() {
        format!("---\n{merged}\n---\n")
    } else {
        format!("---\n{merged}\n---\n\n{prompt}\n")
    }
}

/// 请求里的模型：`{provider, model, reasoning_level?}`，null 或缺省表示继承。
fn model_choice(value: &Value) -> Option<ModelChoice> {
    let provider = value["provider"].as_str()?.trim();
    let model = value["model"].as_str()?.trim();
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    let reasoning_level = value["reasoning_level"]
        .as_str()
        .map(str::trim)
        .filter(|level| !level.is_empty())
        .map(str::to_string);
    Some(ModelChoice {
        provider: provider.to_string(),
        model: model.to_string(),
        reasoning_level,
    })
}

fn model_json(choice: Option<&ModelChoice>) -> Value {
    choice.map_or(Value::Null, |choice| {
        json!({
            "provider": choice.provider,
            "model": choice.model,
            "reasoning_level": choice.reasoning_level,
        })
    })
}

/// 子代理的名字在 frontmatter 里，文件名可以不同：先按 frontmatter 找已有文件。
fn subagent_file(root: &Path, name: &str) -> Option<PathBuf> {
    std::fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|path| {
            path.extension().is_some_and(|x| x == "md")
                && std::fs::read_to_string(path).is_ok_and(|text| {
                    let (fm, _) = frontmatter::parse(&text);
                    frontmatter::get(&fm, "name") == Some(name)
                })
        })
}

fn write_entry(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, text)
}

/// GET /api/settings/commands?workspace=
pub(crate) async fn commands_list(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let workspace = q.get("workspace").map(String::as_str).unwrap_or_default();
    let Some(root) = resolve_allowed(&state, workspace) else {
        return err(StatusCode::BAD_REQUEST, "workspace not allowed");
    };
    let project = root.join(".nocode");
    let rows: Vec<Value> = nocode_core::commands::discover(&root)
        .into_iter()
        .map(|c| {
            let scope = if c.path.starts_with(&project) {
                SCOPE_PROJECT
            } else {
                SCOPE_USER
            };
            json!({
                "name": c.name,
                "description": c.description,
                "argument_hint": c.argument_hint.unwrap_or_default(),
                "body": c.body,
                "scope": scope,
            })
        })
        .collect();
    json_response(&json!({ "commands": rows }))
}

/// PUT /api/settings/commands `{name,description,argument_hint,body,scope,workspace}`
pub(crate) async fn commands_save(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let name = body["name"].as_str().unwrap_or_default().trim().to_string();
    if !valid_name(&name) {
        return err(StatusCode::BAD_REQUEST, "invalid command name");
    }
    let scope = body["scope"].as_str().unwrap_or(SCOPE_USER);
    let Some(root) = scope_root(&state, &body_query(&body), scope, "commands") else {
        return err(StatusCode::BAD_REQUEST, "invalid scope");
    };
    match write_entry(&root.join(format!("{name}.md")), &render_command(&body)) {
        Ok(()) => json_response(&json!({"ok": true})),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// DELETE /api/settings/commands/{name}?workspace=&scope=
pub(crate) async fn commands_delete(
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !valid_name(&name) {
        return err(StatusCode::BAD_REQUEST, "invalid command name");
    }
    let scope = q.get("scope").map(String::as_str).unwrap_or(SCOPE_USER);
    let Some(root) = scope_root(&state, &q, scope, "commands") else {
        return err(StatusCode::BAD_REQUEST, "invalid scope");
    };
    match std::fs::remove_file(root.join(format!("{name}.md"))) {
        Ok(()) => json_response(&json!({"ok": true})),
        Err(_) => err(StatusCode::NOT_FOUND, "command not found"),
    }
}

/// GET /api/settings/subagents?workspace=
///
/// 行里带模型（内置 agent 是 `agents-state.json` 里的覆盖）、颜色，用户级的还有启用状态。
pub(crate) async fn subagents_list(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let mut rows: Vec<Value> = Vec::new();
    let mut push = |profile: AgentProfile, scope: &str| {
        rows.retain(|row| row["name"] != profile.name.as_str());
        let model = match scope {
            SCOPE_BUILTIN => subagents::builtin_model_override(&profile.name),
            _ => profile.model.clone(),
        };
        let enabled = scope != SCOPE_USER || subagents::user_agent_enabled(&profile.name);
        // 自定义 agent 的工具按文件原文给，规则（`Bash(git push:*)`）保存时才不会丢
        let tools = match &profile.path {
            Some(path) => std::fs::read_to_string(path)
                .map(|text| subagents::tool_specs_in(&text))
                .unwrap_or_default(),
            None => profile.allowed_tools.clone().unwrap_or_default(),
        };
        rows.push(json!({
            "name": profile.name,
            "description": profile.description,
            "tools": tools.join(", "),
            "prompt": profile.system_prompt,
            "model": model_json(model.as_ref()),
            "color": profile.color,
            "enabled": enabled,
            "scope": scope,
        }));
    };
    for profile in subagents::builtin_profiles() {
        push(profile, SCOPE_BUILTIN);
    }
    for scope in [SCOPE_USER, SCOPE_PROJECT] {
        let Some(root) = scope_root(&state, &q, scope, "agents") else {
            continue;
        };
        for profile in subagents::load_custom_profiles_from(vec![root]) {
            push(profile, scope);
        }
    }
    json_response(&json!({ "subagents": rows }))
}

/// 目录里和 `name` 撞名的 agent（不分大小写：运行时按类型名宽松匹配）。
fn name_taken(root: &Path, name: &str, except: Option<&str>) -> bool {
    subagents::load_custom_profiles_from(vec![root.to_path_buf()])
        .iter()
        .any(|profile| {
            profile.name.eq_ignore_ascii_case(name) && Some(profile.name.as_str()) != except
        })
}

/// PUT /api/settings/subagents
/// `{name, original_name?, description, tools, prompt, model?, color?, scope, workspace}`
///
/// 内置 agent（`scope: "builtin"`）只能改模型，写进 `agents-state.json`。自定义 agent 只改表单里的字段，
/// 其余 frontmatter 原样保留；带 `original_name` 是编辑（可改名），没有就是新建，撞名返回 409。
pub(crate) async fn subagents_save(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let name = body["name"].as_str().unwrap_or_default().trim().to_string();
    let scope = body["scope"].as_str().unwrap_or(SCOPE_USER);
    let model = model_choice(&body["model"]);
    if scope == SCOPE_BUILTIN {
        if !subagents::builtin_profiles()
            .iter()
            .any(|profile| profile.name == name)
        {
            return err(StatusCode::NOT_FOUND, "subagent not found");
        }
        return match subagents::set_builtin_model(&name, model.as_ref()) {
            Ok(()) => json_response(&json!({"ok": true})),
            Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
        };
    }
    if !valid_subagent_name(&name) {
        return err(StatusCode::BAD_REQUEST, "invalid subagent name");
    }
    let description = body["description"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    if description.is_empty() {
        return err(StatusCode::BAD_REQUEST, "description is required");
    }
    let color = body["color"]
        .as_str()
        .map(str::trim)
        .filter(|color| !color.is_empty());
    if color.is_some_and(|color| !subagents::VALID_COLORS.contains(&color)) {
        return err(StatusCode::BAD_REQUEST, "invalid color");
    }
    let Some(root) = scope_root(&state, &body_query(&body), scope, "agents") else {
        return err(StatusCode::BAD_REQUEST, "invalid scope");
    };
    let original = body["original_name"]
        .as_str()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    let existing = match original {
        Some(original) => match subagent_file(&root, original) {
            Some(path) => Some(path),
            None => return err(StatusCode::NOT_FOUND, "subagent not found"),
        },
        None => None,
    };
    let new_path = root.join(format!("{name}.md"));
    // 新建时连同名文件也算撞名：大小写不敏感的文件系统上 `Helper.md` 就是 `helper.md`
    if name_taken(&root, &name, original) || (existing.is_none() && new_path.exists()) {
        return err(
            StatusCode::CONFLICT,
            format!("Agent file \"{name}.md\" already exists"),
        );
    }
    let form = SubagentForm {
        name: name.clone(),
        description,
        color: color.map(str::to_string),
        model,
        tools: tool_specs(body["tools"].as_str().unwrap_or_default()),
        prompt: body["prompt"].as_str().unwrap_or_default().to_string(),
    };
    let text = existing
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok());
    // 改名时文件名跟着改（文件名本来就是旧名字、新文件名又没被占的话）
    let path = match (&existing, original) {
        (Some(path), Some(original))
            if original != name
                && path.file_stem().is_some_and(|stem| stem == original)
                && !new_path.exists() =>
        {
            new_path.clone()
        }
        (Some(path), _) => path.clone(),
        (None, _) => new_path.clone(),
    };
    if let Err(e) = write_entry(&path, &render_subagent(text.as_deref(), &form)) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    if let Some(old) = existing.filter(|old| *old != path) {
        let _ = std::fs::remove_file(old);
    }
    if let (Some(original), SCOPE_USER) = (original, scope) {
        if original != name {
            if let Err(e) = subagents::move_user_agent_state(original, Some(&name)) {
                return err(StatusCode::INTERNAL_SERVER_ERROR, e);
            }
        }
    }
    json_response(&json!({"ok": true}))
}

/// PUT /api/settings/subagents/enabled `{name, enabled}`：只有用户级的自定义 agent 能停用
/// （运行时只对它们读 `disabledAgentIds`）。
pub(crate) async fn subagents_set_enabled(Json(body): Json<Value>) -> Response {
    let name = body["name"].as_str().unwrap_or_default().trim();
    let Some(enabled) = body["enabled"].as_bool() else {
        return err(StatusCode::BAD_REQUEST, "enabled must be a boolean");
    };
    let root = nocode_providers::config::data_dir().join("agents");
    if name.is_empty() || subagent_file(&root, name).is_none() {
        return err(StatusCode::NOT_FOUND, "subagent not found");
    }
    match subagents::set_user_agent_enabled(name, enabled) {
        Ok(()) => json_response(&json!({"ok": true})),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// DELETE /api/settings/subagents/{name}?workspace=&scope=
pub(crate) async fn subagents_delete(
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let scope = q.get("scope").map(String::as_str).unwrap_or(SCOPE_USER);
    let Some(root) = scope_root(&state, &q, scope, "agents") else {
        return err(StatusCode::BAD_REQUEST, "invalid scope");
    };
    match subagent_file(&root, &name).map(std::fs::remove_file) {
        Some(Ok(())) => {
            if scope == SCOPE_USER {
                let _ = subagents::move_user_agent_state(&name, None);
            }
            json_response(&json!({"ok": true}))
        }
        _ => err(StatusCode::NOT_FOUND, "subagent not found"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_escape_the_directory_are_rejected() {
        assert!(valid_name("review-pr_2"));
        for bad in ["", "../x", "a/b", "Upper", "-leading", "a b"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn rendered_command_is_read_back_by_core() {
        let dir = tempfile::tempdir().unwrap();
        let body = json!({
            "description": "two\nlines",
            "argument_hint": "[pr]",
            "body": "Review $ARGUMENTS",
        });
        write_entry(&dir.path().join("review.md"), &render_command(&body)).unwrap();
        let commands = nocode_core::commands::discover_in(vec![dir.path().to_path_buf()]);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].description, "two lines");
        assert_eq!(commands[0].argument_hint.as_deref(), Some("[pr]"));
        assert_eq!(commands[0].body.trim(), "Review $ARGUMENTS");
    }

    #[test]
    fn saving_a_subagent_reuses_the_file_that_declares_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("other-file-name.md");
        std::fs::write(
            &existing,
            "---\nname: reviewer\ndescription: old\n---\n\nold prompt\n",
        )
        .unwrap();
        assert_eq!(
            subagent_file(dir.path(), "reviewer"),
            Some(existing.clone())
        );
        assert_eq!(subagent_file(dir.path(), "missing"), None);

        let text = std::fs::read_to_string(&existing).unwrap();
        let form = SubagentForm {
            name: "reviewer".into(),
            description: "new".into(),
            color: None,
            model: None,
            tools: tool_specs("Read, Grep"),
            prompt: "new prompt".into(),
        };
        write_entry(&existing, &render_subagent(Some(&text), &form)).unwrap();
        let profiles = subagents::load_custom_profiles_from(vec![dir.path().to_path_buf()]);
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].description, "new");
        assert_eq!(
            profiles[0].allowed_tools,
            Some(vec!["Read".to_string(), "Grep".to_string()])
        );
    }

    #[test]
    fn subagent_names_follow_the_original_rule() {
        for good in ["abc", "Code-Reviewer", "a1-b2", &"x".repeat(50)] {
            assert!(valid_subagent_name(good), "{good}");
        }
        for bad in [
            "ab",
            &"x".repeat(51),
            "has space",
            "under_score",
            "../etc",
            "名字很长的代理",
        ] {
            assert!(!valid_subagent_name(bad), "{bad}");
        }
    }

    fn parse(text: &str) -> AgentProfile {
        subagents::parse_agent_markdown(text, None, subagents::ProfileSource::User)
            .profile
            .expect("profile")
    }

    #[test]
    fn saving_keeps_the_frontmatter_the_form_does_not_edit() {
        let original = [
            "---",
            "name: reviewer",
            "description: old",
            "# 注释留着",
            "permissionMode: acceptEdits",
            "maxTurns: 12",
            "tools:",
            "  - Read",
            "",
            "  - Grep",
            "skills:",
            "  - review",
            "mcpServers:",
            "  - github",
            "memory: project",
            "model: zai/glm-4.5$low",
            "thoughtLevel: low",
            "injectAgentsMd: false",
            "futureKey: kept",
            "---",
            "",
            "old prompt",
            "",
        ]
        .join("\n");
        let form = SubagentForm {
            name: "reviewer".into(),
            description: "Says \"hi\"\nand more".into(),
            color: Some("cyan".into()),
            model: Some(ModelChoice {
                provider: "zai".into(),
                model: "glm-4.6".into(),
                reasoning_level: Some("high".into()),
            }),
            tools: tool_specs("Read, Bash(git push:*)"),
            prompt: "  new prompt  ".into(),
        };
        let text = render_subagent(Some(&original), &form);
        for kept in [
            "# 注释留着",
            "permissionMode: acceptEdits",
            "maxTurns: 12",
            "skills:\n  - review",
            "mcpServers:\n  - github",
            "memory: project",
            "injectAgentsMd: false",
            "futureKey: kept",
        ] {
            assert!(text.contains(kept), "{kept} missing:\n{text}");
        }
        // 旧的工具列表整块换掉，包括隔着空行的列表项
        assert_eq!(text.matches("Grep").count(), 0, "{text}");
        assert!(text.ends_with("---\n\nnew prompt\n"), "{text}");

        let profile = parse(&text);
        assert_eq!(profile.name, "reviewer");
        assert_eq!(profile.description, "Says \"hi\"\nand more");
        assert_eq!(profile.color.as_deref(), Some("cyan"));
        assert_eq!(
            profile.model,
            Some(ModelChoice {
                provider: "zai".into(),
                model: "glm-4.6".into(),
                reasoning_level: Some("high".into()),
            })
        );
        assert_eq!(
            profile.allowed_tools,
            Some(vec!["Read".to_string(), "Bash".to_string()])
        );
        // 设置页按原文显示，规则不丢
        assert_eq!(
            subagents::tool_specs_in(&text),
            ["Read", "Bash(git push:*)"]
        );
        assert_eq!(profile.permission_mode.as_deref(), Some("acceptEdits"));
        assert_eq!(profile.max_turns, Some(12));
        assert_eq!(profile.skills, vec!["review".to_string()]);
        assert_eq!(profile.mcp_servers, Some(vec!["github".to_string()]));
        assert_eq!(profile.inject_agents_md, Some(false));
        assert_eq!(profile.system_prompt, "new prompt");

        // 继承模型、全部工具：对应的键删掉，别的不动
        let inherit = SubagentForm {
            model: None,
            tools: Vec::new(),
            color: None,
            ..form
        };
        let text = render_subagent(Some(&text), &inherit);
        for gone in ["model:", "thoughtLevel:", "tools:", "color:"] {
            assert!(!text.contains(gone), "{gone} left:\n{text}");
        }
        assert!(text.contains("maxTurns: 12"), "{text}");
        let profile = parse(&text);
        assert_eq!(profile.model, None);
        assert_eq!(profile.allowed_tools, None);
    }

    #[test]
    fn added_keys_go_next_to_the_form_key_before_them() {
        let original =
            "---\nname: a-b-c\ndescription: d\nmodel: zai/glm-4.6\nmaxTurns: 3\n---\n\nbody\n";
        let form = SubagentForm {
            name: "a-b-c".into(),
            description: "d".into(),
            color: Some("red".into()),
            model: Some(ModelChoice {
                provider: "zai".into(),
                model: "glm-4.6".into(),
                reasoning_level: Some("high".into()),
            }),
            tools: Vec::new(),
            prompt: "body".into(),
        };
        let text = render_subagent(Some(original), &form);
        assert_eq!(
            text,
            "---\nname: \"a-b-c\"\ndescription: \"d\"\ncolor: red\nmodel: zai/glm-4.6\n\
             thoughtLevel: high\nmaxTurns: 3\n---\n\nbody\n"
        );
    }

    #[test]
    fn new_subagents_are_written_like_the_original() {
        let form = SubagentForm {
            name: "helper".into(),
            description: "Helps".into(),
            color: Some("yellow".into()),
            model: Some(ModelChoice {
                provider: "my/provider".into(),
                model: "m$1".into(),
                reasoning_level: None,
            }),
            tools: Vec::new(),
            prompt: "Do it".into(),
        };
        let text = render_subagent(None, &form);
        assert_eq!(
            text,
            [
                "---",
                "name: \"helper\"",
                "description: \"Helps\"",
                "color: yellow",
                "model: \"custom:my%2Fprovider:m%241\"",
                "---",
                "",
                "Do it",
                "",
            ]
            .join("\n")
        );
        let profile = parse(&text);
        assert_eq!(
            profile.model.as_ref().map(|m| m.provider.as_str()),
            Some("my/provider")
        );
        assert_eq!(
            profile.model.as_ref().map(|m| m.model.as_str()),
            Some("m$1")
        );
    }
}
