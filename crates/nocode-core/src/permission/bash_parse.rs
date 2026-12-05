//! Bash 命令分析（对齐原版 `bash-command-parser.ts`，原版基于 npm `unbash`）。
//!
//! 权限只需要「这条命令由哪些简单命令组成」：逐词切分 `;`、`&&`、`||`、`|`、`|&`、换行，
//! 识别引号、转义、展开与重定向。复合语法（子 shell、if/for/while/case、函数、`[[ ]]`）
//! 记为 unsupported 并整段跳过，其内部命令不进入结果，语义与原版一致。

/// 超长命令不分析（`MAX_BASH_PARSE_LENGTH`）。
const MAX_BASH_PARSE_LENGTH: usize = 10_000;

/// 词面事实（原版 `CommandWord`）：不执行展开，也不把未知词当作已知选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandWord {
    pub value: String,
    pub dynamic: bool,
    pub has_unquoted_glob: bool,
    pub start: usize,
    pub end: usize,
}

/// 命令前的 `NAME=value`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnvAssignment {
    pub name: String,
    pub value: String,
}

/// 一条简单命令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BashInvocation {
    pub words: Vec<CommandWord>,
    pub argv: Vec<String>,
    /// 这条命令在原文里的那一段（赋值到最后一个词，原版 `commandText`）；只读判定拿它单独分析。
    pub command_text: String,
    pub env_assignments: Vec<EnvAssignment>,
    pub has_dynamic_words: bool,
    pub has_redirects: bool,
}

/// 整条命令的分析结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct BashAnalysis {
    pub commands: Vec<BashInvocation>,
    pub has_dynamic_words: bool,
    pub has_parse_errors: bool,
    pub has_redirects: bool,
    pub has_unsupported_syntax: bool,
}

impl BashAnalysis {
    /// `isBashCommandPermissionSafe`。
    pub fn is_permission_safe(&self) -> bool {
        !self.has_parse_errors && !self.has_unsupported_syntax && !self.has_dynamic_words
    }
}

/// `literalPosixWord`：从原始词面算出去引号后的值与 dynamic 标记。
fn literal_posix_word(text: &str, start: usize, end: usize) -> CommandWord {
    let chars: Vec<char> = text.chars().collect();
    let mut value = String::new();
    let mut quote: Option<char> = None;
    let mut dynamic = false;
    let mut has_unquoted_glob = false;
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if Some(c) == quote {
            quote = None;
            index += 1;
            continue;
        }
        if quote != Some('\'') && c == '\\' {
            let Some(&next) = chars.get(index + 1) else {
                dynamic = true;
                break;
            };
            if quote.is_none() || matches!(next, '$' | '`' | '"' | '\\' | '\n') {
                if next != '\n' {
                    value.push(next);
                }
                index += 2;
                continue;
            }
        }
        if quote.is_none() && (c == '\'' || c == '"') {
            quote = Some(c);
            index += 1;
            continue;
        }
        if quote != Some('\'') && (c == '$' || c == '`') {
            dynamic = true;
        }
        if quote.is_none() && matches!(c, '*' | '?' | '[' | '{' | '}' | '~') {
            dynamic = true;
        }
        if quote.is_none() && matches!(c, '*' | '?' | '[') {
            has_unquoted_glob = true;
        }
        value.push(c);
        index += 1;
    }
    CommandWord {
        value,
        dynamic: dynamic || quote.is_some(),
        has_unquoted_glob,
        start,
        end,
    }
}

/// 词法单元。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(RawWord),
    /// `;` `;;` `&` `&&` `||` `|` `|&` `(` `)` 换行
    Op(&'static str),
    Redirect {
        dynamic: bool,
    },
    End,
}

/// 词法阶段的单词。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawWord {
    /// 源文本切片（含引号）。
    text: String,
    /// 去引号后的值。
    value: String,
    start: usize,
    end: usize,
    /// 含命令/参数/算术替换、brace 展开、extglob 等动态部分。
    dynamic_parts: bool,
    /// 顶层字面片段里有未引用的 glob 字符。
    literal_glob: bool,
    /// 是否完全没有引号与转义（保留字只认裸词）。
    bare: bool,
}

/// 待读取的 heredoc。
struct PendingHeredoc {
    delimiter: String,
    strip_tabs: bool,
    expand: bool,
}

