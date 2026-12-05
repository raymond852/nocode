//! 设置页的技能清单（原版 `packages/services/src/skills/skillsService.ts` 的桌面端部分）。
//!
//! 和运行时（[`crate::skills`]：根自身加一层子目录）不同，设置页递归扫描，分组目录
//! `root/<group>/<name>/SKILL.md` 也列出来。根是工作区一路到 worktree 根每一层的
//! `.nocode/skills`、`.agents/skills`（里层在前），加用户级 `<数据目录>/skills` 和
//! `~/.agents/skills`；后者里和用户根同目录名或同名的技能不列。
//!
//! 开关只写用户 `cli/config.json` 的 `skills[SKILL.md 真实路径]`：停用写 `{enable:false}`，
//! 启用删掉这一项。删除只认受控根里的目录，软链只删链接；内置技能不能删。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::config::{patch_config_file, worktree_directories};
use crate::extensions::utf16_len;
use crate::frontmatter;
use crate::skills::{should_walk, SKILL_FILE, SYSTEM_SKILLS_DIRECTORY};

const META_FILE: &str = "_meta.json";
const MAX_DESCRIPTION_LENGTH: usize = 1024;
/// 递归深度上限（根自身为 0）。真实布局至多两层，留足余量，也给软链环路兜底。
const MAX_SCAN_DEPTH: usize = 8;

/// 开关和删除串行：每次都是读改写同一个配置文件。
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// 用户级的两个根和开关所在的配置文件。测试注入临时目录。
#[derive(Debug, Clone)]
pub struct SkillPaths {
    /// `<数据目录>/skills`（默认 `~/.nocode/skills`）。
    pub user_root: PathBuf,
    /// `~/.agents/skills`。
    pub agents_root: PathBuf,
    /// `<数据目录>/cli/config.json`。
    pub config_file: PathBuf,
}

impl SkillPaths {
    pub fn current() -> Self {
        Self {
            user_root: nocode_providers::config::data_dir().join("skills"),
            agents_root: dirs::home_dir()
                .unwrap_or_default()
                .join(".agents")
                .join("skills"),
            config_file: nocode_providers::config::json_config_path(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillScope {
    Workspace,
    User,
}

impl SkillScope {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "workspace" => Some(Self::Workspace),
            "user" => Some(Self::User),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::User => "user",
        }
    }
}

/// 技能安装器写在 `_meta.json` 里的附加信息。
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    /// SKILL.md 的真实路径（软链已展开），开关按它记。
    pub path: PathBuf,
    /// 扫描到的原始路径；软链导入的技能删除时靠它只删链接。
    pub source_path: PathBuf,
    pub scope: SkillScope,
    pub enabled: bool,
    /// `<用户根>/.system` 下随程序发布的技能，不能删。
    pub builtin: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<SkillMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillDiagnostic {
    pub code: &'static str,
    /// `error` / `warning`。
    pub severity: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SkillList {
    pub skills: Vec<SkillSummary>,
    pub diagnostics: Vec<SkillDiagnostic>,
}

/// 开关、删除失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillActionError {
    NotFound(String),
    /// 内置技能或受控根之外的目录。
    Denied(String),
    /// 配置文件读写或删除目录失败。
    Failed(String),
}

impl fmt::Display for SkillActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(message) | Self::Denied(message) | Self::Failed(message) => {
                f.write_str(message)
            }
        }
    }
}

/// 列出技能并带上开关状态。`workspace` 为空时只扫用户级。
pub fn list(workspace: Option<&Path>, paths: &SkillPaths) -> SkillList {
    let mut list = discover(workspace, paths);
    let enabled = enabled_map(&read_config_lenient(&paths.config_file));
    for skill in &mut list.skills {
        skill.enabled = enabled
            .get(&config_key(&skill.path))
            .copied()
            .unwrap_or(true);
    }
    list
}

