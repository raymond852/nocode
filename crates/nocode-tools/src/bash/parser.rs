//! Bash 命令的静态分析。
//!
//! 对应原 `bash-command-parser.ts`。原版靠 npm 的 unbash 出 AST，这里手写一个只认简单命令、
//! `&&` `||`、管道、顺序列表与重定向的解析器：结果只喂给只读判定、退出码语义和读状态回填，
//! 这些消费方都把“看不懂”当作需要审批，所以遇到复合命令就登记 unsupported 并停止，不去
//! 还原完整语法。Shell 语法字符都是 ASCII，UTF-8 续字节不会与之相撞，因此按字节扫描。

/// 超过这个长度不解析，直接算解析失败（按 UTF-16 码元计，与原版一致）。
const MAX_BASH_PARSE_LENGTH: usize = 10_000;

/// AST 定位后的单词事实；不执行 expansion，也不把未知词当作已知选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandWord {
    pub value: String,
    pub dynamic: bool,
    pub has_unquoted_glob: bool,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BashOperator {
    And,
    Or,
    Pipe,
    PipeAnd,
    Sequence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvAssignment {
    pub name: Option<String>,
    pub value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashRedirect {
    pub fd: Option<u32>,
    pub operator: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashInvocation {
    pub words: Vec<CommandWord>,
    pub argv: Vec<String>,
    pub command_text: String,
    pub env_assignments: Vec<EnvAssignment>,
    pub has_assignment_prefix: bool,
    pub has_dynamic_words: bool,
    pub has_redirects: bool,
    pub name: String,
    pub operator_before: Option<BashOperator>,
    pub redirects: Vec<BashRedirect>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BashAnalysis {
    pub commands: Vec<BashInvocation>,
    pub has_dynamic_words: bool,
    pub has_parse_errors: bool,
    pub has_redirects: bool,
    pub has_unsupported_syntax: bool,
    pub unsupported_node_types: Vec<String>,
}

/// 分析一条命令。空白命令得到空分析，过长或语法错误只置标记，从不失败。
pub fn analyze_bash_command(command: &str) -> BashAnalysis {
    if command.trim().is_empty() {
        return BashAnalysis::default();
    }
    if command.encode_utf16().count() > MAX_BASH_PARSE_LENGTH {
        return BashAnalysis {
            has_parse_errors: true,
            ..BashAnalysis::default()
        };
    }

    let mut parser = Parser::new(command);
    parser.parse_script();
    parser.finish()
}

/// 无解析错误、无不支持语法、无动态词时才能用于权限判断。
pub fn is_permission_safe(analysis: &BashAnalysis) -> bool {
    !analysis.has_parse_errors && !analysis.has_unsupported_syntax && !analysis.has_dynamic_words
}

/// 按 POSIX 规则去掉引号与转义，同时记录单词是否依赖展开。
pub fn literal_posix_word(text: &str, start: usize, end: usize) -> CommandWord {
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

/// 解析中的单词：`value` 已去引号，展开保留原文。
struct Word {
    value: String,
    dynamic: bool,
    has_unquoted_glob: bool,
    start: usize,
    end: usize,
}

/// 等待正文的 here-document。正文在下一个换行之后，这时命令可能已经入列。
struct PendingHeredoc {
    delimiter: String,
    strip_tabs: bool,
    quoted: bool,
    command_index: usize,
}

struct Parser<'a> {
    source: &'a str,
    bytes: &'a [u8],
    pos: usize,
    commands: Vec<BashInvocation>,
    has_dynamic_words: bool,
    has_parse_errors: bool,
    has_redirects: bool,
    unsupported: Vec<String>,
    pending_heredocs: Vec<PendingHeredoc>,
    /// 解析错误或遇到不支持的节点后不再往下走。
    stopped: bool,
}

impl<'a> Parser<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            pos: 0,
            commands: Vec::new(),
            has_dynamic_words: false,
            has_parse_errors: false,
            has_redirects: false,
            unsupported: Vec::new(),
            pending_heredocs: Vec::new(),
            stopped: false,
        }
    }

    fn finish(mut self) -> BashAnalysis {
        if !self.pending_heredocs.is_empty() && !self.stopped {
            self.has_parse_errors = true;
        }
        BashAnalysis {
            has_unsupported_syntax: !self.unsupported.is_empty(),
            commands: self.commands,
            has_dynamic_words: self.has_dynamic_words,
            has_parse_errors: self.has_parse_errors,
            has_redirects: self.has_redirects,
            unsupported_node_types: self.unsupported,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn starts_with(&self, text: &str) -> bool {
        self.bytes[self.pos.min(self.bytes.len())..].starts_with(text.as_bytes())
    }

    fn fail(&mut self) {
        self.has_parse_errors = true;
        self.stopped = true;
    }

    fn unsupported(&mut self, node: &str) {
        if !self.unsupported.iter().any(|known| known == node) {
            self.unsupported.push(node.to_string());
        }
    }

    /// 跳过同一行内的空白、续行和注释。注释只会出现在单词边界，这里正好是单词边界。
    fn skip_blanks(&mut self) {
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\r') => self.pos += 1,
                Some(b'\\') if self.peek_at(1) == Some(b'\n') => self.pos += 2,
                Some(b'#') => {
                    while self.peek().is_some_and(|c| c != b'\n') {
                        self.pos += 1;
                    }
                }
                _ => return,
            }
        }
    }

    /// 跳过空白和换行；越过换行时读掉挂起的 here-document 正文。
    fn skip_newlines(&mut self) {
        loop {
            self.skip_blanks();
            if self.peek() != Some(b'\n') {
                return;
            }
            self.pos += 1;
            self.read_heredoc_bodies();
            if self.stopped {
                return;
            }
        }
    }

    fn parse_script(&mut self) {
        let mut first = true;
        loop {
            self.skip_newlines();
            if self.stopped || self.peek().is_none() {
                return;
            }
            let operator = if first {
                None
            } else {
                Some(BashOperator::Sequence)
            };
            first = false;
            self.parse_and_or(operator);
            if self.stopped {
                return;
            }
            self.skip_blanks();
            match self.peek() {
                None | Some(b'\n') => {}
                Some(b';') if self.peek_at(1) == Some(b';') => return self.fail(),
                Some(b';') => self.pos += 1,
                Some(b'&') => {
                    self.unsupported("background");
                    self.pos += 1;
                }
                Some(_) => return self.fail(),
            }
        }
    }

    fn parse_and_or(&mut self, operator: Option<BashOperator>) {
        let mut operator = operator;
        loop {
            self.parse_pipeline(operator);
            if self.stopped {
                return;
            }
            self.skip_blanks();
            if self.starts_with("&&") {
                operator = Some(BashOperator::And);
            } else if self.starts_with("||") {
                operator = Some(BashOperator::Or);
            } else {
                return;
            }
            self.pos += 2;
            self.skip_newlines();
            if self.stopped {
                return;
            }
        }
    }

    fn parse_pipeline(&mut self, operator: Option<BashOperator>) {
        let mut time_at = None;
        loop {
            self.skip_blanks();
            if self.keyword_at_cursor("time") && !self.only_terminator_after(4) {
                time_at = Some(self.pos);
                self.pos += 4;
            } else if self.peek() == Some(b'!') && self.boundary_at(1) {
                self.pos += 1;
            } else {
                break;
            }
        }

        let first_index = self.commands.len();
        let mut operator = operator;
        loop {
            self.parse_command(operator);
            if self.stopped {
                return;
            }
            self.skip_blanks();
            if self.starts_with("|&") {
                self.pos += 2;
                operator = Some(BashOperator::PipeAnd);
            } else if self.peek() == Some(b'|') && self.peek_at(1) != Some(b'|') {
                self.pos += 1;
                operator = Some(BashOperator::Pipe);
            } else {
                break;
            }
            self.skip_newlines();
            if self.stopped {
                return;
            }
        }

        // time 不进 argv，否则 `time -o file` 的参数会被误当成可执行文件；只把它记回 words。
        if let (Some(at), Some(first)) = (time_at, self.commands.get_mut(first_index)) {
            first.words.insert(
                0,
                CommandWord {
                    value: "time".to_string(),
                    dynamic: false,
                    has_unquoted_glob: false,
                    start: at,
                    end: at + 4,
                },
            );
        }
    }

    /// 单词结束后是否是单词边界。
    fn boundary_at(&self, offset: usize) -> bool {
        match self.peek_at(offset) {
            None => true,
            Some(c) => matches!(
                c,
                b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'
            ),
        }
    }

    fn keyword_at_cursor(&self, keyword: &str) -> bool {
        self.starts_with(keyword) && self.boundary_at(keyword.len())
    }

    /// 关键字后面是否已经没有命令可接。单独的 `time` 按普通命令处理。
    fn only_terminator_after(&self, offset: usize) -> bool {
        let mut index = self.pos + offset;
        while matches!(self.bytes.get(index), Some(b' ' | b'\t' | b'\r')) {
            index += 1;
        }
        matches!(
            self.bytes.get(index),
            None | Some(b'\n' | b';' | b'&' | b'|' | b')' | b'#')
        )
    }

    /// 命令位置上的复合命令和关键字。
    fn compound_node(&self) -> Option<&'static str> {
        if self.starts_with("((") {
            return Some("ArithmeticCommand");
        }
        if self.peek() == Some(b'(') {
            return Some("Subshell");
        }
        const NODES: [(&str, &str); 10] = [
            ("if", "If"),
            ("for", "For"),
            ("while", "While"),
            ("until", "While"),
            ("case", "Case"),
            ("select", "Select"),
            ("function", "Function"),
            ("coproc", "Coproc"),
            ("{", "BraceGroup"),
            ("[[", "TestCommand"),
        ];
        NODES
            .iter()
            .find(|(keyword, _)| self.keyword_at_cursor(keyword))
            .map(|(_, node)| *node)
    }

    /// 只有配合复合命令才合法的关键字，单独出现是语法错误。
    fn stray_keyword(&self) -> bool {
        ["then", "elif", "else", "fi", "do", "done", "esac", "}"]
            .iter()
            .any(|keyword| self.keyword_at_cursor(keyword))
    }

    fn at_command_end(&self) -> bool {
        match self.peek() {
            None => true,
            Some(b'\n' | b';' | b'|' | b')') => true,
            Some(b'&') => self.peek_at(1) != Some(b'>'),
            _ => false,
        }
    }

    fn parse_command(&mut self, operator: Option<BashOperator>) {
        self.skip_blanks();
        if let Some(node) = self.compound_node() {
            self.unsupported(node);
            self.stopped = true;
            return;
        }
        if self.stray_keyword() {
            return self.fail();
        }

        let start = self.pos;
        let command_index = self.commands.len();
        let mut end = start;
        let mut redirects: Vec<BashRedirect> = Vec::new();
        let mut assignments: Vec<EnvAssignment> = Vec::new();
        let mut words: Vec<Word> = Vec::new();
        let mut dynamic = false;

        loop {
            self.skip_blanks();
            if self.at_command_end() {
                break;
            }
            if self.try_parse_redirect(&mut redirects, &mut dynamic, command_index) {
                if self.stopped {
                    return;
                }
                end = self.pos;
                continue;
            }
            if words.is_empty() {
                if let Some(eq) = self.assignment_end() {
                    let name_end = if self.bytes[eq - 1] == b'+' {
                        eq - 1
                    } else {
                        eq
                    };
                    let name = self.source[self.pos..name_end]
                        .split('[')
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    self.pos = eq + 1;
                    if self.peek() == Some(b'(') {
                        self.unsupported("ArrayAssignment");
                        self.stopped = true;
                        return;
                    }
                    let value = self.parse_word();
                    if self.stopped {
                        return;
                    }
                    dynamic |= value.dynamic;
                    assignments.push(EnvAssignment {
                        name: Some(name),
                        value: Some(value.value),
                    });
                    end = self.pos;
                    continue;
                }
            }

            let word = self.parse_word();
            if self.stopped {
                return;
            }
            if word.start == word.end {
                // 单词起始就是元字符，例如紧贴的 `(`
                return self.fail();
            }
            if self.peek() == Some(b'(') {
                if words.is_empty() {
                    self.unsupported("Function");
                    self.stopped = true;
                } else {
                    self.fail();
                }
                return;
            }
            dynamic |= word.dynamic;
            end = word.end;
            words.push(word);
        }

        if words.is_empty() && assignments.is_empty() && redirects.is_empty() {
            return self.fail();
        }

        let name = words
            .first()
            .map(|word| word.value.clone())
            .unwrap_or_default();
        let argv: Vec<String> = words.iter().map(|word| word.value.clone()).collect();
        let facts = words
            .iter()
            .map(|word| {
                let mut fact =
                    literal_posix_word(&self.source[word.start..word.end], word.start, word.end);
                fact.has_unquoted_glob = word.has_unquoted_glob;
                fact
            })
            .collect();

        if dynamic {
            self.has_dynamic_words = true;
        }
        if !redirects.is_empty() {
            self.has_redirects = true;
        }
        self.commands.push(BashInvocation {
            words: facts,
            argv,
            command_text: self.source[start..end].to_string(),
            has_assignment_prefix: !assignments.is_empty(),
            env_assignments: assignments,
            has_dynamic_words: dynamic,
            has_redirects: !redirects.is_empty(),
            name,
            operator_before: operator,
            redirects,
        });
    }

    /// 命令前缀里的赋值：返回 `=` 的位置。
    fn assignment_end(&self) -> Option<usize> {
        let bytes = &self.bytes[self.pos..];
        let first = *bytes.first()?;
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return None;
        }
        let mut index = 1;
        while bytes
            .get(index)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        {
            index += 1;
        }
        if bytes.get(index) == Some(&b'[') {
            while bytes.get(index).is_some_and(|c| *c != b']' && *c != b'\n') {
                index += 1;
            }
            if bytes.get(index) != Some(&b']') {
                return None;
            }
            index += 1;
        }
        if bytes.get(index) == Some(&b'+') {
            index += 1;
        }
        (bytes.get(index) == Some(&b'=')).then_some(self.pos + index)
    }

    fn try_parse_redirect(
        &mut self,
        redirects: &mut Vec<BashRedirect>,
        dynamic: &mut bool,
        command_index: usize,
    ) -> bool {
        let mut cursor = self.pos;
        let mut fd = None;
        while self.bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
        }
        if cursor > self.pos && matches!(self.bytes.get(cursor), Some(b'<' | b'>')) {
            fd = self.source[self.pos..cursor].parse().ok();
        } else {
            cursor = self.pos;
        }

        // `{name}>file` 让 shell 分配描述符，算动态
        let mut named_fd = false;
        if self.bytes.get(cursor) == Some(&b'{') {
            if let Some(close) = self.bytes[cursor..].iter().position(|c| *c == b'}') {
                let name = &self.bytes[cursor + 1..cursor + close];
                let valid = !name.is_empty()
                    && name.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_');
                if valid && matches!(self.bytes.get(cursor + close + 1), Some(b'<' | b'>')) {
                    cursor += close + 1;
                    named_fd = true;
                }
            }
        }

        const OPERATORS: [&str; 12] = [
            "&>>", "&>", "<<<", "<<-", "<<", "<>", "<&", ">>", ">&", ">|", "<", ">",
        ];
        let rest = &self.bytes[cursor..];
        let Some(operator) = OPERATORS.iter().find(|op| rest.starts_with(op.as_bytes())) else {
            return false;
        };
        // `<(` `>(` 是进程替换，属于单词
        if matches!(*operator, "<" | ">") && rest.get(1) == Some(&b'(') {
            return false;
        }

        self.pos = cursor + operator.len();
        self.skip_blanks();
        if self.at_command_end() {
            self.fail();
            return true;
        }
        let target = self.parse_word();
        if self.stopped {
            return true;
        }
        if target.start == target.end {
            self.fail();
            return true;
        }
        if named_fd || target.dynamic {
            *dynamic = true;
        }
        if matches!(*operator, "<<" | "<<-") {
            let raw = &self.source[target.start..target.end];
            self.pending_heredocs.push(PendingHeredoc {
                delimiter: target.value.clone(),
                strip_tabs: *operator == "<<-",
                quoted: raw.contains(['\'', '"', '\\']),
                command_index,
            });
        }
        redirects.push(BashRedirect {
            fd,
            operator: operator.to_string(),
            target: target.value,
        });
        true
    }

    fn read_heredoc_bodies(&mut self) {
        for heredoc in std::mem::take(&mut self.pending_heredocs) {
            let body_start = self.pos;
            let mut closed = false;
            while self.pos < self.bytes.len() {
                let line_start = self.pos;
                let line_end = self.bytes[line_start..]
                    .iter()
                    .position(|c| *c == b'\n')
                    .map_or(self.bytes.len(), |at| line_start + at);
                self.pos = (line_end + 1).min(self.bytes.len());
                let line = &self.source[line_start..line_end];
                let line = if heredoc.strip_tabs {
                    line.trim_start_matches('\t')
                } else {
                    line
                };
                if line == heredoc.delimiter {
                    let body = &self.source[body_start..line_start];
                    if !heredoc.quoted && heredoc_body_is_dynamic(body) {
                        self.has_dynamic_words = true;
                        if let Some(command) = self.commands.get_mut(heredoc.command_index) {
                            command.has_dynamic_words = true;
                        }
                    }
                    closed = true;
                    break;
                }
            }
            if !closed {
                return self.fail();
            }
        }
    }

    fn parse_word(&mut self) -> Word {
        let start = self.pos;
        let mut value: Vec<u8> = Vec::new();
        let mut dynamic = false;
        let mut has_unquoted_glob = false;
        // extglob 只认紧贴在未加引号字符后的 `(`
        let mut previous_unquoted = None;

        while let Some(c) = self.peek() {
            let current_unquoted = previous_unquoted.take();
            match c {
                b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b')' => break,
                b'<' | b'>' => {
                    if self.peek_at(1) != Some(b'(') {
                        break;
                    }
                    let from = self.pos;
                    self.pos += 1;
                    self.skip_parens();
                    dynamic = true;
                    value.extend_from_slice(&self.bytes[from..self.pos]);
                }
                b'(' => {
                    if !matches!(current_unquoted, Some(b'?' | b'*' | b'+' | b'@' | b'!')) {
                        break;
                    }
                    let from = self.pos;
                    self.skip_parens();
                    dynamic = true;
                    value.extend_from_slice(&self.bytes[from..self.pos]);
                }
                b'\\' => match self.peek_at(1) {
                    Some(b'\n') => self.pos += 2,
                    Some(next) => {
                        value.push(next);
                        self.pos += 2;
                    }
                    None => {
                        self.fail();
                        break;
                    }
                },
                b'\'' => {
                    let Some(close) = self.bytes[self.pos + 1..].iter().position(|b| *b == b'\'')
                    else {
                        self.fail();
                        break;
                    };
                    value.extend_from_slice(&self.bytes[self.pos + 1..self.pos + 1 + close]);
                    self.pos += close + 2;
                }
                b'"' => {
                    self.pos += 1;
                    self.parse_double_quoted(&mut value, &mut dynamic);
                }
                b'`' => {
                    let from = self.pos;
                    self.skip_backticks();
                    dynamic = true;
                    value.extend_from_slice(&self.bytes[from..self.pos]);
                }
                b'$' => match self.peek_at(1) {
                    Some(b'\'') => {
                        self.pos += 2;
                        self.parse_ansi_c_quoted(&mut value);
                    }
                    Some(b'"') => {
                        self.pos += 2;
                        self.parse_double_quoted(&mut value, &mut dynamic);
                    }
                    _ => {
                        if !self.parse_expansion(&mut value, &mut dynamic) {
                            value.push(b'$');
                            self.pos += 1;
                        }
                    }
                },
                b'{' => {
                    if let Some(end) = self.brace_expansion_end() {
                        dynamic = true;
                        value.extend_from_slice(&self.bytes[self.pos..end]);
                        self.pos = end;
                    } else {
                        value.push(c);
                        self.pos += 1;
                    }
                }
                _ => {
                    if matches!(c, b'*' | b'?' | b'[') {
                        has_unquoted_glob = true;
                    }
                    value.push(c);
                    self.pos += 1;
                    previous_unquoted = Some(c);
                }
            }
            if self.stopped {
                break;
            }
        }

        Word {
            value: String::from_utf8_lossy(&value).into_owned(),
            dynamic,
            has_unquoted_glob,
            start,
            end: self.pos,
        }
    }

    /// 光标在开引号之后；吃掉闭引号。
    fn parse_double_quoted(&mut self, value: &mut Vec<u8>, dynamic: &mut bool) {
        while let Some(c) = self.peek() {
            match c {
                b'"' => {
                    self.pos += 1;
                    return;
                }
                b'\\' => match self.peek_at(1) {
                    Some(b'\n') => self.pos += 2,
                    Some(next @ (b'$' | b'`' | b'"' | b'\\')) => {
                        value.push(next);
                        self.pos += 2;
                    }
                    _ => {
                        value.push(b'\\');
                        self.pos += 1;
                    }
                },
                b'$' => {
                    if !self.parse_expansion(value, dynamic) {
                        value.push(b'$');
                        self.pos += 1;
                    }
                    if self.stopped {
                        return;
                    }
                }
                b'`' => {
                    let from = self.pos;
                    self.skip_backticks();
                    *dynamic = true;
                    value.extend_from_slice(&self.bytes[from..self.pos]);
                    if self.stopped {
                        return;
                    }
                }
                _ => {
                    value.push(c);
                    self.pos += 1;
                }
            }
        }
        self.fail();
    }

    /// `$'…'`：解码常见转义。光标在开引号之后。
    fn parse_ansi_c_quoted(&mut self, value: &mut Vec<u8>) {
        while let Some(c) = self.peek() {
            self.pos += 1;
            match c {
                b'\'' => return,
                b'\\' => {
                    let Some(escape) = self.peek() else { break };
                    self.pos += 1;
                    match escape {
                        b'a' => value.push(0x07),
                        b'b' => value.push(0x08),
                        b'e' | b'E' => value.push(0x1b),
                        b'f' => value.push(0x0c),
                        b'n' => value.push(b'\n'),
                        b'r' => value.push(b'\r'),
                        b't' => value.push(b'\t'),
                        b'v' => value.push(0x0b),
                        b'x' => {
                            let code = self.take_digits(2, 16);
                            value.push(code.unwrap_or(0) as u8);
                        }
                        b'u' | b'U' => {
                            let width = if escape == b'u' { 4 } else { 8 };
                            if let Some(ch) = self.take_digits(width, 16).and_then(char::from_u32) {
                                value.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                            }
                        }
                        b'0'..=b'7' => {
                            self.pos -= 1;
                            let code = self.take_digits(3, 8);
                            value.push(code.unwrap_or(0) as u8);
                        }
                        other => value.push(other),
                    }
                }
                other => value.push(other),
            }
        }
        self.fail();
    }

    fn take_digits(&mut self, max: usize, radix: u32) -> Option<u32> {
        let start = self.pos;
        while self.pos - start < max && self.peek().is_some_and(|c| (c as char).is_digit(radix)) {
            self.pos += 1;
        }
        u32::from_str_radix(&self.source[start..self.pos], radix).ok()
    }

    /// 光标在 `$` 上。是展开时吃掉整段、记动态并返回 true；孤立的 `$` 返回 false。
    fn parse_expansion(&mut self, value: &mut Vec<u8>, dynamic: &mut bool) -> bool {
        let from = self.pos;
        match self.peek_at(1) {
            Some(b'(') => {
                self.pos += 1;
                self.skip_parens();
            }
            Some(b'{') => {
                self.pos += 1;
                self.skip_braces();
            }
            Some(c) if c.is_ascii_alphabetic() || c == b'_' => {
                self.pos += 2;
                while self
                    .peek()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    self.pos += 1;
                }
            }
            Some(c)
                if c.is_ascii_digit()
                    || matches!(c, b'@' | b'*' | b'#' | b'?' | b'-' | b'$' | b'!') =>
            {
                self.pos += 2;
            }
            _ => return false,
        }
        *dynamic = true;
        value.extend_from_slice(&self.bytes[from..self.pos]);
        true
    }

    /// 光标在 `(` 上，跳到配对的 `)` 之后。
    fn skip_parens(&mut self) {
        let mut depth = 0usize;
        while let Some(c) = self.peek() {
            match c {
                b'(' => {
                    depth += 1;
                    self.pos += 1;
                }
                b')' => {
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        return;
                    }
                }
                _ => {
                    self.skip_quoted_or_one();
                    if self.stopped {
                        return;
                    }
                }
            }
        }
        self.fail();
    }

    /// 光标在 `{` 上，跳到配对的 `}` 之后。
    fn skip_braces(&mut self) {
        let mut depth = 0usize;
        while let Some(c) = self.peek() {
            match c {
                b'{' => {
                    depth += 1;
                    self.pos += 1;
                }
                b'}' => {
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        return;
                    }
                }
                _ => {
                    self.skip_quoted_or_one();
                    if self.stopped {
                        return;
                    }
                }
            }
        }
        self.fail();
    }

    fn skip_quoted_or_one(&mut self) {
        match self.peek() {
            Some(b'\\') => self.pos = (self.pos + 2).min(self.bytes.len()),
            Some(b'\'') => match self.bytes[self.pos + 1..].iter().position(|c| *c == b'\'') {
                Some(close) => self.pos += close + 2,
                None => self.fail(),
            },
            Some(b'"') => {
                self.pos += 1;
                let mut ignored = Vec::new();
                let mut dynamic = false;
                self.parse_double_quoted(&mut ignored, &mut dynamic);
            }
            Some(b'`') => self.skip_backticks(),
            Some(_) => self.pos += 1,
            None => {}
        }
    }

    /// 光标在开反引号上。
    fn skip_backticks(&mut self) {
        self.pos += 1;
        while let Some(c) = self.peek() {
            match c {
                b'\\' => self.pos = (self.pos + 2).min(self.bytes.len()),
                b'`' => {
                    self.pos += 1;
                    return;
                }
                _ => self.pos += 1,
            }
        }
        self.fail();
    }

    /// 光标在未加引号的 `{` 上：是花括号展开时返回结束位置。`{}` 和普通 `{x}` 不是。
    fn brace_expansion_end(&self) -> Option<usize> {
        let mut depth = 0usize;
        let mut expands = false;
        let mut index = self.pos;
        while let Some(&c) = self.bytes.get(index) {
            match c {
                b'\\' => index += 1,
                b'\'' | b'"' => {
                    // 引号里的空白不打断展开：`{a,"b c"}` 仍然是两个词
                    let close = self.bytes[index + 1..].iter().position(|b| *b == c)?;
                    index += close + 1;
                }
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return expands.then_some(index + 1);
                    }
                }
                b',' if depth == 1 => expands = true,
                b'.' if depth == 1 && self.bytes.get(index + 1) == Some(&b'.') => expands = true,
                b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')' => {
                    return None
                }
                _ => {}
            }
            index += 1;
        }
        None
    }
}