struct Lexer<'a> {
    source: &'a str,
    pos: usize,
    errors: bool,
    pending_heredocs: Vec<PendingHeredoc>,
    heredoc_dynamic: bool,
}

impl<'a> Lexer<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            pos: 0,
            errors: false,
            pending_heredocs: Vec::new(),
            heredoc_dynamic: false,
        }
    }

    fn peek(&self) -> Option<char> {
        self.source[self.pos..].chars().next()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.source[self.pos..].chars().nth(offset)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn starts_with(&self, text: &str) -> bool {
        self.source[self.pos..].starts_with(text)
    }

    fn eat(&mut self, text: &str) -> bool {
        if self.starts_with(text) {
            self.pos += text.len();
            true
        } else {
            false
        }
    }

    /// 跳过空白、行继续与注释；不跳过换行。
    fn skip_blank(&mut self) {
        loop {
            match self.peek() {
                Some(' ' | '\t' | '\r') => {
                    self.bump();
                }
                Some('\\') if self.peek_at(1) == Some('\n') => {
                    self.pos += 2;
                }
                Some('#') => {
                    while let Some(c) = self.peek() {
                        if c == '\n' {
                            break;
                        }
                        self.bump();
                    }
                }
                _ => return,
            }
        }
    }

    fn next_token(&mut self) -> Token {
        self.skip_blank();
        let Some(c) = self.peek() else {
            return Token::End;
        };
        match c {
            '\n' => {
                self.bump();
                self.read_pending_heredocs();
                Token::Op("\n")
            }
            ';' => {
                self.bump();
                if self.eat(";") || self.eat("&") {
                    Token::Op(";;")
                } else {
                    Token::Op(";")
                }
            }
            '&' => {
                if self.starts_with("&>") {
                    self.pos += if self.starts_with("&>>") { 3 } else { 2 };
                    return self.read_redirect_target();
                }
                self.bump();
                if self.eat("&") {
                    Token::Op("&&")
                } else {
                    Token::Op("&")
                }
            }
            '|' => {
                self.bump();
                if self.eat("|") {
                    Token::Op("||")
                } else if self.eat("&") {
                    Token::Op("|&")
                } else {
                    Token::Op("|")
                }
            }
            '(' => {
                self.bump();
                Token::Op("(")
            }
            ')' => {
                self.bump();
                Token::Op(")")
            }
            '<' | '>' if self.peek_at(1) != Some('(') => self.read_redirect(),
            _ => self.read_word_or_fd_redirect(),
        }
    }

    /// 词；若是紧贴 `<`/`>` 的纯数字，则是带 fd 的重定向。
    fn read_word_or_fd_redirect(&mut self) -> Token {
        let digits = self.source[self.pos..]
            .chars()
            .take_while(char::is_ascii_digit)
            .count();
        if digits > 0 {
            let after = self.source[self.pos + digits..].chars().next();
            if matches!(after, Some('<' | '>')) {
                let follow = self.source[self.pos + digits + 1..].chars().next();
                if follow != Some('(') {
                    self.pos += digits;
                    return self.read_redirect();
                }
            }
        }
        Token::Word(self.read_word())
    }

    fn read_redirect(&mut self) -> Token {
        const OPERATORS: [&str; 10] = ["<<<", "<<-", "<<", ">>", ">&", "<&", ">|", "<>", ">", "<"];
        let Some(operator) = OPERATORS.iter().find(|op| self.starts_with(op)) else {
            self.errors = true;
            self.bump();
            return Token::Redirect { dynamic: false };
        };
        self.pos += operator.len();
        if *operator == "<<" || *operator == "<<-" {
            self.skip_blank();
            if !matches!(self.peek(), Some(c) if !is_word_end(c)) {
                self.errors = true;
                return Token::Redirect { dynamic: false };
            }
            let word = self.read_word();
            self.pending_heredocs.push(PendingHeredoc {
                expand: word.bare,
                delimiter: word.value,
                strip_tabs: *operator == "<<-",
            });
            return Token::Redirect {
                dynamic: word.dynamic_parts,
            };
        }
        self.read_redirect_target()
    }

    fn read_redirect_target(&mut self) -> Token {
        self.skip_blank();
        match self.peek() {
            Some(c) if !is_word_end(c) => {
                let word = self.read_word();
                Token::Redirect {
                    dynamic: word.dynamic_parts,
                }
            }
            _ => {
                self.errors = true;
                Token::Redirect { dynamic: false }
            }
        }
    }

    /// 换行之后消费 heredoc 正文；未终止的 heredoc 读到结尾（bash 仅告警）。
    fn read_pending_heredocs(&mut self) {
        for heredoc in std::mem::take(&mut self.pending_heredocs) {
            loop {
                if self.pos >= self.source.len() {
                    break;
                }
                let rest = &self.source[self.pos..];
                let line_end = rest.find('\n').unwrap_or(rest.len());
                let line = &rest[..line_end];
                self.pos += (line_end + 1).min(rest.len());
                let candidate = if heredoc.strip_tabs {
                    line.trim_start_matches('\t')
                } else {
                    line
                };
                if candidate == heredoc.delimiter {
                    break;
                }
                if heredoc.expand && (line.contains('$') || line.contains('`')) {
                    self.heredoc_dynamic = true;
                }
            }
        }
    }

    /// 读取一个完整的词。调用方保证当前位置不是词边界，或是 `<(` / `>(`。
    fn read_word(&mut self) -> RawWord {
        let start = self.pos;
        let mut value = String::new();
        let mut dynamic_parts = false;
        let mut literal_glob = false;
        let mut bare = true;
        while let Some(c) = self.peek() {
            match c {
                '<' | '>' if self.peek_at(1) == Some('(') => {
                    self.bump();
                    self.skip_parens();
                    dynamic_parts = true;
                    bare = false;
                }
                _ if is_word_end(c) => break,
                '\\' => {
                    bare = false;
                    self.bump();
                    match self.bump() {
                        Some('\n') => {}
                        Some(next) => value.push(next),
                        None => self.errors = true,
                    }
                }
                '\'' => {
                    bare = false;
                    self.bump();
                    self.read_single_quoted(&mut value);
                }
                '"' => {
                    bare = false;
                    self.bump();
                    dynamic_parts |= self.read_double_quoted(&mut value);
                }
                '$' => {
                    bare = false;
                    match self.peek_at(1) {
                        Some('\'') => {
                            self.pos += 2;
                            self.read_ansi_c_quoted(&mut value);
                        }
                        Some('"') => {
                            self.pos += 2;
                            dynamic_parts |= self.read_double_quoted(&mut value);
                        }
                        _ => {
                            let before = self.pos;
                            dynamic_parts |= self.read_dollar();
                            value.push_str(&self.source[before..self.pos]);
                        }
                    }
                }
                '`' => {
                    bare = false;
                    self.bump();
                    self.skip_backticks();
                    dynamic_parts = true;
                }
                '*' | '?' | '+' | '@' | '!' if self.peek_at(1) == Some('(') => {
                    // extglob：`?(a|b)`、`@(a)`…
                    bare = false;
                    self.bump();
                    self.skip_parens();
                    dynamic_parts = true;
                }
                '{' if self.is_brace_expansion() => {
                    bare = false;
                    dynamic_parts = true;
                    self.bump();
                    value.push('{');
                }
                _ => {
                    if matches!(c, '*' | '?' | '[') {
                        literal_glob = true;
                    }
                    value.push(c);
                    self.bump();
                }
            }
        }
        RawWord {
            text: self.source[start..self.pos].to_string(),
            value,
            start,
            end: self.pos,
            dynamic_parts,
            literal_glob,
            bare,
        }
    }

    fn read_single_quoted(&mut self, value: &mut String) {
        loop {
            match self.bump() {
                Some('\'') => return,
                Some(c) => value.push(c),
                None => {
                    self.errors = true;
                    return;
                }
            }
        }
    }

    /// 双引号内容；返回是否含动态部分。
    fn read_double_quoted(&mut self, value: &mut String) -> bool {
        let mut dynamic = false;
        loop {
            match self.peek() {
                Some('"') => {
                    self.bump();
                    return dynamic;
                }
                Some('\\') => {
                    self.bump();
                    match self.bump() {
                        Some('\n') => {}
                        Some(next @ ('$' | '`' | '"' | '\\')) => value.push(next),
                        Some(next) => {
                            value.push('\\');
                            value.push(next);
                        }
                        None => {
                            self.errors = true;
                            return dynamic;
                        }
                    }
                }
                Some('$') => {
                    let before = self.pos;
                    dynamic |= self.read_dollar();
                    value.push_str(&self.source[before..self.pos]);
                }
                Some('`') => {
                    self.bump();
                    self.skip_backticks();
                    dynamic = true;
                }
                Some(c) => {
                    value.push(c);
                    self.bump();
                }
                None => {
                    self.errors = true;
                    return dynamic;
                }
            }
        }
    }

    /// `$'...'`：转义按 ANSI-C 还原。
    fn read_ansi_c_quoted(&mut self, value: &mut String) {
        loop {
            match self.bump() {
                Some('\'') => return,
                Some('\\') => match self.bump() {
                    Some('n') => value.push('\n'),
                    Some('t') => value.push('\t'),
                    Some('r') => value.push('\r'),
                    Some('a') => value.push('\u{7}'),
                    Some('b') => value.push('\u{8}'),
                    Some('e' | 'E') => value.push('\u{1b}'),
                    Some('f') => value.push('\u{c}'),
                    Some('v') => value.push('\u{b}'),
                    Some(next) => value.push(next),
                    None => {
                        self.errors = true;
                        return;
                    }
                },
                Some(c) => value.push(c),
                None => {
                    self.errors = true;
                    return;
                }
            }
        }
    }

    /// `$` 开头的片段；返回是否动态（孤立的 `$` 是字面量）。
    fn read_dollar(&mut self) -> bool {
        self.bump();
        match self.peek() {
            Some('(') => {
                self.skip_parens();
                true
            }
            Some('{') => {
                self.skip_braces();
                true
            }
            Some(c) if c == '_' || c.is_ascii_alphabetic() => {
                while matches!(self.peek(), Some(c) if c == '_' || c.is_ascii_alphanumeric()) {
                    self.bump();
                }
                true
            }
            Some(c)
                if c.is_ascii_digit() || matches!(c, '@' | '*' | '#' | '?' | '-' | '$' | '!') =>
            {
                self.bump();
                true
            }
            _ => false,
        }
    }

    /// 当前位于 `(`：跳到配对的 `)`，尊重引号与嵌套。
    fn skip_parens(&mut self) {
        self.skip_balanced('(', ')');
    }

    fn skip_braces(&mut self) {
        self.skip_balanced('{', '}');
    }

    fn skip_balanced(&mut self, open: char, close: char) {
        let mut depth = 0usize;
        while let Some(c) = self.bump() {
            match c {
                '\\' => {
                    self.bump();
                }
                '\'' => {
                    while let Some(inner) = self.bump() {
                        if inner == '\'' {
                            break;
                        }
                    }
                }
                '"' => {
                    while let Some(inner) = self.bump() {
                        match inner {
                            '\\' => {
                                self.bump();
                            }
                            '"' => break,
                            _ => {}
                        }
                    }
                }
                '`' => self.skip_backticks(),
                _ if c == open => depth += 1,
                _ if c == close => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return;
                    }
                }
                _ => {}
            }
        }
        self.errors = true;
    }

    fn skip_backticks(&mut self) {
        while let Some(c) = self.bump() {
            match c {
                '\\' => {
                    self.bump();
                }
                '`' => return,
                _ => {}
            }
        }
        self.errors = true;
    }

    /// `{a,b}` / `{1..3}`：同一个词内有配对的 `}`，且顶层含 `,` 或 `..`。
    fn is_brace_expansion(&self) -> bool {
        let mut depth = 0usize;
        let mut found = false;
        let mut prev = '\0';
        for c in self.source[self.pos..].chars() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return found;
                    }
                }
                ',' if depth == 1 => found = true,
                '.' if depth == 1 && prev == '.' => found = true,
                _ if is_word_end(c) || c == '\'' || c == '"' => return false,
                _ => {}
            }
            prev = c;
        }
        false
    }
}

