//! 发给模型的工具顺序。
//!
//! 对应原 `core/src/tool/provider-visible-order.ts`：名单内的工具按名字排序，名单外的
//! 按注册顺序跟在其后；MCP 工具按名字排序放在最后，顺序与 server 连接顺序无关。工具段
//! 字节稳定才不会打断提示缓存。

use std::cmp::Ordering;

const MCP_TOOL_NAME_PREFIX: &str = "mcp__";

const SORTED_PROVIDER_TOOL_NAMES: &[&str] = &[
    "Agent",
    "AskUserQuestion",
    "Bash",
    "CronCreate",
    "CronDelete",
    "CronList",
    "CronUpdate",
    "Edit",
    "EnterPlanMode",
    "EnterWorktree",
    "ExitPlanMode",
    "ExitWorktree",
    "Glob",
    "Grep",
    "LSP",
    "NotebookEdit",
    "Read",
    "ScheduleWakeup",
    "SendMessage",
    "Skill",
    "TaskCreate",
    "TaskGet",
    "TaskList",
    "TaskOutput",
    "TaskStop",
    "TaskUpdate",
    "TodoRead",
    "TodoWrite",
    "ToolSearch",
    "WebFetch",
    "WebSearch",
    "Workflow",
    "Write",
];

/// en-US 排序规则下 ASCII 标点的先后；数字在其后，字母最后。
const ASCII_PUNCTUATION_ORDER: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

/// 主权重：先比字符类别，字母不分大小写。
fn primary_weight(character: char) -> (u8, u32) {
    if let Some(position) = ASCII_PUNCTUATION_ORDER.find(character) {
        return (0, position as u32);
    }
    if character.is_ascii_digit() {
        return (1, character as u32);
    }
    if character.is_ascii_alphabetic() {
        return (2, character.to_ascii_lowercase() as u32);
    }
    (3, character as u32)
}

/// 固定 en-US 的名字比较（原版 `localeCompare(right, "en-US")`）。全部主权重相同才看
/// 大小写，小写在前；不随进程语言变化。
fn compare_names(left: &str, right: &str) -> Ordering {
    let primary = left
        .chars()
        .map(primary_weight)
        .cmp(right.chars().map(primary_weight));
    primary.then_with(|| {
        let case = |text: &str| -> Vec<bool> {
            text.chars()
                .map(|character| character.is_ascii_uppercase())
                .collect()
        };
        case(left).cmp(&case(right))
    })
}

/// 按最终输出顺序重排。`name` 取出每项的工具名。
pub fn order_provider_visible<T>(
    tools: impl IntoIterator<Item = T>,
    name: impl Fn(&T) -> &str,
) -> Vec<T> {
    let mut reference = Vec::new();
    let mut local = Vec::new();
    let mut mcp = Vec::new();
    for tool in tools {
        let tool_name = name(&tool);
        if SORTED_PROVIDER_TOOL_NAMES.contains(&tool_name) {
            reference.push(tool);
        } else if tool_name.starts_with(MCP_TOOL_NAME_PREFIX) {
            mcp.push(tool);
        } else {
            local.push(tool);
        }
    }
    reference.sort_by(|left, right| compare_names(name(left), name(right)));
    mcp.sort_by(|left, right| compare_names(name(left), name(right)));
    reference.extend(local);
    reference.extend(mcp);
    reference
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ordered(names: &[&'static str]) -> Vec<&'static str> {
        order_provider_visible(names.iter().copied(), |name| name)
    }

    #[test]
    fn reference_names_sort_then_registration_order_then_mcp() {
        assert_eq!(
            ordered(&[
                "Write",
                "skill_local",
                "mcp__b__x",
                "Bash",
                "memory",
                "mcp__a__x",
                "Agent"
            ]),
            [
                "Agent",
                "Bash",
                "Write",
                "skill_local",
                "memory",
                "mcp__a__x",
                "mcp__b__x"
            ]
        );
    }

    #[test]
    fn mcp_names_follow_en_us_collation() {
        // 期望值取自 Node 的 localeCompare(b, "en-US")
        assert_eq!(
            ordered(&[
                "mcp__b__x",
                "mcp__a-b__x",
                "mcp__a_b__x",
                "mcp__ab__x",
                "mcp__A__x",
                "mcp__a__x",
                "mcp__a__X",
                "mcp__a1__x",
            ]),
            [
                "mcp__a__x",
                "mcp__a__X",
                "mcp__A__x",
                "mcp__a_b__x",
                "mcp__a-b__x",
                "mcp__a1__x",
                "mcp__ab__x",
                "mcp__b__x",
            ]
        );
    }

    #[test]
    fn a_shorter_prefix_sorts_first() {
        assert_eq!(compare_names("mcp__a", "mcp__a_b"), Ordering::Less);
    }
}
