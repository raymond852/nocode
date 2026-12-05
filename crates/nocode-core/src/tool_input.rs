//! 工具入参的通用规整与校验，权限之前跑。移植原版四个文件：
//!
//! - `input-normalization.ts`：runtime schema（zod）解析成功时换成解析结果。这里没有 zod，
//!   [`prepare`] 做其中和 schema 有关的部分：整数还原、补默认值、去掉多余的键。
//! - `json-schema.ts`：[`schema_issues`]，只认原版那个最小子集：oneOf、const、enum、type、
//!   字符串长度、数字范围、数组长度与 items、对象的 properties / required /
//!   `additionalProperties: false`，其余关键字一律放行。
//! - `tool-input-validation-issues.ts`：[`Issue`] 序列化的形状和键序就是模型看到的 JSON。
//! - `input-validation-model-content.ts`：[`format_error`] 和 [`project`]。

use nocode_tools::{Tool, UnknownKeys};
use serde::Serialize;
use serde_json::{Map, Value};

/// schema 嵌套超过这么多层就不再往下查：MCP server 给的 schema 不可信，不能把栈打穿。
const MAX_DEPTH: usize = 64;

/// issue 路径的一段：对象键序列化成字符串，数组下标序列化成数字。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum Segment {
    Key(String),
    Index(usize),
}

pub(crate) type Path = Vec<Segment>;

/// 字段名做路径，`None` 是对象本身。
pub(crate) fn path_of(field: Option<&str>) -> Path {
    field
        .map(|name| Segment::Key(name.to_string()))
        .into_iter()
        .collect()
}

fn child(path: &Path, segment: Segment) -> Path {
    let mut path = path.clone();
    path.push(segment);
    path
}

/// 校验问题（原版 `ToolInputValidationIssue`）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum Issue {
    InvalidType {
        expected: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        format: Option<&'static str>,
        code: &'static str,
        path: Path,
        message: String,
    },
    InvalidValue {
        code: &'static str,
        values: Vec<Value>,
        path: Path,
        message: String,
    },
    UnrecognizedKeys {
        code: &'static str,
        keys: Vec<String>,
        path: Path,
        message: String,
    },
    TooSmall {
        origin: &'static str,
        code: &'static str,
        minimum: Value,
        inclusive: bool,
        path: Path,
        message: String,
    },
    TooBig {
        origin: &'static str,
        code: &'static str,
        maximum: Value,
        inclusive: bool,
        path: Path,
        message: String,
    },
    InvalidUnion {
        code: &'static str,
        errors: Vec<Vec<Issue>>,
        path: Path,
        message: &'static str,
    },
    Custom {
        code: &'static str,
        path: Path,
        message: String,
    },
}

