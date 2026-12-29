// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! PL/pgSQL (PLAN.md §M30 A8 F4): the language PostgreSQL's documentation
//! describes, read here into statements.
//!
//! What is SQL in it — a statement, an expression, a type — is kept as its
//! text, which the SQL parser reads as any other.  An `INTO` is taken out
//! of a statement, blanks left in its place, so positions hold.

mod calls;
mod compiled;
mod run;

use crate::error::{Error, Result};
use crate::lexer::{Token, tokenize_spans};
pub use calls::Spot;
pub(crate) use calls::{UnderWay, sql_line, statement};
pub(crate) use run::{check, fired, run};

/// A piece of SQL: its text and the line of the body it begins on.
#[derive(Debug, Clone, PartialEq)]
pub struct Sql {
    pub text: String,
    pub of: Of,
    pub line: usize,
    /// Its number among the body's pieces.
    pub id: usize,
    /// The names it sees ([`Body::scopes`]).
    pub scope: usize,
}

/// What a piece of SQL is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Of {
    /// What a `SELECT` may be followed by.
    Expression,
    Statement,
    Type,
}

impl Sql {
    /// It as a statement.
    pub fn statement(&self) -> std::borrow::Cow<'_, str> {
        match self.of {
            Of::Expression => format!("SELECT {}", self.text).into(),
            Of::Statement | Of::Type => self.text.as_str().into(),
        }
    }
}

/// What a routine returns, as far as its `RETURN`s are held to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gives {
    /// A procedure, nothing or what its `OUT` arguments are.
    Procedure,
    /// `void`.
    Nothing,
    /// What its `OUT` arguments are; rows of them.
    Arguments {
        set: bool,
    },
    Value,
    Set,
}

/// The variables of a routine's body, each a place in [`Body::variables`]:
/// its arguments first, as many as were given.
pub type Slot = usize;

/// Names that hold where it is, those of `parent` around them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Scope {
    pub parent: Option<usize>,
    pub label: Option<String>,
    pub names: Vec<(String, Slot)>,
}

/// A variable.
#[derive(Debug, Clone, PartialEq)]
pub struct Variable {
    pub name: String,
    pub what: Kind,
    /// Where it was declared.
    pub scope: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// The routine's nth argument.
    Argument(usize),
    Declared {
        ty: Type,
        constant: bool,
        not_null: bool,
    },
    /// A cursor declared for a query.
    Cursor {
        scroll: Option<bool>,
        args: Vec<(String, Slot)>,
        query: Sql,
    },
    /// An argument of one.
    CursorArgument(Type),
    /// The counter of a loop over a range.
    Counter,
    /// `FOUND`.
    Found,
    /// `SQLSTATE`, `SQLERRM` in a handler.
    State,
    Message,
    /// What a `CASE` compares: a record of one field, `v`.
    Compared,
}

/// A name found: the variable, and how many of the names said it.
pub type Meant = (Slot, usize);

/// The variable `names` (`x`, `x.field`, `label.x`, …) begin with, seen
/// from `scope`.
pub fn lookup(scopes: &[Scope], scope: usize, names: &[&str]) -> Option<Meant> {
    let mut at = Some(scope);
    while let Some(i) = at {
        let s = &scopes[i];
        let of = |n: &str| s.names.iter().rev().find(|(m, _)| m == n).map(|(_, v)| *v);
        if let Some(v) = of(names[0]) {
            return Some((v, 1));
        }
        if names.len() > 1
            && s.label.as_deref() == Some(names[0])
            && let Some(v) = of(names[1])
        {
            return Some((v, 2));
        }
        at = s.parent;
    }
    None
}

/// `[<<label>>] [DECLARE …] BEGIN … [EXCEPTION …] END`.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub label: Option<String>,
    pub declarations: Vec<Declaration>,
    pub body: Vec<Statement>,
    /// `None` without `EXCEPTION`: nothing is to be taken back.
    pub handlers: Option<Vec<Handler>>,
}

/// A variable a block begins with: made anew each time it does.
#[derive(Debug, Clone, PartialEq)]
pub struct Declaration {
    pub slot: Slot,
    pub line: usize,
    pub default: Option<Sql>,
}

/// A variable's type.
#[derive(Debug, Clone, PartialEq)]
pub enum Type {
    Sql(Sql),
    /// `variable%TYPE`, `table.column%TYPE`, and whether an array of it.
    Of(Vec<String>, bool),
    /// `table%ROWTYPE`.
    RowOf(Vec<String>),
    Record,
}

/// `WHEN condition OR … THEN …`.
#[derive(Debug, Clone, PartialEq)]
pub struct Handler {
    pub conditions: Vec<Condition>,
    /// Its `SQLSTATE` and `SQLERRM`.
    pub state: Slot,
    pub message: Slot,
    pub body: Vec<Statement>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Condition {
    /// All but a cancellation and a failed assertion.
    Others,
    /// `SQLSTATE '22012'`.
    State(String),
    /// `division_by_zero`.
    Named(String),
}

/// What is assigned to: a variable, a field or an element of one.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub slot: Slot,
    pub path: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Field(String),
    Element(Sql),
}

/// `INTO [STRICT] target, …`.
#[derive(Debug, Clone, PartialEq)]
pub struct Into {
    pub strict: bool,
    pub targets: Vec<Target>,
}

/// `EXECUTE text [USING value, …]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Dynamic {
    pub text: Sql,
    pub using: Vec<Sql>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Rows {
    Query(Sql),
    Dynamic(Dynamic),
    /// `FOR r IN cursor [(argument, …)]`.
    Cursor(Slot, Vec<Argument>),
}

