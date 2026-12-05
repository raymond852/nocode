//! 模型选项映射：受限表达式 + JSON Merge Patch。
//!
//! 对应原 `packages/model-option-map`。规则目录里每个模型的 `reasoningLevel.map`
//! 与 `maxOutputTokens.map` 是一段表达式，求值得到补丁，按序合并进请求体。
//! 这是 reasoning / 最大输出字段的唯一权威来源。

use serde_json::{Map, Number, Value};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message} at offset {offset}")]
pub struct OptionMapError {
    pub message: String,
    pub offset: usize,
}

fn err<T>(message: impl Into<String>, offset: usize) -> Result<T, OptionMapError> {
    Err(OptionMapError {
        message: message.into(),
        offset,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Identifier,
    Str,
    Number,
    Operator,
    Punctuation,
    Eof,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    value: String,
    offset: usize,
}

const DOUBLE_OPERATORS: &[&str] = &["&&", "||", "==", "!=", "<=", ">="];
const SINGLE_OPERATORS: &[char] = &['+', '-', '*', '/', '%', '!', '<', '>'];
const PUNCTUATION: &[char] = &['{', '}', '[', ']', '(', ')', ',', ':', '?', '.'];

fn tokenize(source: &str) -> Result<Vec<Token>, OptionMapError> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '\'' || c == '"' {
            let (value, end) = read_string(&chars, i, c)?;
            tokens.push(Token {
                kind: TokenKind::Str,
                value,
                offset: i,
            });
            i = end;
            continue;
        }
        if c.is_ascii_digit() {
            let end = read_number(&chars, i)?;
            tokens.push(Token {
                kind: TokenKind::Number,
                value: chars[i..end].iter().collect(),
                offset: i,
            });
            i = end;
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let mut end = i + 1;
            while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
                end += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Identifier,
                value: chars[i..end].iter().collect(),
                offset: i,
            });
            i = end;
            continue;
        }
        if i + 1 < chars.len() {
            let pair: String = chars[i..i + 2].iter().collect();
            if DOUBLE_OPERATORS.contains(&pair.as_str()) {
                tokens.push(Token {
                    kind: TokenKind::Operator,
                    value: pair,
                    offset: i,
                });
                i += 2;
                continue;
            }
        }
        if SINGLE_OPERATORS.contains(&c) {
            tokens.push(Token {
                kind: TokenKind::Operator,
                value: c.to_string(),
                offset: i,
            });
            i += 1;
            continue;
        }
        if PUNCTUATION.contains(&c) {
            tokens.push(Token {
                kind: TokenKind::Punctuation,
                value: c.to_string(),
                offset: i,
            });
            i += 1;
            continue;
        }
        return err(format!("unsupported token {c:?}"), i);
    }
    tokens.push(Token {
        kind: TokenKind::Eof,
        value: String::new(),
        offset: chars.len(),
    });
    Ok(tokens)
}

/// `(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?`
fn read_number(chars: &[char], start: usize) -> Result<usize, OptionMapError> {
    let digits = |from: usize| {
        let mut i = from;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        i
    };
    let mut end = if chars[start] == '0' {
        start + 1
    } else {
        digits(start)
    };
    if end == start {
        return err("invalid number literal", start);
    }
    if end + 1 < chars.len() && chars[end] == '.' && chars[end + 1].is_ascii_digit() {
        end = digits(end + 1);
    }
    if end < chars.len() && (chars[end] == 'e' || chars[end] == 'E') {
        let mut exp = end + 1;
        if exp < chars.len() && (chars[exp] == '+' || chars[exp] == '-') {
            exp += 1;
        }
        if exp < chars.len() && chars[exp].is_ascii_digit() {
            end = digits(exp);
        }
    }
    Ok(end)
}

