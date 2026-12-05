use async_trait::async_trait;
use nocode_tools::ask_user::AskUserQuestionTool;
use nocode_tools::{PermissionKind, Tool, ToolContext, ToolOutcome, UnknownKeys};
use serde_json::{json, Value};

use super::*;

fn issues(value: Value, schema: Value) -> Value {
    serde_json::to_value(schema_issues(&value, &schema)).unwrap()
}

/// 只有 schema 和多余键处理方式的工具。
struct SchemaTool {
    schema: Value,
    unknown_keys: UnknownKeys,
}

#[async_trait]
impl Tool for SchemaTool {
    fn name(&self) -> &str {
        "SchemaTool"
    }
    fn description(&self) -> &str {
        ""
    }
    fn input_schema(&self) -> Value {
        self.schema.clone()
    }
    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }
    fn unknown_keys(&self) -> UnknownKeys {
        self.unknown_keys
    }
    async fn execute(&self, _input: &Value, _ctx: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok("")
    }
}

fn tool(schema: Value, unknown_keys: UnknownKeys) -> SchemaTool {
    SchemaTool {
        schema,
        unknown_keys,
    }
}

/// 原版 json-schema.test.ts「validates object properties, required fields, and additionalProperties」。
#[test]
fn objects_report_values_missing_fields_and_extra_keys_in_order() {
    let schema = json!({
        "type": "object",
        "properties": {
            "status": {"enum": ["ok", "failed"]},
            "count": {"type": "integer", "minimum": 0},
        },
        "required": ["status", "count"],
        "additionalProperties": false,
    });
    assert!(schema_issues(&json!({"status": "ok", "count": 2}), &schema).is_empty());
    assert_eq!(
        issues(json!({"status": "maybe", "extra": true}), schema),
        json!([
            {
                "code": "invalid_value",
                "values": ["ok", "failed"],
                "path": ["status"],
                "message": "Invalid option: expected one of \"ok\"|\"failed\"",
            },
            {
                "expected": "number",
                "code": "invalid_type",
                "path": ["count"],
                "message": "Invalid input: expected number, received undefined",
            },
            {
                "code": "unrecognized_keys",
                "keys": ["extra"],
                "path": [],
                "message": "Unrecognized key: \"extra\"",
            },
        ])
    );
}

/// 原版「validates oneOf variants and array item schemas」：候选的路径从它自己的根算。
#[test]
fn one_of_needs_exactly_one_match_and_items_carry_their_index() {
    let schema = json!({
        "oneOf": [
            {"type": "string"},
            {
                "type": "object",
                "properties": {"values": {"type": "array", "items": {"type": "integer"}}},
                "required": ["values"],
                "additionalProperties": false,
            },
        ],
    });
    assert!(schema_issues(&json!("plain"), &schema).is_empty());
    assert!(schema_issues(&json!({"values": [1, 2, 3]}), &schema).is_empty());
    assert_eq!(
        issues(json!({"values": [1, "bad"]}), schema),
        json!([{
            "code": "invalid_union",
            "errors": [
                [{
                    "expected": "string",
                    "code": "invalid_type",
                    "path": [],
                    "message": "Invalid input: expected string, received object",
                }],
                [{
                    "expected": "number",
                    "code": "invalid_type",
                    "path": ["values", 1],
                    "message": "Invalid input: expected number, received string",
                }],
            ],
            "path": [],
            "message": "Invalid input",
        }])
    );
}

/// 原版「emits source-compatible integer and multi-type issues」。
#[test]
fn integer_and_multi_type_issues_match_the_original() {
    assert_eq!(
        issues(json!(1.5), json!({"type": "integer"})),
        json!([{
            "expected": "int",
            "format": "safeint",
            "code": "invalid_type",
            "path": [],
            "message": "Invalid input: expected int, received number",
        }])
    );
    assert_eq!(
        issues(json!(true), json!({"type": ["string", "number"]})),
        json!([{
            "code": "invalid_union",
            "errors": [
                [{
                    "expected": "string",
                    "code": "invalid_type",
                    "path": [],
                    "message": "Invalid input: expected string, received boolean",
                }],
                [{
                    "expected": "number",
                    "code": "invalid_type",
                    "path": [],
                    "message": "Invalid input: expected number, received boolean",
                }],
            ],
            "path": [],
            "message": "Invalid input",
        }])
    );
    // JS 里 2.0 就是整数
    assert!(schema_issues(&json!(2.0), &json!({"type": "integer"})).is_empty());
}