/// An argument of a cursor, by its name (`name := value`) or its place.
#[derive(Debug, Clone, PartialEq)]
pub struct Argument {
    pub name: Option<String>,
    pub value: Sql,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Statement {
    /// Its line, and what it is called where an error came about.
    pub spot: Spot,
    pub what: What,
}

/// What a statement is called ([`Statement::spot`]).
fn kind_of(w: &What) -> &'static str {
    match w {
        What::Block(_) => "statement block",
        What::Assign(..) => "assignment",
        What::If(..) => "IF",
        What::Case { .. } => "CASE",
        What::Loop {
            condition: None, ..
        } => "LOOP",
        What::Loop { .. } => "WHILE",
        What::Range { .. } => "FOR with integer loop variable",
        What::ForRows { rows, .. } => match rows {
            Rows::Query(_) => "FOR over SELECT rows",
            Rows::Dynamic(_) => "FOR over EXECUTE statement",
            Rows::Cursor(..) => "FOR over cursor",
        },
        What::ForEach { .. } => "FOREACH over array",
        What::Leave { again: false, .. } => "EXIT",
        What::Leave { .. } => "CONTINUE",
        What::Return(_) => "RETURN",
        What::ReturnNext(_) => "RETURN NEXT",
        What::ReturnQuery(_) => "RETURN QUERY",
        What::Raise(_) => "RAISE",
        What::Assert(..) => "ASSERT",
        What::Execute(..) => "EXECUTE",
        What::Perform(_) => "PERFORM",
        What::Sql(s, _)
            if s.text
                .get(..4)
                .is_some_and(|w| w.eq_ignore_ascii_case("call")) =>
        {
            "CALL"
        }
        What::Sql(..) => "SQL statement",
        What::Open { .. } => "OPEN",
        What::Fetch { into: None, .. } => "MOVE",
        What::Fetch { .. } => "FETCH",
        What::Close(_) => "CLOSE",
        What::Diagnostics { .. } => "GET DIAGNOSTICS",
        What::End { commit: true, .. } => "COMMIT",
        What::End { .. } => "ROLLBACK",
        What::Null => "NULL",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Debug,
    Log,
    Info,
    Notice,
    Warning,
    Exception,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Raise {
    pub level: Level,
    pub what: Raised,
    /// `USING option = value, …`.
    pub options: Vec<(String, Sql)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Raised {
    /// `RAISE;`: the error being handled, again.
    Again,
    Format(String, Vec<Sql>),
    Condition(Condition),
    /// `USING` says it all.
    Options,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Direction {
    Next,
    Prior,
    First,
    Last,
    Absolute(Sql),
    Relative(Sql),
    /// `FORWARD n | ALL` (`None`), `BACKWARD …`: of `MOVE` alone.
    Forward(Option<Sql>),
    Backward(Option<Sql>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum What {
    Block(Block),
    Assign(Target, Sql),
    /// Each condition with its statements, and `ELSE`'s.
    If(Vec<(Sql, Vec<Statement>)>, Vec<Statement>),
    /// `CASE [value] WHEN …`, the value kept in a variable the conditions
    /// read; without an `ELSE` none fitting is an error.
    Case {
        of: Option<(Slot, Sql)>,
        whens: Vec<(Sql, Vec<Statement>)>,
        otherwise: Option<Vec<Statement>>,
    },
    /// `LOOP`, `WHILE condition LOOP`.
    Loop {
        label: Option<String>,
        condition: Option<Sql>,
        body: Vec<Statement>,
    },
    Range {
        label: Option<String>,
        slot: Slot,
        reverse: bool,
        from: Sql,
        to: Sql,
        by: Option<Sql>,
        body: Vec<Statement>,
    },
    ForRows {
        label: Option<String>,
        targets: Vec<Target>,
        rows: Rows,
        body: Vec<Statement>,
    },
    ForEach {
        label: Option<String>,
        targets: Vec<Target>,
        slice: usize,
        array: Sql,
        body: Vec<Statement>,
    },
    /// `EXIT` (or `CONTINUE`) `[label] [WHEN condition]`.
    Leave {
        again: bool,
        label: Option<String>,
        condition: Option<Sql>,
    },
    Return(Option<Sql>),
    ReturnNext(Option<Sql>),
    ReturnQuery(Rows),
    Raise(Raise),
    Assert(Sql, Option<Sql>),
    Execute(Dynamic, Option<Into>),
    /// `PERFORM …`: a query whose rows nobody wants.
    Perform(Sql),
    /// Any other statement is SQL's.
    Sql(Sql, Option<Into>),
    Open {
        cursor: Slot,
        scroll: Option<bool>,
        /// `None`: the one it is declared for, with these arguments.
        rows: Option<Rows>,
        args: Vec<Argument>,
    },
    Fetch {
        cursor: Slot,
        direction: Direction,
        /// `None`: `MOVE`.
        into: Option<Vec<Target>>,
    },
    Close(Slot),
    /// `GET [STACKED] DIAGNOSTICS target = item, …`.
    Diagnostics {
        stacked: bool,
        items: Vec<(Target, String)>,
    },
    /// `COMMIT` (or `ROLLBACK`) `[AND CHAIN]`.
    End {
        commit: bool,
        chain: bool,
    },
    Null,
}

/// What a name that is both a variable's and a column's means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Conflict {
    /// An error.
    #[default]
    Refused,
    Variable,
    Column,
}

/// A routine's body.
#[derive(Debug, Clone, PartialEq)]
pub struct Body {
    pub conflict: Conflict,
    pub block: Block,
    pub variables: Vec<Variable>,
    pub scopes: Vec<Scope>,
    /// Its pieces of SQL, by [`Sql::id`].
    pub pieces: Vec<Sql>,
}

/// How deep blocks and loops may lie in one another.
const MAX_DEPTH: usize = 100;

/// Reads the body of a routine `name` of PL/pgSQL, its arguments called
/// `args`.
pub fn parse(text: &str, name: &str, args: &[Option<&str>], gives: Gives) -> Result<Body> {
    let mut p = Parser {
        text,
        toks: tokenize_spans(text)?,
        at: 0,
        depth: 0,
        variables: Vec::new(),
        scopes: vec![Scope {
            parent: None,
            label: Some(name.to_string()),
            names: Vec::new(),
        }],
        scope: 0,
        read: false,
        pieces: Vec::new(),
        gives,
        around: Vec::new(),
    };
    for (i, a) in args.iter().enumerate() {
        let slot = p.variable(a.unwrap_or_default(), Kind::Argument(i));
        if let Some(a) = a {
            p.scopes[0].names.push((a.to_string(), slot));
        }
    }
    p.named("found", Kind::Found);
    let mut conflict = Conflict::default();
    while p.op("#") {
        let option = p.name("an option")?;
        let value = p.name("its value")?;
        conflict = match (option.as_str(), value.as_str()) {
            ("variable_conflict", "error") => Conflict::Refused,
            ("variable_conflict", "use_variable") => Conflict::Variable,
            ("variable_conflict", "use_column") => Conflict::Column,
            ("print_strict_params", "on" | "off") => conflict,
            _ => return Err(p.wrong("a known option")),
        };
    }
    let label = p.label()?;
    let block = p.block(label)?;
    p.op(";");
    match p.peek() {
        None => Ok(Body {
            conflict,
            block,
            variables: p.variables,
            scopes: p.scopes,
            pieces: p.pieces,
        }),
        Some(_) => Err(p.wrong("the end of the body")),
    }
}

/// A trigger's function counts what it is given in `TG_ARGV` from none on:
/// `body` with those places told from one on, as an array's are.
pub(crate) fn arguments_from_one(body: &str) -> Result<std::borrow::Cow<'_, str>> {
    let toks = tokenize_spans(body)?;
    let is = |i: usize, o: &'static str| toks.get(i).is_some_and(|t| t.0 == Token::Op(o));
    let mut out = String::new();
    let mut at = 0;
    let mut i = 0;
    while i < toks.len() {
        let named = matches!(&toks[i].0, Token::Word(w) if w == "tg_argv");
        if !named || !is(i + 1, "[") {
            i += 1;
            continue;
        }
        // (Its place, or both of a slice.)
        let (mut deep, mut from) = (0, toks[i + 1].1.end);
        let mut j = i + 2;
        while j < toks.len() {
            let ends = deep == 0 && (is(j, "]") || is(j, ":"));
            if ends {
                let place = &body[from..toks[j].1.start];
                out.push_str(&body[at..from]);
                match place.trim().is_empty() {
                    true => out.push_str(place),
                    // (The end of a line may end a comment.)
                    false => out.push_str(&format!("1+({place})")),
                }
                (at, from) = (toks[j].1.start, toks[j].1.end);
                if is(j, "]") {
                    break;
                }
            } else if is(j, "[") || is(j, "(") {
                deep += 1;
            } else if is(j, "]") || is(j, ")") {
                deep -= 1;
            }
            j += 1;
        }
        i = j;
    }
    if at == 0 {
        return Ok(body.into());
    }
    out.push_str(&body[at..]);
    Ok(out.into())
}

struct Parser<'a> {
    text: &'a str,
    toks: Vec<(Token, std::ops::Range<usize>)>,
    at: usize,
    depth: usize,
    variables: Vec<Variable>,
    scopes: Vec<Scope>,
    /// The present one.
    scope: usize,
    /// A piece of SQL sees it as it is: a name to come is not in it.
    read: bool,
    pieces: Vec<Sql>,
    gives: Gives,
    /// The labels of the blocks and loops (`true`) it is in.
    around: Vec<(bool, Option<String>)>,
}

impl Parser<'_> {
    fn variable(&mut self, name: &str, what: Kind) -> Slot {
        self.variables.push(Variable {
            name: name.to_string(),
            what,
            scope: self.scope,
        });
        self.variables.len() - 1
    }

    /// Gives `slot` a name in the present scope.
    fn call(&mut self, name: &str, slot: Slot) {
        if self.read {
            let label = self.scopes[self.scope].label.clone();
            self.scopes.push(Scope {
                parent: Some(self.scope),
                label,
                names: Vec::new(),
            });
            self.scope = self.scopes.len() - 1;
            self.read = false;
        }
        self.scopes[self.scope].names.push((name.to_string(), slot));
    }

    fn named(&mut self, name: &str, what: Kind) -> Slot {
        let slot = self.variable(name, what);
        self.call(name, slot);
        slot
    }

    /// Runs `f` in a scope of its own.
    fn within<T>(
        &mut self,
        label: Option<String>,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let before = (self.scope, self.read);
        self.scopes.push(Scope {
            parent: Some(self.scope),
            label,
            names: Vec::new(),
        });
        self.scope = self.scopes.len() - 1;
        self.read = false;
        let out = f(self);
        (self.scope, self.read) = before;
        out
    }

    /// The variable `names` begin with, or an error.
    fn known(&self, names: &[&str]) -> Result<Meant> {
        lookup(&self.scopes, self.scope, names).ok_or_else(|| {
            Error::syntax(format!(
                "\"{}\" is not a known variable (line {} of the body)",
                names.join("."),
                self.line()
            ))
        })
    }

    /// A cursor by its variable's name.
    fn cursor(&mut self) -> Result<Slot> {
        let n = self.name("a cursor")?;
        Ok(self.known(&[&n])?.0)
    }

    fn peek(&self) -> Option<&Token> {
        self.ahead(0)
    }

    fn ahead(&self, n: usize) -> Option<&Token> {
        self.toks.get(self.at + n).map(|t| &t.0)
    }

    fn is(&self, word: &str) -> bool {
        self.peek().is_some_and(|t| t.is(word))
    }

    fn next_is(&self, word: &str) -> bool {
        self.ahead(1).is_some_and(|t| t.is(word))
    }

    fn eat(&mut self, word: &str) -> bool {
        let yes = self.is(word);
        self.at += usize::from(yes);
        yes
    }

    fn is_op(&self, op: &str) -> bool {
        is_op(self.peek(), op)
    }

    fn op(&mut self, op: &str) -> bool {
        let yes = self.is_op(op);
        self.at += usize::from(yes);
        yes
    }

    /// The line the next token is on.
    fn line(&self) -> usize {
        let at = self
            .toks
            .get(self.at)
            .map_or(self.text.len(), |t| t.1.start);
        1 + self.text[..at].matches('\n').count()
    }

    fn wrong(&self, wanted: &str) -> Error {
        let near = match self.toks.get(self.at) {
            Some((_, r)) => format!("at or near \"{}\"", &self.text[r.clone()]),
            None => "at the end of the body".into(),
        };
        Error::syntax(format!(
            "syntax error {near}, line {} of the body: expected {wanted}",
            self.line()
        ))
    }

    fn need(&mut self, word: &str) -> Result<()> {
        match self.eat(word) {
            true => Ok(()),
            false => Err(self.wrong(&word.to_uppercase())),
        }
    }

    fn need_op(&mut self, op: &str) -> Result<()> {
        match self.op(op) {
            true => Ok(()),
            false => Err(self.wrong(op)),
        }
    }

    fn name(&mut self, what: &str) -> Result<String> {
        match self.peek() {
            Some(Token::Word(n) | Token::Quoted(n)) => {
                let n = n.clone();
                self.at += 1;
                Ok(n)
            }
            _ => Err(self.wrong(what)),
        }
    }

    fn label(&mut self) -> Result<Option<String>> {
        if !self.op("<<") {
            return Ok(None);
        }
        let n = self.name("a label")?;
        self.need_op(">>")?;
        Ok(Some(n))
    }

    /// After an `END`: the label there was, said again or not.
    fn end_label(&mut self, label: &Option<String>) -> Result<()> {
        if let Some(Token::Word(n) | Token::Quoted(n)) = self.peek() {
            if label.as_ref() != Some(n) {
                return Err(self.wrong("the label it begins with"));
            }
            self.at += 1;
        }
        Ok(())
    }

    /// The SQL from token `from` to the present one.
    fn piece(&mut self, from: usize) -> Result<Sql> {
        if from >= self.at {
            return Err(self.wrong("an expression"));
        }
        let (start, end) = (self.toks[from].1.start, self.toks[self.at - 1].1.end);
        let line = 1 + self.text[..start].matches('\n').count();
        Ok(self.sql_of(self.text[start..end].to_string(), line, Of::Expression))
    }

    fn sql_of(&mut self, text: String, line: usize, of: Of) -> Sql {
        self.read = true;
        let s = Sql {
            text,
            of,
            line,
            id: self.pieces.len(),
            scope: self.scope,
        };
        self.pieces.push(s.clone());
        s
    }

    /// `s`, read as an expression, as the statement (or type) it is.
    fn it_is(&mut self, mut s: Sql, of: Of) -> Sql {
        s.of = of;
        self.pieces[s.id] = s.clone();
        s
    }

    /// Goes to where, in no parentheses nor `CASE`, `stop` holds.
    fn skip_to(&mut self, wanted: &str, stop: impl Fn(&Token) -> bool) -> Result<()> {
        let (mut parens, mut cases) = (0usize, 0usize);
        loop {
            let Some(t) = self.peek() else {
                return Err(self.wrong(wanted));
            };
            if parens == 0 && cases == 0 && stop(t) {
                return Ok(());
            }
            match t {
                Token::Op("(" | "[") => parens += 1,
                Token::Op(")" | "]") => match parens.checked_sub(1) {
                    Some(n) => parens = n,
                    None => return Err(self.wrong(wanted)),
                },
                Token::Op(";") => return Err(self.wrong(wanted)),
                t if t.is("case") => cases += 1,
                t if t.is("end") && cases > 0 => cases -= 1,
                _ => {}
            }
            self.at += 1;
        }
    }

    /// An expression up to where `stop` holds (not read over).
    fn until(&mut self, wanted: &str, stop: impl Fn(&Token) -> bool) -> Result<Sql> {
        let from = self.at;
        self.skip_to(wanted, stop)?;
        self.piece(from)
    }

    fn until_word(&mut self, word: &str) -> Result<Sql> {
        let x = self.until(&word.to_uppercase(), |t| t.is(word))?;
        self.at += 1;
        Ok(x)
    }

    fn until_end(&mut self) -> Result<Sql> {
        let x = self.until(";", |t| *t == Token::Op(";"))?;
        self.at += 1;
        Ok(x)
    }

    /// `a, b, …` up to where `stop` holds.
    fn list(&mut self, wanted: &str, stop: impl Fn(&Token) -> bool) -> Result<Vec<Sql>> {
        let mut out = Vec::new();
        loop {
            out.push(self.until(wanted, |t| *t == Token::Op(",") || stop(t))?);
            if !self.op(",") {
                return Ok(out);
            }
        }
    }

    fn deeper<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.depth >= MAX_DEPTH {
            return Err(Error::statement_too_complex(format!(
                "blocks lie more than {MAX_DEPTH} deep in one another"
            )));
        }
        self.depth += 1;
        let out = f(self);
        self.depth -= 1;
        out
    }

    fn block(&mut self, label: Option<String>) -> Result<Block> {
        self.within(label.clone(), |p| p.block_within(label))
    }

    fn block_within(&mut self, label: Option<String>) -> Result<Block> {
        let mut declarations = Vec::new();
        let mut taken = std::collections::HashSet::new();
        while self.eat("declare") {
            while !self.is("begin") && !self.is("declare") {
                self.declaration(&mut taken, &mut declarations)?;
            }
        }
        self.need("begin")?;
        self.around.push((false, label.clone()));
        let body = self.statements(&["exception", "end"])?;
        let mut handlers = None;
        if self.eat("exception") {
            let mut all = Vec::new();
            while self.eat("when") {
                let mut conditions = vec![self.condition()?];
                while self.eat("or") {
                    conditions.push(self.condition()?);
                }
                self.need("then")?;
                all.push(self.within(None, |p| {
                    let state = p.named("sqlstate", Kind::State);
                    let message = p.named("sqlerrm", Kind::Message);
                    Ok(Handler {
                        conditions,
                        state,
                        message,
                        body: p.statements(&["when", "end"])?,
                    })
                })?);
            }
            if all.is_empty() {
                return Err(self.wrong("WHEN"));
            }
            handlers = Some(all);
        }
        self.around.pop();
        self.need("end")?;
        self.end_label(&label)?;
        Ok(Block {
            label,
            declarations,
            body,
            handlers,
        })
    }

    fn condition(&mut self) -> Result<Condition> {
        if self.eat("sqlstate") {
            return Ok(Condition::State(self.state()?));
        }
        let n = self.name("a condition")?;
        Ok(match n.as_str() {
            "others" => Condition::Others,
            _ if crate::conditions::named(&n).next().is_some() => Condition::Named(n),
            _ => {
                return Err(Error::undefined_object(format!(
                    "unrecognized exception condition \"{n}\""
                )));
            }
        })
    }

    fn state(&mut self) -> Result<String> {
        match self.peek() {
            Some(Token::Str(s))
                if s.len() == 5
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase()) =>
            {
                let s = s.clone();
                self.at += 1;
                Ok(s)
            }
            _ => Err(self.wrong("an SQLSTATE, five digits and capitals")),
        }
    }