/// `formatReceivedType`：JS 里的类型名，缺失是 `undefined`。
pub(crate) fn received_type(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

/// JS 的数字转字符串：整数值不带小数点。
fn js_number_text(number: f64) -> String {
    format!("{number}")
}

/// 数字写进 issue：整数值序列化成整数，和 `JSON.stringify` 一样。
fn js_number(number: f64) -> Value {
    if number.fract() == 0.0 && number >= i64::MIN as f64 && number < i64::MAX as f64 {
        Value::from(number as i64)
    } else {
        serde_json::Number::from_f64(number).map_or(Value::Null, Value::Number)
    }
}

/// `String(value)`，字符串加引号（原版 `formatIssueValue`）。
fn issue_value(value: &Value) -> String {
    match value {
        Value::String(text) => format!("\"{text}\""),
        other => js_string(other),
    }
}

fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => match (number.as_i64(), number.as_u64()) {
            (Some(int), _) => int.to_string(),
            (_, Some(uint)) => uint.to_string(),
            _ => js_number_text(number.as_f64().unwrap_or_default()),
        },
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(js_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

fn size_message(label: &str, comparison: &str, origin: &str, limit: f64) -> String {
    let limit = js_number_text(limit);
    match origin {
        "string" => format!("{label}: expected string to have {comparison}{limit} characters"),
        "array" => format!("{label}: expected array to have {comparison}{limit} items"),
        _ => format!("{label}: expected {origin} to be {comparison}{limit}"),
    }
}

impl Issue {
    /// `expected` 是 `int` 时带上 `format: "safeint"`（原版 integer 遇到有限数字时这样报）。
    pub(crate) fn invalid_type(expected: &str, value: Option<&Value>, path: Path) -> Self {
        Self::InvalidType {
            expected: expected.to_string(),
            format: (expected == "int").then_some("safeint"),
            code: "invalid_type",
            path,
            message: format!(
                "Invalid input: expected {expected}, received {}",
                received_type(value)
            ),
        }
    }

    pub(crate) fn invalid_value(values: Vec<Value>, path: Path) -> Self {
        let message = match values.as_slice() {
            [only] => format!("Invalid input: expected {}", issue_value(only)),
            _ => format!(
                "Invalid option: expected one of {}",
                values.iter().map(issue_value).collect::<Vec<_>>().join("|")
            ),
        };
        Self::InvalidValue {
            code: "invalid_value",
            values,
            path,
            message,
        }
    }

    pub(crate) fn unrecognized_keys(keys: Vec<String>, path: Path) -> Self {
        let plural = if keys.len() > 1 { "s" } else { "" };
        let listed = keys
            .iter()
            .map(|key| format!("\"{key}\""))
            .collect::<Vec<_>>()
            .join(", ");
        Self::UnrecognizedKeys {
            code: "unrecognized_keys",
            message: format!("Unrecognized key{plural}: {listed}"),
            keys,
            path,
        }
    }

    pub(crate) fn too_small(
        origin: &'static str,
        minimum: f64,
        inclusive: bool,
        path: Path,
    ) -> Self {
        let comparison = if inclusive { ">=" } else { ">" };
        Self::TooSmall {
            origin,
            code: "too_small",
            minimum: js_number(minimum),
            inclusive,
            path,
            message: size_message("Too small", comparison, origin, minimum),
        }
    }

    pub(crate) fn too_big(origin: &'static str, maximum: f64, inclusive: bool, path: Path) -> Self {
        let comparison = if inclusive { "<=" } else { "<" };
        Self::TooBig {
            origin,
            code: "too_big",
            maximum: js_number(maximum),
            inclusive,
            path,
            message: size_message("Too big", comparison, origin, maximum),
        }
    }

    pub(crate) fn invalid_union(errors: Vec<Vec<Issue>>, path: Path) -> Self {
        Self::InvalidUnion {
            code: "invalid_union",
            errors,
            path,
            message: "Invalid input",
        }
    }

    pub(crate) fn custom(message: impl Into<String>, path: Path) -> Self {
        Self::Custom {
            code: "custom",
            path,
            message: message.into(),
        }
    }

    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::InvalidType { code, .. }
            | Self::InvalidValue { code, .. }
            | Self::UnrecognizedKeys { code, .. }
            | Self::TooSmall { code, .. }
            | Self::TooBig { code, .. }
            | Self::InvalidUnion { code, .. }
            | Self::Custom { code, .. } => code,
        }
    }

    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::InvalidType { path, .. }
            | Self::InvalidValue { path, .. }
            | Self::UnrecognizedKeys { path, .. }
            | Self::TooSmall { path, .. }
            | Self::TooBig { path, .. }
            | Self::InvalidUnion { path, .. }
            | Self::Custom { path, .. } => path,
        }
    }

    /// 缺字段：原版按 message 里的 `received undefined` 认。
    fn is_missing(&self) -> bool {
        matches!(self, Self::InvalidType { message, .. } if message.contains("received undefined"))
    }

    /// 格式化时会列成人话的参数类问题。
    fn is_parameter(&self) -> bool {
        matches!(
            self,
            Self::InvalidType { .. } | Self::UnrecognizedKeys { .. }
        )
    }

    /// 同一个问题在两套校验里的配对判据。
    fn pairs_with(&self, other: &Self) -> bool {
        self.code() == other.code() && self.path() == other.path()
    }

    /// runtime 没报、JSON Schema 独有的结构问题：runtime schema 可能有默认值或 preprocess，这些
    /// 问题仍要留给模型。
    fn is_structural(&self) -> bool {
        matches!(self, Self::UnrecognizedKeys { .. }) || self.is_missing()
    }

    /// runtime 独有时能否原样进投影（`canonicalizeRuntimeOnlyIssue`）。
    fn is_canonical(&self) -> bool {
        matches!(
            self,
            Self::TooSmall { .. } | Self::TooBig { .. } | Self::Custom { .. }
        )
    }
}