/// 打开或关闭一个技能。只改 `skills` 里的路径项：开启是默认值不落盘，已有的
/// `{enable:true}` 也顺带清掉；`skills` 空了整键删除。
pub fn set_enabled(
    workspace: Option<&Path>,
    paths: &SkillPaths,
    id: &str,
    enabled: bool,
) -> Result<(), SkillActionError> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let skill = find(workspace, paths, id)?;
    let key = config_key(&skill.path);
    patch_config_file(&paths.config_file, |root| {
        let mut next = enabled_map(root);
        next.insert(key, enabled);
        let mut skills = root
            .get("skills")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (path, enable) in next {
            if enable {
                skills.shift_remove(&path);
            } else {
                skills.insert(path, json!({ "enable": false }));
            }
        }
        if skills.is_empty() {
            root.shift_remove("skills");
        } else {
            root.insert("skills".to_string(), Value::Object(skills));
        }
    })
    .map_err(SkillActionError::Failed)
}

/// 删除技能目录。父目录展开软链后必须落在受控根里（工作区各层的两个根和用户级两个根），
/// 叶子是软链时只删链接。
pub fn delete(
    workspace: Option<&Path>,
    paths: &SkillPaths,
    id: &str,
) -> Result<(), SkillActionError> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let skill = find(workspace, paths, id)?;
    if skill.builtin {
        return Err(SkillActionError::Denied(format!(
            "Built-in skills cannot be deleted: {}",
            skill.name
        )));
    }
    let denied = || {
        SkillActionError::Denied(format!(
            "This skill cannot be deleted: {}",
            skill.path.display()
        ))
    };
    let directory = skill.source_path.parent().ok_or_else(denied)?;
    let leaf = directory.file_name().ok_or_else(denied)?;
    let parent = directory.parent().ok_or_else(denied)?;
    let canonical_parent = std::fs::canonicalize(parent).map_err(|_| denied())?;
    let mut allowed = workspace.map(workspace_roots).unwrap_or_default();
    allowed.push(paths.user_root.clone());
    allowed.push(paths.agents_root.clone());
    let contained = allowed.iter().any(|root| {
        let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        canonical_parent.starts_with(&canonical)
    });
    if !contained {
        return Err(denied());
    }
    remove_entry(&canonical_parent.join(leaf))
        .map_err(|e| SkillActionError::Failed(format!("Failed to delete skill: {e}")))
}

/// `target`（已展开软链）是不是这些工作区或用户级列出的某个 SKILL.md。
/// 设置页「打开」软链导入的技能时，真实路径在所有根之外，靠它放行。
pub fn is_listed_skill_file(workspaces: &[PathBuf], target: &Path, paths: &SkillPaths) -> bool {
    let matches = |list: SkillList| list.skills.iter().any(|skill| skill.path == target);
    if workspaces.is_empty() {
        return matches(discover(None, paths));
    }
    workspaces
        .iter()
        .any(|workspace| matches(discover(Some(workspace), paths)))
}

fn find(
    workspace: Option<&Path>,
    paths: &SkillPaths,
    id: &str,
) -> Result<SkillSummary, SkillActionError> {
    discover(workspace, paths)
        .skills
        .into_iter()
        .find(|skill| skill.id == id)
        .ok_or_else(|| SkillActionError::NotFound(format!("Skill not found: {id}")))
}

