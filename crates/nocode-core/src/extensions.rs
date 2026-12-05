//! skills 与自定义命令共用的发现规则（对齐原版 `adapters/src/{skills,commands}/roots.ts`）。
//!
//! 根目录次序即优先级：配置的额外根 → 用户目录 → 从 cwd 向上到 worktree 根的项目目录
//! （每级 `.nocode` 优先于 `.agents`）→ 附加工作区 → 外部解析好的根（插件、内置）。

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::{lexical_join, worktree_directories, DiagnosticSeverity, LoadedConfig};

const NOCODE_DIR: &str = ".nocode";
const AGENTS_DIR: &str = ".agents";
const HOME_PREFIX: &str = "~/";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionScope {
    #[default]
    Project,
    User,
    System,
    Admin,
}

impl ExtensionScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
            Self::System => "system",
            Self::Admin => "admin",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionSource {
    #[default]
    Nocode,
    Agents,
    Bundled,
    Remote,
}

impl ExtensionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nocode => "nocode",
            Self::Agents => "agents",
            Self::Bundled => "bundled",
            Self::Remote => "remote",
        }
    }
}

/// 一个发现根。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtensionRoot {
    pub path: PathBuf,
    pub scope: ExtensionScope,
    pub source: ExtensionSource,
    /// 附加工作区的目录限定名，不是项目身份。
    pub namespace: Option<String>,
}

/// 发现参数。缺省值即运行时行为，测试经 `home` 隔离真实用户目录。
#[derive(Debug, Clone, Default)]
pub struct ExtensionOptions {
    /// 覆盖用户主目录；`None` 时用户根是 `data_dir()/<kind>` 和 `~/.agents/<kind>`。
    pub home: Option<PathBuf>,
    /// 附加工作区，发现到的条目带目录限定名。
    pub additional_directories: Vec<PathBuf>,
    /// 配置的额外根（`skills.roots`），支持 `~/` 和相对路径。
    pub extra_roots: Vec<String>,
    /// 外部解析好的根（内置）。
    pub extra_resolved_roots: Vec<ExtensionRoot>,
    /// 配置里禁用的文件路径。
    pub disabled_paths: BTreeSet<String>,
}

impl ExtensionOptions {
    /// skill 发现参数；总开关关闭时返回 `None`。
    pub fn for_skills(config: &LoadedConfig) -> Option<Self> {
        config.skills_enabled().then(|| Self {
            extra_roots: config.skills.roots.clone(),
            disabled_paths: config.disabled_skill_paths(),
            ..Default::default()
        })
    }

    pub fn for_commands(config: &LoadedConfig) -> Self {
        Self {
            disabled_paths: config.disabled_command_paths(),
            ..Default::default()
        }
    }

    fn expand_configured_root(&self, path: &str, workspace: &Path) -> PathBuf {
        let expanded = match path.strip_prefix(HOME_PREFIX) {
            Some(rest) => self.home_directory().join(rest),
            None => PathBuf::from(path),
        };
        if expanded.is_absolute() {
            expanded
        } else {
            lexical_join(workspace, path)
        }
    }

    fn home_directory(&self) -> PathBuf {
        self.home
            .clone()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// 判断路径是否被禁用：配置可能写真实路径，发现走的可能是符号链接。
    pub fn is_disabled(&self, path: &Path) -> bool {
        if self.disabled_paths.is_empty() {
            return false;
        }
        let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let target = canonical(path);
        self.disabled_paths.iter().any(|disabled| {
            let disabled = Path::new(disabled);
            disabled == path || canonical(disabled) == target
        })
    }
}

fn roots_for_base(base: &Path, kind: &str, scope: ExtensionScope) -> [ExtensionRoot; 2] {
    // 合并而不是回退：`.nocode` 和 `.agents` 同时可见，同名时 `.nocode` 优先
    [
        ExtensionRoot {
            path: base.join(NOCODE_DIR).join(kind),
            scope,
            source: ExtensionSource::Nocode,
            ..Default::default()
        },
        ExtensionRoot {
            path: base.join(AGENTS_DIR).join(kind),
            scope,
            source: ExtensionSource::Agents,
            ..Default::default()
        },
    ]
}

/// 解析发现根。`kind` 是目录名（`skills` / `commands`）。
pub fn resolve_roots(
    workspace: &Path,
    kind: &str,
    options: &ExtensionOptions,
) -> Vec<ExtensionRoot> {
    let mut roots: Vec<ExtensionRoot> = options
        .extra_roots
        .iter()
        .map(|root| ExtensionRoot {
            path: options.expand_configured_root(root, workspace),
            ..Default::default()
        })
        .collect();

    let mut user = roots_for_base(&options.home_directory(), kind, ExtensionScope::User);
    if options.home.is_none() {
        // `data_dir()` 尊重 `NOCODE_DATA_DIR` / `NOCODE_DATA_DIR`，它本身就是数据根
        user[0].path = nocode_providers::config::data_dir().join(kind);
    }
    // 内置技能（skill-creator）在 `<用户根>/.system/<name>`，比一层扫描深一级，单独作根
    let system = (kind == "skills").then(|| ExtensionRoot {
        path: user[0].path.join(crate::skills::SYSTEM_SKILLS_DIRECTORY),
        scope: ExtensionScope::User,
        source: ExtensionSource::Nocode,
        ..Default::default()
    });
    roots.extend(user);
    roots.extend(system);

    let mut directories = worktree_directories(workspace);
    directories.reverse();
    for directory in &directories {
        roots.extend(roots_for_base(directory, kind, ExtensionScope::Project));
    }

    let mut seen = HashSet::new();
    for directory in &options.additional_directories {
        if directory == workspace || !seen.insert(directory.clone()) {
            continue;
        }
        let namespace = directory
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        for mut root in roots_for_base(directory, kind, ExtensionScope::Project) {
            root.namespace = namespace.clone();
            roots.push(root);
        }
    }

    roots.extend(options.extra_resolved_roots.iter().cloned());
    roots
}

/// 发现过程的诊断。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionDiagnostic {
    pub code: &'static str,
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub path: Option<PathBuf>,
    /// 涉及的 skill / 命令名。
    pub subject: Option<String>,
}

