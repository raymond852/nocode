//! Bash 命令表：规则建议靠它认出 `git push`、`pnpm run lint` 这样的稳定前缀。
//!
//! 数据来自 `@withfig/autocomplete` 2.692.3（ISC），经原版生成成
//! `generated/bash-command-registry.ts`，再由 `scripts/convert-bash-command-registry.py`
//! 裁成只剩子命令名、选项（带不带参数）和「参数是命令 / 模块」两个标志位。第一次用到时解析。

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::Value;

const REGISTRY_JSON: &str = include_str!("bash_command_registry.json");

/// 参数是另一条命令（`npx prettier`、`watch make`）。
pub(super) const ARG_IS_COMMAND: u8 = 1;
/// 参数是模块名（`go run`、`cargo` 的插件之类）。
pub(super) const ARG_IS_MODULE: u8 = 2;

#[derive(Debug, Default)]
pub(super) struct CommandNode {
    /// 子命令的名字和别名；顶层节点按命令名索引，这里是空的。
    pub names: Vec<String>,
    /// 不带参数的选项。
    pub plain_options: Vec<String>,
    /// 带一个参数的选项（`-C dir`）；写成 `--dir=x` 时参数在同一个词里。
    pub value_options: Vec<String>,
    pub flags: u8,
    pub children: Vec<CommandNode>,
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `[名字, 不带参数的选项, 带参数的选项, 标志位, 子命令]`，末尾的空项省掉了。
fn node(value: &Value) -> CommandNode {
    CommandNode {
        names: strings(value.get(0)),
        plain_options: strings(value.get(1)),
        value_options: strings(value.get(2)),
        flags: value.get(3).and_then(Value::as_u64).unwrap_or(0) as u8,
        children: value
            .get(4)
            .and_then(Value::as_array)
            .map(|items| items.iter().map(node).collect())
            .unwrap_or_default(),
    }
}

fn registry() -> &'static HashMap<String, CommandNode> {
    static REGISTRY: OnceLock<HashMap<String, CommandNode>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let parsed: Value = serde_json::from_str(REGISTRY_JSON).unwrap_or_default();
        parsed["commands"]
            .as_object()
            .map(|commands| {
                commands
                    .iter()
                    .map(|(name, value)| (name.clone(), node(value)))
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// 按可执行文件名（小写、去掉路径）找命令。
pub(super) fn command(name: &str) -> Option<&'static CommandNode> {
    registry().get(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_the_credited_fig_release() {
        let parsed: Value = serde_json::from_str(REGISTRY_JSON).unwrap();
        assert_eq!(parsed["version"], "fig-2.692.3");
        assert!(registry().len() > 700);
    }

    #[test]
    fn nodes_keep_subcommands_options_and_flags() {
        let git = command("git").unwrap();
        assert!(git.names.is_empty());
        assert!(git.value_options.iter().any(|option| option == "-C"));
        let push = git
            .children
            .iter()
            .find(|child| child.names.iter().any(|name| name == "push"))
            .unwrap();
        // 后面不会再加词的子命令不带选项
        assert!(push.plain_options.is_empty() && push.children.is_empty());
        let npx = command("npx").unwrap();
        assert_ne!(npx.flags & ARG_IS_COMMAND, 0);
        assert!(command("no-such-command").is_none());
    }
}