    fn declaration(
        &mut self,
        taken: &mut std::collections::HashSet<String>,
        out: &mut Vec<Declaration>,
    ) -> Result<()> {
        let line = self.line();
        let name = self.name("a variable's name, or BEGIN")?;
        if !taken.insert(name.clone()) {
            return Err(Error::syntax(format!(
                "duplicate declaration: \"{name}\" (line {line} of the body)"
            )));
        }
        if self.eat("alias") {
            self.need("for")?;
            let (of, _) = self.of()?;
            self.need_op(";")?;
            self.call(&name, of);
            return Ok(());
        }
        let is_cursor = self.is("cursor")
            || (self.is("scroll") && self.next_is("cursor"))
            || (self.is("no") && self.next_is("scroll"));
        let (what, default) = if is_cursor {
            let scroll = self.scroll()?;
            self.need("cursor")?;
            // (Its arguments are its query's to see.)
            let what = self.within(Some(name.clone()), |p| {
                let mut args = Vec::new();
                if p.op("(") {
                    loop {
                        let n = p.name("an argument's name")?;
                        let ty = p.ty(|t| matches!(t, Token::Op("," | ")")))?;
                        args.push((n.clone(), p.variable(&n, Kind::CursorArgument(ty))));
                        if !p.op(",") {
                            break;
                        }
                    }
                    p.need_op(")")?;
                }
                for (n, v) in &args {
                    p.call(n, *v);
                }
                if !p.eat("for") {
                    p.need("is")?;
                }
                Ok(Kind::Cursor {
                    scroll,
                    args,
                    query: {
                        let q = p.until_end()?;
                        p.it_is(q, Of::Statement)
                    },
                })
            })?;
            self.read = true;
            (what, None)
        } else {
            let constant = self.eat("constant");
            let ty = self.ty(|t| {
                matches!(t, Token::Op(":=" | "=" | ";"))
                    || ["not", "default", "collate"].iter().any(|w| t.is(w))
            })?;
            if self.eat("collate") {
                self.name("a collation")?;
            }
            let not_null = self.eat("not");
            if not_null {
                self.need("null")?;
            }
            let default = if self.op(":=") || self.op("=") || self.eat("default") {
                Some(self.until_end()?)
            } else {
                self.need_op(";")?;
                None
            };
            if not_null && default.is_none() {
                return Err(Error::null_value(format!(
                    "variable \"{name}\" must have a default value, since it's declared NOT NULL"
                )));
            }
            let what = Kind::Declared {
                ty,
                constant,
                not_null,
            };
            (what, default)
        };
        let slot = self.named(&name, what);
        out.push(Declaration {
            slot,
            line,
            default,
        });
        Ok(())
    }

