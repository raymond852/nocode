//! Cron 工具的入参校验。模型看到的错误文本也是工具契约，这里移植原版的三步：
//!
//! 1. `input-normalization.ts`：字符串入参按 JSON 解析，runtime schema 通过时换成解析结果。
//! 2. `json-schema.ts` + `input-validation-model-content.ts`：权限之前按 JSON Schema 校验，失败时
//!    把两套 issue 投影成给模型的文本。JSON Schema 通过就放行，哪怕 runtime schema 不过。
//! 3. zod 3 的 `.parse`：handler 里的最后一道，错误就是 ZodError 的 JSON。
//!
//! 字段只有几种形状，按 [`FieldKind`] 建表。第 2 步的 JSON Schema 校验和投影用通用的
//! [`tool_input`]，这里只模拟 zod 的那一层。

use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::automation::cron::js_trim;
use crate::tool_input::{self, path_of, Issue, Path};

const INTERVAL_UNITS: [&str; 6] = ["minute", "hourly", "daily", "weekly", "monthly", "yearly"];
const INTERVAL_MIN: i64 = 1;
const INTERVAL_MAX: i64 = 200;

/// 字段形状，注释是对应的 zod 定义。
#[derive(Debug, Clone, Copy)]
pub(super) enum FieldKind {
    /// `z.string().trim().min(1)`。必填字段都是它。
    Text { required: bool },
    /// `z.boolean()`
    Boolean,
    /// `z.number().int().positive()`
    PositiveInt,
    /// `z.number().int().positive().max(max).nullable()`，JSON Schema 是 `oneOf`。
    NullablePositiveInt { max: Option<i64> },
    /// `z.enum([...])`
    IntervalUnit,
    /// `z.number().int().min(1).max(200)`
    Interval,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Field {
    pub name: &'static str,
    pub kind: FieldKind,
    pub description: &'static str,
}

/// 没过的 refinement。`path` 缺省时落在对象本身。
#[derive(Debug, Clone, Copy)]
pub(super) struct Violation {
    pub path: Option<&'static str>,
    pub message: &'static str,
}

/// 一个工具的入参契约。
pub(super) struct InputContract {
    pub tool: &'static str,
    pub description: &'static str,
    pub fields: &'static [Field],
    pub refine: fn(&Map<String, Value>) -> Vec<Violation>,
}

/// zod 3 的 issue，键序来自 `addIssueToContext`。
#[derive(Serialize)]
#[serde(untagged)]
enum ZodIssue<'a> {
    TooSmall {
        code: &'static str,
        minimum: &'a Value,
        #[serde(rename = "type")]
        kind: &'static str,
        inclusive: bool,
        exact: bool,
        message: String,
        path: &'a Path,
    },
    Custom {
        code: &'static str,
        message: &'a str,
        path: &'a Path,
    },
}

/// handler 里能出现的问题换成 zod 3 的形状；JSON Schema 先拦下了其余问题，到不了 handler。
fn zod_issue(issue: &Issue) -> Option<ZodIssue<'_>> {
    match issue {
        Issue::TooSmall {
            origin,
            minimum,
            inclusive,
            path,
            ..
        } => {
            let message = match (*origin, *inclusive) {
                ("string", _) => format!("String must contain at least {minimum} character(s)"),
                (_, true) => format!("Number must be greater than or equal to {minimum}"),
                (_, false) => format!("Number must be greater than {minimum}"),
            };
            Some(ZodIssue::TooSmall {
                code: "too_small",
                minimum,
                kind: origin,
                inclusive: *inclusive,
                exact: false,
                message,
                path,
            })
        }
        Issue::Custom { path, message, .. } => Some(ZodIssue::Custom {
            code: "custom",
            message,
            path,
        }),
        _ => None,
    }
}

fn wrong_type(expected: &str, value: &Value, field: Option<&str>) -> Issue {
    Issue::invalid_type(expected, Some(value), path_of(field))
}

fn missing(field: &str) -> Issue {
    Issue::invalid_type("string", None, path_of(Some(field)))
}

fn invalid_unit(field: Option<&str>) -> Issue {
    Issue::invalid_value(INTERVAL_UNITS.map(Value::from).to_vec(), path_of(field))
}

fn too_small(origin: &'static str, minimum: i64, inclusive: bool, field: Option<&str>) -> Issue {
    Issue::too_small(origin, minimum as f64, inclusive, path_of(field))
}

fn too_big(maximum: i64, field: Option<&str>) -> Issue {
    Issue::too_big("number", maximum as f64, true, path_of(field))
}

/// zod 的数字检查：类型不对才中止，返回是否中止。`int` 没过只是 dirty，后面的检查和 refinement
/// 照跑。
fn parse_number(
    value: &Value,
    minimum: i64,
    inclusive: bool,
    maximum: Option<i64>,
    field: Option<&'static str>,
    issues: &mut Vec<Issue>,
) -> bool {
    let Some(number) = value.as_f64() else {
        issues.push(wrong_type("number", value, field));
        return true;
    };
    if number.fract() != 0.0 {
        issues.push(wrong_type("int", value, field));
    }
    let lower = minimum as f64;
    if number < lower || (!inclusive && number == lower) {
        issues.push(too_small("number", minimum, inclusive, field));
    }
    if let Some(maximum) = maximum.filter(|maximum| number > *maximum as f64) {
        issues.push(too_big(maximum, field));
    }
    false
}

impl FieldKind {
    fn is_required(self) -> bool {
        matches!(self, Self::Text { required: true })
    }

    fn is_integer(self) -> bool {
        matches!(
            self,
            Self::PositiveInt | Self::NullablePositiveInt { .. } | Self::Interval
        )
    }

