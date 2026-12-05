//! 子 agent 的 profile：内置 general-purpose / Explore，加上用户 `<数据根>/agents` 与项目
//! `<cwd>/.nocode/agents` 的自定义 profile。对应原 `subagent/profile.ts`、`bootstrap/src/subagents.ts`
//! 与 `subagent/runner.ts` 的类型解析。
//!
//! - 合并：内置在前，自定义按 用户 → 项目 依次同名覆盖（覆盖留在原位置，新名字追加）
//! - 只读目录根下的 `.md` / `.markdown` 普通文件（不跟符号链接），按路径排序
//! - `subagent_type` 先精确匹配，再按 NFKC + 小写 + 去掉空白、横线与下划线宽松匹配；
//!   多个命中或没有命中都是错误，不回退到 general-purpose

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use unicode_normalization::UnicodeNormalization;

use super::mcp_scope;
use super::profile_markdown::{self, tool_name_from_spec, ProfileDiagnostic};
use super::prompts;

pub const GENERAL_PURPOSE: &str = "general-purpose";
pub const EXPLORE: &str = "Explore";

/// 内置 Explore 运行时的工具面（原 `EXPLORE_AGENT_ALLOWED_TOOLS`）。没有写文件的工具，
/// Bash 是唯一的副作用入口，只读靠 prompt 约束。
pub const EXPLORE_TOOLS: [&str; 9] = [
    "ToolSearch",
    "DeferredToolCall",
    "Bash",
    "Glob",
    "Grep",
    "Read",
    "WebFetch",
    "WebSearch",
    "TodoWrite",
];

/// 列表里内置 Explore 的工具说明（原 `formatExploreAllowedToolsForAgentDescription`）。
const EXPLORE_LISTING_TOOLS: [&str; 7] = [
    "Glob",
    "Grep",
    "Read",
    "Bash",
    "WebFetch",
    "WebSearch",
    "TodoWrite",
];

/// 子 agent 没有计划审批的恢复面，计划工具一律剔除。
const CHILD_FORCED_DISALLOWED: [&str; 2] = [
    nocode_tools::plan_mode::ENTER_PLAN_MODE_TOOL_NAME,
    nocode_tools::plan_mode::EXIT_PLAN_MODE_TOOL_NAME,
];

/// profile 的来源。项目来源是仓库输入，部分字段不生效。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProfileSource {
    BuiltIn,
    #[default]
    User,
    Project,
}

impl ProfileSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ProfileSource::BuiltIn => "built-in",
            ProfileSource::User => "user",
            ProfileSource::Project => "project",
        }
    }
}

/// 持久记忆的范围（frontmatter `memory`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryScope {
    User,
    Project,
    Local,
}

impl MemoryScope {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "project" => Some(Self::Project),
            "local" => Some(Self::Local),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Local => "local",
        }
    }
}

/// frontmatter `model`（加 `thoughtLevel`）选出的模型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub provider: String,
    pub model: String,
    pub reasoning_level: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AgentProfile {
    pub name: String,
    pub description: String,
    pub source: ProfileSource,
    /// 定义文件；内置为 None。
    pub path: Option<PathBuf>,
    /// frontmatter `tools`。None、空表或含 `*` = 继承父 agent 的全部工具。
    pub allowed_tools: Option<Vec<String>>,
    pub disallowed_tools: Vec<String>,
    pub system_prompt: String,
    /// 总是在后台运行（frontmatter `background: true`）。
    pub background: bool,
    /// None 视为注入 AGENTS.md。
    pub inject_agents_md: Option<bool>,
    pub model: Option<ModelChoice>,
    pub color: Option<String>,
    /// frontmatter `permissionMode`：子 agent 按它定自己的协作模式（见 `declared_mode`）。
    pub permission_mode: Option<String>,
    /// 只记录，不限制轮数（原版同样不读）。
    pub max_turns: Option<u32>,
    pub memory: Option<MemoryScope>,
    /// frontmatter `skills`：子 agent 只能看到、加载这些技能；空表示全部。
    pub skills: Vec<String>,
    pub mcp_servers: Option<Vec<String>>,
}