    fn scroll(&mut self) -> Result<Option<bool>> {
        if self.eat("no") {
            self.need("scroll")?;
            return Ok(Some(false));
        }
        Ok(self.eat("scroll").then_some(true))
    }

    fn ty(&mut self, stop: impl Fn(&Token) -> bool) -> Result<Type> {
        let from = self.at;
        self.skip_to("a type", stop)?;
        let toks = &self.toks[from..self.at];
        if let [(t, _)] = toks
            && t.is("record")
        {
            return Ok(Type::Record);
        }
        if let Some(i) = toks.iter().position(|(t, _)| *t == Token::Op("%")) {
            let names = names(&toks[..i]);
            let rest: Vec<&Token> = toks[i + 1..].iter().map(|(t, _)| t).collect();
            return match (names, rest.as_slice()) {
                (Some(n), [t]) if t.is("rowtype") => Ok(Type::RowOf(n)),
                (Some(n), [t, rest @ ..])
                    if t.is("type")
                        && matches!(rest, [] | [Token::Op("["), .., Token::Op("]")]) =>
                {
                    Ok(Type::Of(n, !rest.is_empty()))
                }
                _ => Err(self.wrong("name%TYPE or name%ROWTYPE before it")),
            };
        }
        let t = self.piece(from)?;
        Ok(Type::Sql(self.it_is(t, Of::Type)))
    }

    /// `$1`, `x`, `label.x`: the variable, and the name after it read
    /// already, if what seemed a label is one.
    fn of(&mut self) -> Result<Meant> {
        if let Some(Token::Param(n)) = self.peek() {
            let n = *n;
            let there = n > 0
                && self
                    .variables
                    .get(n - 1)
                    .is_some_and(|v| matches!(v.what, Kind::Argument(_)));
            if !there {
                return Err(Error::undefined_parameter(format!(
                    "there is no parameter ${n}"
                )));
            }
            self.at += 1;
            return Ok((n - 1, 1));
        }
        let line = self.at;
        let first = self.name("a variable")?;
        let second = match (self.is_op("."), self.ahead(1)) {
            (true, Some(Token::Word(n) | Token::Quoted(n))) => Some(n.clone()),
            _ => None,
        };
        let names: Vec<&str> = std::iter::once(first.as_str())
            .chain(second.as_deref())
            .collect();
        let found = lookup(&self.scopes, self.scope, &names);
        let Some((slot, said)) = found else {
            self.at = line;
            return Err(self.known(&[&first]).expect_err("not found"));
        };
        if said == 2 {
            self.at += 2;
        }
        Ok((slot, said))
    }

    fn target(&mut self) -> Result<Target> {
        let (slot, _) = self.of()?;
        let v = &self.variables[slot];
        if matches!(v.what, Kind::Declared { constant: true, .. }) {
            return Err(Error::with_state(
                "22005",
                format!("variable \"{}\" is declared CONSTANT", v.name),
            ));
        }
        let mut path = Vec::new();
        loop {
            if self.op(".") {
                path.push(Step::Field(self.name("a field")?));
            } else if self.op("[") {
                path.push(Step::Element(self.until("]", |t| *t == Token::Op("]"))?));
                self.at += 1;
            } else {
                return Ok(Target { slot, path });
            }
        }
    }

    fn targets(&mut self) -> Result<Vec<Target>> {
        let mut out = vec![self.target()?];
        while self.op(",") {
            out.push(self.target()?);
        }
        Ok(out)
    }

    fn into(&mut self) -> Result<Option<Into>> {
        if !self.eat("into") {
            return Ok(None);
        }
        Ok(Some(Into {
            strict: self.eat("strict"),
            targets: self.targets()?,
        }))
    }

    fn statements(&mut self, ends: &[&str]) -> Result<Vec<Statement>> {
        self.deeper(|p| {
            let mut out = Vec::new();
            while !ends.iter().any(|w| p.is(w)) || p.assigns() {
                if p.peek().is_none() {
                    return Err(p.wrong("END"));
                }
                let line = p.line();
                let what = p.statement()?;
                let spot = Spot::new(line, kind_of(&what));
                out.push(Statement { spot, what });
            }
            Ok(out)
        })
    }

    /// Whether what follows is `target :=` (or `=`): a variable may be
    /// named as a statement is.
    fn assigns(&self) -> bool {
        if !matches!(
            self.peek(),
            Some(Token::Word(_) | Token::Quoted(_) | Token::Param(_))
        ) {
            return false;
        }
        let mut i = 1;
        loop {
            match self.ahead(i) {
                Some(Token::Op(":=" | "=")) => return true,
                Some(Token::Op(".")) => i += 2,
                Some(Token::Op("[")) => {
                    let mut open = 0usize;
                    loop {
                        match self.ahead(i) {
                            Some(Token::Op("[")) => open += 1,
                            Some(Token::Op("]")) => open -= 1,
                            None | Some(Token::Op(";")) => return false,
                            _ => {}
                        }
                        i += 1;
                        if open == 0 {
                            break;
                        }
                    }
                }
                _ => return false,
            }
        }
    }