fn remove_entry(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        // 软链（指向目录也一样）和普通文件只删这一项
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// 工作区一路到 worktree 根每一层的 `.nocode/skills`、`.agents/skills`，里层在前。
/// 不在 git 仓库里时只有工作区自己这一层。
fn workspace_roots(workspace: &Path) -> Vec<PathBuf> {
    let mut directories = worktree_directories(workspace);
    directories.reverse();
    directories
        .iter()
        .flat_map(|directory| {
            [
                directory.join(".nocode").join("skills"),
                directory.join(".agents").join("skills"),
            ]
        })
        .collect()
}

struct Root {
    path: PathBuf,
    scope: SkillScope,
}

fn exists(path: &Path) -> bool {
    std::fs::metadata(path).is_ok()
}

fn discover(workspace: Option<&Path>, paths: &SkillPaths) -> SkillList {
    let mut roots: Vec<Root> = Vec::new();
    if let Some(workspace) = workspace {
        let mut seen = HashSet::new();
        for path in workspace_roots(workspace) {
            if seen.insert(path.clone()) {
                roots.push(Root {
                    path,
                    scope: SkillScope::Workspace,
                });
            }
        }
    }
    // 用户级两个根合并扫描：`.nocode` 有技能也不截断 `.agents`，否则导入的外部技能会消失
    roots.push(Root {
        path: paths.user_root.clone(),
        scope: SkillScope::User,
    });
    roots.push(Root {
        path: paths.agents_root.clone(),
        scope: SkillScope::User,
    });

    let mut out = SkillList::default();
    let user_name_keys: HashSet<String> = if exists(&paths.user_root) {
        walk(&paths.user_root, &mut Vec::new())
            .iter()
            .map(|file| name_key(file))
            .collect()
    } else {
        HashSet::new()
    };
    // 同一个路径既是工作区根又是用户根时按后者算（原版用 Map 收集，后写覆盖）
    let scope_by_path: HashMap<PathBuf, SkillScope> = roots
        .iter()
        .map(|root| (root.path.clone(), root.scope))
        .collect();
    let builtin_root = paths.user_root.join(SYSTEM_SKILLS_DIRECTORY);
    let mut seen_files = HashSet::new();
    let root_paths: Vec<PathBuf> = roots.into_iter().map(|root| root.path).collect();
    for root_path in dedupe_scan_roots(root_paths) {
        let Some(&scope) = scope_by_path.get(&root_path) else {
            continue;
        };
        if !exists(&root_path) {
            continue;
        }
        for file in walk(&root_path, &mut out.diagnostics) {
            if root_path == paths.agents_root && covered_by_user_root(&file, paths, &user_name_keys)
            {
                continue;
            }
            let canonical = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
            if !seen_files.insert(canonical.clone()) {
                continue;
            }
            // 指向不存在目标的软链
            if !exists(&file) {
                continue;
            }
            let bytes = match std::fs::read(&file) {
                Ok(bytes) => bytes,
                Err(e) => {
                    out.diagnostics.push(SkillDiagnostic {
                        code: "skill_read_failed",
                        severity: "warning",
                        message: e.to_string(),
                        path: Some(file.clone()),
                        skill_name: None,
                    });
                    continue;
                }
            };
            let parsed = parse(&String::from_utf8_lossy(&bytes));
            let name = resolved_name(&parsed, &folder_name(&file));
            if name.is_empty() {
                out.diagnostics.push(SkillDiagnostic {
                    code: "skill_missing_name",
                    severity: "error",
                    message: format!("Skill frontmatter must include a name: {}", file.display()),
                    path: Some(file.clone()),
                    skill_name: None,
                });
                continue;
            }
            let description = parsed.description.trim().to_string();
            if utf16_len(&description) > MAX_DESCRIPTION_LENGTH {
                out.diagnostics.push(SkillDiagnostic {
                    code: "skill_description_too_long",
                    severity: "error",
                    message: format!(
                        "Skill description is too long (>{MAX_DESCRIPTION_LENGTH}): {name}"
                    ),
                    path: Some(file.clone()),
                    skill_name: Some(name),
                });
                continue;
            }
            out.skills.push(SkillSummary {
                id: skill_id(scope, &name, &canonical),
                metadata: read_metadata(&file),
                builtin: file.starts_with(&builtin_root),
                name,
                description,
                path: canonical,
                source_path: file,
                scope,
                enabled: true,
            });
        }
    }
    out.skills.sort_by(|a, b| {
        compare_names(&a.name, &b.name)
            .then_with(|| a.scope.as_str().cmp(b.scope.as_str()))
            .then_with(|| a.path.cmp(&b.path))
    });
    out
}

fn compare_names(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

fn skill_id(scope: SkillScope, name: &str, canonical: &Path) -> String {
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let hash: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("skill:{}:{name}:{}", scope.as_str(), &hash[..12])
}

/// 去掉包含另一个已存在根的祖先根（同一 SKILL.md 会以两种路径出现），再按真实路径去重。
fn dedupe_scan_roots(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let existing: Vec<bool> = paths.iter().map(|path| exists(path)).collect();
    let kept: Vec<PathBuf> = paths
        .iter()
        .enumerate()
        .filter(|(index, path)| {
            !existing[*index]
                || !paths.iter().enumerate().any(|(other_index, other)| {
                    other_index != *index
                        && existing[other_index]
                        && other != *path
                        && other.starts_with(path)
                })
        })
        .map(|(_, path)| path.clone())
        .collect();
    let mut seen = HashSet::new();
    kept.into_iter()
        .filter(|path| {
            let canonical = if exists(path) {
                std::fs::canonicalize(path).unwrap_or_else(|_| path.clone())
            } else {
                path.clone()
            };
            seen.insert(canonical)
        })
        .collect()
}

/// `~/.agents/skills` 里的技能被用户 NoCode 根覆盖：同目录名，或同名（不分大小写）。
fn covered_by_user_root(file: &Path, paths: &SkillPaths, user_name_keys: &HashSet<String>) -> bool {
    let folder = folder_name(file);
    exists(&paths.user_root.join(&folder).join(SKILL_FILE))
        || user_name_keys.contains(&name_key(file))
}

/// 一个根下所有 `SKILL.md`（扫描规则同 [`walk`]），不要诊断（外部 Agent 导入用）。
pub(crate) fn skill_files(root: &Path) -> Vec<PathBuf> {
    walk(root, &mut Vec::new())
}

/// 深度优先找 `SKILL.md`：一个目录有它就是技能，子目录照样往下找。跳过内容目录和
/// 点目录（`.system` 除外）；软链只跟指向目录的，按真实路径去重防环。
fn walk(root: &Path, diagnostics: &mut Vec<SkillDiagnostic>) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited_links = HashSet::new();
    let scan_failed = |path: &Path, error: &std::io::Error| SkillDiagnostic {
        code: "skill_scan_failed",
        severity: "warning",
        message: error.to_string(),
        path: Some(path.to_path_buf()),
        skill_name: None,
    };
    while let Some((directory, depth)) = stack.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(e) => {
                diagnostics.push(scan_failed(&directory, &e));
                continue;
            }
        };
        let mut has_skill = false;
        let mut children = Vec::new();
        let mut links = Vec::new();
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // 普通文件或指向文件的软链都算
            if name == SKILL_FILE && !kind.is_dir() {
                has_skill = true;
                continue;
            }
            if !should_walk(&name) {
                continue;
            }
            if kind.is_dir() {
                children.push(entry.path());
            } else if kind.is_symlink() {
                links.push(entry.path());
            }
        }
        if has_skill {
            found.insert(directory.join(SKILL_FILE));
        }
        if depth >= MAX_SCAN_DEPTH {
            continue;
        }
        stack.extend(children.into_iter().map(|child| (child, depth + 1)));
        for link in links {
            match std::fs::metadata(&link) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => continue,
                Err(e) => {
                    diagnostics.push(scan_failed(&link, &e));
                    continue;
                }
            }
            let canonical = std::fs::canonicalize(&link).unwrap_or_else(|_| link.clone());
            if visited_links.insert(canonical) {
                stack.push((link, depth + 1));
            }
        }
    }
    found.into_iter().collect()
}

