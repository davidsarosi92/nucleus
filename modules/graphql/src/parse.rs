// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! GraphQL's executable documents (the specification, October 2021, §2),
//! read into a tree: operations, fragments, selections, arguments,
//! variables and directives.  Written here: a lexer over the source's
//! characters and a recursive descent parser, bounded in how deep it
//! nests (a hostile document cannot exhaust the stack).

use std::fmt;

/// How deep selections, values and types may nest.
pub const MAX_DEPTH: usize = 64;

/// A document: its operations and fragments.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Document {
    /// Its operations, in order.
    pub operations: Vec<Operation>,
    /// Its fragments, in order.
    pub fragments: Vec<Fragment>,
}

/// What an operation does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpKind {
    /// `query` (or a bare selection set).
    Query,
    /// `mutation`.
    Mutation,
    /// `subscription`.
    Subscription,
}

/// An operation.
#[derive(Clone, Debug, PartialEq)]
pub struct Operation {
    /// Query, mutation or subscription.
    pub kind: OpKind,
    /// Its name, if it has one.
    pub name: Option<String>,
    /// The variables it declares.
    pub variables: Vec<VariableDef>,
    /// Its directives.
    pub directives: Vec<Directive>,
    /// What it selects.
    pub selection: Vec<Selection>,
}

/// A variable an operation declares.
#[derive(Clone, Debug, PartialEq)]
pub struct VariableDef {
    /// Its name, without `$`.
    pub name: String,
    /// Its type.
    pub ty: Type,
    /// Its default, if any.
    pub default: Option<Value>,
}

/// A type reference: `Int`, `[Int]`, `Int!`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    /// A named type.
    Named(String),
    /// A list of a type.
    List(Box<Type>),
    /// A type that is never null.
    NonNull(Box<Type>),
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::Named(n) => f.write_str(n),
            Type::List(t) => write!(f, "[{t}]"),
            Type::NonNull(t) => write!(f, "{t}!"),
        }
    }
}

/// One selection.
#[derive(Clone, Debug, PartialEq)]
pub enum Selection {
    /// A field.
    Field(Field),
    /// `...Name`: a fragment spread.
    Spread {
        /// The fragment's name.
        name: String,
        /// Its directives.
        directives: Vec<Directive>,
    },
    /// `... on Type { … }` (or without a type).
    Inline {
        /// The type it applies to, if named.
        on: Option<String>,
        /// Its directives.
        directives: Vec<Directive>,
        /// What it selects.
        selection: Vec<Selection>,
    },
}

/// A field selected.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    /// Where it is in the document: line and column (from 1).
    pub at: (usize, usize),
    /// Its alias, if any: the key of its answer.
    pub alias: Option<String>,
    /// Its name.
    pub name: String,
    /// Its arguments, in order.
    pub arguments: Vec<(String, Value)>,
    /// Its directives.
    pub directives: Vec<Directive>,
    /// What it selects of its value (empty for a scalar).
    pub selection: Vec<Selection>,
}

impl Field {
    /// The key its answer goes under: the alias, else the name.
    pub fn key(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }

    /// An argument's value.
    pub fn argument(&self, name: &str) -> Option<&Value> {
        self.arguments
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v)
    }
}

/// A directive: `@skip(if: $x)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Directive {
    /// Its name, without `@`.
    pub name: String,
    /// Its arguments.
    pub arguments: Vec<(String, Value)>,
}

/// A fragment: `fragment Name on Type { … }`.
#[derive(Clone, Debug, PartialEq)]
pub struct Fragment {
    /// Its name.
    pub name: String,
    /// The type it applies to.
    pub on: String,
    /// Its directives.
    pub directives: Vec<Directive>,
    /// What it selects.
    pub selection: Vec<Selection>,
}