fn is_word_end(c: char) -> bool {
    c.is_ascii_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')')
}

/// 赋值前缀 `NAME=...`（含 `NAME+=`）：返回变量名长度。
fn assignment_name_len(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if !bytes
        .first()
        .is_some_and(|b| *b == b'_' || b.is_ascii_alphabetic())
    {
        return None;
    }
    let len = bytes
        .iter()
        .take_while(|b| **b == b'_' || b.is_ascii_alphanumeric())
        .count();
    match (bytes.get(len), bytes.get(len + 1)) {
        (Some(b'='), _) => Some(len),
        (Some(b'+'), Some(b'=')) => Some(len),
        _ => None,
    }
}

/// 递归下降收集简单命令。
struct Parser<'a> {
    lexer: Lexer<'a>,
    current: Token,
    analysis: BashAnalysis,
    /// 管道开头的 `time` 关键字（位置留给下一条简单命令）。
    pending_time: Option<(usize, usize)>,
}

impl<'a> Parser<'a> {
    fn new(source: &'a str) -> Self {
        let mut lexer = Lexer::new(source);
        let current = lexer.next_token();
        Self {
            lexer,
            current,
            analysis: BashAnalysis::default(),
            pending_time: None,
        }
    }

    fn advance(&mut self) -> Token {
        let next = self.lexer.next_token();
        std::mem::replace(&mut self.current, next)
    }