struct Parsed {
    has_frontmatter: bool,
    name: String,
    description: String,
}

fn parse(text: &str) -> Parsed {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    match frontmatter::extract(&normalized) {
        Some(fence) => {
            let flat = frontmatter::parse_flat(&fence, true);
            Parsed {
                has_frontmatter: true,
                name: flat.scalar("name").unwrap_or_default(),
                description: flat.scalar("description").unwrap_or_default(),
            }
        }
        None => Parsed {
            has_frontmatter: false,
            name: String::new(),
            description: String::new(),
        },
    }
}

fn folder_name(file: &Path) -> String {
    file.parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 有 frontmatter 用其中的 name，没有或为空时用目录名。
fn resolved_name(parsed: &Parsed, folder: &str) -> String {
    let raw = if parsed.has_frontmatter {
        parsed.name.trim()
    } else {
        folder
    };
    if raw.is_empty() {
        folder.to_string()
    } else {
        raw.to_string()
    }
}

/// 判重用的技能名：frontmatter 的 name（没有用目录名），去空白转小写。
pub(crate) fn name_key(file: &Path) -> String {
    let folder = folder_name(file);
    let name = match std::fs::read(file) {
        Ok(bytes) => resolved_name(&parse(&String::from_utf8_lossy(&bytes)), &folder),
        Err(_) => folder,
    };
    name.trim().to_lowercase()
}

/// `_meta.json` 坏了不影响技能本体展示。
fn read_metadata(file: &Path) -> Option<SkillMetadata> {
    let path = file.parent()?.join(META_FILE);
    let value: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let object = value.as_object()?;
    let text = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let metadata = SkillMetadata {
        slug: text("slug"),
        version: text("version"),
        owner_id: text("ownerId"),
        published_at: object
            .get("publishedAt")
            .and_then(Value::as_f64)
            .filter(|number| number.is_finite()),
    };
    (metadata != SkillMetadata::default()).then_some(metadata)
}

fn config_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// 只给列表用：配置坏了按空配置展示，写入走 [`patch_config_file`]（坏了报错不覆盖）。
fn read_config_lenient(path: &Path) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

/// `skills` 里值带布尔 `enable` 的路径项（运行参数 `enabled`、`roots` 等不算）。
fn enabled_map(config: &Map<String, Value>) -> BTreeMap<String, bool> {
    config
        .get("skills")
        .and_then(Value::as_object)
        .map(|skills| {
            skills
                .iter()
                .filter_map(|(path, value)| {
                    let enable = value.get("enable")?.as_bool()?;
                    Some((path.replace('\\', "/"), enable))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        base: PathBuf,
        paths: SkillPaths,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let paths = SkillPaths {
            user_root: base.join("data/skills"),
            agents_root: base.join("home/.agents/skills"),
            config_file: base.join("data/cli/config.json"),
        };
        Fixture {
            _tmp: tmp,
            base,
            paths,
        }
    }

    fn write_skill(dir: &Path, text: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let file = dir.join(SKILL_FILE);
        std::fs::write(&file, text).unwrap();
        file
    }

    fn skill(name: &str, description: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\n\nbody\n")
    }

    fn names(list: &SkillList) -> Vec<(String, SkillScope)> {
        list.skills
            .iter()
            .map(|skill| (skill.name.clone(), skill.scope))
            .collect()
    }

    fn config(paths: &SkillPaths) -> Value {
        serde_json::from_str(&std::fs::read_to_string(&paths.config_file).unwrap()).unwrap()
    }

    #[test]
    fn walks_up_to_the_worktree_root_and_recurses_into_groups() {
        let f = fixture();
        let repo = f.base.join("repo");
        let workspace = repo.join("packages/app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        write_skill(
            &workspace.join(".nocode/skills/inner"),
            &skill("inner", "a"),
        );
        write_skill(
            &repo.join(".agents/skills/group/outer"),
            &skill("outer", "b"),
        );
        // 根之外的上层目录不扫
        write_skill(&f.base.join(".nocode/skills/above"), &skill("above", "c"));
        write_skill(&f.paths.user_root.join("mine"), &skill("Mine", "d"));
        write_skill(&f.paths.agents_root.join("theirs"), &skill("theirs", "e"));
        // 内容目录、点目录、太深的目录都不进
        write_skill(
            &f.paths.user_root.join("node_modules/dep"),
            &skill("dep", "x"),
        );
        write_skill(
            &f.paths.user_root.join(".hidden/secret"),
            &skill("secret", "x"),
        );
        let deep = (0..9).fold(f.paths.user_root.clone(), |dir, i| {
            dir.join(format!("d{i}"))
        });
        write_skill(&deep, &skill("too-deep", "x"));

        let list = list(Some(&workspace), &f.paths);
        assert_eq!(
            names(&list),
            vec![
                ("inner".to_string(), SkillScope::Workspace),
                ("Mine".to_string(), SkillScope::User),
                ("outer".to_string(), SkillScope::Workspace),
                ("theirs".to_string(), SkillScope::User),
            ]
        );
        assert!(list.diagnostics.is_empty(), "{:?}", list.diagnostics);
        let inner = &list.skills[0];
        assert!(
            inner.id.starts_with("skill:workspace:inner:"),
            "{}",
            inner.id
        );
        assert_eq!(inner.path, workspace.join(".nocode/skills/inner/SKILL.md"));
        assert!(inner.enabled && !inner.builtin);
    }

    #[test]
    fn a_workspace_outside_git_only_scans_itself() {
        let f = fixture();
        let workspace = f.base.join("plain/ws");
        write_skill(&workspace.join(".nocode/skills/here"), &skill("here", "a"));
        write_skill(
            &f.base.join("plain/.nocode/skills/parent"),
            &skill("parent", "b"),
        );
        let list = list(Some(&workspace), &f.paths);
        assert_eq!(
            names(&list),
            vec![("here".to_string(), SkillScope::Workspace)]
        );
        assert_eq!(names(&super::list(None, &f.paths)), vec![]);
    }

    #[test]
    fn agents_skills_covered_by_the_user_root_are_hidden() {
        let f = fixture();
        write_skill(
            &f.paths.user_root.join("shared"),
            &skill("shared", "nocode copy"),
        );
        write_skill(
            &f.paths.user_root.join("renamed-dir"),
            &skill("Same-Name", "nocode"),
        );
        write_skill(
            &f.paths.agents_root.join("shared"),
            &skill("other-name", "agents copy"),
        );
        write_skill(
            &f.paths.agents_root.join("elsewhere"),
            &skill("same-name", "agents"),
        );
        write_skill(
            &f.paths.agents_root.join("unique"),
            &skill("unique", "agents"),
        );
        let list = list(None, &f.paths);
        let found: Vec<&str> = list.skills.iter().map(|s| s.description.as_str()).collect();
        assert_eq!(
            found,
            vec!["nocode", "nocode copy", "agents"],
            "{:?}",
            names(&list)
        );
    }

    #[test]
    fn symlinked_skills_are_deduped_and_broken_links_skipped() {
        let f = fixture();
        let real = write_skill(&f.base.join("elsewhere/linked"), &skill("linked", "real"));
        std::fs::create_dir_all(&f.paths.user_root).unwrap();
        std::fs::create_dir_all(&f.paths.agents_root).unwrap();
        std::os::unix::fs::symlink(real.parent().unwrap(), f.paths.user_root.join("linked"))
            .unwrap();
        std::os::unix::fs::symlink(
            real.parent().unwrap(),
            f.paths.agents_root.join("linked-too"),
        )
        .unwrap();
        std::fs::create_dir_all(f.paths.user_root.join("broken")).unwrap();
        std::os::unix::fs::symlink(
            f.base.join("missing.md"),
            f.paths.user_root.join("broken/SKILL.md"),
        )
        .unwrap();
        let list = list(None, &f.paths);
        assert_eq!(names(&list), vec![("linked".to_string(), SkillScope::User)]);
        assert_eq!(list.skills[0].path, real);
        assert_eq!(
            list.skills[0].source_path,
            f.paths.user_root.join("linked/SKILL.md")
        );
    }

    #[test]
    fn parses_names_descriptions_metadata_and_reports_problems() {
        let f = fixture();
        write_skill(&f.paths.user_root.join("plain-dir"), "# no frontmatter\n");
        write_skill(
            &f.paths.user_root.join("blank-name"),
            "---\ndescription: \"quoted\"\n---\n",
        );
        write_skill(
            &f.paths.user_root.join("folded"),
            "---\r\nname: folded\r\ndescription: >\r\n  first\r\n  second\r\n---\r\n",
        );
        let long = "长".repeat(1025);
        write_skill(&f.paths.user_root.join("long"), &skill("long", &long));
        let meta_dir = f.paths.user_root.join("meta");
        write_skill(&meta_dir, &skill("meta", "has meta"));
        std::fs::write(
            meta_dir.join(META_FILE),
            r#"{"slug":" s ","version":"1.2.0","ownerId":"","publishedAt":1700000000000}"#,
        )
        .unwrap();
        write_skill(&f.paths.user_root.join("bad-meta"), &skill("bad-meta", "x"));
        std::fs::write(f.paths.user_root.join("bad-meta").join(META_FILE), "{").unwrap();

        let list = list(None, &f.paths);
        let by_name = |name: &str| list.skills.iter().find(|s| s.name == name).unwrap();
        assert_eq!(by_name("plain-dir").description, "");
        assert_eq!(by_name("blank-name").description, "quoted");
        assert_eq!(by_name("folded").description, "first second");
        assert_eq!(
            by_name("meta").metadata,
            Some(SkillMetadata {
                slug: Some("s".into()),
                version: Some("1.2.0".into()),
                owner_id: None,
                published_at: Some(1_700_000_000_000.0),
            })
        );
        assert_eq!(by_name("bad-meta").metadata, None);
        assert!(list.skills.iter().all(|s| s.name != "long"));
        assert_eq!(list.diagnostics.len(), 1);
        assert_eq!(list.diagnostics[0].code, "skill_description_too_long");
        assert_eq!(list.diagnostics[0].severity, "error");
        assert_eq!(list.diagnostics[0].skill_name.as_deref(), Some("long"));
    }

    #[test]
    fn toggles_write_only_disabled_paths_and_keep_other_config() {
        let f = fixture();
        let file = write_skill(&f.paths.user_root.join("one"), &skill("one", "a"));
        write_skill(&f.paths.user_root.join("two"), &skill("two", "b"));
        std::fs::create_dir_all(f.paths.config_file.parent().unwrap()).unwrap();
        std::fs::write(
            &f.paths.config_file,
            r#"{"mcp":{"servers":{}},"skills":{"enabled":true,"/gone/SKILL.md":{"enable":true}}}"#,
        )
        .unwrap();
        let id = list(None, &f.paths).skills[0].id.clone();

        set_enabled(None, &f.paths, &id, false).unwrap();
        let key = file.to_string_lossy().to_string();
        let expected: Value = serde_json::from_str(&format!(
            r#"{{"mcp":{{"servers":{{}}}},"skills":{{"enabled":true,"{key}":{{"enable":false}}}}}}"#
        ))
        .unwrap();
        assert_eq!(config(&f.paths), expected);
        let listed = list(None, &f.paths);
        assert!(!listed.skills[0].enabled && listed.skills[1].enabled);

        set_enabled(None, &f.paths, &id, true).unwrap();
        assert_eq!(
            config(&f.paths),
            json!({"mcp":{"servers":{}},"skills":{"enabled":true}})
        );

        // 只剩路径项时开回去整键删除
        std::fs::write(
            &f.paths.config_file,
            format!(r#"{{"skills":{{"{key}":{{"enable":false}}}}}}"#),
        )
        .unwrap();
        set_enabled(None, &f.paths, &id, true).unwrap();
        assert_eq!(config(&f.paths), json!({}));

        // 配置坏了报错，不覆盖
        std::fs::write(&f.paths.config_file, "{broken").unwrap();
        assert!(matches!(
            set_enabled(None, &f.paths, &id, false),
            Err(SkillActionError::Failed(_))
        ));
        assert_eq!(
            std::fs::read_to_string(&f.paths.config_file).unwrap(),
            "{broken"
        );
        assert!(matches!(
            set_enabled(None, &f.paths, "skill:user:nope:000000000000", false),
            Err(SkillActionError::NotFound(_))
        ));
    }

    #[test]
    fn delete_removes_directories_or_only_the_link_and_refuses_builtins() {
        let f = fixture();
        let workspace = f.base.join("ws");
        let dir = workspace.join(".nocode/skills/group/gone");
        write_skill(&dir, &skill("gone", "a"));
        std::fs::write(dir.join("extra.txt"), "x").unwrap();
        let target = write_skill(&f.base.join("outside/kept"), &skill("kept", "b"));
        std::fs::create_dir_all(&f.paths.agents_root).unwrap();
        let link = f.paths.agents_root.join("kept");
        std::os::unix::fs::symlink(target.parent().unwrap(), &link).unwrap();
        crate::skills::install_builtin_skills(&f.paths.user_root).unwrap();

        let listed = list(Some(&workspace), &f.paths);
        let id = |name: &str| {
            listed
                .skills
                .iter()
                .find(|s| s.name == name)
                .unwrap()
                .id
                .clone()
        };
        let creator = listed
            .skills
            .iter()
            .find(|s| s.name == "skill-creator")
            .unwrap();
        assert!(creator.builtin && creator.scope == SkillScope::User);

        delete(Some(&workspace), &f.paths, &id("gone")).unwrap();
        assert!(!dir.exists() && workspace.join(".nocode/skills/group").is_dir());
        delete(Some(&workspace), &f.paths, &id("kept")).unwrap();
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert!(target.is_file(), "link target survives");
        assert!(matches!(
            delete(Some(&workspace), &f.paths, &id("skill-creator")),
            Err(SkillActionError::Denied(_))
        ));
    }

    #[test]
    fn delete_refuses_skills_whose_parent_escapes_the_roots() {
        let f = fixture();
        let workspace = f.base.join("ws");
        // 根自己就是技能目录：父目录 `.nocode` 不在任何根里
        write_skill(
            &workspace.join(".nocode/skills"),
            &skill("root-level", "a"),
        );
        let listed = list(Some(&workspace), &f.paths);
        let id = listed.skills[0].id.clone();
        assert!(matches!(
            delete(Some(&workspace), &f.paths, &id),
            Err(SkillActionError::Denied(_))
        ));
        assert!(workspace.join(".nocode/skills/SKILL.md").is_file());
    }

    #[test]
    fn listed_skill_files_include_symlink_targets() {
        let f = fixture();
        let target = write_skill(&f.base.join("outside/linked"), &skill("linked", "b"));
        std::fs::create_dir_all(&f.paths.user_root).unwrap();
        std::os::unix::fs::symlink(target.parent().unwrap(), f.paths.user_root.join("linked"))
            .unwrap();
        assert!(is_listed_skill_file(&[], &target, &f.paths));
        assert!(!is_listed_skill_file(
            &[],
            &f.base.join("outside/other.md"),
            &f.paths
        ));
    }

    #[test]
    fn builtin_skills_are_installed_once_and_restored_when_changed() {
        let f = fixture();
        crate::skills::install_builtin_skills(&f.paths.user_root).unwrap();
        let file = f.paths.user_root.join(".system/skill-creator/SKILL.md");
        let original = std::fs::read_to_string(&file).unwrap();
        assert!(original.contains("name: skill-creator"));
        std::fs::write(&file, "edited").unwrap();
        crate::skills::install_builtin_skills(&f.paths.user_root).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    }
}