fn read_string(
    chars: &[char],
    start: usize,
    quote: char,
) -> Result<(String, usize), OptionMapError> {
    let mut cursor = start + 1;
    let mut value = String::new();
    while cursor < chars.len() {
        let c = chars[cursor];
        if c == quote {
            return Ok((value, cursor + 1));
        }
        if c == '\n' || c == '\r' {
            return err("unterminated string literal", start);
        }
        if c != '\\' {
            value.push(c);
            cursor += 1;
            continue;
        }
        let escape_offset = cursor;
        cursor += 1;
        let Some(&escaped) = chars.get(cursor) else {
            return err("unterminated string escape", escape_offset);
        };
        let simple = match escaped {
            '\'' => Some('\''),
            '"' => Some('"'),
            '\\' => Some('\\'),
            'b' => Some('\u{8}'),
            'f' => Some('\u{c}'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            _ => None,
        };
        if let Some(s) = simple {
            value.push(s);
            cursor += 1;
            continue;
        }
        if escaped == 'u' {
            let digits: String = chars.iter().skip(cursor + 1).take(4).collect();
            let code = (digits.len() == 4)
                .then(|| u32::from_str_radix(&digits, 16).ok())
                .flatten()
                .and_then(char::from_u32);
            let Some(ch) = code else {
                return err("invalid unicode escape", escape_offset);
            };
            value.push(ch);
            cursor += 5;
            continue;
        }
        return err(
            format!("unsupported string escape \\{escaped}"),
            escape_offset,
        );
    }
    err("unterminated string literal", start)
}

#[derive(Debug, Clone)]
enum Expr {
    Literal(Value, usize),
    Input(usize),
    Array(Vec<Expr>, usize),
    Object(Vec<(String, Expr)>, usize),
    Unary {
        op: String,
        operand: Box<Expr>,
        offset: usize,
    },
    Binary {
        op: String,
        left: Box<Expr>,
        right: Box<Expr>,
        offset: usize,
    },
    Conditional {
        condition: Box<Expr>,
        when_true: Box<Expr>,
        when_false: Box<Expr>,
        offset: usize,
    },
}

impl Expr {
    fn offset(&self) -> usize {
        match self {
            Expr::Literal(_, o) | Expr::Input(o) | Expr::Array(_, o) | Expr::Object(_, o) => *o,
            Expr::Unary { offset, .. }
            | Expr::Binary { offset, .. }
            | Expr::Conditional { offset, .. } => *offset,
        }
    }
}

struct Parser<'a> {
    tokens: &'a [Token],
    index: usize,
    variable: &'a str,
}