    fn statement(&mut self) -> Result<What> {
        if self.assigns() {
            let target = self.target()?;
            self.at += 1;
            return Ok(What::Assign(target, self.until_end()?));
        }
        let label = self.label()?;
        let Some(Token::Word(word)) = self.peek().cloned() else {
            // (A query in parentheses.)
            return match self.is_op("(") && label.is_none() {
                true => self.sql(),
                false => Err(self.wrong("a statement")),
            };
        };
        if label.is_some()
            && !["declare", "begin", "loop", "while", "for", "foreach"].contains(&word.as_str())
        {
            return Err(self.wrong("a block or a loop after a label"));
        }
        let from = self.at;
        self.at += 1;
        let what = match word.as_str() {
            "declare" | "begin" => {
                self.at = from;
                let b = self.block(label)?;
                self.need_op(";")?;
                What::Block(b)
            }
            "if" => self.branches()?,
            "case" => self.case()?,
            "loop" => What::Loop {
                body: self.looped(&label)?,
                label,
                condition: None,
            },
            "while" => {
                let condition = Some(self.until_word("loop")?);
                What::Loop {
                    condition,
                    body: self.looped(&label)?,
                    label,
                }
            }
            "for" => self.for_loop(label)?,
            "foreach" => {
                let targets = self.targets()?;
                let slice = if self.eat("slice") {
                    let n = match self.peek() {
                        Some(Token::Number(n)) => n.parse().ok(),
                        _ => None,
                    };
                    let n = n.ok_or_else(|| self.wrong("how many dimensions"))?;
                    self.at += 1;
                    n
                } else {
                    0
                };
                self.need("in")?;
                self.need("array")?;
                let array = self.until_word("loop")?;
                What::ForEach {
                    targets,
                    slice,
                    array,
                    body: self.looped(&label)?,
                    label,
                }
            }
            "exit" | "continue" => {
                let label = match self.peek() {
                    Some(Token::Word(w)) if w == "when" => None,
                    Some(Token::Word(_) | Token::Quoted(_)) => Some(self.name("a label")?),
                    _ => None,
                };
                let condition = if self.eat("when") {
                    Some(self.until_end()?)
                } else {
                    self.need_op(";")?;
                    None
                };
                self.leaves(&word, label.as_deref())?;
                What::Leave {
                    again: word == "continue",
                    label,
                    condition,
                }
            }
            "return" => {
                let rows = [(self.is("next"), "NEXT"), (self.is("query"), "QUERY")];
                if let Some((_, w)) = rows.iter().find(|(there, _)| *there)
                    && !matches!(self.gives, Gives::Set | Gives::Arguments { set: true })
                {
                    return Err(Error::type_mismatch(format!(
                        "cannot use RETURN {w} in a non-SETOF function"
                    )));
                }
                if self.eat("next") {
                    let x = self.maybe()?;
                    match (&x, self.gives) {
                        (Some(_), Gives::Arguments { .. }) => {
                            return Err(Error::type_mismatch(
                                "RETURN NEXT cannot have a parameter in function with OUT parameters",
                            ));
                        }
                        (None, Gives::Set) => {
                            return Err(Error::syntax("missing expression after RETURN NEXT"));
                        }
                        _ => {}
                    }
                    What::ReturnNext(x)
                } else if self.eat("query") {
                    let rows = self.rows()?;
                    self.need_op(";")?;
                    What::ReturnQuery(rows)
                } else {
                    What::Return(self.returned()?)
                }
            }
            "raise" => What::Raise(self.raise()?),
            "assert" => {
                let c = self.until("; or ,", |t| matches!(t, Token::Op("," | ";")))?;
                let message = self.op(",").then(|| self.until_end()).transpose()?;
                if message.is_none() {
                    self.need_op(";")?;
                }
                What::Assert(c, message)
            }
            "execute" => {
                // (`INTO` and `USING` in either order.)
                let text = self.dynamic_text()?;
                let mut into = self.into()?;
                let using = self.using()?;
                if into.is_none() {
                    into = self.into()?;
                }
                self.need_op(";")?;
                What::Execute(Dynamic { text, using }, into)
            }
            "perform" => {
                let mut q = self.until_end()?;
                q.text.insert_str(0, "SELECT ");
                What::Perform(self.it_is(q, Of::Statement))
            }
            "open" => self.open()?,
            "fetch" | "move" => {
                let direction = self.direction(word == "move")?;
                let cursor = self.cursor()?;
                let into = match word == "fetch" {
                    true => {
                        self.need("into")?;
                        Some(self.targets()?)
                    }
                    false => None,
                };
                self.need_op(";")?;
                What::Fetch {
                    cursor,
                    direction,
                    into,
                }
            }
            "close" => {
                let c = self.cursor()?;
                self.need_op(";")?;
                What::Close(c)
            }
            "get" => {
                let stacked = self.eat("stacked");
                if !stacked {
                    self.eat("current");
                }
                self.need("diagnostics")?;
                let mut items = Vec::new();
                loop {
                    let t = self.target()?;
                    if !self.op(":=") {
                        self.need_op("=")?;
                    }
                    let item = self.name("an item")?;
                    let (own, others) = (
                        ["row_count", "pg_context"],
                        [
                            "returned_sqlstate",
                            "message_text",
                            "pg_exception_detail",
                            "pg_exception_hint",
                            "pg_exception_context",
                            "column_name",
                            "constraint_name",
                            "pg_datatype_name",
                            "table_name",
                            "schema_name",
                        ],
                    );
                    if !own.contains(&item.as_str()) && !others.contains(&item.as_str()) {
                        return Err(Error::syntax(format!(
                            "unrecognized GET DIAGNOSTICS item \"{item}\""
                        )));
                    }
                    if own.contains(&item.as_str()) == stacked {
                        return Err(Error::syntax(format!(
                            "diagnostics item {} is not allowed in GET {} DIAGNOSTICS",
                            item.to_uppercase(),
                            if stacked { "STACKED" } else { "CURRENT" }
                        )));
                    }
                    items.push((t, item));
                    if !self.op(",") {
                        break;
                    }
                }
                self.need_op(";")?;
                What::Diagnostics { stacked, items }
            }
            "commit" | "rollback" => {
                let mut chain = false;
                if self.eat("and") {
                    chain = !self.eat("no");
                    self.need("chain")?;
                }
                self.need_op(";")?;
                What::End {
                    commit: word == "commit",
                    chain,
                }
            }
            "null" if self.is_op(";") => {
                self.at += 1;
                What::Null
            }
            _ => {
                self.at = from;
                return self.sql();
            }
        };
        Ok(what)
    }

    /// Any other statement, its `INTO` apart.
    fn sql(&mut self) -> Result<What> {
        let from = self.at;
        let mut into = None;
        let mut gap = 0..0;
        loop {
            self.skip_to(";", |t| *t == Token::Op(";") || t.is("into"))?;
            if self.is_op(";") {
                break;
            }
            let of_sql = self.at > from
                && ["insert", "merge"]
                    .iter()
                    .any(|w| self.toks[self.at - 1].0.is(w));
            if of_sql {
                self.at += 1;
                continue;
            }
            if into.is_some() {
                return Err(self.wrong("one INTO"));
            }
            let start = self.toks[self.at].1.start;
            into = self.into()?;
            gap = start..self.toks[self.at - 1].1.end;
        }
        let mut s = self.piece(from)?;
        if into.is_some() {
            let base = self.toks[from].1.start;
            let gap = gap.start - base..gap.end - base;
            // (Its lines stay.)
            let blank: String = s.text[gap.clone()]
                .bytes()
                .map(|b| if b == b'\n' { '\n' } else { ' ' })
                .collect();
            s.text.replace_range(gap, &blank);
        }
        self.at += 1;
        Ok(What::Sql(self.it_is(s, Of::Statement), into))
    }

    /// What follows `RETURN`, as the routine may return.
    fn returned(&mut self) -> Result<Option<Sql>> {
        let x = self.maybe()?;
        let place = match (&x, self.gives) {
            (None, Gives::Value) => {
                return Err(Error::syntax(
                    "missing expression after RETURN in a function that returns a value",
                ));
            }
            (None, _) | (Some(_), Gives::Value) => return Ok(x),
            (Some(_), Gives::Procedure) => "a procedure",
            (Some(_), Gives::Nothing) => "function returning void",
            (Some(_), Gives::Arguments { set: false }) => "function with OUT parameters",
            (Some(_), Gives::Set | Gives::Arguments { set: true }) => {
                return Err(Error::type_mismatch(
                    "RETURN cannot have a parameter in function returning set",
                )
                .with_hint("Use RETURN NEXT or RETURN QUERY."));
            }
        };
        Err(Error::type_mismatch(format!(
            "RETURN cannot have a parameter in {place}"
        )))
    }

    /// `EXIT` or `CONTINUE` (`word`) has what it leaves around it.
    fn leaves(&self, word: &str, label: Option<&str>) -> Result<()> {
        let word = word.to_uppercase();
        let Some(l) = label else {
            return match self.around.iter().any(|(looped, _)| *looped) {
                true => Ok(()),
                false if word == "EXIT" => Err(Error::syntax(
                    "EXIT cannot be used outside a loop, unless it has a label",
                )),
                false => Err(Error::syntax("CONTINUE cannot be used outside a loop")),
            };
        };
        match self
            .around
            .iter()
            .rev()
            .find(|(_, a)| a.as_deref() == Some(l))
        {
            Some((false, _)) if word == "CONTINUE" => Err(Error::syntax(format!(
                "block label \"{l}\" cannot be used in CONTINUE"
            ))),
            Some(_) => Ok(()),
            None => Err(Error::syntax(format!(
                "there is no label \"{l}\" attached to any block or loop enclosing this statement"
            ))),
        }
    }

    /// `[expression] ;`
    fn maybe(&mut self) -> Result<Option<Sql>> {
        if self.op(";") {
            return Ok(None);
        }
        self.until_end().map(Some)
    }