/// A value written in the document.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// `$name`.
    Variable(String),
    /// An integer.
    Int(i64),
    /// A float.
    Float(f64),
    /// A string.
    String(String),
    /// `true`, `false`.
    Boolean(bool),
    /// `null`.
    Null,
    /// An enum value: a name other than `true`, `false`, `null`.
    Enum(String),
    /// A list.
    List(Vec<Value>),
    /// An input object: fields in order.
    Object(Vec<(String, Value)>),
}

/// Why a document could not be read, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxError {
    /// What was wrong.
    pub message: String,
    /// Its line (from 1).
    pub line: usize,
    /// Its column (from 1, in characters).
    pub column: usize,
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Syntax Error: {} ({}:{})",
            self.message, self.line, self.column
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Punct(char),
    Spread,
    Name(String),
    Int(i64),
    Float(f64),
    Str(String),
    End,
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Token::Punct(c) => write!(f, "\"{c}\""),
            Token::Spread => f.write_str("\"...\""),
            Token::Name(n) => write!(f, "Name \"{n}\""),
            Token::Int(i) => write!(f, "Int \"{i}\""),
            Token::Float(x) => write!(f, "Float \"{x}\""),
            Token::Str(_) => f.write_str("String"),
            Token::End => f.write_str("<EOF>"),
        }
    }
}