impl Parser<'_> {
    fn parse(&mut self) -> Result<Expr, OptionMapError> {
        let expr = self.conditional()?;
        let trailing = self.current();
        if trailing.kind != TokenKind::Eof {
            return match trailing.value.as_str() {
                "." => err("member access is not supported", trailing.offset),
                "(" => err("function calls are not supported", trailing.offset),
                v => err(format!("unexpected token {v:?}"), trailing.offset),
            };
        }
        Ok(expr)
    }

    fn conditional(&mut self) -> Result<Expr, OptionMapError> {
        let condition = self.logical_or()?;
        if !self.consume("?") {
            return Ok(condition);
        }
        let when_true = self.conditional()?;
        self.expect(":")?;
        let when_false = self.conditional()?;
        let offset = condition.offset();
        Ok(Expr::Conditional {
            condition: Box::new(condition),
            when_true: Box::new(when_true),
            when_false: Box::new(when_false),
            offset,
        })
    }

    fn logical_or(&mut self) -> Result<Expr, OptionMapError> {
        self.binary(&["||"], Self::logical_and)
    }

    fn logical_and(&mut self) -> Result<Expr, OptionMapError> {
        self.binary(&["&&"], Self::equality)
    }

    fn equality(&mut self) -> Result<Expr, OptionMapError> {
        self.binary(&["==", "!="], Self::relational)
    }

    fn relational(&mut self) -> Result<Expr, OptionMapError> {
        self.binary(&["<", "<=", ">", ">="], Self::additive)
    }

    fn additive(&mut self) -> Result<Expr, OptionMapError> {
        self.binary(&["+", "-"], Self::multiplicative)
    }

    fn multiplicative(&mut self) -> Result<Expr, OptionMapError> {
        self.binary(&["*", "/", "%"], Self::unary)
    }

    fn binary(
        &mut self,
        operators: &[&str],
        operand: fn(&mut Self) -> Result<Expr, OptionMapError>,
    ) -> Result<Expr, OptionMapError> {
        let mut expr = operand(self)?;
        while self.current().kind == TokenKind::Operator
            && operators.contains(&self.current().value.as_str())
        {
            let op = self.advance();
            let right = operand(self)?;
            expr = Expr::Binary {
                op: op.value,
                left: Box::new(expr),
                right: Box::new(right),
                offset: op.offset,
            };
        }
        Ok(expr)
    }

    fn unary(&mut self) -> Result<Expr, OptionMapError> {
        let token = self.current().clone();
        if token.kind == TokenKind::Operator && matches!(token.value.as_str(), "!" | "-" | "+") {
            self.advance();
            let operand = self.unary()?;
            return Ok(Expr::Unary {
                op: token.value,
                operand: Box::new(operand),
                offset: token.offset,
            });
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr, OptionMapError> {
        let token = self.advance();
        match token.kind {
            TokenKind::Number => {
                let Some(value) = parse_number(&token.value) else {
                    return err("number literal is not JSON-safe", token.offset);
                };
                return Ok(Expr::Literal(value, token.offset));
            }
            TokenKind::Str => return Ok(Expr::Literal(Value::String(token.value), token.offset)),
            TokenKind::Identifier => {
                if self.current().value == "(" {
                    return err("function calls are not supported", self.current().offset);
                }
                return match token.value.as_str() {
                    v if v == self.variable => Ok(Expr::Input(token.offset)),
                    "true" => Ok(Expr::Literal(Value::Bool(true), token.offset)),
                    "false" => Ok(Expr::Literal(Value::Bool(false), token.offset)),
                    "null" => Ok(Expr::Literal(Value::Null, token.offset)),
                    v => err(format!("unknown identifier {v:?}"), token.offset),
                };
            }
            _ => {}
        }
        match token.value.as_str() {
            "(" => {
                let expr = self.conditional()?;
                self.expect(")")?;
                Ok(expr)
            }
            "[" => self.array(token.offset),
            "{" => self.object(token.offset),
            v => err(format!("unexpected token {v:?}"), token.offset),
        }
    }

    fn array(&mut self, offset: usize) -> Result<Expr, OptionMapError> {
        let mut elements = Vec::new();
        if !self.consume("]") {
            loop {
                elements.push(self.conditional()?);
                if !self.consume(",") {
                    break;
                }
            }
            self.expect("]")?;
        }
        Ok(Expr::Array(elements, offset))
    }

    fn object(&mut self, offset: usize) -> Result<Expr, OptionMapError> {
        let mut entries: Vec<(String, Expr)> = Vec::new();
        if !self.consume("}") {
            loop {
                let key = self.advance();
                if key.kind != TokenKind::Str {
                    return err("object keys must be string literals", key.offset);
                }
                if entries.iter().any(|(k, _)| *k == key.value) {
                    return err(format!("duplicate object key {:?}", key.value), key.offset);
                }
                self.expect(":")?;
                let value = self.conditional()?;
                entries.push((key.value, value));
                if !self.consume(",") {
                    break;
                }
            }
            self.expect("}")?;
        }
        Ok(Expr::Object(entries, offset))
    }

    fn consume(&mut self, value: &str) -> bool {
        if self.current().value != value {
            return false;
        }
        self.index += 1;
        true
    }

    fn expect(&mut self, value: &str) -> Result<(), OptionMapError> {
        if self.consume(value) {
            return Ok(());
        }
        err(format!("expected {value:?}"), self.current().offset)
    }

    fn advance(&mut self) -> Token {
        let token = self.current().clone();
        if token.kind != TokenKind::Eof {
            self.index += 1;
        }
        token
    }

    fn current(&self) -> &Token {
        self.tokens
            .get(self.index)
            .unwrap_or_else(|| &self.tokens[self.tokens.len() - 1])
    }
}

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

fn number_value(n: f64) -> Option<Value> {
    if !n.is_finite() {
        return None;
    }
    if n.fract() == 0.0 {
        if n.abs() > MAX_SAFE_INTEGER {
            return None;
        }
        return Some(Value::Number(Number::from(n as i64)));
    }
    Number::from_f64(n).map(Value::Number)
}

fn parse_number(source: &str) -> Option<Value> {
    source.parse::<f64>().ok().and_then(number_value)
}

fn evaluate(expr: &Expr, input: &Value) -> Result<Value, OptionMapError> {
    match expr {
        Expr::Literal(value, _) => Ok(value.clone()),
        Expr::Input(_) => Ok(input.clone()),
        Expr::Array(elements, _) => elements
            .iter()
            .map(|e| evaluate(e, input))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Expr::Object(entries, _) => {
            let mut out = Map::new();
            for (key, value) in entries {
                out.insert(key.clone(), evaluate(value, input)?);
            }
            Ok(Value::Object(out))
        }
        Expr::Unary {
            op,
            operand,
            offset,
        } => {
            let value = evaluate(operand, input)?;
            if op == "!" {
                return Ok(Value::Bool(!require_bool(&value, *offset)?));
            }
            let n = require_number(&value, *offset)?;
            json_number(if op == "-" { -n } else { n }, *offset)
        }
        Expr::Binary {
            op,
            left,
            right,
            offset,
        } => evaluate_binary(op, left, right, *offset, input),
        Expr::Conditional {
            condition,
            when_true,
            when_false,
            ..
        } => {
            let chosen = evaluate(condition, input)?;
            if require_bool(&chosen, condition.offset())? {
                evaluate(when_true, input)
            } else {
                evaluate(when_false, input)
            }
        }
    }
}

fn evaluate_binary(
    op: &str,
    left: &Expr,
    right: &Expr,
    offset: usize,
    input: &Value,
) -> Result<Value, OptionMapError> {
    let l = evaluate(left, input)?;
    if op == "&&" {
        return Ok(Value::Bool(
            require_bool(&l, left.offset())?
                && require_bool(&evaluate(right, input)?, right.offset())?,
        ));
    }
    if op == "||" {
        return Ok(Value::Bool(
            require_bool(&l, left.offset())?
                || require_bool(&evaluate(right, input)?, right.offset())?,
        ));
    }
    let r = evaluate(right, input)?;
    match op {
        "==" => Ok(Value::Bool(json_equals(&l, &r))),
        "!=" => Ok(Value::Bool(!json_equals(&l, &r))),
        "+" => {
            if let (Value::String(a), Value::String(b)) = (&l, &r) {
                return Ok(Value::String(format!("{a}{b}")));
            }
            let (a, b) = numbers(&l, &r, left, right)?;
            json_number(a + b, offset)
        }
        "-" | "*" | "/" | "%" => {
            let (a, b) = numbers(&l, &r, left, right)?;
            let result = match op {
                "-" => a - b,
                "*" => a * b,
                "/" => a / b,
                _ => a % b,
            };
            json_number(result, offset)
        }
        "<" | "<=" | ">" | ">=" => compare(&l, &r, op, offset),
        _ => err(format!("unsupported operator {op}"), offset),
    }
}

fn numbers(l: &Value, r: &Value, left: &Expr, right: &Expr) -> Result<(f64, f64), OptionMapError> {
    Ok((
        require_number(l, left.offset())?,
        require_number(r, right.offset())?,
    ))
}

fn compare(l: &Value, r: &Value, op: &str, offset: usize) -> Result<Value, OptionMapError> {
    let ordering = match (l, r) {
        (Value::Number(a), Value::Number(b)) => a.as_f64().partial_cmp(&b.as_f64()),
        (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
        _ => None,
    };
    let Some(ordering) = ordering else {
        return err(
            "comparison operands must have the same numeric or string type",
            offset,
        );
    };
    Ok(Value::Bool(match op {
        "<" => ordering.is_lt(),
        "<=" => ordering.is_le(),
        ">" => ordering.is_gt(),
        _ => ordering.is_ge(),
    }))
}

fn require_bool(value: &Value, offset: usize) -> Result<bool, OptionMapError> {
    match value {
        Value::Bool(b) => Ok(*b),
        _ => err("boolean operand required", offset),
    }
}

fn require_number(value: &Value, offset: usize) -> Result<f64, OptionMapError> {
    match value.as_f64() {
        Some(n) => Ok(n),
        None => err("numeric operand required", offset),
    }
}

fn json_number(n: f64, offset: usize) -> Result<Value, OptionMapError> {
    match number_value(n) {
        Some(value) => Ok(value),
        None => err("numeric result is not JSON-safe", offset),
    }
}

fn json_equals(l: &Value, r: &Value) -> bool {
    match (l, r) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| json_equals(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|other| json_equals(v, other)))
        }
        _ => l == r,
    }
}