    fn branches(&mut self) -> Result<What> {
        let mut all = Vec::new();
        loop {
            let c = self.until_word("then")?;
            all.push((c, self.statements(&["elsif", "elseif", "else", "end"])?));
            if !self.eat("elsif") && !self.eat("elseif") {
                break;
            }
        }
        let mut otherwise = Vec::new();
        if self.eat("else") {
            otherwise = self.statements(&["end"])?;
        }
        self.need("end")?;
        self.need("if")?;
        self.need_op(";")?;
        Ok(What::If(all, otherwise))
    }

    fn case(&mut self) -> Result<What> {
        let of = match self.is("when") {
            true => None,
            false => {
                let value = self.until("WHEN", |t| t.is("when"))?;
                // (A name no identifier is written as.)
                let name = format!("case {}", value.id);
                Some((self.named(&name, Kind::Compared), value))
            }
        };
        let mut whens = Vec::new();
        while self.eat("when") {
            let mut test = self.until("THEN", |t| t.is("then"))?;
            if let Some((slot, _)) = &of {
                let name = &self.variables[*slot].name;
                test.text = format!("\"{name}\".v IN ({})", test.text);
                test = self.it_is(test, Of::Expression);
            }
            self.need("then")?;
            whens.push((test, self.statements(&["when", "else", "end"])?));
        }
        if whens.is_empty() {
            return Err(self.wrong("WHEN"));
        }
        let otherwise = match self.eat("else") {
            true => Some(self.statements(&["end"])?),
            false => None,
        };
        self.need("end")?;
        self.need("case")?;
        self.need_op(";")?;
        Ok(What::Case {
            of,
            whens,
            otherwise,
        })
    }

    /// `… END LOOP [label];`, its `LOOP` read.
    fn looped(&mut self, label: &Option<String>) -> Result<Vec<Statement>> {
        self.around.push((true, label.clone()));
        let body = self.statements(&["end"])?;
        self.around.pop();
        self.need("end")?;
        self.need("loop")?;
        self.end_label(label)?;
        self.need_op(";")?;
        Ok(body)
    }

    fn for_loop(&mut self, label: Option<String>) -> Result<What> {
        // A range has `..` before its LOOP; its counter is its own.
        let start = self.at;
        self.skip_to("IN", |t| t.is("in"))?;
        self.skip_to("LOOP", |t| t.is("loop") || *t == Token::Op(".."))?;
        let range = self.is_op("..");
        self.at = start;
        if !range && self.over_cursor() {
            // (Its variable is its own, a record.)
            let name = self.name("one variable before a cursor")?;
            self.need("in")?;
            let rows = self.rows()?;
            self.need("loop")?;
            return self.within(label.clone(), |p| {
                let record = Kind::Declared {
                    ty: Type::Record,
                    constant: false,
                    not_null: false,
                };
                let slot = p.named(&name, record);
                let path = Vec::new();
                Ok(What::ForRows {
                    targets: vec![Target { slot, path }],
                    rows,
                    body: p.looped(&label)?,
                    label,
                })
            });
        }
        if !range {
            let targets = self.targets()?;
            self.need("in")?;
            let rows = self.rows()?;
            self.need("loop")?;
            return Ok(What::ForRows {
                targets,
                rows,
                body: self.looped(&label)?,
                label,
            });
        }
        let name = self.name("one variable before a range")?;
        self.need("in")?;
        let reverse = self.eat("reverse");
        let from = self.until("..", |t| *t == Token::Op(".."))?;
        self.at += 1;
        let to = self.until("LOOP", |t| t.is("loop") || t.is("by"))?;
        let by = match self.eat("by") {
            true => Some(self.until("LOOP", |t| t.is("loop"))?),
            false => None,
        };
        self.need("loop")?;
        self.within(label.clone(), |p| {
            Ok(What::Range {
                slot: p.named(&name, Kind::Counter),
                reverse,
                from,
                to,
                by,
                body: p.looped(&label)?,
                label,
            })
        })
    }

    /// Whether `name IN cursor …` follows, `cursor` a bound one's variable.
    fn over_cursor(&self) -> bool {
        let Some(Token::Word(n) | Token::Quoted(n)) = self.ahead(2) else {
            return false;
        };
        let bound = |(slot, _): Meant| matches!(self.variables[slot].what, Kind::Cursor { .. });
        self.ahead(1).is_some_and(|t| t.is("in"))
            && self
                .ahead(3)
                .is_some_and(|t| t.is("loop") || *t == Token::Op("("))
            && lookup(&self.scopes, self.scope, &[n]).is_some_and(bound)
    }

    /// A query, `EXECUTE …` or a cursor, up to a `LOOP` or `;`.
    fn rows(&mut self) -> Result<Rows> {
        if self.eat("execute") {
            let text = self.dynamic_text()?;
            let using = self.using()?;
            return Ok(Rows::Dynamic(Dynamic { text, using }));
        }
        // (No query is a name alone, nor a call.)
        let from = self.at;
        if let Ok(n) = self.name("")
            && (self.is_op("(") || self.is("loop"))
            && !["select", "values", "with", "table"].contains(&n.as_str())
        {
            let args = self.arguments()?;
            if self.is("loop") {
                return Ok(Rows::Cursor(self.known(&[&n])?.0, args));
            }
        }
        self.at = from;
        let end = |t: &Token| t.is("loop") || *t == Token::Op(";");
        let q = self.until("LOOP or ;", end)?;
        Ok(Rows::Query(self.it_is(q, Of::Statement)))
    }

    fn arguments(&mut self) -> Result<Vec<Argument>> {
        let mut out = Vec::new();
        if !self.op("(") {
            return Ok(out);
        }
        loop {
            let named = matches!(self.peek(), Some(Token::Word(_) | Token::Quoted(_)))
                && (is_op(self.ahead(1), ":=") || is_op(self.ahead(1), "=>"));
            let name = match named {
                true => {
                    let n = self.name("a name")?;
                    self.at += 1;
                    Some(n)
                }
                false => None,
            };
            let value = self.until(")", |t| matches!(t, Token::Op("," | ")")))?;
            out.push(Argument { name, value });
            if !self.op(",") {
                self.need_op(")")?;
                return Ok(out);
            }
        }
    }

    fn dynamic_text(&mut self) -> Result<Sql> {
        self.until(";", |t| {
            *t == Token::Op(";") || ["into", "using", "loop"].iter().any(|w| t.is(w))
        })
    }

    fn using(&mut self) -> Result<Vec<Sql>> {
        if !self.eat("using") {
            return Ok(Vec::new());
        }
        self.list(";", |t| {
            *t == Token::Op(";") || t.is("into") || t.is("loop")
        })
    }

    fn open(&mut self) -> Result<What> {
        let cursor = self.cursor()?;
        if self.is_op("(") || self.is_op(";") {
            let args = self.arguments()?;
            self.need_op(";")?;
            return Ok(What::Open {
                cursor,
                scroll: None,
                rows: None,
                args,
            });
        }
        let scroll = self.scroll()?;
        self.need("for")?;
        let rows = self.rows()?;
        self.need_op(";")?;
        Ok(What::Open {
            cursor,
            scroll,
            rows: Some(rows),
            args: Vec::new(),
        })
    }

    /// `[direction [FROM | IN]]` before a cursor's name.
    fn direction(&mut self, moves: bool) -> Result<Direction> {
        let Some(Token::Word(w)) = self.peek().cloned() else {
            return Ok(Direction::Next);
        };
        // (A cursor may be named as a direction is.)
        if self.next_is("into") || is_op(self.ahead(1), ";") {
            return Ok(Direction::Next);
        }
        let from_or_in = |t: &Token| t.is("from") || t.is("in");
        let d = match w.as_str() {
            "from" | "in" => Direction::Next,
            "next" | "prior" | "first" | "last" => {
                self.at += 1;
                match w.as_str() {
                    "next" => Direction::Next,
                    "prior" => Direction::Prior,
                    "first" => Direction::First,
                    _ => Direction::Last,
                }
            }
            "absolute" | "relative" => {
                self.at += 1;
                let n = self.until("FROM", from_or_in)?;
                match w.as_str() {
                    "absolute" => Direction::Absolute(n),
                    _ => Direction::Relative(n),
                }
            }
            "forward" | "backward" => {
                self.at += 1;
                let one = self.sql_of("1".into(), self.line(), Of::Expression);
                let n = if self.eat("all") {
                    None
                } else if self.peek().is_some_and(from_or_in)
                    || self.next_is("into")
                    || is_op(self.ahead(1), ";")
                {
                    Some(one.clone())
                } else {
                    Some(self.until("FROM", from_or_in)?)
                };
                if !moves && n.as_ref() != Some(&one) {
                    return Err(Error::feature(
                        "FETCH statement cannot return multiple rows",
                    ));
                }
                match w.as_str() {
                    "forward" => Direction::Forward(n),
                    _ => Direction::Backward(n),
                }
            }
            _ => return Ok(Direction::Next),
        };
        if !self.eat("from") {
            self.eat("in");
        }
        Ok(d)
    }

