//! Skills：SKILL.md 发现 + 清单 + `Skill` 工具。
//!
//! 对齐原版 `packages/adapters/src/skills/` + `packages/core/src/tool/handlers/skill.ts`
//! + `packages/core/src/context/sections/skills.ts`：根自身或一层子目录含 `SKILL.md`
//! 即为 skill。有 frontmatter 时 name 和 description 必填，缺了跳过并给诊断。

use std::path::{Path, PathBuf};

use nocode_tools::ToolContext;
use serde_json::{json, Value};

use crate::config::{load_for_workspace, DiagnosticSeverity};
use crate::extensions::{
    read_capped, resolve_roots, utf16_len, ExtensionDiagnostic, ExtensionOptions, ExtensionRoot,
    ExtensionScope, ExtensionSource,
};
use crate::frontmatter;

pub const SKILL_FILE: &str = "SKILL.md";
/// 技能正文的默认字节上限，超出部分从尾部截掉。
pub const MAX_SKILL_BYTES: usize = 100_000;
/// Skill 工具结果的预算，比正文上限宽：结果还带标题和基目录说明。
const MAX_SKILL_RESULT_BYTES: usize = 200_000;
/// 清单字符预算（`skills.metadataBudget` 可覆盖），超出只列名字。
pub const DEFAULT_SKILL_METADATA_BUDGET: usize = 20_000;
const MAX_DESCRIPTION_LENGTH: usize = 1024;
const MAX_LISTING_DESCRIPTION_CHARS: usize = 250;
/// 递归时跳过的目录：这些目录里不会有用户技能，进去只会拖慢扫描。
const SCAN_EXCLUDED_DIRECTORIES: [&str; 12] = [
    "node_modules",
    "dist",
    "build",
    "out",
    "target",
    "vendor",
    "coverage",
    ".cache",
    ".next",
    ".turbo",
    ".venv",
    "__pycache__",
];
/// 内置技能目录（`<数据目录>/skills/.system`）。启动时写入，用户改动会被覆盖。
pub const SYSTEM_SKILLS_DIRECTORY: &str = ".system";
/// 随程序发布的技能，每个子目录一个（SKILL.md 加它引用的资源）。原版 skill-creator 和 visualize
/// 是默认启用的官方插件，这里没有插件，整棵目录树直接当内置技能装进 `.system`。
static BUILTIN_SKILLS: include_dir::Dir<'static> =
    include_dir::include_dir!("$CARGO_MANIFEST_DIR/src/builtin_skills");

/// 内置技能树里的一个 UTF-8 文件，路径相对 `builtin_skills/`（如 `visualize/assets/vendor/d3-7.9.0.min.js`）。
/// 宿主要用的大文件从这里取，不再另外嵌一份。
pub(crate) fn builtin_skill_text(path: &str) -> Option<&'static str> {
    BUILTIN_SKILLS
        .get_file(path)
        .and_then(|file| file.contents_utf8())
}

const SKILL_TOOL_DESCRIPTION: &str = r#"Invoke a skill.

A skill is a packaged set of instructions the user or project has set up for a particular kind of task (deploy steps, a review checklist, a repo-specific workflow). Available skills appear in a system-reminder listing with one-line descriptions. When the task at hand is one a listed skill covers, call this tool first — the skill's instructions load into the turn for you to follow in place of your default approach. Users may also ask for one by name (`/<name>`, or "slash command"); that's a request to invoke it.

- `skill`: exact name from the listing, no leading slash.
- `args`: optional arguments to pass through.

Only names from the listing (or that the user typed explicitly) are valid. Built-in CLI commands (`/help`, `/clear`, …) aren't skills. If a `<command-name>` block is already present this turn, the skill is loaded — follow it directly rather than calling again.
"#;

#[derive(Debug, Clone, Default)]
pub struct SkillEntry {
    /// 调用名（frontmatter name，缺省为目录名）。
    pub name: String,
    pub description: String,
    pub when_to_use: Option<String>,
    /// 限定名：附加工作区是 `<目录>/<skill>`。
    pub qualified_name: Option<String>,
    pub path: PathBuf,
    pub directory: PathBuf,
    pub scope: ExtensionScope,
    pub source: ExtensionSource,
}

impl SkillEntry {
    /// 清单里显示的名字。
    pub fn display_name(&self) -> &str {
        self.qualified_name.as_deref().unwrap_or(&self.name)
    }

