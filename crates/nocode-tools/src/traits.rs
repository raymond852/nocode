//! 工具 trait 与权限级别。

use async_trait::async_trait;
use serde_json::Value;

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};

/// 权限级别：权限引擎（nocode-core）据此决定是否需要用户确认。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionKind {
    /// 只读，免确认。
    ReadOnly,
    /// 写文件，需确认。
    Write,
    /// 执行命令 / 访问网络，需确认。
    Execute,
}

/// 工具声明的风险提示。MCP server 的 `readOnlyHint` / `destructiveHint` 走这里，
/// 权限引擎据此决定 plan 模式是否放行以及风险等级。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolHints {
    pub read_only: bool,
    pub destructive: bool,
}

/// 延迟加载工具的目录项（ToolSearch 的搜索对象，原版 `ToolSearchCandidate`）。
/// MCP 工具默认进目录；`alwaysLoad` 的工具不进，直接常驻请求。
#[derive(Debug, Clone, PartialEq)]
pub struct DeferredToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// MCP 的 server / 原始工具名；内置工具为空。
    pub server: Option<String>,
    pub tool: Option<String>,
    pub search_hint: Option<String>,
    pub always_load: bool,
}

/// 入参里 schema 没声明的键怎么处理（原版 runtime schema 的 zod 对象模式）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UnknownKeys {
    /// zod 默认的 strip：去掉顶层多余的键再校验。
    #[default]
    Strip,
    /// zod 的 `.strict()`：多余的键报给模型。
    Reject,
    /// schema 就是全部契约，按它自己的 `additionalProperties` 来，也不补默认值：
    /// MCP 工具的原始 schema、ExitPlanMode 的 `.catchall`。
    Schema,
}

/// 目录按模型裁剪时看的能力事实：Read 的 `pages` 字段与 PDF 分支（原 `resolveModelContract`）、
/// WebSearch 是否可见（原 `shouldExposeWebSearch`）。未知模型按都不支持处理。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelCapabilities {
    pub supports_image: bool,
    pub supports_pdf: bool,
    pub supports_native_web_search: bool,
}

#[async_trait]
pub trait Tool: Send + Sync {
    /// 注册名（MCP 适配器等动态命名）。
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema（object）。
    fn input_schema(&self) -> Value;
    fn permission(&self) -> PermissionKind;

    /// 针对具体入参的权限级别（如只读 bash 命令免确认）；默认即工具的静态级别。
    fn permission_for(&self, _input: &Value) -> PermissionKind {
        self.permission()
    }

    /// 带运行上下文的权限级别。Bash 判定 git 只读要看工作目录的仓库是否可信；其它工具
    /// 与 [`Tool::permission_for`] 相同。
    fn permission_in_context(&self, input: &Value, _ctx: &ToolContext) -> PermissionKind {
        self.permission_for(input)
    }

    /// 工具声明的风险提示；内置工具没有额外提示。
    fn hints(&self) -> ToolHints {
        ToolHints::default()
    }

    /// 单次执行的墙钟预算。`None` 表示由工具自己控制（Bash / MCP 有内部超时）。
    fn timeout(&self) -> Option<std::time::Duration> {
        None
    }

    /// 是否可与同批其它并发安全调用并行执行；默认只读即并发安全。
    fn concurrency_safe(&self, input: &Value) -> bool {
        self.permission_for(input) == PermissionKind::ReadOnly
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome;

    /// 兼容别名（如 `KillShell` → TaskStop）。查找时规范名优先于别名。
    fn aliases(&self) -> &[&str] {
        &[]
    }

    /// 本工具的结果预算；默认 100000 字节按头部截断。
    fn result_budget(&self) -> ResultBudget {
        ResultBudget::default()
    }

    /// 校验之前的入参规整：模型常把布尔、数字写成字符串，这里按工具语义还原，
    /// 否则顶层类型校验会把这类可恢复的调用直接打回。
    fn normalize_input(&self, input: Value) -> Value {
        input
    }

    /// 多余的键怎么处理；通用规整和 schema 校验都按它来。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Strip
    }