    fn raise(&mut self) -> Result<Raise> {
        if self.op(";") {
            return Ok(Raise {
                level: Level::Exception,
                what: Raised::Again,
                options: Vec::new(),
            });
        }
        let mut level = Level::Exception;
        for (w, l) in [
            ("debug", Level::Debug),
            ("log", Level::Log),
            ("info", Level::Info),
            ("notice", Level::Notice),
            ("warning", Level::Warning),
            ("exception", Level::Exception),
        ] {
            if self.eat(w) {
                level = l;
                break;
            }
        }
        let what = if let Some(Token::Str(f)) = self.peek() {
            let f = f.clone();
            self.at += 1;
            let args = match self.op(",") {
                true => self.list("; or USING", |t| *t == Token::Op(";") || t.is("using"))?,
                false => Vec::new(),
            };
            let mut places = 0;
            let mut rest = f.as_str();
            while let Some(i) = rest.find('%') {
                let twice = rest[i + 1..].starts_with('%');
                places += usize::from(!twice);
                rest = &rest[i + 1 + usize::from(twice)..];
            }
            if places != args.len() {
                return Err(Error::syntax(format!(
                    "too {} parameters specified for RAISE",
                    if places > args.len() { "few" } else { "many" }
                )));
            }
            Raised::Format(f, args)
        } else if self.is("using") {
            Raised::Options
        } else {
            Raised::Condition(self.condition()?)
        };
        let mut options: Vec<(String, Sql)> = Vec::new();
        if self.eat("using") {
            loop {
                let n = self.name("an option of RAISE")?;
                let known = [
                    "message",
                    "detail",
                    "hint",
                    "errcode",
                    "column",
                    "constraint",
                    "datatype",
                    "table",
                    "schema",
                ];
                if !known.contains(&n.as_str()) {
                    self.at -= 1;
                    return Err(self.wrong("an option of RAISE"));
                }
                if options.iter().any(|(o, _)| *o == n)
                    || (n == "message" && matches!(what, Raised::Format(..)))
                {
                    return Err(Error::syntax(format!(
                        "RAISE option already specified: {}",
                        n.to_uppercase()
                    )));
                }
                if !self.op(":=") {
                    self.need_op("=")?;
                }
                let v = self.until("; or ,", |t| matches!(t, Token::Op("," | ";")))?;
                options.push((n, v));
                if !self.op(",") {
                    break;
                }
            }
        }
        self.need_op(";")?;
        Ok(Raise {
            level,
            what,
            options,
        })
    }
}

fn is_op(t: Option<&Token>, op: &str) -> bool {
    match t {
        Some(Token::Op(o)) => *o == op,
        Some(Token::UserOp(o)) => o == op,
        _ => false,
    }
}

