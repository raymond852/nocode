//! 本会话交互视图目录里的 HTML 片段写入免确认（visualize 技能的输出）。
//!
//! 只认 Write / Edit：目标必须是 `<数据目录>/visualizations/<本会话>/` 下一层的 `<slug>.html`，
//! 父目录规范化后正好是这个目录、目标本身不是符号链接。显式 deny、项目 ask 规则和工具自报的
//! alwaysAsk 原样保留；plan 模式的只读拒绝可以放行（视图是对话输出，不改项目）。
//! 子 agent 不公告视图目录，也不走这里（调用方传 None）。

use std::path::{Component, Path};

use serde_json::Value;

use super::{PermissionVerdict, RuleBehavior};

pub(crate) const RULE_VISUALIZATION_FRAGMENT: &str = "visualization.file.fragment";
const REASON_VISUALIZATION_FRAGMENT: &str =
    "Interactive view fragments in this session's visualization directory are allowed";

pub(crate) fn apply(
    verdict: PermissionVerdict,
    tool: &str,
    input: &Value,
    output_dir: Option<&Path>,
) -> PermissionVerdict {
    let Some(directory) = output_dir else {
        return verdict;
    };
    let Some(file_path) = target_file_path(tool, input) else {
        return verdict;
    };
    if !is_session_fragment(Path::new(file_path), directory)
        || preserves_existing_decision(&verdict)
    {
        return verdict;
    }
    PermissionVerdict {
        behavior: RuleBehavior::Allow,
        rule_id: RULE_VISUALIZATION_FRAGMENT.to_string(),
        reason: Some(REASON_VISUALIZATION_FRAGMENT.to_string()),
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

/// 绝对路径、没有 `..` 段、文件名合规、父目录规范化后就是会话目录、目标不是链接或目录。
fn is_session_fragment(target: &Path, directory: &Path) -> bool {
    if !target.is_absolute()
        || target
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return false;
    }
    let Some(name) = target.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !crate::gen_ui::files::valid_file_name(name) {
        return false;
    }
    let (Some(parent), Ok(directory)) = (target.parent(), directory.canonicalize()) else {
        return false;
    };
    if parent.canonicalize().ok().as_deref() != Some(directory.as_path()) {
        return false;
    }
    match std::fs::symlink_metadata(target) {
        Ok(meta) => meta.is_file(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

fn preserves_existing_decision(verdict: &PermissionVerdict) -> bool {
    match verdict.behavior {
        RuleBehavior::Deny => verdict.rule_id != "mode.plan.nonReadOnly",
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
        base: std::path::PathBuf,
        session: std::path::PathBuf,
    }

    fn dirs() -> Dirs {
        let guard = tempfile::tempdir().unwrap();
        let base = guard.path().canonicalize().unwrap();
        let session = base.join("visualizations").join("s1");
        std::fs::create_dir_all(&session).unwrap();
        Dirs {
            _guard: guard,
            base,
            session,
        }
    }

    fn run(d: &Dirs, v: PermissionVerdict, tool: &str, file_path: &Path) -> PermissionVerdict {
        apply(
            v,
            tool,
            &json!({ "file_path": file_path.to_str().unwrap() }),
            Some(&d.session),
        )
    }

    #[test]
    fn fragments_directly_in_the_session_directory_are_allowed() {
        let d = dirs();
        let target = d.session.join("sales-chart.html");
        for tool in ["Write", "Edit"] {
            let out = run(
                &d,
                verdict(RuleBehavior::Ask, "mode.build.write"),
                tool,
                &target,
            );
            assert_eq!(out.behavior, RuleBehavior::Allow);
            assert_eq!(out.rule_id, RULE_VISUALIZATION_FRAGMENT);
        }
        // 已有文件（Edit）也行
        std::fs::write(&target, "<div></div>").unwrap();
        let out = run(
            &d,
            verdict(RuleBehavior::Ask, "mode.build.write"),
            "Edit",
            &target,
        );
        assert_eq!(out.behavior, RuleBehavior::Allow);
        // plan 模式的只读拒绝放行
        let out = run(
            &d,
            verdict(RuleBehavior::Deny, "mode.plan.nonReadOnly"),
            "Write",
            &target,
        );
        assert_eq!(out.behavior, RuleBehavior::Allow);
        // 中间的 `.` 段不改变位置（Path 解析时就去掉了）
        let dotted = d.session.join(".").join("other.html");
        let out = run(
            &d,
            verdict(RuleBehavior::Ask, "mode.build.write"),
            "Write",
            &dotted,
        );
        assert_eq!(out.behavior, RuleBehavior::Allow);
    }

    #[test]
    fn other_targets_and_tools_keep_their_verdict() {
        let d = dirs();
        let ask = || verdict(RuleBehavior::Ask, "mode.build.write");
        std::fs::create_dir_all(d.session.join("nested")).unwrap();
        std::fs::create_dir_all(d.base.join("visualizations/s2")).unwrap();
        for target in [
            d.session.join("Chart.html"),
            d.session.join("chart.htm"),
            d.session.join("chart.js"),
            d.session.join("nested/chart.html"),
            d.session.join("../s2/chart.html"),
            d.base.join("visualizations/s2/chart.html"),
            d.base.join("chart.html"),
        ] {
            let out = run(&d, ask(), "Write", &target);
            assert_eq!(out.behavior, RuleBehavior::Ask, "{}", target.display());
        }
        let out = apply(
            ask(),
            "Bash",
            &json!({ "file_path": d.session.join("a.html").to_str().unwrap() }),
            Some(&d.session),
        );
        assert_eq!(out.behavior, RuleBehavior::Ask);
        // 相对路径不认
        let out = apply(
            ask(),
            "Write",
            &json!({ "file_path": "a.html" }),
            Some(&d.session),
        );
        assert_eq!(out.behavior, RuleBehavior::Ask);
        // 没有会话目录（子 agent）时不生效
        let out = apply(
            ask(),
            "Write",
            &json!({ "file_path": d.session.join("a.html").to_str().unwrap() }),
            None,
        );
        assert_eq!(out.behavior, RuleBehavior::Ask);
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_are_not_followed() {
        let d = dirs();
        let outside = d.base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("real.html"), "x").unwrap();
        std::os::unix::fs::symlink(outside.join("real.html"), d.session.join("link.html")).unwrap();
        std::os::unix::fs::symlink(&outside, d.session.join("dir")).unwrap();
        let ask = || verdict(RuleBehavior::Ask, "mode.build.write");
        for target in [d.session.join("link.html"), d.session.join("dir/real.html")] {
            assert_eq!(run(&d, ask(), "Write", &target).behavior, RuleBehavior::Ask);
        }
        // 会话目录本身经链接访问时按规范化后的位置判断
        let alias = d.base.join("alias");
        std::os::unix::fs::symlink(&d.session, &alias).unwrap();
        assert_eq!(
            run(&d, ask(), "Write", &alias.join("ok.html")).behavior,
            RuleBehavior::Allow
        );
    }

    #[test]
    fn explicit_denials_project_asks_and_always_ask_survive() {
        let d = dirs();
        let target = d.session.join("chart.html");
        let denied = run(
            &d,
            verdict(RuleBehavior::Deny, "rule.user.deny"),
            "Write",
            &target,
        );
        assert_eq!(denied.behavior, RuleBehavior::Deny);
        let project = run(
            &d,
            verdict(RuleBehavior::Ask, "rule.project.ask"),
            "Write",
            &target,
        );
        assert_eq!(project.behavior, RuleBehavior::Ask);
        let mut always = verdict(RuleBehavior::Ask, "mode.build.write");
        always.always_ask = true;
        assert_eq!(
            run(&d, always, "Write", &target).behavior,
            RuleBehavior::Ask
        );
    }
}