impl AgentProfile {
    /// 内置 Explore（同名的自定义 profile 不算）。
    pub fn is_builtin_explore(&self) -> bool {
        self.name == EXPLORE && self.source == ProfileSource::BuiltIn
    }

    pub fn injects_agents_md(&self) -> bool {
        self.inject_agents_md != Some(false)
    }

    /// 子 agent 的 agent prompt：内置 Explore 正文为空时用 Explore 提示词。
    pub fn agent_prompt(&self) -> String {
        let prompt = self.system_prompt.trim();
        if self.is_builtin_explore() && prompt.is_empty() {
            return prompts::EXPLORE_PROMPT.to_string();
        }
        prompt.to_string()
    }

    /// 禁用规则里的工具名：计划工具加上 `disallowedTools`。
    fn disallowed_names(&self) -> HashSet<String> {
        CHILD_FORCED_DISALLOWED
            .iter()
            .map(|name| name.to_string())
            .chain(self.disallowed_tools.iter().map(|rule| rule_name(rule)))
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// 子 agent 申请的工具（原 `resolveAllowedTools`）：内置 Explore 用固定工具面；
    /// 带 skills 时补 `Skill`；再剔除禁用项。
    fn requested_tools(&self, disallowed: &HashSet<String>) -> Vec<String> {
        let mut tools: Vec<String> = if self.is_builtin_explore() {
            EXPLORE_TOOLS.iter().map(|name| name.to_string()).collect()
        } else {
            self.allowed_tools.clone().unwrap_or_default()
        };
        if !self.skills.is_empty() && !self.disallowed_tools.iter().any(|rule| rule == "Skill") {
            tools.push("Skill".to_string());
        }
        tools.retain(|name| !disallowed.contains(&rule_name(name)));
        tools
    }

    /// 写明的工具名单（已剔除禁用项）；申请为空或含 `*` 时返回 None，表示继承父的全部工具。
    pub(super) fn explicit_tools(&self) -> Option<Vec<String>> {
        let requested = self.requested_tools(&self.disallowed_names());
        let inherit = requested.is_empty() || requested.iter().any(|name| name == "*");
        (!inherit).then_some(requested)
    }

    /// 子 agent 的工具集是否含这个工具（原 `resolveSubagentToolAllowlist`）：继承或按名单
    /// （`mcp__<server>__*` 选中整个 server）；`mcpServers` 之外的 MCP 工具、禁用项、
    /// 派生子 agent 的工具一律不给。
    pub fn tool_filter(&self) -> impl Fn(&str) -> bool {
        let disallowed = self.disallowed_names();
        let explicit = self.explicit_tools();
        let scoped = mcp_scope::scoped_servers(self);
        move |name: &str| {
            !matches!(name, "Agent" | "Task")
                && !disallowed.contains(&rule_name(name))
                && mcp_scope::in_scope(scoped.as_ref(), name)
                && explicit
                    .as_ref()
                    .is_none_or(|list| list.iter().any(|wanted| mcp_scope::selects(wanted, name)))
        }
    }

    /// 延迟工具的准入：不看 `allowedTools` 名单。子 agent 拿到 ToolSearch 后，
    /// 目录里的 MCP 工具仍要常驻注册表（只是不进请求），DeferredToolCall 才找得到目标。
    pub fn deferred_filter(&self) -> impl Fn(&str) -> bool {
        let disallowed = self.disallowed_names();
        let scoped = mcp_scope::scoped_servers(self);
        move |name: &str| {
            !matches!(name, "Agent" | "Task")
                && !disallowed.contains(&rule_name(name))
                && mcp_scope::in_scope(scoped.as_ref(), name)
        }
    }

    /// agent 列表里的工具说明：内置 Explore 是固定文本，其他按 `tools` 剔除禁用项；没写不显示。
    pub fn listing_tools(&self) -> Option<Vec<String>> {
        if self.is_builtin_explore() {
            return Some(
                EXPLORE_LISTING_TOOLS
                    .iter()
                    .map(|name| name.to_string())
                    .collect(),
            );
        }
        let disallowed = self.disallowed_names();
        let tools = self.allowed_tools.as_ref()?;
        Some(
            tools
                .iter()
                .filter(|name| !disallowed.contains(&rule_name(name)))
                .cloned()
                .collect(),
        )
    }

    /// metadata.json 里的 `profileSnapshot`（原 profile 对象的字段名）。
    pub fn snapshot(&self) -> Value {
        let mut out = Map::new();
        out.insert("name".into(), json!(self.name));
        out.insert("description".into(), json!(self.description));
        out.insert("source".into(), json!(self.source.as_str()));
        out.insert("systemPrompt".into(), json!(self.system_prompt));
        if let Some(path) = &self.path {
            out.insert("path".into(), json!(path.to_string_lossy()));
        }
        if let Some(choice) = &self.model {
            let mut selection = json!({"providerId": choice.provider, "modelId": choice.model});
            if let Some(level) = &choice.reasoning_level {
                selection["options"] = json!({"reasoningLevel": level});
            }
            out.insert("modelSelection".into(), selection);
        }
        let optional = [
            ("color", self.color.as_ref().map(|v| json!(v))),
            (
                "permissionMode",
                self.permission_mode.as_ref().map(|v| json!(v)),
            ),
            ("maxTurns", self.max_turns.map(|v| json!(v))),
            ("memory", self.memory.map(|v| json!(v.as_str()))),
            ("tools", self.allowed_tools.as_ref().map(|v| json!(v))),
            (
                "disallowedTools",
                (!self.disallowed_tools.is_empty()).then(|| json!(self.disallowed_tools)),
            ),
            (
                "skills",
                (!self.skills.is_empty()).then(|| json!(self.skills)),
            ),
            ("background", self.background.then(|| json!(true))),
            ("injectAgentsMd", self.inject_agents_md.map(|v| json!(v))),
            ("mcpServers", self.mcp_servers.as_ref().map(|v| json!(v))),
        ];
        for (key, value) in optional {
            if let Some(value) = value {
                out.insert(key.into(), value);
            }
        }
        Value::Object(out)
    }
}

/// 规则里的工具名：去掉括号参数，`web_search` 记作 `WebSearch`。
fn rule_name(rule: &str) -> String {
    let name = tool_name_from_spec(rule);
    if name == "web_search" {
        return "WebSearch".to_string();
    }
    name
}

/// 内置 profile：general-purpose 在前，Explore 在后。
pub fn builtin_profiles() -> Vec<AgentProfile> {
    vec![
        AgentProfile {
            name: GENERAL_PURPOSE.into(),
            description: prompts::GENERAL_PURPOSE_DESCRIPTION.into(),
            source: ProfileSource::BuiltIn,
            allowed_tools: Some(vec!["*".into()]),
            system_prompt: prompts::GENERAL_PURPOSE_PROMPT.into(),
            color: Some("blue".into()),
            inject_agents_md: Some(true),
            ..Default::default()
        },
        AgentProfile {
            name: EXPLORE.into(),
            description: prompts::EXPLORE_DESCRIPTION.into(),
            source: ProfileSource::BuiltIn,
            allowed_tools: Some(
                [
                    "Bash",
                    "Glob",
                    "Grep",
                    "Read",
                    "WebFetch",
                    "WebSearch",
                    "TodoWrite",
                ]
                .iter()
                .map(|name| name.to_string())
                .collect(),
            ),
            // 运行时补 Explore 提示词
            system_prompt: String::new(),
            color: Some("cyan".into()),
            inject_agents_md: Some(false),
            ..Default::default()
        },
    ]
}

/// 一个目录的加载结果。
#[derive(Debug, Default)]
pub struct ProfileLoad {
    pub profiles: Vec<AgentProfile>,
    pub diagnostics: Vec<ProfileDiagnostic>,
}

/// 读一个目录根下的 agent 定义。目录不存在不算错误。
pub fn load_profiles_from(root: &Path, source: ProfileSource) -> ProfileLoad {
    let mut out = ProfileLoad::default();
    let Ok(entries) = std::fs::read_dir(root) else {
        return out;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        // 不跟符号链接：只认目录里的普通文件
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
                })
        })
        .collect();
    files.sort();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let parsed = profile_markdown::parse_agent_markdown(&text, Some(&file), source);
        if let Some(diagnostic) = parsed.diagnostic {
            tracing::warn!(code = diagnostic.code, "{}", diagnostic.message);
            out.diagnostics.push(diagnostic);
        }
        out.profiles.extend(parsed.profile);
    }
    out
}