    /// 工具自带的入参校验，`Some` 时代替通用 schema 校验，是回给模型的完整错误文本。
    /// 要在 schema 之外再查什么，自己先跑一遍通用校验。
    fn validate_input(&self, _input: &Value) -> Option<String> {
        None
    }

    /// 本轮是否进模型请求的工具清单。这只是可见性约束，模型幻觉出来的调用仍会到 `execute`。
    fn available_in_turn(&self, _ctx: &ToolContext) -> bool {
        true
    }

    /// 延迟加载目录项：有值表示工具常驻注册表、但不默认进请求，模型要先通过
    /// ToolSearch 发现。`None` 是普通工具。
    fn deferred_spec(&self) -> Option<&DeferredToolSpec> {
        None
    }

    /// 入参摘要（协议通知 / 日志用，避免大文件内容刷屏）。
    fn summarize_input(&self, input: &Value) -> String {
        let mut parts = Vec::new();
        if let Some(obj) = input.as_object() {
            for (k, v) in obj {
                let rendered = match v.as_str() {
                    Some(s) => {
                        let mut s = s.to_string();
                        if s.chars().count() > 80 {
                            let head: String = s.chars().take(80).collect();
                            s = format!("{head}…");
                        }
                        s.replace('\n', "\\n")
                    }
                    None => v.to_string(),
                };
                parts.push(format!("{k}={rendered}"));
            }
        }
        parts.join(", ")
    }
}

/// 把字段里的语义布尔（`true/1/yes/y/on`、`false/0/no/n/off`、数字 1/0）还原成 JSON 布尔。
/// 无法识别的值保持原样，交给校验层报错。
pub fn normalize_semantic_bool(input: &mut Value, key: &str) {
    let Some(slot) = input.get_mut(key) else {
        return;
    };
    if let Some(parsed) = parse_semantic_bool(slot) {
        *slot = Value::Bool(parsed);
    }
}

pub fn parse_semantic_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => match n.as_f64() {
            Some(v) if v == 1.0 => Some(true),
            Some(v) if v == 0.0 => Some(false),
            _ => None,
        },
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "y" | "on" => Some(true),
            "false" | "0" | "no" | "n" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// 把字段里的数字字符串还原成 JSON 数字；空串与非数字保持原样。
pub fn normalize_semantic_number(input: &mut Value, key: &str) {
    let Some(slot) = input.get_mut(key) else {
        return;
    };
    let Some(text) = slot.as_str() else {
        return;
    };
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if let Ok(parsed) = text.parse::<u64>() {
        *slot = Value::from(parsed);
    } else if let Ok(parsed) = text.parse::<i64>() {
        *slot = Value::from(parsed);
    } else if let Ok(parsed) = text.parse::<f64>() {
        if let Some(number) = serde_json::Number::from_f64(parsed) {
            *slot = Value::Number(number);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn semantic_booleans_cover_the_original_spellings() {
        for raw in [
            json!("true"),
            json!("YES"),
            json!("y"),
            json!("on"),
            json!(1),
            json!("1"),
        ] {
            assert_eq!(parse_semantic_bool(&raw), Some(true), "{raw}");
        }
        for raw in [
            json!("false"),
            json!("No"),
            json!("n"),
            json!("off"),
            json!(0),
            json!("0"),
        ] {
            assert_eq!(parse_semantic_bool(&raw), Some(false), "{raw}");
        }
        assert_eq!(parse_semantic_bool(&json!("maybe")), None);
    }

    #[test]
    fn numeric_strings_become_numbers_and_garbage_stays() {
        let mut input = json!({"timeout": "120000", "limit": "abc", "offset": ""});
        normalize_semantic_number(&mut input, "timeout");
        normalize_semantic_number(&mut input, "limit");
        normalize_semantic_number(&mut input, "offset");
        assert_eq!(
            input,
            json!({"timeout": 120000, "limit": "abc", "offset": ""})
        );
    }
}