    fn is_op(&self, op: &str) -> bool {
        matches!(&self.current, Token::Op(current) if *current == op)
    }

    fn skip_newlines(&mut self) {
        while self.is_op("\n") {
            self.advance();
        }
    }

    fn fail(&mut self) {
        self.lexer.errors = true;
    }

    fn unsupported(&mut self) {
        self.analysis.has_unsupported_syntax = true;
    }

    fn parse_script(&mut self) {
        loop {
            self.skip_newlines();
            match self.current {
                Token::End => return,
                Token::Op(")" | ";;" | ";" | "&" | "&&" | "||" | "|" | "|&") => {
                    self.fail();
                    self.advance();
                    continue;
                }
                _ => {}
            }
            self.parse_and_or();
            match self.current {
                Token::Op(";" | "\n") => {
                    self.advance();
                }
                Token::Op("&") => {
                    self.unsupported();
                    self.advance();
                }
                Token::End => return,
                _ => {
                    self.fail();
                    self.advance();
                }
            }
        }
    }

    fn parse_and_or(&mut self) {
        self.parse_pipeline();
        while self.is_op("&&") || self.is_op("||") {
            self.advance();
            self.skip_newlines();
            if matches!(self.current, Token::End | Token::Op(_)) && !self.is_op("(") {
                self.fail();
                return;
            }
            self.parse_pipeline();
        }
    }