/// 按 schema 校验（原版 `validateJsonSchemaValue`），返回给模型的 issue；空 schema 什么都放行。
pub(crate) fn schema_issues(value: &Value, schema: &Value) -> Vec<Issue> {
    let mut issues = Vec::new();
    if let Some(schema) = schema.as_object().filter(|schema| !schema.is_empty()) {
        validate_node(Some(value), schema, &Vec::new(), &mut issues, 0);
    }
    issues
}

/// `oneOf` 只在每一项都是 schema 对象时生效。
fn schema_list(value: Option<&Value>) -> Option<Vec<&Map<String, Value>>> {
    value?.as_array()?.iter().map(Value::as_object).collect()
}

/// 原版用 `Object.is` 比较 const 和 enum：数字按数值比，对象和数组只认同一个引用，永远不相等。
fn same_value(value: &Value, expected: &Value) -> bool {
    match (value, expected) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(_) | Value::Object(_), _) => false,
        _ => value == expected,
    }
}

/// JSON 里的 `2.0` 在 JS 里就是整数。
fn is_integer(value: &Value) -> bool {
    value.as_f64().is_some_and(|number| number.fract() == 0.0)
}

fn matches_type(value: Option<&Value>, expected: &Value) -> bool {
    if let Some(types) = expected.as_array() {
        return types.iter().any(|candidate| matches_type(value, candidate));
    }
    match (expected.as_str(), value) {
        (Some("array"), Some(Value::Array(_)))
        | (Some("boolean"), Some(Value::Bool(_)))
        | (Some("null"), Some(Value::Null))
        | (Some("number"), Some(Value::Number(_)))
        | (Some("object"), Some(Value::Object(_)))
        | (Some("string"), Some(Value::String(_))) => true,
        (Some("integer"), Some(value)) => is_integer(value),
        (Some("array" | "boolean" | "integer" | "null" | "number" | "object" | "string"), _) => {
            false
        }
        _ => true,
    }
}

/// 原版 `createInvalidTypeIssue`：integer 遇到有限数字报 `int`，遇到别的报 `number`。
fn type_issue(value: Option<&Value>, schema_type: &Value, path: Path) -> Issue {
    let expected = match schema_type.as_str() {
        Some("integer") if value.is_some_and(Value::is_number) => "int".to_string(),
        Some("integer") => "number".to_string(),
        _ => js_string(schema_type),
    };
    Issue::invalid_type(&expected, value, path)
}

fn validate_node(
    value: Option<&Value>,
    schema: &Map<String, Value>,
    path: &Path,
    issues: &mut Vec<Issue>,
    depth: usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    if let Some(candidates) = schema_list(schema.get("oneOf")) {
        // 每个候选从自己的根开始算路径
        let results: Vec<Vec<Issue>> = candidates
            .into_iter()
            .map(|candidate| {
                let mut candidate_issues = Vec::new();
                validate_node(
                    value,
                    candidate,
                    &Vec::new(),
                    &mut candidate_issues,
                    depth + 1,
                );
                candidate_issues
            })
            .collect();
        if results.iter().filter(|result| result.is_empty()).count() != 1 {
            issues.push(Issue::invalid_union(results, path.clone()));
        }
        return;
    }

    let mut value_failed = false;
    if let Some(expected) = schema.get("const") {
        if !value.is_some_and(|value| same_value(value, expected)) {
            issues.push(Issue::invalid_value(vec![expected.clone()], path.clone()));
            value_failed = true;
        }
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        if !value.is_some_and(|value| options.iter().any(|option| same_value(value, option))) {
            issues.push(Issue::invalid_value(options.clone(), path.clone()));
            value_failed = true;
        }
    }
    if let Some(expected) = schema.get("type") {
        if !matches_type(value, expected) {
            // 值约束已经报过时不再报类型：provider 的 schema 常常 enum 和推出来的 type 同时有
            if !value_failed {
                issues.push(match expected.as_array() {
                    Some(types) => Issue::invalid_union(
                        types
                            .iter()
                            .map(|candidate| vec![type_issue(value, candidate, Vec::new())])
                            .collect(),
                        path.clone(),
                    ),
                    None => type_issue(value, expected, path.clone()),
                });
            }
            return;
        }
    }

    match value {
        Some(Value::String(text)) => validate_string(text, schema, path, issues),
        Some(Value::Number(number)) => {
            validate_number(number.as_f64().unwrap_or_default(), schema, path, issues)
        }
        Some(Value::Array(items)) => validate_array(items, schema, path, issues, depth),
        Some(Value::Object(object)) => validate_object(object, schema, path, issues, depth),
        _ => {}
    }
}