/// 读文件前 `max_bytes` 字节。返回 (内容, 文件总大小)。
pub(crate) fn read_capped(path: &Path, max_bytes: usize) -> std::io::Result<(Vec<u8>, u64)> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut buffer = Vec::new();
    file.take(max_bytes as u64).read_to_end(&mut buffer)?;
    Ok((buffer, size))
}

/// JS `String.length` 口径（UTF-16 码元）。
pub(crate) fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(roots: &[ExtensionRoot]) -> Vec<String> {
        roots
            .iter()
            .map(|root| root.path.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn roots_follow_the_original_order() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = root.join("repo");
        let cwd = repo.join("a/b");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let options = ExtensionOptions {
            home: Some(root.join("home")),
            extra_roots: vec![
                "~/extra".to_string(),
                "rel/../skills".to_string(),
                "/abs".to_string(),
            ],
            additional_directories: vec![root.join("other"), cwd.clone(), root.join("other")],
            extra_resolved_roots: vec![ExtensionRoot {
                path: root.join("bundled/skills"),
                source: ExtensionSource::Bundled,
                ..Default::default()
            }],
            ..Default::default()
        };
        let roots = resolve_roots(&cwd, "skills", &options);
        let r = root.to_string_lossy();
        let c = cwd.to_string_lossy();
        assert_eq!(
            paths(&roots),
            vec![
                format!("{r}/home/extra"),
                format!("{c}/skills"),
                "/abs".to_string(),
                format!("{r}/home/.nocode/skills"),
                format!("{r}/home/.agents/skills"),
                format!("{r}/home/.nocode/skills/.system"),
                format!("{c}/.nocode/skills"),
                format!("{c}/.agents/skills"),
                format!("{r}/repo/a/.nocode/skills"),
                format!("{r}/repo/a/.agents/skills"),
                format!("{r}/repo/.nocode/skills"),
                format!("{r}/repo/.agents/skills"),
                format!("{r}/other/.nocode/skills"),
                format!("{r}/other/.agents/skills"),
                format!("{r}/bundled/skills"),
            ]
        );
        assert_eq!(roots[3].scope, ExtensionScope::User);
        assert_eq!(roots[4].source, ExtensionSource::Agents);
        assert_eq!(roots[5].scope, ExtensionScope::User);
        assert_eq!(roots[6].scope, ExtensionScope::Project);
        assert_eq!(roots[12].namespace.as_deref(), Some("other"));
        assert_eq!(roots[14].source, ExtensionSource::Bundled);
    }

    #[test]
    fn without_a_marker_only_cwd_is_a_project_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap().join("a/b");
        std::fs::create_dir_all(&cwd).unwrap();
        let options = ExtensionOptions {
            home: Some(tmp.path().join("home")),
            ..Default::default()
        };
        let roots = resolve_roots(&cwd, "commands", &options);
        assert_eq!(roots.len(), 4);
        assert_eq!(roots[2].path, cwd.join(".nocode/commands"));
    }

    #[cfg(unix)]
    #[test]
    fn disabled_paths_match_through_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let real = root.join("real.md");
        std::fs::write(&real, "x").unwrap();
        let link = root.join("link.md");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let options = ExtensionOptions {
            disabled_paths: BTreeSet::from([real.to_string_lossy().into_owned()]),
            ..Default::default()
        };
        assert!(options.is_disabled(&link));
        assert!(options.is_disabled(&real));
        assert!(!options.is_disabled(&root.join("other.md")));
    }

    #[test]
    fn read_capped_reports_the_full_size() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("f");
        std::fs::write(&file, "0123456789").unwrap();
        let (bytes, size) = read_capped(&file, 4).unwrap();
        assert_eq!(bytes, b"0123");
        assert_eq!(size, 10);
    }
}