    fn parse_pipeline(&mut self) {
        let mut timed = false;
        loop {
            match &self.current {
                Token::Word(word) if word.bare && word.value == "!" => {
                    self.advance();
                }
                Token::Word(word) if word.bare && word.value == "time" && !timed => {
                    timed = true;
                    self.pending_time = Some((word.start, word.end));
                    self.advance();
                }
                _ => break,
            }
        }
        self.parse_command();
        self.pending_time = None;
        while self.is_op("|") || self.is_op("|&") {
            self.advance();
            self.skip_newlines();
            if matches!(self.current, Token::End | Token::Op(_)) && !self.is_op("(") {
                self.fail();
                return;
            }
            self.parse_command();
        }
    }

    fn parse_command(&mut self) {
        if self.is_op("(") {
            return self.compound(vec![")"], false);
        }
        if let Token::Word(word) = &self.current {
            if word.bare {
                let value = word.value.clone();
                match value.as_str() {
                    "if" => return self.compound(vec!["fi"], false),
                    "case" => return self.compound(vec!["esac"], false),
                    "for" | "while" | "until" | "select" => return self.compound(Vec::new(), true),
                    "{" => return self.compound(vec!["}"], false),
                    "[[" => return self.compound(vec!["]]"], false),
                    "function" => return self.function_definition(),
                    "then" | "else" | "elif" | "fi" | "do" | "done" | "esac" | "}" | "]]" => {
                        self.fail();
                        self.advance();
                        return;
                    }
                    _ => {}
                }
            }
        }
        self.parse_simple_command();
    }

    fn compound(&mut self, stack: Vec<&'static str>, wait_for_do: bool) {
        self.unsupported();
        self.advance();
        self.skip_compound(stack, wait_for_do);
        self.finish_compound();
    }