    fn json_schema(self) -> Value {
        match self {
            Self::Text { .. } => json!({"type": "string", "minLength": 1}),
            Self::Boolean => json!({"type": "boolean"}),
            Self::PositiveInt => json!({"type": "integer", "exclusiveMinimum": 0}),
            Self::NullablePositiveInt { max } => {
                let mut integer = json!({"type": "integer", "exclusiveMinimum": 0});
                if let Some(max) = max {
                    integer["maximum"] = json!(max);
                }
                json!({"oneOf": [integer, {"type": "null"}]})
            }
            Self::IntervalUnit => json!({"type": "string", "enum": INTERVAL_UNITS}),
            Self::Interval => {
                json!({"type": "integer", "minimum": INTERVAL_MIN, "maximum": INTERVAL_MAX})
            }
        }
    }

    /// zod 这一层，返回是否中止（中止后 refinement 不再运行）。
    fn parse(self, value: &Value, field: Option<&'static str>, issues: &mut Vec<Issue>) -> bool {
        match self {
            Self::Text { .. } => match value.as_str() {
                None => {
                    issues.push(wrong_type("string", value, field));
                    true
                }
                Some(text) => {
                    if js_trim(text).is_empty() {
                        issues.push(too_small("string", 1, true, field));
                    }
                    false
                }
            },
            Self::Boolean => {
                let invalid = !value.is_boolean();
                if invalid {
                    issues.push(wrong_type("boolean", value, field));
                }
                invalid
            }
            Self::PositiveInt => parse_number(value, 0, false, None, field, issues),
            Self::NullablePositiveInt { .. } if value.is_null() => false,
            Self::NullablePositiveInt { max } => parse_number(value, 0, false, max, field, issues),
            Self::IntervalUnit => match value.as_str() {
                None => {
                    issues.push(wrong_type("string", value, field));
                    true
                }
                Some(unit) => {
                    let invalid = !INTERVAL_UNITS.contains(&unit);
                    if invalid {
                        issues.push(invalid_unit(field));
                    }
                    invalid
                }
            },
            Self::Interval => {
                parse_number(value, INTERVAL_MIN, true, Some(INTERVAL_MAX), field, issues)
            }
        }
    }
}

impl InputContract {
    pub(super) fn json_schema(&self) -> Value {
        let mut properties = Map::new();
        for field in self.fields {
            let mut schema = field.kind.json_schema();
            schema["description"] = json!(field.description);
            properties.insert(field.name.to_string(), schema);
        }
        let required: Vec<&str> = self
            .fields
            .iter()
            .filter(|field| field.kind.is_required())
            .map(|field| field.name)
            .collect();
        let mut schema = json!({
            "type": "object",
            "properties": properties,
            "additionalProperties": false,
        });
        if !required.is_empty() {
            schema["required"] = json!(required);
        }
        schema
    }

    fn unexpected_keys(&self, input: &Map<String, Value>) -> Vec<String> {
        input
            .keys()
            .filter(|key| !self.fields.iter().any(|field| field.name == *key))
            .cloned()
            .collect()
    }

    fn runtime_issues(&self, input: &Value) -> Vec<Issue> {
        let Some(object) = input.as_object() else {
            return vec![wrong_type("object", input, None)];
        };
        let mut issues = Vec::new();
        let mut aborted = false;
        for field in self.fields {
            match object.get(field.name) {
                Some(value) => aborted |= field.kind.parse(value, Some(field.name), &mut issues),
                None if field.kind.is_required() => {
                    issues.push(missing(field.name));
                    aborted = true;
                }
                None => {}
            }
        }
        let unexpected = self.unexpected_keys(object);
        if !unexpected.is_empty() {
            issues.push(Issue::unrecognized_keys(unexpected, Vec::new()));
        }
        if !aborted {
            issues.extend(
                (self.refine)(object)
                    .into_iter()
                    .map(|violation| Issue::custom(violation.message, path_of(violation.path))),
            );
        }
        issues
    }

    /// 校验之前的规整。JSON 里 `2.0` 也是整数，无条件还原；字符串只有 runtime schema 通过才换成
    /// trim 后的值，不通过时保留原文给后面报错。
    pub(super) fn normalize(&self, input: Value) -> Value {
        let mut input = match input {
            Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
            other => other,
        };
        let parsed = self.runtime_issues(&input).is_empty();
        let Some(object) = input.as_object_mut() else {
            return input;
        };
        for field in self.fields {
            let Some(slot) = object.get_mut(field.name) else {
                continue;
            };
            if field.kind.is_integer() {
                if let Some(number) = slot.as_f64().filter(|number| number.fract() == 0.0) {
                    if !slot.is_i64() {
                        *slot = json!(number as i64);
                    }
                }
            } else if parsed {
                if let Some(text) = slot.as_str().map(js_trim) {
                    *slot = json!(text);
                }
            }
        }
        input
    }

    /// 第二步：权限之前的 JSON Schema 校验，返回给模型的完整错误。
    pub(super) fn schema_error(&self, input: &Value) -> Option<String> {
        let issues = tool_input::schema_issues(input, &self.json_schema());
        if issues.is_empty() {
            return None;
        }
        let issues = tool_input::project(issues, &self.runtime_issues(input));
        Some(tool_input::validation_error(self.tool, &issues))
    }

    /// 第三步：handler 里的 `.parse`，返回 ZodError 的文本。
    pub(super) fn parse_error(&self, input: &Value) -> Option<String> {
        let issues = self.runtime_issues(input);
        if issues.is_empty() {
            return None;
        }
        let issues: Vec<ZodIssue<'_>> = issues.iter().filter_map(zod_issue).collect();
        Some(serde_json::to_string_pretty(&issues).unwrap_or_else(|_| "[]".to_string()))
    }
}