fn assert_object_result(expr: &Expr) -> Result<(), OptionMapError> {
    match expr {
        Expr::Object(..) => Ok(()),
        Expr::Conditional {
            when_true,
            when_false,
            ..
        } => {
            assert_object_result(when_true)?;
            assert_object_result(when_false)
        }
        other => err("model option map must return a JSON object", other.offset()),
    }
}

/// 编译好的单个选项映射（变量名固定，返回值保证是 JSON 对象）。
#[derive(Debug, Clone)]
pub struct OptionMapProgram {
    expr: Expr,
}

impl OptionMapProgram {
    pub fn compile(source: &str, variable: &str) -> Result<Self, OptionMapError> {
        let source = source.trim();
        if source.is_empty() {
            return err("expression must not be empty", 0);
        }
        let tokens = tokenize(source)?;
        let expr = Parser {
            tokens: &tokens,
            index: 0,
            variable,
        }
        .parse()?;
        assert_object_result(&expr)?;
        Ok(Self { expr })
    }

    pub fn evaluate(&self, input: &Value) -> Result<Value, OptionMapError> {
        let result = evaluate(&self.expr, input)?;
        if !result.is_object() {
            return err("model option map must return a JSON object", 0);
        }
        Ok(result)
    }
}

/// 一个模型的两个选项映射。
#[derive(Debug, Clone, Default)]
pub struct CompiledOptionMaps {
    reasoning: Option<OptionMapProgram>,
    max_output: Option<OptionMapProgram>,
}