fn limit(schema: &Map<String, Value>, key: &str) -> Option<f64> {
    schema.get(key).and_then(Value::as_f64)
}

/// 长度按 UTF-16 码元算，和 JS 的 `length` 一样。
fn validate_string(text: &str, schema: &Map<String, Value>, path: &Path, issues: &mut Vec<Issue>) {
    let length = text.encode_utf16().count() as f64;
    if let Some(minimum) = limit(schema, "minLength").filter(|minimum| length < *minimum) {
        issues.push(Issue::too_small("string", minimum, true, path.clone()));
    }
    if let Some(maximum) = limit(schema, "maxLength").filter(|maximum| length > *maximum) {
        issues.push(Issue::too_big("string", maximum, true, path.clone()));
    }
}

fn validate_number(number: f64, schema: &Map<String, Value>, path: &Path, issues: &mut Vec<Issue>) {
    if let Some(minimum) = limit(schema, "minimum").filter(|minimum| number < *minimum) {
        issues.push(Issue::too_small("number", minimum, true, path.clone()));
    }
    if let Some(maximum) = limit(schema, "maximum").filter(|maximum| number > *maximum) {
        issues.push(Issue::too_big("number", maximum, true, path.clone()));
    }
}

/// 元素的问题排在数组自身的长度问题前面（原版 parser 的顺序）。
fn validate_array(
    items: &[Value],
    schema: &Map<String, Value>,
    path: &Path,
    issues: &mut Vec<Issue>,
    depth: usize,
) {
    let length = items.len() as f64;
    let too_few = limit(schema, "minItems")
        .filter(|minimum| length < *minimum)
        .map(|minimum| Issue::too_small("array", minimum, true, path.clone()));
    let too_many = limit(schema, "maxItems")
        .filter(|maximum| length > *maximum)
        .map(|maximum| Issue::too_big("array", maximum, true, path.clone()));
    if let Some(item_schema) = schema.get("items").and_then(Value::as_object) {
        for (index, item) in items.iter().enumerate() {
            let item_path = child(path, Segment::Index(index));
            validate_node(Some(item), item_schema, &item_path, issues, depth + 1);
        }
    }
    issues.extend(too_few);
    issues.extend(too_many);
}

/// 按 properties 的顺序出 issue：缺的必填项和已有字段的问题交错排，不能把缺字段都提到前面。
fn validate_object(
    object: &Map<String, Value>,
    schema: &Map<String, Value>,
    path: &Path,
    issues: &mut Vec<Issue>,
    depth: usize,
) {
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|keys| keys.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let empty = Map::new();
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    for (key, property) in properties {
        let property_path = child(path, Segment::Key(key.clone()));
        match object.get(key) {
            None if required.contains(&key.as_str()) => {
                issues.extend(missing_issues(property.as_object(), property_path, depth));
            }
            None => {}
            Some(value) => {
                if let Some(property) = property.as_object() {
                    validate_node(Some(value), property, &property_path, issues, depth + 1);
                }
            }
        }
    }
    for key in &required {
        if !properties.contains_key(*key) && !object.contains_key(*key) {
            let key_path = child(path, Segment::Key(key.to_string()));
            issues.push(Issue::invalid_type("unknown", None, key_path));
        }
    }
    if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
        let unexpected: Vec<String> = object
            .keys()
            .filter(|key| !properties.contains_key(*key))
            .cloned()
            .collect();
        if !unexpected.is_empty() {
            issues.push(Issue::unrecognized_keys(unexpected, path.clone()));
        }
    }
}