/// 若干目录的自定义 profile（按用户来源解析，设置页列表用）。
pub fn load_custom_profiles_from(roots: Vec<PathBuf>) -> Vec<AgentProfile> {
    roots
        .iter()
        .flat_map(|root| load_profiles_from(root, ProfileSource::User).profiles)
        .collect()
}

/// 可用 profile：用户 `<数据根>/agents`，再项目 `<workspace>/.nocode/agents`；
/// 最后应用 `v2/agents-state.json` 的模型覆盖与禁用列表。
pub fn available_profiles(workspace: &Path) -> Vec<AgentProfile> {
    let mut profiles = available_profiles_in(&[
        (
            nocode_providers::config::data_dir().join("agents"),
            ProfileSource::User,
        ),
        (
            workspace.join(".nocode").join("agents"),
            ProfileSource::Project,
        ),
    ]);
    super::agents_state::apply(&mut profiles);
    profiles
}

/// 显式目录版本：按顺序同名覆盖。
pub fn available_profiles_in(roots: &[(PathBuf, ProfileSource)]) -> Vec<AgentProfile> {
    let mut out = builtin_profiles();
    for (root, source) in roots {
        for custom in load_profiles_from(root, *source).profiles {
            match out.iter_mut().find(|profile| profile.name == custom.name) {
                Some(slot) => *slot = custom,
                None => out.push(custom),
            }
        }
    }
    out
}

