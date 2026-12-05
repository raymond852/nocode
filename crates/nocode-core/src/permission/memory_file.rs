//! 记忆目录里的 Markdown 写入免确认（原版 `memory-file-permission.ts`）。
//!
//! 只认 Write / Edit：目标在记忆目录内、以 `.md` 结尾、不含 `.git`/`hooks`/`skills`
//! 之类的敏感段时改判 allow。显式的 deny、项目 ask 规则和工具自报的 alwaysAsk 原样保留；
//! plan 模式的只读拒绝可以放行（记忆不算改代码）。Read 不经过这里。

use std::path::Path;

use serde_json::Value;

use super::{PermissionVerdict, RuleBehavior};
use crate::memory_agent::{
    resolve_contained_memory_file_path, resolve_safe_memory_file_path, MemoryPaths,
};

pub(crate) const RULE_MEMORY_MARKDOWN: &str = "memory.file.markdown";
const REASON_MEMORY_MARKDOWN: &str = "Memory Markdown writes are allowed";

/// `applyMemoryFilePermission`。
pub(crate) fn apply(
    verdict: PermissionVerdict,
    tool: &str,
    input: &Value,
    memory_root: Option<&Path>,
    working_directory: &Path,
) -> PermissionVerdict {
    let Some(root) = memory_root else {
        return verdict;
    };
    let Some(file_path) = target_file_path(tool, input) else {
        return verdict;
    };
    let paths = MemoryPaths {
        root,
        working_directory,
    };
    let Some(target) = resolve_contained_memory_file_path(file_path, paths) else {
        return verdict;
    };
    if !target.to_string_lossy().ends_with(".md")
        || resolve_safe_memory_file_path(file_path, paths).is_none()
        || preserves_existing_decision(&verdict)
    {
        return verdict;
    }
    PermissionVerdict {
        behavior: RuleBehavior::Allow,
        rule_id: RULE_MEMORY_MARKDOWN.to_string(),
        reason: Some(REASON_MEMORY_MARKDOWN.to_string()),
        ..verdict
    }
}

fn target_file_path<'a>(tool: &str, input: &'a Value) -> Option<&'a str> {
    if tool != "Write" && tool != "Edit" {
        return None;
    }
    input
        .get("file_path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
}

fn preserves_existing_decision(verdict: &PermissionVerdict) -> bool {
    match verdict.behavior {
        RuleBehavior::Deny => verdict.rule_id != "mode.plan.nonReadOnly",
        // 工具自报的「任何情况都要问」不能因为目标是记忆文件就消失
        _ if verdict.always_ask => true,
        RuleBehavior::Ask => verdict.rule_id == "rule.project.ask",
        RuleBehavior::Allow => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::{RiskLevel, SideEffectScope};
    use serde_json::json;

    fn verdict(behavior: RuleBehavior, rule_id: &str) -> PermissionVerdict {
        PermissionVerdict {
            behavior,
            rule_id: rule_id.to_string(),
            reason: None,
            risk_level: RiskLevel::Medium,
            side_effect_scope: SideEffectScope::Workspace,
            always_ask: false,
            user_once: false,
            suggested_updates: Vec::new(),
        }
    }

    struct Dirs {
        _guard: tempfile::TempDir,
        root: std::path::PathBuf,
        cwd: std::path::PathBuf,
    }

    fn dirs() -> Dirs {
        let guard = tempfile::tempdir().unwrap();
        let base = guard.path().canonicalize().unwrap();
        let root = base.join("memories").join("memory");
        let cwd = base.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        Dirs {
            _guard: guard,
            root,
            cwd,
        }
    }

    fn run(d: &Dirs, v: PermissionVerdict, tool: &str, file_path: &str) -> PermissionVerdict {
        apply(
            v,
            tool,
            &json!({ "file_path": file_path }),
            Some(&d.root),
            &d.cwd,
        )
    }

    #[test]
    fn markdown_writes_inside_the_memory_root_are_allowed() {
        let d = dirs();
        let target = d.root.join("user_role.md");
        for tool in ["Write", "Edit"] {
            let out = run(
                &d,
                verdict(RuleBehavior::Ask, "mode.build.write"),
                tool,
                target.to_str().unwrap(),
            );
            assert_eq!(out.behavior, RuleBehavior::Allow);
            assert_eq!(out.rule_id, RULE_MEMORY_MARKDOWN);
            assert_eq!(out.reason.as_deref(), Some(REASON_MEMORY_MARKDOWN));
        }
        // plan 模式的只读拒绝也放行
        let out = run(
            &d,
            verdict(RuleBehavior::Deny, "mode.plan.nonReadOnly"),
            "Write",
            target.to_str().unwrap(),
        );
        assert_eq!(out.behavior, RuleBehavior::Allow);
        // 相对路径按工作目录解析
        let relative = format!("../memories/memory/{}", "MEMORY.md");
        let out = run(
            &d,
            verdict(RuleBehavior::Ask, "mode.build.write"),
            "Write",
            &relative,
        );
        assert_eq!(out.behavior, RuleBehavior::Allow);
    }

    #[test]
    fn other_targets_and_tools_keep_their_decision() {
        let d = dirs();
        let md = d.root.join("a.md");
        let cases = [
            ("Read", md.to_string_lossy().into_owned()),
            ("Bash", md.to_string_lossy().into_owned()),
            ("Write", d.root.join("a.txt").to_string_lossy().into_owned()),
            ("Write", d.root.join("a.MD").to_string_lossy().into_owned()),
            (
                "Write",
                d.cwd.join("notes.md").to_string_lossy().into_owned(),
            ),
            ("Write", d.root.to_string_lossy().into_owned()),
            (
                "Write",
                d.root
                    .join(".git")
                    .join("x.md")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "Edit",
                d.root
                    .join("skills")
                    .join("x.md")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ("Write", String::new()),
        ];
        for (tool, path) in cases {
            let out = run(
                &d,
                verdict(RuleBehavior::Ask, "mode.build.write"),
                tool,
                &path,
            );
            assert_eq!(out.behavior, RuleBehavior::Ask, "{tool} {path}");
            assert_eq!(out.rule_id, "mode.build.write");
        }
        // 没开记忆
        let out = apply(
            verdict(RuleBehavior::Ask, "mode.build.write"),
            "Write",
            &json!({ "file_path": md }),
            None,
            &d.cwd,
        );
        assert_eq!(out.behavior, RuleBehavior::Ask);
    }

    #[test]
    fn explicit_rules_and_always_ask_are_preserved() {
        let d = dirs();
        let md = d.root.join("a.md");
        let md = md.to_str().unwrap();
        for (behavior, rule) in [
            (RuleBehavior::Deny, "rule.project.deny"),
            (RuleBehavior::Ask, "rule.project.ask"),
        ] {
            let out = run(&d, verdict(behavior, rule), "Write", md);
            assert_eq!(out.behavior, behavior, "{rule}");
            assert_eq!(out.rule_id, rule);
        }
        let mut always = verdict(RuleBehavior::Ask, "tool.alwaysAsk");
        always.always_ask = true;
        assert_eq!(run(&d, always, "Edit", md).behavior, RuleBehavior::Ask);
    }
}