    pub fn matches(&self, name: &str) -> bool {
        self.name == name || self.qualified_name.as_deref() == Some(name)
    }
}

/// 一次发现的结果。
#[derive(Debug, Clone, Default)]
pub struct SkillDiscovery {
    pub skills: Vec<SkillEntry>,
    pub diagnostics: Vec<ExtensionDiagnostic>,
    pub total_discovered: usize,
}

/// 加载出来的技能正文。
#[derive(Debug, Clone)]
pub struct SkillContent {
    pub metadata: SkillEntry,
    pub content: String,
    pub base_directory: PathBuf,
    pub truncated: bool,
}

pub(crate) fn should_walk(name: &str) -> bool {
    if SCAN_EXCLUDED_DIRECTORIES.contains(&name) {
        return false;
    }
    !name.starts_with('.') || name == SYSTEM_SKILLS_DIRECTORY
}

/// 根下所有 SKILL.md：根自身加一层子目录，符号链接照常跟随。根不存在或不是目录时为空。
fn scan_skill_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    match std::fs::metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    }
    let mut files = Vec::new();
    let own = root.join(SKILL_FILE);
    if own.is_file() {
        files.push(own);
    }
    let mut entries: Vec<std::fs::DirEntry> = std::fs::read_dir(root)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let kind = entry.file_type()?;
        if !(kind.is_dir() || kind.is_symlink()) {
            continue;
        }
        if !should_walk(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let candidate = entry.path().join(SKILL_FILE);
        if candidate.is_file() {
            files.push(candidate);
        }
    }
    Ok(files)
}

fn diagnostic(
    code: &'static str,
    severity: DiagnosticSeverity,
    message: String,
    path: &Path,
    subject: Option<&str>,
) -> ExtensionDiagnostic {
    ExtensionDiagnostic {
        code,
        severity,
        message,
        path: Some(path.to_path_buf()),
        subject: subject.map(str::to_string),
    }
}

fn parse_skill(
    path: &Path,
    root: &ExtensionRoot,
    diagnostics: &mut Vec<ExtensionDiagnostic>,
) -> Option<SkillEntry> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            diagnostics.push(diagnostic(
                "skill_read_failed",
                DiagnosticSeverity::Warning,
                e.to_string(),
                path,
                None,
            ));
            return None;
        }
    };
    let raw = String::from_utf8_lossy(&bytes);
    let fence = frontmatter::extract(&raw);
    let parsed = fence
        .as_deref()
        .map(|text| frontmatter::parse_flat(text, true))
        .unwrap_or_default();
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    for line in &parsed.invalid_lines {
        diagnostics.push(diagnostic(
            "skill_invalid_frontmatter",
            DiagnosticSeverity::Warning,
            format!("Invalid frontmatter line {line} in {file_name}"),
            path,
            None,
        ));
    }

    let directory = path.parent().unwrap_or(Path::new("")).to_path_buf();
    // 无 frontmatter 的手写 skill 仍可按目录名加载
    let fallback_name = fence
        .is_none()
        .then(|| {
            directory
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .flatten();
    let Some(name) = parsed.scalar("name").or(fallback_name) else {
        diagnostics.push(diagnostic(
            "skill_missing_name",
            DiagnosticSeverity::Error,
            format!("Skill frontmatter must include a name: {}", path.display()),
            path,
            None,
        ));
        return None;
    };
    let raw_description = parsed.scalar("description");
    if raw_description.is_none() && fence.is_some() {
        diagnostics.push(diagnostic(
            "skill_missing_description",
            DiagnosticSeverity::Error,
            format!(
                "Skill frontmatter must include a description: {}",
                path.display()
            ),
            path,
            Some(&name),
        ));
        return None;
    }
    let description = raw_description.unwrap_or_default();
    if utf16_len(&description) > MAX_DESCRIPTION_LENGTH {
        diagnostics.push(diagnostic(
            "skill_description_too_long",
            DiagnosticSeverity::Error,
            format!("Skill description is too long: {name}"),
            path,
            Some(&name),
        ));
        return None;
    }

    let qualified_name = root
        .namespace
        .as_ref()
        .map(|namespace| format!("{namespace}/{name}"));
    Some(SkillEntry {
        when_to_use: parsed.scalar("when_to_use"),
        qualified_name,
        path: path.to_path_buf(),
        directory,
        scope: root.scope,
        source: root.source,
        name,
        description,
    })
}

/// 在给定根上发现。同名 skill 可能来自不同生态，身份是路径，不按名字去重。
pub fn discover_roots(roots: &[ExtensionRoot], options: &ExtensionOptions) -> SkillDiscovery {
    let mut out = SkillDiscovery::default();
    let mut seen = std::collections::HashSet::new();
    for root in roots {
        let files = match scan_skill_files(&root.path) {
            Ok(files) => files,
            Err(e) => {
                out.diagnostics.push(diagnostic(
                    "skill_scan_failed",
                    DiagnosticSeverity::Warning,
                    e.to_string(),
                    &root.path,
                    None,
                ));
                continue;
            }
        };
        for file in files {
            let Some(entry) = parse_skill(&file, root, &mut out.diagnostics) else {
                continue;
            };
            if options.is_disabled(&entry.path) {
                continue;
            }
            out.total_discovered += 1;
            if seen.insert(entry.path.clone()) {
                out.skills.push(entry);
            }
        }
    }
    out.skills.sort_by(|a, b| compare_names(&a.name, &b.name));
    out
}

fn compare_names(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

/// 按参数发现。
pub fn discover_with(workspace: &Path, options: &ExtensionOptions) -> SkillDiscovery {
    discover_roots(&resolve_roots(workspace, "skills", options), options)
}

/// 把内置技能整棵写进 `<user_root>/.system/<name>/`。字节一致的文件不动；新版里已经没有的文件删掉，
/// 免得升级后残留旧资源。
pub fn install_builtin_skills(user_root: &Path) -> std::io::Result<()> {
    let system = user_root.join(SYSTEM_SKILLS_DIRECTORY);
    for skill in BUILTIN_SKILLS.dirs() {
        let Some(name) = skill.path().file_name() else {
            continue;
        };
        let directory = system.join(name);
        let mut expected = std::collections::HashSet::new();
        install_builtin_tree(skill, skill.path(), &directory, &mut expected)?;
        remove_stale_builtin_files(&directory, &directory, &expected)?;
    }
    Ok(())
}

/// 内置技能的相对路径（以 `skill-creator/` 这类技能目录为根）。
fn builtin_relative<'a>(path: &'a Path, base: &Path) -> &'a Path {
    path.strip_prefix(base).unwrap_or(path)
}