/// 原版「does not duplicate type issues after enum or const value constraints fail」。
#[test]
fn value_constraints_suppress_the_type_issue() {
    let schema = json!({
        "type": "object",
        "properties": {
            "mode": {"type": "string", "enum": ["fast", "safe"]},
            "literal": {"type": "string", "const": "fixed"},
        },
        "required": ["mode", "literal"],
        "additionalProperties": false,
    });
    assert_eq!(
        issues(json!({"mode": 7}), schema),
        json!([
            {
                "code": "invalid_value",
                "values": ["fast", "safe"],
                "path": ["mode"],
                "message": "Invalid option: expected one of \"fast\"|\"safe\"",
            },
            {
                "code": "invalid_value",
                "values": ["fixed"],
                "path": ["literal"],
                "message": "Invalid input: expected \"fixed\"",
            },
        ])
    );
}

/// 原版「emits source-compatible upper-bound issues for every supported value origin」。
#[test]
fn upper_bounds_name_their_origin() {
    let schema = json!({
        "type": "object",
        "properties": {
            "count": {"type": "number", "maximum": 2},
            "label": {"type": "string", "maxLength": 3},
            "values": {"type": "array", "maxItems": 1},
        },
        "required": ["count", "label", "values"],
        "additionalProperties": false,
    });
    assert_eq!(
        issues(
            json!({"count": 3, "label": "long", "values": [1, 2]}),
            schema
        ),
        json!([
            {
                "origin": "number",
                "code": "too_big",
                "maximum": 2,
                "inclusive": true,
                "path": ["count"],
                "message": "Too big: expected number to be <=2",
            },
            {
                "origin": "string",
                "code": "too_big",
                "maximum": 3,
                "inclusive": true,
                "path": ["label"],
                "message": "Too big: expected string to have <=3 characters",
            },
            {
                "origin": "array",
                "code": "too_big",
                "maximum": 1,
                "inclusive": true,
                "path": ["values"],
                "message": "Too big: expected array to have <=1 items",
            },
        ])
    );
}

#[test]
fn string_lengths_count_utf16_units() {
    let schema = json!({"type": "string", "minLength": 2, "maxLength": 2});
    assert!(schema_issues(&json!("😀"), &schema).is_empty());
    assert_eq!(
        issues(json!("😀a"), schema)[0]["message"],
        "Too big: expected string to have <=2 characters"
    );
}

/// 原版 tool-input-validation-error.test.ts「formats missing, unexpected, and wrong-type issues
/// in the required order」。
#[test]
fn parameter_issues_are_listed_missing_then_unexpected_then_types() {
    let schema = json!({
        "additionalProperties": false,
        "properties": {
            "missingValue": {"type": "string"},
            "otherMissing": {"type": "boolean"},
            "items": {
                "items": {
                    "additionalProperties": false,
                    "properties": {"count": {"type": "integer"}},
                    "required": ["count"],
                    "type": "object",
                },
                "type": "array",
            },
        },
        "required": ["missingValue", "otherMissing", "items"],
        "type": "object",
    });
    let input = json!({
        "extraOne": true,
        "extraTwo": false,
        "items": [{"count": "bad", "nestedExtra": true}],
    });
    assert_eq!(
        format_error("ValidationTool", &schema_issues(&input, &schema)),
        [
            "ValidationTool failed due to the following issues:",
            "The required parameter `missingValue` is missing",
            "The required parameter `otherMissing` is missing",
            "An unexpected parameter `nestedExtra` was provided",
            "An unexpected parameter `extraOne` was provided",
            "An unexpected parameter `extraTwo` was provided",
            "The parameter `items[0].count` type is expected as `number` but provided as `string`",
        ]
        .join("\n")
    );
}