/// `a.b.c`'s names.
fn names(toks: &[(Token, std::ops::Range<usize>)]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for (i, (t, _)) in toks.iter().enumerate() {
        match t {
            Token::Word(n) | Token::Quoted(n) if i % 2 == 0 => out.push(n.clone()),
            Token::Op(".") if i % 2 == 1 => {}
            _ => return None,
        }
    }
    (toks.len() % 2 == 1).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With a few variables there are.
    const NAMES: [&str; 14] = [
        "n", "a", "b", "x", "y", "r", "s", "c", "cur", "q", "m", "t", "return", "end",
    ];

    fn parse(text: &str) -> Result<Body> {
        super::parse(text, "f", &NAMES.map(Some), Gives::Arguments { set: true })
    }

    fn slot(name: &str) -> Slot {
        NAMES.iter().position(|n| *n == name).unwrap()
    }

    fn body(text: &str) -> Vec<Statement> {
        let b = parse(&format!("BEGIN {text} END"));
        b.unwrap_or_else(|e| panic!("{text}: {e:?}")).block.body
    }

    fn one(text: &str) -> What {
        let mut b = body(text);
        assert_eq!(b.len(), 1, "{text}");
        b.remove(0).what
    }

    fn wrong(text: &str) -> String {
        parse(text).expect_err(text).message
    }

    #[test]
    fn declarations() {
        let b = parse(
            "#variable_conflict use_column
             <<outer>>
             DECLARE
                 n integer := 1; m CONSTANT numeric(10, 2) NOT NULL DEFAULT 2.5;
                 a text[]; r record; t app.items%ROWTYPE; c items.name%TYPE; d n%TYPE[] = '{}';
                 first ALIAS FOR $1;
                 cur NO SCROLL CURSOR (low integer, high numeric(4,1)) FOR SELECT * FROM t WHERE x > low;
             BEGIN NULL; END outer;",
        )
        .unwrap();
        assert_eq!(b.conflict, Conflict::Column);
        assert_eq!(b.block.label.as_deref(), Some("outer"));
        let d = &b.block.declarations;
        // (An alias is a name, no variable.)
        assert_eq!(d.len(), 8);
        assert_eq!(d[0].line, 4);
        let kind = |i: usize| &b.variables[d[i].slot].what;
        let Kind::Declared {
            ty: Type::Sql(ty),
            constant: true,
            not_null: true,
        } = kind(1)
        else {
            panic!("{:?}", d[1])
        };
        assert_eq!(ty.text, "numeric(10, 2)");
        assert_eq!(d[1].default.as_ref().unwrap().text, "2.5");
        let ty = |i: usize| match kind(i) {
            Kind::Declared { ty, .. } => ty.clone(),
            w => panic!("{w:?}"),
        };
        assert_eq!(ty(3), Type::Record);
        assert_eq!(ty(4), Type::RowOf(vec!["app".into(), "items".into()]));
        assert_eq!(ty(5), Type::Of(vec!["items".into(), "name".into()], false));
        assert_eq!(ty(6), Type::Of(vec!["n".into()], true));
        let Kind::Cursor {
            scroll,
            args,
            query,
        } = kind(7)
        else {
            panic!("{:?}", d[7])
        };
        assert_eq!((*scroll, args.len()), (Some(false), 2));
        assert_eq!(query.text, "SELECT * FROM t WHERE x > low");
        // What each sees.
        let last = b.scopes.len() - 1;
        let see = |scope: usize, names: &[&str]| lookup(&b.scopes, scope, names);
        assert_eq!(see(query.scope, &["low"]), Some((args[0].1, 1)));
        assert_eq!(see(query.scope, &["cur", "high"]), Some((args[1].1, 2)));
        assert_eq!(see(last, &["first"]), Some((0, 1)));
        assert_eq!(see(last, &["low"]), None);
        assert_eq!(see(last, &["n"]), Some((d[0].slot, 1)));
        assert_eq!(see(last, &["outer", "n"]), Some((d[0].slot, 2)));
        assert_eq!(see(last, &["f", "n"]), Some((slot("n"), 2)));
        assert_eq!(see(last, &["r", "low"]), Some((d[3].slot, 1)));
        // A default sees what is before it, itself not.
        let x = d[0].default.as_ref().unwrap().scope;
        assert_eq!(see(x, &["n"]), Some((slot("n"), 1)));
        assert_eq!(see(x, &["m"]), Some((slot("m"), 1)));
    }

    #[test]
    fn into_is_taken_out() {
        let What::Sql(s, Some(i)) = one("SELECT a, b INTO STRICT x, r.f\n FROM t WHERE c;") else {
            panic!()
        };
        assert_eq!(s.text, "SELECT a, b                   \n FROM t WHERE c");
        assert!(i.strict);
        assert_eq!(i.targets.len(), 2);
        assert_eq!(i.targets[1].path, [Step::Field("f".into())]);
        let What::Sql(s, Some(_)) = one("INSERT INTO t VALUES (1) RETURNING id INTO n;") else {
            panic!()
        };
        assert_eq!(s.text.trim_end(), "INSERT INTO t VALUES (1) RETURNING id");
        assert!(matches!(
            one("WITH w AS (INSERT INTO t VALUES (1) RETURNING id) SELECT 1 FROM w;"),
            What::Sql(_, None)
        ));
        assert!(wrong("BEGIN SELECT 1 INTO a INTO b; END").contains("one INTO"));
    }

    #[test]
    fn assigned() {
        assert!(matches!(one("n := n + 1;"), What::Assign(t, _) if t.path.is_empty()));
        assert!(matches!(one("a[i + b[2]].f = 3;"), What::Assign(t, _) if t.path.len() == 2));
        assert!(matches!(one("$1 := 3;"), What::Assign(t, _) if t.slot == 0));
        // A variable named as a statement is.
        assert!(matches!(one("return := 3;"), What::Assign(..)));
        assert_eq!(body("IF true THEN \"end\" := 1; END IF;").len(), 1);
    }

    #[test]
    fn branches_and_loops() {
        let What::If(b, e) = one(
            "IF CASE WHEN a THEN b ELSE c END THEN x := 1; ELSIF d THEN NULL; ELSEIF f THEN ELSE y := 2; END IF;",
        ) else {
            panic!()
        };
        assert_eq!((b.len(), e.len()), (3, 1));
        assert_eq!(b[0].0.text, "CASE WHEN a THEN b ELSE c END");
        let What::Case {
            of: Some(_),
            whens,
            otherwise: None,
        } = one("CASE n WHEN 1, (2) THEN NULL; WHEN 3 THEN NULL; END CASE;")
        else {
            panic!()
        };
        assert!(whens[0].0.text.ends_with("\".v IN (1, (2))"), "{whens:?}");
        let What::Range {
            reverse,
            from,
            to,
            by,
            label,
            ..
        } = one(
            "<<l>> FOR i IN REVERSE 10..n + 1 BY 2 LOOP EXIT l WHEN i < 3; CONTINUE; END LOOP l;",
        )
        else {
            panic!()
        };
        assert!(reverse && by.is_some() && label.is_some());
        assert_eq!((from.text.as_str(), to.text.as_str()), ("10", "n + 1"));
        let rows = |t: &str| match one(t) {
            What::ForRows { rows, .. } => rows,
            w => panic!("{w:?}"),
        };
        assert!(matches!(
            rows("FOR r IN SELECT 1 LOOP END LOOP;"),
            Rows::Query(_)
        ));
        assert!(matches!(
            rows("FOR r IN (SELECT 1) LOOP END LOOP;"),
            Rows::Query(_)
        ));
        assert!(matches!(
            rows("FOR a, b IN EXECUTE 'x' || y USING 1, f(2, 3) LOOP END LOOP;"),
            Rows::Dynamic(d) if d.using.len() == 2
        ));
        assert!(matches!(
            rows("FOR r IN cur(1, high := 2) LOOP END LOOP;"),
            Rows::Cursor(_, a) if a.len() == 2 && a[1].name.is_some()
        ));
        assert!(matches!(
            one("FOREACH x SLICE 1 IN ARRAY a LOOP NULL; END LOOP;"),
            What::ForEach { slice: 1, .. }
        ));
        assert!(matches!(
            one("WHILE n > 0 LOOP n := n - 1; END LOOP;"),
            What::Loop { .. }
        ));
    }

    #[test]
    fn raised_and_caught() {
        let What::Raise(r) =
            one("RAISE NOTICE '% of 100%%', n USING hint = 'a' || b, errcode = 'P0001';")
        else {
            panic!()
        };
        assert_eq!((r.level, r.options.len()), (Level::Notice, 2));
        assert!(matches!(one("RAISE;"), What::Raise(r) if r.what == Raised::Again));
        assert!(matches!(
            one("RAISE division_by_zero;"),
            What::Raise(r) if r.what == Raised::Condition(Condition::Named("division_by_zero".into()))
        ));
        assert!(matches!(
            one("RAISE SQLSTATE '22012';"),
            What::Raise(r) if r.what == Raised::Condition(Condition::State("22012".into()))
        ));
        assert!(wrong("BEGIN RAISE NOTICE '% %', 1; END").contains("too few"));
        assert!(wrong("BEGIN RAISE NOTICE 'x', 1; END").contains("too many"));
        assert!(wrong("BEGIN RAISE USING colour = 1; END").contains("an option of RAISE"));
        let b = parse(
            "BEGIN NULL; EXCEPTION WHEN unique_violation OR SQLSTATE '22012' THEN NULL;
             WHEN OTHERS THEN GET STACKED DIAGNOSTICS m = message_text; y := sqlerrm; END",
        )
        .unwrap();
        let h = b.block.handlers.unwrap();
        assert_eq!((h.len(), h[0].conditions.len()), (2, 2));
        assert_eq!(h[1].conditions, [Condition::Others]);
    }

    #[test]
    fn cursors_and_the_rest() {
        let direction = |t: &str| match one(t) {
            What::Fetch {
                direction, cursor, ..
            } => {
                assert_eq!(cursor, slot("c"), "{t}");
                direction
            }
            w => panic!("{w:?}"),
        };
        assert_eq!(direction("FETCH c INTO x;"), Direction::Next);
        assert_eq!(direction("FETCH LAST FROM c INTO x, y;"), Direction::Last);
        assert!(matches!(
            direction("FETCH RELATIVE -2 FROM c INTO x;"),
            Direction::Relative(_)
        ));
        assert!(matches!(
            direction("FETCH FORWARD FROM c INTO x;"),
            Direction::Forward(Some(_))
        ));
        assert_eq!(
            direction("MOVE FORWARD ALL FROM c;"),
            Direction::Forward(None)
        );
        assert!(wrong("BEGIN FETCH ALL FROM c INTO x; END").contains("\"all\" is not a known"));
        assert!(matches!(one("OPEN c;"), What::Open { rows: None, .. }));
        assert!(matches!(one("OPEN c(1, 2);"), What::Open { args, .. } if args.len() == 2));
        assert!(matches!(
            one("OPEN c SCROLL FOR EXECUTE q USING 1;"),
            What::Open {
                scroll: Some(true),
                rows: Some(Rows::Dynamic(_)),
                ..
            }
        ));
        assert!(matches!(
            one("EXECUTE q INTO x USING 1;"),
            What::Execute(_, Some(_))
        ));
        assert!(matches!(
            one("EXECUTE q USING 1 INTO x;"),
            What::Execute(_, Some(_))
        ));
        assert!(matches!(one("PERFORM f(1);"), What::Perform(s) if s.text == "SELECT f(1)"));
        assert!(matches!(
            one("COMMIT AND CHAIN;"),
            What::End {
                commit: true,
                chain: true
            }
        ));
        assert!(matches!(
            one("RETURN QUERY SELECT 1;"),
            What::ReturnQuery(Rows::Query(_))
        ));
        assert!(matches!(one("RETURN;"), What::Return(None)));
        assert!(matches!(one("CALL p(1);"), What::Sql(_, None)));
    }

    #[test]
    fn refused() {
        for (text, says) in [
            ("BEGIN x := 1 END", "expected ;"),
            ("BEGIN\nIF a THEN\nNULL;\nEND;", "line 4"),
            ("BEGIN NULL; END; SELECT 1", "the end of the body"),
            ("<<a>> BEGIN NULL; END b", "the label"),
            ("BEGIN <<a>> NULL; END", "after a label"),
            ("BEGIN LOOP END", "LOOP"),
            (
                "DECLARE x integer NOT NULL; BEGIN END",
                "must have a default",
            ),
            ("BEGIN x := (1; END", "expected ;"),
            ("", "BEGIN"),
            ("BEGIN EXIT; END", "outside a loop"),
            ("BEGIN CONTINUE; END", "outside a loop"),
            ("<<k>> BEGIN LOOP CONTINUE k; END LOOP; END", "in CONTINUE"),
            ("BEGIN LOOP EXIT k; END LOOP; END", "no label \"k\""),
            ("DECLARE k CONSTANT int := 1; BEGIN k := 2; END", "CONSTANT"),
            ("BEGIN RETURN 1; END", "cannot have a parameter"),
            ("BEGIN GET DIAGNOSTICS n = message_text; END", "not allowed"),
            ("BEGIN GET DIAGNOSTICS n = nosuch; END", "unrecognized"),
            ("BEGIN RAISE nosuch; END", "unrecognized exception"),
            ("BEGIN z := 1; END", "\"z\" is not a known variable"),
            ("DECLARE z int; z int; BEGIN END", "duplicate declaration"),
            ("DECLARE z ALIAS FOR $99; BEGIN END", "no parameter $99"),
        ] {
            let m = wrong(text);
            assert!(m.contains(says), "{text}: {m}");
        }
        let deep = "BEGIN ".repeat(200) + &"END; ".repeat(200);
        assert_eq!(parse(&deep).unwrap_err().code, "54001");
    }
}