impl CompiledOptionMaps {
    pub fn compile(
        reasoning_map: Option<&str>,
        max_output_map: Option<&str>,
    ) -> Result<Self, OptionMapError> {
        Ok(Self {
            reasoning: reasoning_map
                .map(|s| OptionMapProgram::compile(s, "reasoningLevel"))
                .transpose()?,
            max_output: max_output_map
                .map(|s| OptionMapProgram::compile(s, "maxOutputTokens"))
                .transpose()?,
        })
    }

    /// 把本轮选项值写入请求体；两个映射写到重叠路径视为配置错误（fail-closed）。
    pub fn apply(
        &self,
        body: &mut Value,
        reasoning_level: Option<&str>,
        max_output_tokens: Option<u64>,
    ) -> Result<(), OptionMapError> {
        let mut patches: Vec<(&str, Value)> = Vec::new();
        if let (Some(program), Some(level)) = (&self.reasoning, reasoning_level) {
            patches.push((
                "reasoningLevel",
                program.evaluate(&Value::String(level.to_string()))?,
            ));
        }
        if let (Some(program), Some(max)) = (&self.max_output, max_output_tokens) {
            patches.push((
                "maxOutputTokens",
                program.evaluate(&Value::Number(Number::from(max)))?,
            ));
        }
        apply_ordered_merge_patches(body, &patches)
    }
}

fn apply_ordered_merge_patches(
    body: &mut Value,
    patches: &[(&str, Value)],
) -> Result<(), OptionMapError> {
    let mut owned: Vec<(&str, Vec<String>)> = Vec::new();
    for (option, patch) in patches {
        let mut paths = Vec::new();
        collect_written_paths(patch, &mut Vec::new(), &mut paths);
        for path in paths {
            if let Some((other, _)) = owned.iter().find(|(_, p)| paths_overlap(p, &path)) {
                return err(
                    format!(
                        "model option maps write conflicting JSON path $.{}: {other} and {option}",
                        path.join(".")
                    ),
                    0,
                );
            }
            owned.push((option, path));
        }
        merge_object(body, patch);
    }
    Ok(())
}

fn collect_written_paths(patch: &Value, prefix: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
    let Value::Object(map) = patch else { return };
    for (key, value) in map {
        prefix.push(key.clone());
        match value {
            Value::Object(inner) if !inner.is_empty() => collect_written_paths(value, prefix, out),
            _ => out.push(prefix.clone()),
        }
        prefix.pop();
    }
}

fn paths_overlap(left: &[String], right: &[String]) -> bool {
    left.iter().zip(right).all(|(a, b)| a == b)
}