/// 原版「uses empty paths and unknown when the received type cannot be extracted」。
#[test]
fn unreadable_types_format_as_unknown_at_the_root() {
    let issue = Issue::InvalidType {
        expected: "string".to_string(),
        format: None,
        code: "invalid_type",
        path: Vec::new(),
        message: "custom type mismatch".to_string(),
    };
    assert_eq!(
        format_error("RootTool", &[issue]),
        "RootTool failed due to the following issue:\nThe parameter `` type is expected as `string` but provided as `unknown`"
    );
}

/// 原版「omits unrecognized issue kinds when a recognized issue exists」。
#[test]
fn other_issue_kinds_drop_out_when_a_parameter_issue_exists() {
    let issues = [
        Issue::invalid_value(vec![json!("fast"), json!("safe")], path_of(Some("mode"))),
        Issue::invalid_type("string", None, path_of(Some("name"))),
    ];
    assert_eq!(
        format_error("MixedTool", &issues),
        "MixedTool failed due to the following issue:\nThe required parameter `name` is missing"
    );
}

/// 原版「preserves schema property order across present constraints and missing enums」：没有参数类
/// 问题时给 issue 的 JSON，数组下标是数字。
#[test]
fn constraint_only_issues_fall_back_to_json_in_property_order() {
    let schema = json!({
        "additionalProperties": false,
        "properties": {
            "todos": {
                "items": {
                    "additionalProperties": false,
                    "properties": {
                        "content": {"type": "string", "minLength": 1},
                        "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
                        "priority": {"type": "string", "enum": ["high", "medium", "low"]},
                    },
                    "required": ["content", "status", "priority"],
                    "type": "object",
                },
                "type": "array",
            },
        },
        "required": ["todos"],
        "type": "object",
    });
    let input = json!({"todos": [{"content": "", "priority": "high"}]});
    assert_eq!(
        format_error("TodoWrite", &schema_issues(&input, &schema)),
        r#"[
  {
    "origin": "string",
    "code": "too_small",
    "minimum": 1,
    "inclusive": true,
    "path": [
      "todos",
      0,
      "content"
    ],
    "message": "Too small: expected string to have >=1 characters"
  },
  {
    "code": "invalid_value",
    "values": [
      "pending",
      "in_progress",
      "completed"
    ],
    "path": [
      "todos",
      0,
      "status"
    ],
    "message": "Invalid option: expected one of \"pending\"|\"in_progress\"|\"completed\""
  }
]"#
    );
}

fn valid_question(index: usize) -> Value {
    json!({
        "question": format!("Question {index}?"),
        "header": format!("Q{index}"),
        "options": [
            {"label": "A", "description": "first"},
            {"label": "B", "description": "second"},
        ],
        "multiSelect": false,
    })
}

fn ask_user_error(input: Value) -> String {
    let input = prepare_for(&AskUserQuestionTool, input);
    tool_schema_error(&AskUserQuestionTool, &input).expect("invalid input")
}

/// 原版「does not report a defaulted field when another AskUserQuestion constraint fails」：
/// 缺的 `multiSelect` 先补上默认值。
#[test]
fn defaulted_fields_are_not_reported_missing() {
    let error = ask_user_error(json!({
        "questions": [{"header": "Choice", "options": [], "question": "Which option?"}],
    }));
    assert!(error.contains("\"code\": \"too_small\""), "{error}");
    assert!(
        error.contains("\"path\": [\n      \"questions\",\n      0,\n      \"options\"\n    ]"),
        "{error}"
    );
    assert!(!error.contains("multiSelect"), "{error}");
}

/// 原版「places nested item constraints before outer array constraints」。
#[test]
fn item_issues_come_before_the_array_bounds() {
    let mut questions: Vec<Value> = (0..5).map(valid_question).collect();
    questions[0]["options"] = json!([]);
    let error = ask_user_error(json!({"questions": questions}));
    let nested = error
        .find("\"path\": [\n      \"questions\",\n      0,\n      \"options\"\n    ]")
        .expect("nested issue");
    let outer = error
        .find("\"path\": [\n      \"questions\"\n    ]")
        .expect("outer issue");
    assert!(outer > nested, "{error}");
}