/// 未加引号定界符的 here-document 正文仍会做展开。
fn heredoc_body_is_dynamic(body: &str) -> bool {
    let bytes = body.as_bytes();
    let mut index = 0;
    while let Some(&c) = bytes.get(index) {
        match c {
            b'\\' => index += 1,
            b'`' => return true,
            b'$' => {
                if let Some(&next) = bytes.get(index + 1) {
                    if next.is_ascii_alphanumeric()
                        || matches!(
                            next,
                            b'_' | b'(' | b'{' | b'@' | b'*' | b'#' | b'?' | b'-' | b'$' | b'!'
                        )
                    {
                        return true;
                    }
                }
            }
            _ => {}
        }
        index += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(analysis: &BashAnalysis, index: usize) -> Vec<&str> {
        analysis.commands[index]
            .argv
            .iter()
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn empty_commands_produce_an_empty_analysis() {
        assert_eq!(analyze_bash_command("   \n "), BashAnalysis::default());
    }

    #[test]
    fn overlong_commands_are_parse_errors() {
        let analysis = analyze_bash_command(&"a".repeat(10_001));
        assert!(analysis.has_parse_errors);
        assert!(analysis.commands.is_empty());
        assert!(!analyze_bash_command(&"a".repeat(10_000)).has_parse_errors);
    }

    #[test]
    fn collects_lists_pipelines_and_operators() {
        let analysis = analyze_bash_command("ls -la && cat a | wc -l; echo done || true\npwd");
        assert!(is_permission_safe(&analysis), "{analysis:?}");
        let operators: Vec<_> = analysis
            .commands
            .iter()
            .map(|c| c.operator_before)
            .collect();
        assert_eq!(
            operators,
            vec![
                None,
                Some(BashOperator::And),
                Some(BashOperator::Pipe),
                Some(BashOperator::Sequence),
                Some(BashOperator::Or),
                Some(BashOperator::Sequence),
            ]
        );
        assert_eq!(argv(&analysis, 0), ["ls", "-la"]);
        assert_eq!(analysis.commands[2].name, "wc");
        assert_eq!(analysis.commands[1].command_text, "cat a");
    }

    #[test]
    fn quotes_are_removed_from_values_and_kept_in_positions() {
        let analysis = analyze_bash_command(r#"grep "a b" 'c d' e\ f $'g\th'"#);
        assert!(is_permission_safe(&analysis), "{analysis:?}");
        assert_eq!(argv(&analysis, 0), ["grep", "a b", "c d", "e f", "g\th"]);
        let second = &analysis.commands[0].words[1];
        assert_eq!(
            &r#"grep "a b" 'c d' e\ f $'g\th'"#[second.start..second.end],
            "\"a b\""
        );
    }

    #[test]
    fn expansions_are_dynamic() {
        for command in [
            "echo $HOME",
            "echo ${HOME}",
            "echo \"$HOME\"",
            "echo $(date)",
            "echo `date`",
            "echo $((1+1))",
            "echo {a,b}",
            "echo {1..3}",
            "echo {a,\"b c\"}",
            "ls @(a|b)",
            "diff <(ls) >(cat)",
            "cat <<EOF\n$HOME\nEOF\n",
            "cat > $FILE",
        ] {
            let analysis = analyze_bash_command(command);
            assert!(analysis.has_dynamic_words, "{command}: {analysis:?}");
            assert!(!is_permission_safe(&analysis), "{command}");
        }
    }

    #[test]
    fn plain_globs_and_literal_braces_stay_static() {
        for command in [
            "ls *.rs",
            "find . -exec cat {} +",
            "echo '$HOME'",
            "echo \\$HOME",
            "echo 5$",
            "cat <<'EOF'\n$HOME\nEOF\n",
        ] {
            let analysis = analyze_bash_command(command);
            assert!(is_permission_safe(&analysis), "{command}: {analysis:?}");
        }
        let glob = analyze_bash_command("ls *.rs");
        assert!(glob.commands[0].words[1].has_unquoted_glob);
        assert!(!analyze_bash_command("ls '*.rs'").commands[0].words[1].has_unquoted_glob);
    }

    #[test]
    fn compound_commands_are_unsupported() {
        for (command, node) in [
            ("if true; then ls; fi", "If"),
            ("for f in a; do ls; done", "For"),
            ("while true; do ls; done", "While"),
            ("case a in a) ;; esac", "Case"),
            ("(ls)", "Subshell"),
            ("{ ls; }", "BraceGroup"),
            ("((1+1))", "ArithmeticCommand"),
            ("[[ -f a ]]", "TestCommand"),
            ("f() { ls; }", "Function"),
            ("function f { ls; }", "Function"),
            ("ls &", "background"),
            ("A=(1 2) ls", "ArrayAssignment"),
        ] {
            let analysis = analyze_bash_command(command);
            assert!(analysis.has_unsupported_syntax, "{command}: {analysis:?}");
            assert!(
                analysis.unsupported_node_types.iter().any(|n| n == node),
                "{command}: {analysis:?}"
            );
            assert!(!is_permission_safe(&analysis));
        }
    }

    #[test]
    fn broken_syntax_is_reported() {
        for command in [
            "echo 'open",
            "echo \"open",
            "echo $(ls",
            "echo `ls",
            "echo ${a",
            "| ls",
            "ls |",
            "&& ls",
            "ls &&",
            "ls ;; ls",
            "ls )",
            "cat <",
            "fi",
            "done",
            "cat <<EOF\nno end",
        ] {
            let analysis = analyze_bash_command(command);
            assert!(analysis.has_parse_errors, "{command}: {analysis:?}");
        }
    }

    #[test]
    fn redirects_record_descriptor_operator_and_target() {
        let analysis = analyze_bash_command("cmd 2>&1 >out.txt <in &>>all <<<word");
        let redirects = &analysis.commands[0].redirects;
        assert_eq!(redirects.len(), 5);
        assert_eq!(
            redirects[0],
            BashRedirect {
                fd: Some(2),
                operator: ">&".into(),
                target: "1".into()
            }
        );
        assert_eq!(
            redirects[1],
            BashRedirect {
                fd: None,
                operator: ">".into(),
                target: "out.txt".into()
            }
        );
        assert_eq!(redirects[3].operator, "&>>");
        assert_eq!(redirects[4].operator, "<<<");
        assert!(analysis.has_redirects);
        assert!(analysis.commands[0].has_redirects);
        assert_eq!(argv(&analysis, 0), ["cmd"]);
    }

    #[test]
    fn digits_only_form_a_descriptor_when_touching_the_operator() {
        let analysis = analyze_bash_command("echo 2 > a");
        assert_eq!(argv(&analysis, 0), ["echo", "2"]);
        assert_eq!(analysis.commands[0].redirects[0].fd, None);
    }

    #[test]
    fn assignments_are_only_a_prefix() {
        let analysis = analyze_bash_command("FOO=1 BAR+=2 cmd BAZ=3");
        let command = &analysis.commands[0];
        assert_eq!(command.env_assignments.len(), 2);
        assert_eq!(
            command.env_assignments[0],
            EnvAssignment {
                name: Some("FOO".into()),
                value: Some("1".into())
            }
        );
        assert_eq!(command.env_assignments[1].name.as_deref(), Some("BAR"));
        assert_eq!(command.name, "cmd");
        assert_eq!(argv(&analysis, 0), ["cmd", "BAZ=3"]);
        assert!(command.has_assignment_prefix);

        let bare = analyze_bash_command("FOO=bar");
        assert!(bare.commands[0].argv.is_empty());
        assert_eq!(bare.commands[0].name, "");
    }

    #[test]
    fn time_stays_out_of_argv_but_is_kept_in_words() {
        let analysis = analyze_bash_command("time ls -la");
        assert_eq!(argv(&analysis, 0), ["ls", "-la"]);
        assert_eq!(analysis.commands[0].words[0].value, "time");
        // `time -o file` 的 -o 不被吞掉，所以不会被当成 ls 这样的只读命令
        assert_eq!(
            argv(&analyze_bash_command("time -o f ls"), 0),
            ["-o", "f", "ls"]
        );
        // 单独的 time 是普通命令
        assert_eq!(argv(&analyze_bash_command("time"), 0), ["time"]);
    }

    #[test]
    fn negation_and_comments_are_transparent() {
        let analysis = analyze_bash_command("! grep a b # trailing\n# whole line\nls");
        assert_eq!(analysis.commands.len(), 2);
        assert_eq!(argv(&analysis, 0), ["grep", "a", "b"]);
    }

    #[test]
    fn heredoc_bodies_do_not_become_commands() {
        let analysis = analyze_bash_command("cat <<-EOF\n\trm -rf /\n\tEOF\nls");
        assert_eq!(analysis.commands.len(), 2);
        assert_eq!(analysis.commands[1].name, "ls");
        assert!(!analysis.has_parse_errors);
    }

    #[test]
    fn line_continuations_join_words() {
        let analysis = analyze_bash_command("echo a\\\nb c \\\n d");
        assert_eq!(argv(&analysis, 0), ["echo", "ab", "c", "d"]);
    }

    #[test]
    fn multibyte_text_survives() {
        let analysis = analyze_bash_command("grep '你好' 文件.txt");
        assert_eq!(argv(&analysis, 0), ["grep", "你好", "文件.txt"]);
    }

    #[test]
    fn literal_word_tracks_quotes_and_expansion() {
        let word = literal_posix_word("a\"b c\"\\$d", 0, 9);
        assert_eq!(word.value, "ab c$d");
        assert!(!word.dynamic);
        assert!(literal_posix_word("~/x", 0, 3).dynamic);
        assert!(literal_posix_word("'open", 0, 5).dynamic);
        assert!(literal_posix_word("end\\", 0, 4).dynamic);
        let glob = literal_posix_word("*.rs", 0, 4);
        assert!(glob.has_unquoted_glob && glob.dynamic);
    }
}