/// RFC 7396：`null` 删除键，对象递归合并，其余整体替换。
fn merge_object(target: &mut Value, patch: &Value) {
    let Value::Object(patch) = patch else { return };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let Value::Object(target) = target else {
        return;
    };
    for (key, value) in patch {
        match value {
            Value::Null => {
                target.remove(key);
            }
            Value::Object(_) => {
                let entry = target
                    .entry(key.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                merge_object(entry, value);
            }
            other => {
                target.insert(key.clone(), other.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(source: &str, variable: &str, input: Value) -> Result<Value, OptionMapError> {
        OptionMapProgram::compile(source, variable)?.evaluate(&input)
    }

    #[test]
    fn maps_level_into_nested_object() {
        let out = run(
            r#"{"thinking":{"type":"adaptive"},"output_config":{"effort":reasoningLevel}}"#,
            "reasoningLevel",
            json!("high"),
        )
        .unwrap();
        assert_eq!(
            out,
            json!({"thinking":{"type":"adaptive"},"output_config":{"effort":"high"}})
        );
    }

    #[test]
    fn ternary_and_single_quotes() {
        let source = r#"reasoningLevel == 'disabled' ? {"thinking":{"type":"disabled"}} : {'thinking':{'type':'enabled'}}"#;
        assert_eq!(
            run(source, "reasoningLevel", json!("disabled")).unwrap(),
            json!({"thinking":{"type":"disabled"}})
        );
        assert_eq!(
            run(source, "reasoningLevel", json!("max")).unwrap(),
            json!({"thinking":{"type":"enabled"}})
        );
    }

    #[test]
    fn numeric_input_stays_integer() {
        let out = run(
            r#"{"max_tokens": maxOutputTokens}"#,
            "maxOutputTokens",
            json!(32000),
        )
        .unwrap();
        assert_eq!(out.to_string(), r#"{"max_tokens":32000}"#);
        let out = run(
            r#"{"budget": maxOutputTokens / 2}"#,
            "maxOutputTokens",
            json!(32000),
        )
        .unwrap();
        assert_eq!(out.to_string(), r#"{"budget":16000}"#);
    }

    #[test]
    fn logical_operators_short_circuit() {
        let source = r#"reasoningLevel == 'a' || reasoningLevel == 'b' ? {"x":1} : {}"#;
        assert_eq!(
            run(source, "reasoningLevel", json!("b")).unwrap(),
            json!({"x":1})
        );
        assert_eq!(
            run(source, "reasoningLevel", json!("c")).unwrap(),
            json!({})
        );
    }

    #[test]
    fn rejects_non_object_result_and_unknown_identifier() {
        assert!(OptionMapProgram::compile("reasoningLevel", "reasoningLevel").is_err());
        assert!(OptionMapProgram::compile(r#"{"a": other}"#, "reasoningLevel").is_err());
        assert!(OptionMapProgram::compile(r#"{"a": foo()}"#, "reasoningLevel").is_err());
        assert!(OptionMapProgram::compile(r#"{"a":1,"a":2}"#, "reasoningLevel").is_err());
        assert!(OptionMapProgram::compile("   ", "reasoningLevel").is_err());
    }

    #[test]
    fn apply_merges_and_deletes_with_null() {
        let maps = CompiledOptionMaps::compile(
            Some(r#"{"thinking":{"type":"enabled"},"temperature":null}"#),
            Some(r#"{"max_tokens": maxOutputTokens}"#),
        )
        .unwrap();
        let mut body = json!({"model":"m","temperature":0.5,"thinking":{"budget":1}});
        maps.apply(&mut body, Some("high"), Some(1024)).unwrap();
        assert_eq!(
            body,
            json!({"model":"m","max_tokens":1024,"thinking":{"budget":1,"type":"enabled"}})
        );
    }

    #[test]
    fn overlapping_paths_fail_closed() {
        let maps = CompiledOptionMaps::compile(
            Some(r#"{"limits":{"x":1}}"#),
            Some(r#"{"limits":{"x": maxOutputTokens}}"#),
        )
        .unwrap();
        let mut body = json!({});
        assert!(maps.apply(&mut body, Some("high"), Some(1)).is_err());
    }

    #[test]
    fn unicode_escape_and_offsets() {
        let out = run(r#"{"a":"中"}"#, "reasoningLevel", json!("x")).unwrap();
        assert_eq!(out, json!({"a":"中"}));
        let e = OptionMapProgram::compile(r#"{"a":@}"#, "reasoningLevel").unwrap_err();
        assert_eq!(e.offset, 5);
    }
}