    /// 复合语句尾部可带重定向。
    fn finish_compound(&mut self) {
        while let Token::Redirect { dynamic } = self.current {
            self.analysis.has_redirects = true;
            self.analysis.has_dynamic_words |= dynamic;
            self.advance();
        }
    }

    fn function_definition(&mut self) {
        self.unsupported();
        self.advance();
        if matches!(self.current, Token::Word(_)) {
            self.advance();
        }
        if self.is_op("(") {
            self.advance();
            if self.is_op(")") {
                self.advance();
            } else {
                self.fail();
            }
        }
        self.skip_newlines();
        self.parse_command();
    }

    /// 跳过复合语句：按开闭词维护嵌套栈，只在命令位置识别保留字。
    fn skip_compound(&mut self, mut stack: Vec<&'static str>, wait_for_do: bool) {
        let mut waiting = wait_for_do;
        let mut command_position = true;
        loop {
            if !waiting && stack.is_empty() {
                return;
            }
            match self.advance() {
                Token::End => {
                    self.fail();
                    return;
                }
                Token::Op(op) => {
                    if stack.last() == Some(&op) {
                        stack.pop();
                        command_position = false;
                    } else {
                        if op == "(" {
                            stack.push(")");
                        }
                        command_position = true;
                    }
                }
                Token::Redirect { .. } => {}
                Token::Word(word) => {
                    let value = word.value.as_str();
                    if !word.bare {
                        command_position = false;
                        continue;
                    }
                    // `]]` 不在命令位置上，其余闭合词都必须在命令位置。
                    let closes = stack.last().is_some_and(|top| *top == value);
                    if closes && (command_position || value == "]]") {
                        stack.pop();
                        command_position = false;
                        continue;
                    }
                    if !command_position {
                        continue;
                    }
                    match value {
                        "if" => stack.push("fi"),
                        "case" => stack.push("esac"),
                        "{" => stack.push("}"),
                        "do" => {
                            waiting = false;
                            stack.push("done");
                        }
                        "[[" => stack.push("]]"),
                        "then" | "else" | "elif" | "while" | "until" | "for" | "!" => {}
                        _ => command_position = false,
                    }
                }
            }
        }
    }

    fn parse_simple_command(&mut self) {
        let mut assignments: Vec<EnvAssignment> = Vec::new();
        let mut words: Vec<RawWord> = Vec::new();
        let mut has_dynamic = false;
        let mut has_redirects = false;
        // 赋值和词在原文里的范围；重定向没有位置，带重定向的命令本来就不按前缀授权
        let mut span: Option<(usize, usize)> = None;
        loop {
            match &self.current {
                Token::Word(word) => {
                    span =
                        Some(span.map_or((word.start, word.end), |(start, _)| (start, word.end)));
                    if words.is_empty() {
                        if let Some(len) = word.bare_assignment_len() {
                            let value = word.value[len..].trim_start_matches('+');
                            assignments.push(EnvAssignment {
                                name: word.value[..len].to_string(),
                                value: value.strip_prefix('=').unwrap_or(value).to_string(),
                            });
                            has_dynamic |= word.dynamic_parts;
                            self.advance();
                            continue;
                        }
                    }
                    words.push(word.clone());
                    self.advance();
                }
                Token::Redirect { dynamic } => {
                    has_redirects = true;
                    has_dynamic |= *dynamic;
                    self.advance();
                }
                _ => break,
            }
        }
        // `name() { ...; }`
        if words.len() == 1 && assignments.is_empty() && self.is_op("(") {
            self.unsupported();
            self.advance();
            if self.is_op(")") {
                self.advance();
            } else {
                self.fail();
            }
            self.skip_newlines();
            self.parse_command();
            return;
        }
        if words.is_empty() && assignments.is_empty() && !has_redirects {
            self.fail();
            return;
        }
        has_dynamic |= words.iter().any(|word| word.dynamic_parts);
        self.analysis.has_redirects |= has_redirects;
        self.analysis.has_dynamic_words |= has_dynamic;
        let mut facts: Vec<CommandWord> = words
            .iter()
            .map(|word| {
                let mut fact = literal_posix_word(&word.text, word.start, word.end);
                fact.has_unquoted_glob = word.literal_glob;
                fact
            })
            .collect();
        if let Some((start, end)) = self.pending_time.take() {
            // time 关键字不进 argv，但要留在 words 里给 guarded 拆 wrapper。
            facts.insert(
                0,
                CommandWord {
                    value: "time".to_string(),
                    dynamic: false,
                    has_unquoted_glob: false,
                    start,
                    end,
                },
            );
        }
        let command_text = span
            .and_then(|(start, end)| self.lexer.source.get(start..end))
            .unwrap_or_default()
            .to_string();
        self.analysis.commands.push(BashInvocation {
            argv: words.into_iter().map(|word| word.value).collect(),
            command_text,
            words: facts,
            env_assignments: assignments,
            has_dynamic_words: has_dynamic,
            has_redirects,
        });
    }
}