/// 原版 tool-input-normalization.test.ts「applies runtime schema defaults before hooks and handlers」。
#[test]
fn defaults_and_integral_numbers_are_restored() {
    let schema = json!({
        "type": "object",
        "properties": {
            "flag": {"type": "boolean", "default": false},
            "count": {"type": "integer"},
            "items": {"type": "array", "items": {"type": "object", "properties": {"on": {"default": true}}}},
        },
        "additionalProperties": false,
    });
    let prepared = prepare(
        json!({"count": 2.0, "items": [{}, {"on": false}], "ratio": 1.5}),
        &schema,
        UnknownKeys::Reject,
    );
    assert_eq!(
        prepared,
        json!({"count": 2, "items": [{"on": true}, {"on": false}], "ratio": 1.5, "flag": false})
    );
    assert!(prepared["count"].is_i64());
}

#[test]
fn strip_drops_extra_keys_only_when_the_rest_is_valid() {
    let schema = json!({
        "type": "object",
        "properties": {"path": {"type": "string"}},
        "required": ["path"],
        "additionalProperties": false,
    });
    let strip = tool(schema.clone(), UnknownKeys::Strip);
    let prepared = prepare_for(&strip, json!({"path": "a", "noise": 1}));
    assert_eq!(prepared, json!({"path": "a"}));
    assert_eq!(tool_schema_error(&strip, &prepared), None);
    // 去掉后还是不过：原样校验，多余的键也一起报
    let broken = prepare_for(&strip, json!({"path": 1, "noise": 1}));
    assert_eq!(broken, json!({"path": 1, "noise": 1}));
    assert_eq!(
        tool_schema_error(&strip, &broken).unwrap(),
        "<tool_use_error>InputValidationError: SchemaTool failed due to the following issues:\nAn unexpected parameter `noise` was provided\nThe parameter `path` type is expected as `string` but provided as `number`</tool_use_error>"
    );
}

#[test]
fn reject_reports_extra_keys_even_without_additional_properties() {
    let reject = tool(
        json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        UnknownKeys::Reject,
    );
    let prepared = prepare_for(&reject, json!({"path": "a", "noise": 1}));
    assert_eq!(prepared, json!({"path": "a", "noise": 1}));
    assert_eq!(
        tool_schema_error(&reject, &prepared).unwrap(),
        "<tool_use_error>InputValidationError: SchemaTool failed due to the following issue:\nAn unexpected parameter `noise` was provided</tool_use_error>"
    );
}

/// MCP 的原始 schema：不补默认值、不去多余的键，`additionalProperties` 按 schema 自己的来。
#[test]
fn raw_schemas_are_taken_as_written() {
    let open = tool(
        json!({
            "type": "object",
            "properties": {
                "limit": {"type": "integer", "default": 10},
                "count": {"type": "integer"},
            },
        }),
        UnknownKeys::Schema,
    );
    let prepared = prepare_for(&open, json!({"extra": true, "count": 3.0}));
    assert_eq!(prepared, json!({"extra": true, "count": 3}));
    assert_eq!(tool_schema_error(&open, &prepared), None);

    let closed = tool(
        json!({
            "type": "object",
            "properties": {"limit": {"type": "integer"}},
            "additionalProperties": false,
        }),
        UnknownKeys::Schema,
    );
    let error = tool_schema_error(&closed, &json!({"extra": true})).unwrap();
    assert!(
        error.contains("An unexpected parameter `extra` was provided"),
        "{error}"
    );
}

#[test]
fn non_object_inputs_are_type_errors() {
    let schema = json!({"type": "object", "properties": {}});
    assert_eq!(
        schema_error("RootTool", &schema, &json!([1])).unwrap(),
        "<tool_use_error>InputValidationError: RootTool failed due to the following issue:\nThe parameter `` type is expected as `object` but provided as `array`</tool_use_error>"
    );
}

#[test]
fn deep_schemas_stop_at_the_depth_limit() {
    let mut schema = json!({"type": "string"});
    let mut value = json!(1);
    for _ in 0..200 {
        schema = json!({"type": "object", "properties": {"a": schema}});
        value = json!({ "a": value });
    }
    // 不会把栈打穿；超出深度的部分不再查
    assert!(schema_issues(&value, &schema).is_empty());
}