/// 缺的必填项按它自己的 schema 报（原版 `createMissingPropertyIssues`）：enum 报可选值，
/// 其余报类型；什么约束都没有时按 schema 的形状猜类型。
fn missing_issues(schema: Option<&Map<String, Value>>, path: Path, depth: usize) -> Vec<Issue> {
    if let Some(schema) = schema {
        let mut issues = Vec::new();
        validate_node(None, schema, &path, &mut issues, depth + 1);
        if !issues.is_empty() {
            return issues;
        }
    }
    let inferred = match schema {
        None => "unknown",
        Some(schema) => match schema.get("type").and_then(Value::as_str) {
            Some(kind) => kind,
            None if schema.get("properties").is_some_and(Value::is_object)
                || schema.get("required").is_some_and(Value::is_array) =>
            {
                "object"
            }
            None if schema.get("items").is_some_and(Value::is_object) => "array",
            None => "unknown",
        },
    };
    vec![type_issue(None, &Value::from(inferred), path)]
}

/// 原版 `formatValidationPath`：`a.b[0]`。
fn display_path(path: &Path) -> String {
    let mut text = String::new();
    for (index, segment) in path.iter().enumerate() {
        match segment {
            Segment::Index(item) => text.push_str(&format!("[{item}]")),
            Segment::Key(key) if index == 0 => text.push_str(key),
            Segment::Key(key) => {
                text.push('.');
                text.push_str(key);
            }
        }
    }
    text
}