impl RawWord {
    /// 赋值词：变量名部分必须是裸字面量（`"A"=1` 不是赋值）。
    fn bare_assignment_len(&self) -> Option<usize> {
        let len = assignment_name_len(&self.text)?;
        self.value
            .get(..len)
            .filter(|name| self.text.starts_with(name))?;
        Some(len)
    }
}

/// `analyzeBashCommand`。
pub(crate) fn analyze_bash_command(command: &str) -> BashAnalysis {
    if command.trim().is_empty() {
        return BashAnalysis::default();
    }
    if command.chars().count() > MAX_BASH_PARSE_LENGTH {
        return BashAnalysis {
            has_parse_errors: true,
            ..Default::default()
        };
    }
    let mut parser = Parser::new(command);
    parser.parse_script();
    parser.lexer.read_pending_heredocs();
    let mut analysis = parser.analysis;
    analysis.has_parse_errors = parser.lexer.errors;
    analysis.has_dynamic_words |= parser.lexer.heredoc_dynamic;
    analysis
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(command: &str) -> Vec<Vec<String>> {
        analyze_bash_command(command)
            .commands
            .iter()
            .map(|c| c.argv.clone())
            .collect()
    }

    #[test]
    fn splits_sequences_pipelines_and_lists() {
        assert_eq!(
            argv("git status; rm -rf / && ls | wc -l || echo x\nnext"),
            vec![
                vec!["git", "status"],
                vec!["rm", "-rf", "/"],
                vec!["ls"],
                vec!["wc", "-l"],
                vec!["echo", "x"],
                vec!["next"],
            ]
        );
    }

    #[test]
    fn each_command_keeps_its_source_text() {
        let texts: Vec<String> = analyze_bash_command("FOO=1 git  log 'a b'; ls -l | wc -l")
            .commands
            .into_iter()
            .map(|c| c.command_text)
            .collect();
        assert_eq!(texts, ["FOO=1 git  log 'a b'", "ls -l", "wc -l"]);
    }

    #[test]
    fn quotes_and_escapes_produce_literal_values() {
        assert_eq!(
            argv(r#"echo 'a b' "c d" e\ f $'g\n'"#),
            vec![vec!["echo", "a b", "c d", "e f", "g\n"]]
        );
    }

    #[test]
    fn quoted_separators_do_not_split() {
        assert_eq!(argv(r#"echo "a; rm -rf /""#).len(), 1);
        assert_eq!(argv("echo 'a && b'").len(), 1);
    }

    #[test]
    fn expansions_are_dynamic() {
        for command in [
            "echo $HOME",
            "echo ${HOME}",
            "echo $(whoami)",
            "echo `whoami`",
            "echo \"$(whoami)\"",
            "echo $((1 + 2))",
            "cat <(ls)",
            "echo {a,b}",
            "echo {1..3}",
            "ls @(a|b)",
        ] {
            let analysis = analyze_bash_command(command);
            assert!(analysis.has_dynamic_words, "{command}");
            assert!(!analysis.is_permission_safe(), "{command}");
        }
    }

    #[test]
    fn single_quotes_and_plain_braces_stay_static() {
        for command in ["echo '$HOME'", "echo {}", "find . -name '*.rs'", "echo a{b"] {
            let analysis = analyze_bash_command(command);
            assert!(!analysis.has_dynamic_words, "{command}");
            assert!(analysis.is_permission_safe(), "{command}");
        }
    }

    #[test]
    fn redirects_are_flagged_and_their_targets_are_not_arguments() {
        let analysis = analyze_bash_command("echo hi > /tmp/x 2>&1");
        assert!(analysis.has_redirects);
        assert_eq!(analysis.commands[0].argv, ["echo", "hi"]);
        assert!(analysis.commands[0].has_redirects);
        assert!(analyze_bash_command("ls &> out").has_redirects);
        assert!(analyze_bash_command("cat <<< hello").has_redirects);
    }

    #[test]
    fn heredoc_bodies_are_not_commands() {
        let analysis = analyze_bash_command("cat <<EOF\nrm -rf /\nEOF\nls");
        assert_eq!(analysis.commands.len(), 2);
        assert_eq!(analysis.commands[1].argv, ["ls"]);
        assert!(!analysis.has_dynamic_words);
        assert!(analyze_bash_command("cat <<EOF\n$(rm -rf /)\nEOF").has_dynamic_words);
        assert!(!analyze_bash_command("cat <<'EOF'\n$(rm)\nEOF").has_dynamic_words);
    }

    #[test]
    fn compound_syntax_is_unsupported_and_skipped() {
        for command in [
            "(rm -rf /)",
            "{ rm -rf /; }",
            "if true; then rm -rf /; fi",
            "for f in a b; do rm \"$f\"; done",
            "while true; do ls; done",
            "case x in a) rm;; esac",
            "f() { rm -rf /; }",
            "function f { rm -rf /; }",
            "[[ -f x ]]",
        ] {
            let analysis = analyze_bash_command(command);
            assert!(analysis.has_unsupported_syntax, "{command}");
            assert!(!analysis.has_parse_errors, "{command}");
            assert!(
                analysis.commands.is_empty(),
                "{command}: {:?}",
                analysis.commands
            );
        }
    }

    #[test]
    fn commands_after_a_compound_are_still_collected() {
        let analysis = analyze_bash_command("(ls); rm -rf /");
        assert!(analysis.has_unsupported_syntax);
        assert_eq!(analysis.commands[0].argv, ["rm", "-rf", "/"]);
    }

    #[test]
    fn background_is_unsupported_but_collected() {
        let analysis = analyze_bash_command("sleep 1 & ls");
        assert!(analysis.has_unsupported_syntax);
        assert_eq!(analysis.commands.len(), 2);
    }

    #[test]
    fn syntax_errors_are_reported() {
        for command in [
            "echo 'unterminated",
            "echo \"x",
            "a &&",
            "| b",
            "a | ",
            "echo $(x",
            "echo `x",
            "ls )",
        ] {
            assert!(analyze_bash_command(command).has_parse_errors, "{command}");
        }
        let long = "a".repeat(MAX_BASH_PARSE_LENGTH + 1);
        assert!(analyze_bash_command(&long).has_parse_errors);
    }

    #[test]
    fn assignments_are_split_from_the_command() {
        let analysis = analyze_bash_command("FOO=bar BAZ= ls -l");
        let command = &analysis.commands[0];
        assert_eq!(command.argv, ["ls", "-l"]);
        assert_eq!(
            command.env_assignments,
            vec![
                EnvAssignment {
                    name: "FOO".into(),
                    value: "bar".into()
                },
                EnvAssignment {
                    name: "BAZ".into(),
                    value: String::new()
                },
            ]
        );
        assert_eq!(argv("echo A=1"), vec![vec!["echo", "A=1"]]);
    }

    #[test]
    fn time_keyword_stays_in_words_only() {
        let analysis = analyze_bash_command("time ls -l");
        let command = &analysis.commands[0];
        assert_eq!(command.argv, ["ls", "-l"]);
        assert_eq!(command.words[0].value, "time");
    }

    #[test]
    fn comments_and_blank_commands_are_ignored() {
        assert_eq!(argv("# only a comment"), Vec::<Vec<String>>::new());
        assert_eq!(argv("ls # trailing; rm -rf /"), vec![vec!["ls"]]);
        assert!(analyze_bash_command("   ").commands.is_empty());
    }

    #[test]
    fn word_facts_track_globs_and_dynamic_literals() {
        let analysis = analyze_bash_command(r#"rm *.txt '*.md' ~/x"#);
        let words = &analysis.commands[0].words;
        assert!(words[1].has_unquoted_glob && words[1].dynamic);
        assert!(!words[2].has_unquoted_glob && !words[2].dynamic);
        assert!(words[3].dynamic);
        assert_eq!(words[2].value, "*.md");
    }
}