struct Lexer<'a> {
    chars: std::iter::Peekable<std::str::CharIndices<'a>>,
    src: &'a str,
    line: usize,
    line_start: usize,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            chars: src.char_indices().peekable(),
            src,
            line: 1,
            line_start: 0,
        }
    }

    fn here(&mut self) -> (usize, usize) {
        let at = self.chars.peek().map_or(self.src.len(), |&(i, _)| i);
        (self.line, self.src[self.line_start..at].chars().count() + 1)
    }

    fn error(&mut self, message: impl Into<String>) -> SyntaxError {
        let (line, column) = self.here();
        SyntaxError {
            message: message.into(),
            line,
            column,
        }
    }

    fn bump(&mut self) -> Option<char> {
        let (i, c) = self.chars.next()?;
        if c == '\n' || (c == '\r' && self.chars.peek().is_none_or(|&(_, n)| n != '\n')) {
            self.line += 1;
            self.line_start = i + c.len_utf8();
        }
        Some(c)
    }

    fn peek(&mut self) -> Option<char> {
        self.chars.peek().map(|&(_, c)| c)
    }

    /// Skips what is ignored: white space, line terminators, commas,
    /// comments, a byte order mark.
    fn skip(&mut self) {
        while let Some(c) = self.peek() {
            match c {
                ' ' | '\t' | '\n' | '\r' | ',' | '\u{feff}' => {
                    self.bump();
                }
                '#' => {
                    while self.peek().is_some_and(|c| c != '\n' && c != '\r') {
                        self.bump();
                    }
                }
                _ => break,
            }
        }
    }

    /// The next token, and where it starts.
    fn next(&mut self) -> Result<(Token, (usize, usize)), SyntaxError> {
        self.skip();
        let at = self.here();
        let Some(c) = self.peek() else {
            return Ok((Token::End, at));
        };
        let token = match c {
            '!' | '$' | '&' | '(' | ')' | ':' | '=' | '@' | '[' | ']' | '{' | '|' | '}' => {
                self.bump();
                Token::Punct(c)
            }
            '.' => {
                for _ in 0..3 {
                    if self.bump() != Some('.') {
                        return Err(self.error("expected \"...\""));
                    }
                }
                Token::Spread
            }
            '_' | 'a'..='z' | 'A'..='Z' => {
                let mut name = String::new();
                while let Some(c) = self
                    .peek()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                {
                    name.push(c);
                    self.bump();
                }
                Token::Name(name)
            }
            '-' | '0'..='9' => self.number()?,
            '"' => self.string()?,
            other => return Err(self.error(format!("unexpected character {other:?}"))),
        };
        Ok((token, at))
    }

    fn digits(&mut self, out: &mut String) -> bool {
        let mut any = false;
        while let Some(d) = self.peek().filter(char::is_ascii_digit) {
            out.push(d);
            self.bump();
            any = true;
        }
        any
    }

    fn number(&mut self) -> Result<Token, SyntaxError> {
        let mut text = String::new();
        if self.peek() == Some('-') {
            text.push('-');
            self.bump();
        }
        let first = self.peek();
        if !self.digits(&mut text) {
            return Err(self.error("expected a digit"));
        }
        if first == Some('0') && text.trim_start_matches('-').len() > 1 {
            return Err(self.error("a number does not start with 0"));
        }
        let mut float = false;
        if self.peek() == Some('.') {
            float = true;
            text.push('.');
            self.bump();
            if !self.digits(&mut text) {
                return Err(self.error("expected a digit after \".\""));
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            float = true;
            text.push('e');
            self.bump();
            if let Some(s @ ('+' | '-')) = self.peek() {
                text.push(s);
                self.bump();
            }
            if !self.digits(&mut text) {
                return Err(self.error("expected a digit in the exponent"));
            }
        }
        // A number runs into no name and no further ".".
        if self
            .peek()
            .is_some_and(|c| c == '.' || c == '_' || c.is_ascii_alphabetic())
        {
            return Err(self.error("a number runs into what follows"));
        }
        if float {
            text.parse()
                .map(Token::Float)
                .map_err(|_| self.error("a malformed float"))
        } else {
            text.parse()
                .map(Token::Int)
                .map_err(|_| self.error("an integer out of range"))
        }
    }

    fn string(&mut self) -> Result<Token, SyntaxError> {
        self.bump();
        let rest = &self.src[self.chars.peek().map_or(self.src.len(), |&(i, _)| i)..];
        if rest.starts_with("\"\"") {
            self.bump();
            self.bump();
            return self.block_string();
        }
        let mut out = String::new();
        loop {
            match self.bump() {
                None | Some('\n' | '\r') => return Err(self.error("an unterminated string")),
                Some('"') => return Ok(Token::Str(out)),
                Some('\\') => match self.bump() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('/') => out.push('/'),
                    Some('b') => out.push('\u{8}'),
                    Some('f') => out.push('\u{c}'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('u') => {
                        let c = self.unicode()?;
                        out.push(c);
                    }
                    _ => return Err(self.error("a malformed escape")),
                },
                Some(c) => out.push(c),
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, SyntaxError> {
        let mut v = 0;
        for _ in 0..4 {
            let d = self
                .bump()
                .and_then(|c| c.to_digit(16))
                .ok_or_else(|| self.error("a malformed \\u escape"))?;
            v = v * 16 + d;
        }
        Ok(v)
    }

    /// `\uXXXX` (a surrogate pair as two) or `\u{…}`.
    fn unicode(&mut self) -> Result<char, SyntaxError> {
        if self.peek() == Some('{') {
            self.bump();
            let mut v: u32 = 0;
            let mut n = 0;
            loop {
                match self.bump() {
                    Some('}') if n > 0 => break,
                    Some(c) if c.is_ascii_hexdigit() && n < 8 => {
                        v = v * 16 + c.to_digit(16).unwrap_or(0);
                        n += 1;
                    }
                    _ => return Err(self.error("a malformed \\u{…} escape")),
                }
            }
            return char::from_u32(v).ok_or_else(|| self.error("not a Unicode scalar value"));
        }
        let hi = self.hex4()?;
        if (0xd800..0xdc00).contains(&hi) {
            if self.bump() != Some('\\') || self.bump() != Some('u') {
                return Err(self.error("a lone surrogate"));
            }
            let lo = self.hex4()?;
            if !(0xdc00..0xe000).contains(&lo) {
                return Err(self.error("a lone surrogate"));
            }
            let c = 0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00);
            return char::from_u32(c).ok_or_else(|| self.error("not a Unicode scalar value"));
        }
        char::from_u32(hi).ok_or_else(|| self.error("a lone surrogate"))
    }

    /// `"""…"""`: raw but for `\"""`, its indentation removed (§2.9.4).
    fn block_string(&mut self) -> Result<Token, SyntaxError> {
        let mut raw = String::new();
        loop {
            let rest_at = self.chars.peek().map_or(self.src.len(), |&(i, _)| i);
            let rest = &self.src[rest_at..];
            if rest.starts_with("\"\"\"") {
                for _ in 0..3 {
                    self.bump();
                }
                return Ok(Token::Str(block_value(&raw)));
            }
            if rest.starts_with("\\\"\"\"") {
                for _ in 0..4 {
                    self.bump();
                }
                raw.push_str("\"\"\"");
                continue;
            }
            match self.bump() {
                None => return Err(self.error("an unterminated block string")),
                Some(c) => raw.push(c),
            }
        }
    }
}

/// A block string's value: common indentation removed, blank first and
/// last lines dropped (§2.9.4 BlockStringValue).
fn block_value(raw: &str) -> String {
    let lines: Vec<&str> = raw
        .split("\r\n")
        .flat_map(|l| l.split(['\n', '\r']))
        .collect();
    let indent = |l: &str| l.len() - l.trim_start_matches([' ', '\t']).len();
    let common = lines
        .iter()
        .skip(1)
        .filter(|l| l.chars().any(|c| c != ' ' && c != '\t'))
        .map(|l| indent(l))
        .min();
    let mut out: Vec<String> = lines
        .iter()
        .enumerate()
        .map(|(i, l)| match common {
            Some(n) if i > 0 => l.get(n.min(l.len())..).unwrap_or("").to_string(),
            _ => l.to_string(),
        })
        .collect();
    let blank = |l: &String| l.chars().all(|c| c == ' ' || c == '\t');
    while out.first().is_some_and(blank) {
        out.remove(0);
    }
    while out.last().is_some_and(blank) {
        out.pop();
    }
    out.join("\n")
}

struct Parser<'a> {
    lexer: Lexer<'a>,
    token: Token,
    at: (usize, usize),
    depth: usize,
}

/// Reads an executable document.
pub fn parse(src: &str) -> Result<Document, SyntaxError> {
    let mut lexer = Lexer::new(src);
    let (token, at) = lexer.next()?;
    let mut p = Parser {
        lexer,
        token,
        at,
        depth: 0,
    };
    let mut doc = Document::default();
    if p.token == Token::End {
        return Err(p.error("a document with no definitions"));
    }
    while p.token != Token::End {
        match &p.token {
            Token::Punct('{') => {
                let selection = p.selection_set()?;
                doc.operations.push(Operation {
                    kind: OpKind::Query,
                    name: None,
                    variables: Vec::new(),
                    directives: Vec::new(),
                    selection,
                });
            }
            Token::Name(n) if n == "fragment" => {
                p.advance()?;
                let name = p.name()?;
                if name == "on" {
                    return Err(p.error("a fragment is not named \"on\""));
                }
                p.keyword("on")?;
                let on = p.name()?;
                let directives = p.directives()?;
                let selection = p.selection_set()?;
                doc.fragments.push(Fragment {
                    name,
                    on,
                    directives,
                    selection,
                });
            }
            Token::Name(n) if matches!(n.as_str(), "query" | "mutation" | "subscription") => {
                let kind = match n.as_str() {
                    "query" => OpKind::Query,
                    "mutation" => OpKind::Mutation,
                    _ => OpKind::Subscription,
                };
                p.advance()?;
                let name = match &p.token {
                    Token::Name(_) => Some(p.name()?),
                    _ => None,
                };
                let variables = p.variable_defs()?;
                let directives = p.directives()?;
                let selection = p.selection_set()?;
                doc.operations.push(Operation {
                    kind,
                    name,
                    variables,
                    directives,
                    selection,
                });
            }
            other => {
                let other = other.to_string();
                return Err(p.error(format!("unexpected {other}")));
            }
        }
    }
    Ok(doc)
}

impl Parser<'_> {
    fn error(&self, message: impl Into<String>) -> SyntaxError {
        SyntaxError {
            message: message.into(),
            line: self.at.0,
            column: self.at.1,
        }
    }

    fn advance(&mut self) -> Result<(), SyntaxError> {
        let (token, at) = self.lexer.next()?;
        self.token = token;
        self.at = at;
        Ok(())
    }

    fn deeper(&mut self) -> Result<(), SyntaxError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.error(format!("nested deeper than {MAX_DEPTH}")));
        }
        Ok(())
    }

    fn expect(&mut self, c: char) -> Result<(), SyntaxError> {
        if self.token != Token::Punct(c) {
            let got = self.token.to_string();
            return Err(self.error(format!("expected \"{c}\", found {got}")));
        }
        self.advance()
    }

    fn eat(&mut self, c: char) -> Result<bool, SyntaxError> {
        if self.token == Token::Punct(c) {
            self.advance()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn name(&mut self) -> Result<String, SyntaxError> {
        let Token::Name(n) = &self.token else {
            let got = self.token.to_string();
            return Err(self.error(format!("expected Name, found {got}")));
        };
        let n = n.clone();
        self.advance()?;
        Ok(n)
    }

    fn keyword(&mut self, word: &str) -> Result<(), SyntaxError> {
        if !matches!(&self.token, Token::Name(n) if n == word) {
            let got = self.token.to_string();
            return Err(self.error(format!("expected \"{word}\", found {got}")));
        }
        self.advance()
    }

    fn variable_defs(&mut self) -> Result<Vec<VariableDef>, SyntaxError> {
        let mut out = Vec::new();
        if !self.eat('(')? {
            return Ok(out);
        }
        loop {
            self.expect('$')?;
            let name = self.name()?;
            self.expect(':')?;
            let ty = self.ty()?;
            let default = if self.eat('=')? {
                Some(self.value(true)?)
            } else {
                None
            };
            // Directives on a variable are read and not kept.
            self.directives()?;
            out.push(VariableDef { name, ty, default });
            if self.eat(')')? {
                return Ok(out);
            }
        }
    }

    fn ty(&mut self) -> Result<Type, SyntaxError> {
        self.deeper()?;
        let t = if self.eat('[')? {
            let inner = self.ty()?;
            self.expect(']')?;
            Type::List(Box::new(inner))
        } else {
            Type::Named(self.name()?)
        };
        self.depth -= 1;
        Ok(if self.eat('!')? {
            Type::NonNull(Box::new(t))
        } else {
            t
        })
    }

    fn directives(&mut self) -> Result<Vec<Directive>, SyntaxError> {
        let mut out = Vec::new();
        while self.eat('@')? {
            let name = self.name()?;
            let arguments = self.arguments()?;
            out.push(Directive { name, arguments });
        }
        Ok(out)
    }

    fn arguments(&mut self) -> Result<Vec<(String, Value)>, SyntaxError> {
        let mut out = Vec::new();
        if !self.eat('(')? {
            return Ok(out);
        }
        loop {
            let name = self.name()?;
            self.expect(':')?;
            let v = self.value(false)?;
            out.push((name, v));
            if self.eat(')')? {
                return Ok(out);
            }
        }
    }

    /// A value; `constant`: no variables (a default's).
    fn value(&mut self, constant: bool) -> Result<Value, SyntaxError> {
        self.deeper()?;
        let v = match self.token.clone() {
            Token::Punct('$') if !constant => {
                self.advance()?;
                Value::Variable(self.name()?)
            }
            Token::Int(i) => {
                self.advance()?;
                Value::Int(i)
            }
            Token::Float(x) => {
                self.advance()?;
                Value::Float(x)
            }
            Token::Str(s) => {
                self.advance()?;
                Value::String(s)
            }
            Token::Name(n) => {
                self.advance()?;
                match n.as_str() {
                    "true" => Value::Boolean(true),
                    "false" => Value::Boolean(false),
                    "null" => Value::Null,
                    _ => Value::Enum(n),
                }
            }
            Token::Punct('[') => {
                self.advance()?;
                let mut items = Vec::new();
                while !self.eat(']')? {
                    items.push(self.value(constant)?);
                }
                Value::List(items)
            }
            Token::Punct('{') => {
                self.advance()?;
                let mut fields = Vec::new();
                while !self.eat('}')? {
                    let name = self.name()?;
                    self.expect(':')?;
                    fields.push((name, self.value(constant)?));
                }
                Value::Object(fields)
            }
            other => {
                let other = other.to_string();
                return Err(self.error(format!("expected a value, found {other}")));
            }
        };
        self.depth -= 1;
        Ok(v)
    }

    fn selection_set(&mut self) -> Result<Vec<Selection>, SyntaxError> {
        self.deeper()?;
        self.expect('{')?;
        let mut out = Vec::new();
        loop {
            if self.token == Token::Punct('}') {
                if out.is_empty() {
                    return Err(self.error("an empty selection set"));
                }
                self.advance()?;
                self.depth -= 1;
                return Ok(out);
            }
            out.push(self.selection()?);
        }
    }

    fn selection(&mut self) -> Result<Selection, SyntaxError> {
        if self.token == Token::Spread {
            self.advance()?;
            return Ok(match &self.token {
                Token::Name(n) if n != "on" => {
                    let name = self.name()?;
                    let directives = self.directives()?;
                    Selection::Spread { name, directives }
                }
                _ => {
                    let on = if matches!(&self.token, Token::Name(n) if n == "on") {
                        self.advance()?;
                        Some(self.name()?)
                    } else {
                        None
                    };
                    let directives = self.directives()?;
                    let selection = self.selection_set()?;
                    Selection::Inline {
                        on,
                        directives,
                        selection,
                    }
                }
            });
        }
        let at = self.at;
        let first = self.name()?;
        let (alias, name) = if self.eat(':')? {
            (Some(first), self.name()?)
        } else {
            (None, first)
        };
        let arguments = self.arguments()?;
        let directives = self.directives()?;
        let selection = if self.token == Token::Punct('{') {
            self.selection_set()?
        } else {
            Vec::new()
        };
        Ok(Selection::Field(Field {
            at,
            alias,
            name,
            arguments,
            directives,
            selection,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(s: &Selection) -> &Field {
        match s {
            Selection::Field(f) => f,
            other => panic!("not a field: {other:?}"),
        }
    }

    #[test]
    fn documents_are_read() {
        let doc = parse(
            r#"
            # a comment
            query Posts($n: Int = 10, $who: [String!]!) @cached {
              posts(limit: $n, where: {author: {in: $who}, title: {like: "a%"}}) {
                id, title
                by: author { name ...Who }
                ... on Post @include(if: true) { body }
                ... @skip(if: false) { id }
              }
            }
            fragment Who on Author { id }
            { __typename }
            mutation { deletePosts(where: {id: {eq: -1}}) { count } }
            subscription S { posts { id } }
            "#,
        )
        .unwrap();
        assert_eq!(doc.operations.len(), 4);
        assert_eq!(doc.fragments.len(), 1);
        let q = &doc.operations[0];
        assert_eq!((q.kind, q.name.as_deref()), (OpKind::Query, Some("Posts")));
        assert_eq!(q.variables[0].default, Some(Value::Int(10)));
        assert_eq!(q.variables[1].ty.to_string(), "[String!]!");
        assert_eq!(q.directives[0].name, "cached");
        let posts = field(&q.selection[0]);
        assert_eq!(posts.argument("limit"), Some(&Value::Variable("n".into())));
        let Some(Value::Object(w)) = posts.argument("where") else {
            panic!()
        };
        assert_eq!(w[1].0, "title");
        assert_eq!(posts.selection.len(), 5);
        let by = field(&posts.selection[2]);
        assert_eq!((by.key(), by.name.as_str()), ("by", "author"));
        assert_eq!(by.at, (6, 17));
        assert!(matches!(&by.selection[1], Selection::Spread { name, .. } if name == "Who"));
        assert!(
            matches!(&posts.selection[3], Selection::Inline { on: Some(t), directives, .. }
            if t == "Post" && directives[0].name == "include")
        );
        assert!(matches!(
            &posts.selection[4],
            Selection::Inline { on: None, .. }
        ));
        assert_eq!(doc.operations[1].kind, OpKind::Query);
        assert_eq!(doc.operations[2].kind, OpKind::Mutation);
        let m = field(&doc.operations[2].selection[0]);
        let Some(Value::Object(w)) = m.argument("where") else {
            panic!()
        };
        assert_eq!(w[0].1, Value::Object(vec![("eq".into(), Value::Int(-1))]));
        assert_eq!(doc.operations[3].kind, OpKind::Subscription);
        assert_eq!(doc.fragments[0].on, "Author");
    }

    #[test]
    fn values_are_read() {
        let doc = parse(
            r#"{ f(a: 1.5e3, b: "x\"\u00e9\uD83D\uDE00\u{1F600}\n", c: [1 [true null] ENUM], d: """
                  first
                    indented
                  last
                """, e: 0, f: -0.5) }"#,
        )
        .unwrap();
        let f = field(&doc.operations[0].selection[0]);
        assert_eq!(f.argument("a"), Some(&Value::Float(1500.0)));
        assert_eq!(f.argument("b"), Some(&Value::String("x\"é😀😀\n".into())));
        assert_eq!(
            f.argument("c"),
            Some(&Value::List(vec![
                Value::Int(1),
                Value::List(vec![Value::Boolean(true), Value::Null]),
                Value::Enum("ENUM".into())
            ]))
        );
        assert_eq!(
            f.argument("d"),
            Some(&Value::String("first\n  indented\nlast".into()))
        );
        assert_eq!(f.argument("e"), Some(&Value::Int(0)));
        assert_eq!(f.argument("f"), Some(&Value::Float(-0.5)));
    }

    #[test]
    fn malformed_documents_are_refused_with_where() {
        for (src, line, column) in [
            ("", 1, 1),
            ("{ }", 1, 3),
            ("{ a(b: ) }", 1, 8),
            ("{ a }\n  }", 2, 3),
            ("{ a(b: 01) }", 1, 10),
            ("{ a(b: 1x) }", 1, 9),
            ("{ a(b: \"open) }", 1, 16),
            ("{ a(b: \"\\q\") }", 1, 11),
            ("{ a(b: \"\\uD800\") }", 1, 16),
            ("query ($x: Int = $y) { a }", 1, 18),
            ("fragment on on T { a }", 1, 13),
            ("{ a(b: 99999999999999999999) }", 1, 28),
            ("{ a } ~", 1, 7),
            ("{ ..a }", 1, 6),
        ] {
            let e = parse(src).unwrap_err();
            assert_eq!((e.line, e.column), (line, column), "{src:?}: {e}");
        }
        // Nesting is bounded.
        let deep = format!("{}{}", "{ a ".repeat(100), "}".repeat(100));
        assert!(parse(&deep).unwrap_err().message.contains("deeper"));
        let deep = format!("{{ a(b: {}1{}) }}", "[".repeat(100), "]".repeat(100));
        assert!(parse(&deep).unwrap_err().message.contains("deeper"));
    }
}