/// 类型错误里 `received` 后面的词；原版从 message 里取，取不到是 `unknown`。
fn received_word(message: &str) -> &str {
    message
        .match_indices("received ")
        .find_map(|(at, marker)| {
            let rest = &message[at + marker.len()..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            (end > 0).then(|| &rest[..end])
        })
        .unwrap_or("unknown")
}

/// `formatToolInputValidationError`：缺参、多余参数、类型错列成人话，其余种类不进文字；
/// 一行都没有时给 issue 的 JSON。
pub(crate) fn format_error(tool: &str, issues: &[Issue]) -> String {
    let mut lines: Vec<String> = issues
        .iter()
        .filter(|issue| issue.is_missing())
        .map(|issue| {
            format!(
                "The required parameter `{}` is missing",
                display_path(issue.path())
            )
        })
        .collect();
    for issue in issues {
        if let Issue::UnrecognizedKeys { keys, .. } = issue {
            lines.extend(
                keys.iter()
                    .map(|key| format!("An unexpected parameter `{key}` was provided")),
            );
        }
    }
    for issue in issues.iter().filter(|issue| !issue.is_missing()) {
        if let Issue::InvalidType {
            expected,
            path,
            message,
            ..
        } = issue
        {
            lines.push(format!(
                "The parameter `{}` type is expected as `{expected}` but provided as `{}`",
                display_path(path),
                received_word(message)
            ));
        }
    }
    if lines.is_empty() {
        return serde_json::to_string_pretty(issues).unwrap_or_else(|_| "[]".to_string());
    }
    let noun = if lines.len() > 1 { "issues" } else { "issue" };
    format!(
        "{tool} failed due to the following {noun}:\n{}",
        lines.join("\n")
    )
}

/// 回给模型的完整错误文本。
pub(crate) fn validation_error(tool: &str, issues: &[Issue]) -> String {
    format!(
        "<tool_use_error>InputValidationError: {}</tool_use_error>",
        format_error(tool, issues)
    )
}

/// 按 schema 校验，失败时给模型的错误文本。
pub(crate) fn schema_error(tool: &str, schema: &Value, input: &Value) -> Option<String> {
    let issues = schema_issues(input, schema);
    (!issues.is_empty()).then(|| validation_error(tool, &issues))
}

/// 校验用的 schema：严格的工具在顶层补上 `additionalProperties: false`（zod 的 `.strict()`）。
pub(crate) fn effective_schema(tool: &dyn Tool) -> Value {
    let mut schema = tool.input_schema();
    if tool.unknown_keys() == UnknownKeys::Reject {
        if let Some(object) = schema.as_object_mut() {
            object.insert("additionalProperties".to_string(), Value::Bool(false));
        }
    }
    schema
}

/// 工具的通用 schema 校验。
pub(crate) fn tool_schema_error(tool: &dyn Tool, input: &Value) -> Option<String> {
    schema_error(tool.name(), &effective_schema(tool), input)
}

/// 校验之前的规整，相当于原版 runtime schema 解析成功时换成的结果：
///
/// - 整数值的浮点数还原成整数：JS 不区分 `2.0` 和 `2`，工具按整数取值时不能落空；
/// - 内置工具补上 schema 里的 `default`，嵌套的也补；
/// - strip 的工具去掉顶层多余的键。去掉后能通过校验才用：原版解析失败时校验的是原始入参。
pub(crate) fn prepare(mut input: Value, schema: &Value, unknown_keys: UnknownKeys) -> Value {
    integralize(&mut input);
    if unknown_keys == UnknownKeys::Schema {
        return input;
    }
    apply_defaults(&mut input, schema, 0);
    if unknown_keys == UnknownKeys::Strip {
        if let Some(stripped) = strip_unknown_keys(&input, schema) {
            if schema_issues(&stripped, schema).is_empty() {
                return stripped;
            }
        }
    }
    input
}

/// 按工具的设置规整。
pub(crate) fn prepare_for(tool: &dyn Tool, input: Value) -> Value {
    prepare(input, &tool.input_schema(), tool.unknown_keys())
}

fn integralize(value: &mut Value) {
    match value {
        Value::Number(number) if number.is_f64() => {
            let float = number.as_f64().unwrap_or_default();
            if float.fract() != 0.0 {
                return;
            }
            if float >= i64::MIN as f64 && float < i64::MAX as f64 {
                *value = Value::from(float as i64);
            } else if float > 0.0 && float < u64::MAX as f64 {
                *value = Value::from(float as u64);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(integralize),
        Value::Object(object) => object.values_mut().for_each(integralize),
        _ => {}
    }
}

fn apply_defaults(value: &mut Value, schema: &Value, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    match value {
        Value::Object(object) => {
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                return;
            };
            for (key, property) in properties {
                match object.get_mut(key) {
                    Some(field) => apply_defaults(field, property, depth + 1),
                    None => {
                        if let Some(default) = property.get("default") {
                            object.insert(key.clone(), default.clone());
                        }
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items") {
                for item in items {
                    apply_defaults(item, item_schema, depth + 1);
                }
            }
        }
        _ => {}
    }
}

/// 去掉 properties 里没有的顶层键；没有可去的，或 schema 明说允许多余的键时返回 None。
fn strip_unknown_keys(input: &Value, schema: &Value) -> Option<Value> {
    let properties = schema.get("properties")?.as_object()?;
    if schema
        .get("additionalProperties")
        .is_some_and(|extra| extra != &Value::Bool(false))
    {
        return None;
    }
    let object = input.as_object()?;
    if object.keys().all(|key| properties.contains_key(key)) {
        return None;
    }
    Some(Value::Object(
        object
            .iter()
            .filter(|(key, _)| properties.contains_key(*key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    ))
}

fn push_unique(issues: &mut Vec<Issue>, issue: &Issue) {
    if !issues.contains(issue) {
        issues.push(issue.clone());
    }
}

/// `projectInitialModelValidationIssues`，给带 runtime 校验的工具（Cron 的 zod 模拟）用：
/// runtime issue 判断问题是否真实存在，JSON issue 提供字段结构。参数类问题用 JSON 的顺序；
/// 其余按 runtime 的顺序，能配对的换成 JSON 的形状。
pub(crate) fn project(json_issues: Vec<Issue>, runtime_issues: &[Issue]) -> Vec<Issue> {
    let mut matched: Vec<Option<usize>> = vec![None; runtime_issues.len()];
    let mut projection = Vec::new();
    for (index, issue) in json_issues.iter().enumerate() {
        let pair = runtime_issues
            .iter()
            .enumerate()
            .find(|(candidate, runtime)| matched[*candidate].is_none() && runtime.pairs_with(issue))
            .map(|(candidate, _)| candidate);
        match pair {
            Some(candidate) => matched[candidate] = Some(index),
            None if !issue.is_structural() => continue,
            None => {}
        }
        push_unique(&mut projection, issue);
    }
    if projection.iter().any(Issue::is_parameter) {
        return projection;
    }

    let mut fallback = Vec::new();
    for (index, issue) in runtime_issues.iter().enumerate() {
        match matched[index] {
            Some(json_index) => push_unique(&mut fallback, &json_issues[json_index]),
            None if issue.is_canonical() => push_unique(&mut fallback, issue),
            None => {}
        }
    }
    if fallback.is_empty() {
        json_issues
    } else {
        fallback
    }
}

#[cfg(test)]
mod tests;