fn install_builtin_tree(
    dir: &include_dir::Dir<'_>,
    base: &Path,
    target: &Path,
    expected: &mut std::collections::HashSet<PathBuf>,
) -> std::io::Result<()> {
    for entry in dir.entries() {
        match entry {
            include_dir::DirEntry::Dir(child) => {
                install_builtin_tree(child, base, target, expected)?;
            }
            include_dir::DirEntry::File(file) => {
                let relative = builtin_relative(file.path(), base);
                let path = target.join(relative);
                expected.insert(relative.to_path_buf());
                match std::fs::symlink_metadata(&path) {
                    Ok(meta) if meta.is_file() => {
                        if std::fs::read(&path).is_ok_and(|current| current == file.contents()) {
                            continue;
                        }
                    }
                    // 同名目录或链接挡路：内置目录归程序管，直接换成文件
                    Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path)?,
                    Ok(_) => std::fs::remove_file(&path)?,
                    Err(_) => {}
                }
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&path, file.contents())?;
            }
        }
    }
    Ok(())
}

/// 删掉内置技能目录里不属于当前版本的文件和随之变空的目录；不跟随符号链接。
fn remove_stale_builtin_files(
    root: &Path,
    dir: &Path,
    expected: &std::collections::HashSet<PathBuf>,
) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            remove_stale_builtin_files(root, &path, expected)?;
            if std::fs::read_dir(&path)?.next().is_none() {
                std::fs::remove_dir(&path)?;
            }
        } else if !expected.contains(builtin_relative(&path, root)) {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// 全量发现（读工作区配置；`features.skill` / `skills.enabled` 关闭时为空）。
pub fn discover(workspace: &Path) -> Vec<SkillEntry> {
    let config = load_for_workspace(workspace);
    ExtensionOptions::for_skills(&config)
        .map(|options| discover_with(workspace, &options).skills)
        .unwrap_or_default()
}

/// 显式 roots 版本。
#[cfg(test)]
pub fn discover_in(roots: Vec<PathBuf>) -> Vec<SkillEntry> {
    let roots: Vec<ExtensionRoot> = roots
        .into_iter()
        .map(|path| ExtensionRoot {
            path,
            ..Default::default()
        })
        .collect();
    discover_roots(&roots, &ExtensionOptions::default()).skills
}

/// 扫描一个根：`root/SKILL.md` 或 `root/<dir>/SKILL.md`。
#[cfg(test)]
pub fn scan_root(root: &Path) -> Vec<SkillEntry> {
    discover_in(vec![root.to_path_buf()])
}

/// 读取 skill 正文。`max_bytes` 控制截断。
pub fn load(entry: &SkillEntry, max_bytes: usize) -> Result<SkillContent, String> {
    let (bytes, size_bytes) = read_capped(&entry.path, max_bytes).map_err(|e| e.to_string())?;
    let raw = String::from_utf8_lossy(&bytes);
    Ok(SkillContent {
        metadata: entry.clone(),
        content: frontmatter::strip(&raw).trim().to_string(),
        base_directory: entry.directory.clone(),
        truncated: size_bytes > max_bytes as u64,
    })
}

/// 按名字（或限定名）加载。
pub fn load_named(
    skills: &[SkillEntry],
    name: &str,
    max_bytes: usize,
) -> Result<SkillContent, String> {
    let entry = skills
        .iter()
        .find(|skill| skill.matches(name))
        .ok_or_else(|| format!("Skill not found: {name}"))?;
    load(entry, max_bytes)
}

/// `Skill` 工具返回给模型的文本。
pub fn render(loaded: &SkillContent) -> String {
    let base = loaded.base_directory.to_string_lossy();
    let content = loaded
        .content
        .replace("${CLAUDE_SKILL_DIR}", &base)
        .replace("${NOCODE_SKILL_DIR}", &base);
    let name = &loaded.metadata.name;
    let lines = [
        format!("<skill_content name=\"{name}\">"),
        format!("# Skill: {name}"),
        String::new(),
        content,
        String::new(),
        format!("Base directory for this skill: {base}"),
        "Relative paths in this skill are relative to this base directory.".to_string(),
        if loaded.truncated {
            "[Skill content truncated]".to_string()
        } else {
            String::new()
        },
        "</skill_content>".to_string(),
    ];
    lines
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn alias_suffix(skill: &SkillEntry) -> String {
    match &skill.qualified_name {
        Some(qualified) if *qualified != skill.name => {
            format!(" (also loadable as {})", skill.name)
        }
        _ => String::new(),
    }
}

fn listing_line(skill: &SkillEntry) -> String {
    let description = match &skill.when_to_use {
        Some(when) => format!("{} - {when}", skill.description),
        None => skill.description.clone(),
    };
    let trimmed = if description.chars().count() > MAX_LISTING_DESCRIPTION_CHARS {
        let head: String = description
            .chars()
            .take(MAX_LISTING_DESCRIPTION_CHARS - 1)
            .collect();
        format!("{head}...")
    } else {
        description
    };
    format!(
        "- {}: {trimmed}{} (file: {})",
        skill.display_name(),
        alias_suffix(skill),
        skill.path.display()
    )
}

/// 清单文本；超预算时退化成只列名字。
pub fn listing(skills: &[SkillEntry], budget: usize) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    const HEADER: &str = "The following skills are available for use with the Skill tool:\n\n";
    let mut sorted: Vec<&SkillEntry> = skills.iter().collect();
    sorted.sort_by(|a, b| compare_names(a.display_name(), b.display_name()));
    let full: Vec<String> = sorted.iter().map(|skill| listing_line(skill)).collect();
    let text = format!("{HEADER}{}", full.join("\n"));
    if utf16_len(&text) <= budget {
        return Some(text);
    }
    let names: Vec<String> = sorted
        .iter()
        .map(|skill| {
            format!(
                "- {}{} (file: {})",
                skill.display_name(),
                alias_suffix(skill),
                skill.path.display()
            )
        })
        .collect();
    Some(format!("{HEADER}{}", names.join("\n")))
}

enum Catalog {
    #[cfg(test)]
    Fixed(Vec<SkillEntry>),
    /// 调用时重新发现：会话中途新建的 skill 也能加载。
    Live(ExtensionOptions),
}

/// `Skill` 工具（readOnly）。
pub struct SkillTool {
    catalog: Catalog,
    /// 只能加载这些技能（子 agent 的 `skills`，按名字或限定名）；None 不限。
    allowed: Option<Vec<String>>,
}

impl SkillTool {
    #[cfg(test)]
    pub fn new(skills: Vec<SkillEntry>) -> Self {
        Self {
            catalog: Catalog::Fixed(skills),
            allowed: None,
        }
    }

    pub fn live(options: ExtensionOptions) -> Self {
        Self {
            catalog: Catalog::Live(options),
            allowed: None,
        }
    }

    /// 只认 `names` 里的技能（原版子 agent 的 `FilteredSkillPort`）。
    pub fn allowing(mut self, names: Vec<String>) -> Self {
        self.allowed = Some(names);
        self
    }
}

/// 子 agent 的 `skills` 名单放行这个技能（名字或限定名对得上）。
pub fn allowed_by(skill: &SkillEntry, names: &[String]) -> bool {
    names.iter().any(|name| skill.matches(name))
}

#[async_trait::async_trait]
impl nocode_tools::Tool for SkillTool {
    fn name(&self) -> &str {
        "Skill"
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(30))
    }

    fn description(&self) -> &str {
        SKILL_TOOL_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "skill": {
                    "type": "string",
                    "description": "The name of a skill from the available-skills list. Do not guess names."
                },
                "args": {"type": "string", "description": "Optional arguments for the skill"}
            },
            "required": ["skill"]
        })
    }

    fn permission(&self) -> nocode_tools::PermissionKind {
        nocode_tools::PermissionKind::ReadOnly
    }

    fn result_budget(&self) -> nocode_tools::ResultBudget {
        nocode_tools::ResultBudget::truncate(MAX_SKILL_RESULT_BYTES, MAX_SKILL_RESULT_BYTES)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> nocode_tools::ToolOutcome {
        // 旧调用方传 `name`
        let name = input
            .get("skill")
            .or_else(|| input.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty());
        let Some(name) = name else {
            return nocode_tools::ToolOutcome::err("missing required string param `skill`");
        };
        let mut skills = match &self.catalog {
            #[cfg(test)]
            Catalog::Fixed(skills) => skills.clone(),
            Catalog::Live(options) => discover_with(ctx.workspace(), options).skills,
        };
        if let Some(allowed) = &self.allowed {
            skills.retain(|skill| allowed_by(skill, allowed));
            if !skills.iter().any(|skill| skill.matches(name)) {
                return nocode_tools::ToolOutcome::failure(format!(
                    "Skill is not allowed for subagent: {name}. Allowed skills: {}",
                    allowed.join(", ")
                ));
            }
        }
        match load_named(&skills, name, MAX_SKILL_BYTES) {
            Ok(loaded) => nocode_tools::ToolOutcome::ok(render(&loaded)),
            Err(message) => nocode_tools::ToolOutcome::err(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nocode_tools::Tool as _;

    fn write_skill(root: &Path, dir: &str, text: &str) -> PathBuf {
        let dir = root.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(SKILL_FILE);
        std::fs::write(&file, text).unwrap();
        file
    }

    fn options(home: &Path) -> ExtensionOptions {
        ExtensionOptions {
            home: Some(home.to_path_buf()),
            ..Default::default()
        }
    }

    #[test]
    fn keeps_same_named_skills_from_different_roots() {
        let data = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let user_root = data.path().join("skills");
        write_skill(
            &user_root,
            "deploy",
            "---\nname: deploy\ndescription: Deploy the app\n---\nBody",
        );
        write_skill(
            &ws.path().join(".nocode/skills"),
            "deploy",
            "---\nname: deploy\ndescription: Project deploy\n---\nBody",
        );
        write_skill(
            &ws.path().join(".nocode/skills"),
            "test-gen",
            "---\nname: test-gen\ndescription: 写测试\nwhen_to_use: 需要 TDD 时\n---\nBody",
        );

        let skills = discover_in(vec![user_root, ws.path().join(".nocode/skills")]);

        assert_eq!(skills.len(), 3);
        assert_eq!(skills[0].name, "deploy"); // 用户根优先
        assert_eq!(skills[0].description, "Deploy the app");
        assert_eq!(skills[2].when_to_use.as_deref(), Some("需要 TDD 时"));
    }

    #[test]
    fn name_falls_back_to_dir_without_frontmatter() {
        let tmp = tempfile::tempdir().unwrap();
        write_skill(tmp.path(), "mydir", "no frontmatter here");
        let skills = scan_root(tmp.path());
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "mydir");
        assert_eq!(skills[0].description, "");
    }

    #[test]
    fn invalid_frontmatter_skips_the_skill_with_a_diagnostic() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("skills");
        write_skill(&root, "no-name", "---\ndescription: x\n---\n");
        write_skill(&root, "no-desc", "---\nname: a\n---\n");
        let long = "x".repeat(1025);
        write_skill(
            &root,
            "too-long",
            &format!("---\nname: b\ndescription: {long}\n---\n"),
        );
        write_skill(
            &root,
            "bad-line",
            "---\nname: c\ndescription: ok\nnot yaml\n---\n",
        );
        let root = ExtensionRoot {
            path: root,
            ..Default::default()
        };
        let found = discover_roots(&[root], &ExtensionOptions::default());
        assert_eq!(found.skills.len(), 1);
        assert_eq!(found.skills[0].name, "c");
        let codes: Vec<&str> = found.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(
            codes,
            vec![
                "skill_invalid_frontmatter",
                "skill_missing_description",
                "skill_missing_name",
                "skill_description_too_long"
            ]
        );
        assert_eq!(
            found.diagnostics[0].message,
            "Invalid frontmatter line 3 in SKILL.md"
        );
        assert_eq!(found.diagnostics[1].severity, DiagnosticSeverity::Error);
        assert_eq!(
            found.diagnostics[3].message,
            "Skill description is too long: b"
        );
    }

    #[test]
    fn scans_one_level_and_skips_heavy_or_hidden_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_skill(root, ".", "---\nname: root-skill\ndescription: d\n---\n");
        write_skill(root, "a", "---\nname: a\ndescription: d\n---\n");
        write_skill(root, ".system", "---\nname: system\ndescription: d\n---\n");
        write_skill(root, ".hidden", "---\nname: hidden\ndescription: d\n---\n");
        write_skill(root, "node_modules", "---\nname: nm\ndescription: d\n---\n");
        write_skill(
            root,
            "group/nested",
            "---\nname: nested\ndescription: d\n---\n",
        );
        let names: Vec<String> = scan_root(root).into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["a", "root-skill", "system"]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_skill_directories_are_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        write_skill(
            &outside,
            "linked",
            "---\nname: linked\ndescription: d\n---\n",
        );
        let root = tmp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(outside.join("linked"), root.join("linked")).unwrap();

        assert_eq!(scan_root(&root).len(), 1);
    }

    #[test]
    fn walk_up_and_agents_roots_are_discovered_and_disabled_paths_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = root.join("repo");
        let cwd = repo.join("sub");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let home = root.join("home");
        write_skill(
            &home.join(".agents/skills"),
            "home-agents",
            "---\nname: home-agents\ndescription: d\n---\n",
        );
        write_skill(
            &repo.join(".agents/skills"),
            "top",
            "---\nname: top\ndescription: d\n---\n",
        );
        let hidden = write_skill(
            &cwd.join(".nocode/skills"),
            "off",
            "---\nname: off\ndescription: d\n---\n",
        );
        write_skill(
            &root.join(".nocode/skills"),
            "outside-worktree",
            "---\nname: outside\ndescription: d\n---\n",
        );

        let mut options = options(&home);
        options
            .disabled_paths
            .insert(hidden.to_string_lossy().into_owned());
        let found = discover_with(&cwd, &options);
        let names: Vec<&str> = found.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["home-agents", "top"]);
        assert_eq!(found.skills[0].scope, ExtensionScope::User);
        assert_eq!(found.skills[0].source, ExtensionSource::Agents);
        assert_eq!(found.skills[1].scope, ExtensionScope::Project);
    }

    #[test]
    fn additional_directories_qualify_names() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let other = root.join("other-repo");
        write_skill(
            &other.join(".nocode/skills"),
            "lint",
            "---\nname: lint\ndescription: d\n---\n",
        );
        let cwd = root.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut options = options(&root.join("home"));
        options.additional_directories.push(other);
        let found = discover_with(&cwd, &options);
        assert_eq!(
            found.skills[0].qualified_name.as_deref(),
            Some("other-repo/lint")
        );
        let listing = listing(&found.skills, 20_000).unwrap();
        assert!(
            listing.contains("- other-repo/lint: d (also loadable as lint) (file: "),
            "{listing}"
        );
    }

    #[test]
    fn listing_truncates_descriptions_and_falls_back_to_names() {
        let skill = |name: &str, description: &str| SkillEntry {
            name: name.to_string(),
            description: description.to_string(),
            path: PathBuf::from(format!("/s/{name}/SKILL.md")),
            ..Default::default()
        };
        let long = "y".repeat(300);
        let skills = vec![skill("b", "short"), skill("a", &long)];
        let text = listing(&skills, 20_000).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            "The following skills are available for use with the Skill tool:"
        );
        assert_eq!(lines[1], "");
        assert_eq!(
            lines[2],
            format!("- a: {}... (file: /s/a/SKILL.md)", "y".repeat(249))
        );
        assert_eq!(lines[3], "- b: short (file: /s/b/SKILL.md)");

        let names = listing(&skills, 100).unwrap();
        assert_eq!(
            names,
            "The following skills are available for use with the Skill tool:\n\n- a (file: /s/a/SKILL.md)\n- b (file: /s/b/SKILL.md)"
        );
        assert_eq!(listing(&[], 100), None);
    }

    #[test]
    fn the_configured_metadata_budget_replaces_the_default() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user.json");
        std::fs::write(&user, r#"{"skills":{"metadataBudget":100.5}}"#).unwrap();
        let config = crate::config::load(&crate::config::ConfigLoadOptions {
            working_directory: Some(tmp.path().to_path_buf()),
            user_config_path: Some(user),
            env: Some(std::collections::BTreeMap::new()),
            ..Default::default()
        });
        let skills = vec![SkillEntry {
            name: "a".to_string(),
            description: "d".repeat(80),
            path: PathBuf::from("/s/a/SKILL.md"),
            ..Default::default()
        }];
        let budget = config.skill_metadata_budget().unwrap();
        assert!(
            !listing(&skills, budget).unwrap().contains("ddd"),
            "超预算只列名字"
        );
        assert!(listing(&skills, DEFAULT_SKILL_METADATA_BUDGET)
            .unwrap()
            .contains("ddd"));
    }

    #[tokio::test]
    async fn skill_tool_renders_the_original_envelope() {
        let tmp = tempfile::tempdir().unwrap();
        write_skill(tmp.path(), "demo", "---\nname: demo\ndescription: d\n---\nStep one in ${NOCODE_SKILL_DIR} and ${CLAUDE_SKILL_DIR}.\n");
        let tool = SkillTool::new(scan_root(tmp.path()));
        assert_eq!(tool.name(), "Skill");
        assert!(tool.concurrency_safe(&json!({})));
        let ctx = ToolContext::new(std::env::temp_dir());
        let out = tool.execute(&json!({"skill": "demo"}), &ctx).await;
        assert!(out.ok, "{}", out.output);
        let dir = tmp.path().join("demo");
        let dir = dir.display();
        assert_eq!(
            out.output,
            format!(
                "<skill_content name=\"demo\">\n# Skill: demo\nStep one in {dir} and {dir}.\nBase directory for this skill: {dir}\nRelative paths in this skill are relative to this base directory.\n</skill_content>"
            )
        );

        let legacy = tool.execute(&json!({"name": "demo"}), &ctx).await;
        assert!(legacy.ok);
        let miss = tool.execute(&json!({"skill": "nope"}), &ctx).await;
        assert!(!miss.ok);
        assert_eq!(miss.output, "Skill not found: nope");
    }

    #[test]
    fn oversized_skills_are_cut_and_marked() {
        let tmp = tempfile::tempdir().unwrap();
        let body = "z".repeat(50);
        write_skill(
            tmp.path(),
            "big",
            &format!("---\nname: big\ndescription: d\n---\n{body}"),
        );
        let skills = scan_root(tmp.path());
        let loaded = load_named(&skills, "big", 40).unwrap();
        assert!(loaded.truncated);
        assert!(render(&loaded).contains("\n[Skill content truncated]\n</skill_content>"));
    }

    #[tokio::test]
    async fn live_catalog_sees_skills_created_mid_session() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let cwd = root.join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let tool = SkillTool::live(options(&root.join("home")));
        let ctx = ToolContext::new(&cwd);
        assert!(!tool.execute(&json!({"skill": "fresh"}), &ctx).await.ok);
        write_skill(
            &cwd.join(".nocode/skills"),
            "fresh",
            "---\nname: fresh\ndescription: d\n---\nNew",
        );
        let out = tool.execute(&json!({"skill": "fresh"}), &ctx).await;
        assert!(out.ok, "{}", out.output);
    }
}