static SEPARATORS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{White_Space}\p{Pd}_]+").expect("valid separator pattern"));

/// 宽松匹配用的形式；空串返回 None。
fn normalize_type(name: &str) -> Option<String> {
    let folded: String = name.trim().nfkc().collect::<String>().to_lowercase();
    let normalized = SEPARATORS.replace_all(&folded, "").into_owned();
    (!normalized.is_empty()).then_some(normalized)
}

/// 按 `subagent_type` 找 profile；缺省 general-purpose。错误文本逐字对齐原版。
pub fn resolve_profile<'a>(
    profiles: &'a [AgentProfile],
    requested: Option<&str>,
) -> Result<&'a AgentProfile, String> {
    let requested = requested.unwrap_or(GENERAL_PURPOSE);
    if let Some(exact) = profiles.iter().find(|profile| profile.name == requested) {
        return Ok(exact);
    }
    let available: Vec<&str> = profiles
        .iter()
        .map(|profile| profile.name.as_str())
        .collect();
    let not_found = || {
        format!(
            "Agent type '{requested}' not found. Available agents: {}",
            available.join(", ")
        )
    };
    let Some(wanted) = normalize_type(requested) else {
        return Err(not_found());
    };
    let matches: Vec<&AgentProfile> = profiles
        .iter()
        .filter(|profile| normalize_type(&profile.name).as_deref() == Some(wanted.as_str()))
        .collect();
    match matches.as_slice() {
        [single] => Ok(single),
        [] => Err(not_found()),
        many => {
            let names: Vec<&str> = many.iter().map(|profile| profile.name.as_str()).collect();
            Err([
                format!("Agent type '{requested}' is ambiguous"),
                format!("matches {}", names.join(", ")),
                format!("Use the exact name: {}", names.join(" or ")),
            ]
            .join(" — "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom(name: &str) -> AgentProfile {
        AgentProfile {
            name: name.into(),
            description: "d".into(),
            ..Default::default()
        }
    }

    #[test]
    fn builtins_match_the_original() {
        let profiles = builtin_profiles();
        assert_eq!(profiles[0].name, GENERAL_PURPOSE);
        assert_eq!(profiles[1].name, EXPLORE);
        assert!(profiles[0]
            .system_prompt
            .starts_with("You are an agent for NoCode CLI."));
        assert!(profiles[1]
            .agent_prompt()
            .starts_with("You are NoCode Explore"));
        assert!(profiles[0].injects_agents_md());
        assert!(!profiles[1].injects_agents_md());
        assert_eq!(profiles[0].listing_tools(), Some(vec!["*".to_string()]));
        assert_eq!(
            profiles[1].listing_tools().unwrap().join(", "),
            "Glob, Grep, Read, Bash, WebFetch, WebSearch, TodoWrite"
        );
    }

    #[test]
    fn custom_profiles_override_in_place_and_project_wins() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            user.join("Explore.md"),
            "---\nname: Explore\ndescription: mine\n---\nCustom prompt body",
        )
        .unwrap();
        std::fs::write(
            user.join("b.MARKDOWN"),
            "---\nname: reviewer\ndescription: user\n---\n",
        )
        .unwrap();
        std::fs::write(
            project.join("r.md"),
            "---\nname: reviewer\ndescription: project\n---\n",
        )
        .unwrap();
        std::fs::write(
            project.join("notes.txt"),
            "---\nname: ignored\ndescription: x\n---\n",
        )
        .unwrap();
        std::fs::write(project.join("broken.md"), "no frontmatter").unwrap();
        std::fs::create_dir_all(project.join("nested")).unwrap();
        std::fs::write(
            project.join("nested").join("deep.md"),
            "---\nname: deep\ndescription: x\n---\n",
        )
        .unwrap();

        let profiles = available_profiles_in(&[
            (user, ProfileSource::User),
            (project.clone(), ProfileSource::Project),
        ]);
        let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec![GENERAL_PURPOSE, EXPLORE, "reviewer"]);
        let explore = &profiles[1];
        assert_eq!(explore.description, "mine");
        assert!(!explore.is_builtin_explore());
        // 同名覆盖后不再套用内置 Explore 的提示词与工具面
        assert_eq!(explore.agent_prompt(), "Custom prompt body");
        assert!(explore.injects_agents_md());
        assert_eq!(profiles[2].description, "project");
        assert_eq!(profiles[2].source, ProfileSource::Project);
        let load = load_profiles_from(&project, ProfileSource::Project);
        assert_eq!(load.diagnostics.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_definitions_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.md");
        std::fs::write(&outside, "---\nname: planted\ndescription: x\n---\n").unwrap();
        let root = dir.path().join("agents");
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("planted.md")).unwrap();
        assert!(load_profiles_from(&root, ProfileSource::Project)
            .profiles
            .is_empty());
    }

    #[test]
    fn types_match_loosely_but_never_fall_back() {
        let profiles = vec![
            custom("general-purpose"),
            custom("Explore"),
            custom("code_reviewer"),
        ];
        assert_eq!(
            resolve_profile(&profiles, None).unwrap().name,
            "general-purpose"
        );
        assert_eq!(
            resolve_profile(&profiles, Some("explore")).unwrap().name,
            "Explore"
        );
        assert_eq!(
            resolve_profile(&profiles, Some(" General Purpose "))
                .unwrap()
                .name,
            "general-purpose"
        );
        assert_eq!(
            resolve_profile(&profiles, Some("Code–Reviewer"))
                .unwrap()
                .name,
            "code_reviewer"
        );
        // 全角字母经 NFKC 折叠
        assert_eq!(
            resolve_profile(&profiles, Some("ＥＸＰＬＯＲＥ"))
                .unwrap()
                .name,
            "Explore"
        );
        assert_eq!(
            resolve_profile(&profiles, Some("Plan")).unwrap_err(),
            "Agent type 'Plan' not found. Available agents: general-purpose, Explore, code_reviewer"
        );
        assert_eq!(
            resolve_profile(&profiles, Some(" -_ ")).unwrap_err(),
            "Agent type ' -_ ' not found. Available agents: general-purpose, Explore, code_reviewer"
        );
        let clashing = vec![custom("code-reviewer"), custom("Code Reviewer")];
        assert_eq!(
            resolve_profile(&clashing, Some("codereviewer")).unwrap_err(),
            "Agent type 'codereviewer' is ambiguous — matches code-reviewer, Code Reviewer — Use the exact name: code-reviewer or Code Reviewer"
        );
    }

    #[test]
    fn child_tools_inherit_or_follow_the_list() {
        let allows = |profile: &AgentProfile, names: &[&str]| -> Vec<String> {
            let filter = profile.tool_filter();
            names
                .iter()
                .filter(|n| filter(n))
                .map(|n| n.to_string())
                .collect()
        };
        let all = [
            "Read",
            "Write",
            "Bash",
            "Skill",
            "EnterPlanMode",
            "ExitPlanMode",
            "Agent",
            "Task",
            "mcp__gh__issues",
        ];
        let inherit = custom("a");
        assert_eq!(
            allows(&inherit, &all),
            vec!["Read", "Write", "Bash", "Skill", "mcp__gh__issues"]
        );
        let star = AgentProfile {
            allowed_tools: Some(vec!["*".into()]),
            disallowed_tools: vec!["Bash(rm *)".into(), "mcp__gh__issues".into()],
            ..custom("b")
        };
        assert_eq!(allows(&star, &all), vec!["Read", "Write", "Skill"]);
        let listed = AgentProfile {
            allowed_tools: Some(vec!["Read".into(), "Agent".into(), "ExitPlanMode".into()]),
            ..custom("c")
        };
        assert_eq!(allows(&listed, &all), vec!["Read"]);
        let skilled = AgentProfile {
            allowed_tools: Some(vec!["Read".into()]),
            skills: vec!["lint".into()],
            ..custom("d")
        };
        assert_eq!(allows(&skilled, &all), vec!["Read", "Skill"]);
        let explore = builtin_profiles().remove(1);
        assert_eq!(allows(&explore, &all), vec!["Read", "Bash"]);
        // 名单上的工具全被禁用时，和原版一样退回继承
        let emptied = AgentProfile {
            allowed_tools: Some(vec!["Read".into()]),
            disallowed_tools: vec!["Read".into()],
            ..custom("e")
        };
        assert_eq!(
            allows(&emptied, &all),
            vec!["Write", "Bash", "Skill", "mcp__gh__issues"]
        );
    }

    #[test]
    fn listing_and_snapshot_reflect_the_definition() {
        let profile = AgentProfile {
            allowed_tools: Some(vec!["Read".into(), "Write".into()]),
            disallowed_tools: vec!["Write".into()],
            model: Some(ModelChoice {
                provider: "zai".into(),
                model: "glm".into(),
                reasoning_level: Some("high".into()),
            }),
            memory: Some(MemoryScope::Local),
            ..custom("a")
        };
        assert_eq!(profile.listing_tools(), Some(vec!["Read".to_string()]));
        assert_eq!(custom("b").listing_tools(), None);
        let snapshot = profile.snapshot();
        assert_eq!(snapshot["source"], "user");
        assert_eq!(
            snapshot["modelSelection"]["options"]["reasoningLevel"],
            "high"
        );
        assert_eq!(snapshot["memory"], "local");
        assert_eq!(snapshot["disallowedTools"], json!(["Write"]));
        assert!(snapshot.get("background").is_none());
    }
}
