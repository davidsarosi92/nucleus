// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A hand-written recursive-descent parser (Pratt-style for expressions),
//! for a PostgreSQL-like dialect (PLAN.md D4).

use crate::ast::*;
use crate::databases::Change as Databases;
use crate::error::{Error, Result};
use crate::ext::Volatility;
use crate::lexer::{Token, tokenize};
use crate::routines::{
    CreateRoutine, Mode, Naming, NewArgument, RoutineChange, RoutineKind, RoutineOption,
};
use crate::schedules::Change as Schedules;
use crate::schemas::{Mention, Names, beside, plain, qualified};
use crate::triggers::Change as Triggers;
use crate::types::{DataType, Value};

/// Parses a string of `;`-separated statements.
pub fn parse(sql: &str) -> Result<Vec<Statement>> {
    let mut p = Parser::new(sql)?;
    let mut out = Vec::new();
    loop {
        while p.eat_op(";") {}
        if p.at_end() {
            return Ok(out);
        }
        out.push(p.top_statement()?);
        if !p.at_end() && !p.eat_op(";") {
            return Err(p.error("expected ; or end of input"));
        }
    }
}

/// The same, each statement with its text (for the audit log).
pub fn parse_with_text(sql: &str) -> Result<Vec<(Statement, String)>> {
    let mut p = Parser::new(sql)?;
    let mut out = Vec::new();
    loop {
        while p.eat_op(";") {}
        if p.at_end() {
            return Ok(out);
        }
        let (stmt, text) = p.text_of(|p| p.top_statement())?;
        out.push((stmt, text));
        if !p.at_end() && !p.eat_op(";") {
            return Err(p.error("expected ; or end of input"));
        }
    }
}

/// Where the statements of `sql` name something without a schema, in
/// order ([`crate::schemas::resolve`]).
pub fn mentions(sql: &str) -> Result<Vec<Mention>> {
    let mut p = Parser::new(sql)?;
    p.noted = Some(Vec::new());
    loop {
        while p.eat_op(";") {}
        if p.at_end() {
            break;
        }
        p.top_statement()?;
        if !p.at_end() && !p.eat_op(";") {
            return Err(p.error("expected ; or end of input"));
        }
    }
    let ends: Vec<usize> = crate::lexer::tokenize_spans(sql)?
        .into_iter()
        .map(|(_, r)| r.end)
        .collect();
    // (A form tried twice noted its names twice: the last reading holds.)
    let mut by_place = std::collections::BTreeMap::new();
    for (token, names) in p.noted.take().unwrap_or_default() {
        let closes = names == Names::Close;
        by_place.insert((token, closes), names);
    }
    Ok(by_place
        .into_iter()
        .map(|((token, _), names)| {
            let (start, end) = (p.toks[token].1, ends[token]);
            match names {
                Names::Open | Names::OpenExact => Mention {
                    start,
                    end: start,
                    names,
                },
                Names::Close => Mention {
                    start: end,
                    end,
                    names,
                },
                _ => Mention { start, end, names },
            }
        })
        .collect())
}

/// `0A000`: what is written with its database where only this one's goes.
fn elsewhere(what: &str) -> Error {
    Error::feature(what).with_hint(
        "Of another database (database.schema.table) a query reads tables and views, in FROM; \
         INSERT, UPDATE, DELETE, MERGE and COPY write one; to do more there, connect to it. In this one, leave the database out.",
    )
}

/// `stmt`, its table of `database` where one was written.
fn in_database(database: Option<String>, stmt: Statement) -> Result<Statement> {
    Ok(match database {
        None => stmt,
        Some(database) => Statement::Beside {
            database,
            statement: Box::new(stmt),
        },
    })
}

/// Whether columns of `r` may be named `t.column`.
fn names_table(r: &TableRef, t: &str) -> bool {
    match r {
        TableRef::Table { name, alias, .. } | TableRef::Function { name, alias, .. } => {
            crate::schemas::plain(alias.as_ref().unwrap_or(name)) == t
        }
        TableRef::Subquery { alias, .. } => alias == t,
        TableRef::Lateral(r) | TableRef::Beside { table: r, .. } => names_table(r, t),
        TableRef::Join { left, right, .. } => names_table(left, t) || names_table(right, t),
        // (Their aliases are not looked for: the name is theirs.)
        TableRef::GraphTable(_) | TableRef::GraphCall(_) => true,
    }
}

/// `base` with the field at `path` replaced by `value`.
fn with_field(base: Expr, path: &[String], value: Expr) -> Expr {
    let value = match path {
        [_] => value,
        [first, rest @ ..] => {
            let inner = Expr::Field {
                expr: Box::new(base.clone()),
                field: first.clone(),
            };
            with_field(inner, rest, value)
        }
        [] => unreachable!("a path has a field"),
    };
    Expr::WithField {
        expr: Box::new(base),
        field: path[0].clone(),
        value: Box::new(value),
    }
}

fn schedule(c: Schedules) -> Statement {
    Statement::Schedule(Box::new(c))
}

/// The name an identifier's text writes (`Orders`, `"Orders"`).
pub fn identifier(text: &str) -> Result<String> {
    Parser::new(text)?.ident()
}

/// The text a string literal's SQL writes.
pub fn string_value(sql: &str) -> Result<String> {
    Parser::new(sql)?.string()
}

/// Parses one statement (a trailing `;` is allowed).
pub fn parse_one(sql: &str) -> Result<Statement> {
    let mut all = parse(sql)?;
    match all.len() {
        1 => Ok(all.remove(0)),
        0 => Err(Error::syntax("empty statement")),
        _ => Err(Error::syntax("expected one statement")),
    }
}

/// Parses an expression (for stored `DEFAULT` and `CHECK` text).
pub fn parse_expr(sql: &str) -> Result<Expr> {
    let mut p = Parser::new(sql)?;
    p.stored = true;
    let e = p.expr()?;
    if !p.at_end() {
        return Err(p.error("unexpected input after the expression"));
    }
    Ok(e)
}

fn too_deep() -> Error {
    Error::statement_too_complex(format!(
        "the statement nests too deeply (more than {MAX_NESTING} levels of parentheses, subqueries or chained operators)"
    ))
}

/// Words that cannot be a bare alias or column name.
/// Words that open `EXPLAIN`'s option list (`EXPLAIN (` then one of
/// these; else a parenthesised query).  Only `ANALYZE` and `TIMING` are
/// supported; the others are named in the error.
const EXPLAIN_OPTIONS: &[&str] = &[
    "analyze",
    "timing",
    "verbose",
    "costs",
    "buffers",
    "format",
    "summary",
    "settings",
    "wal",
    "generic_plan",
    "serialize",
    "memory",
];

/// Whether `word` (lower case) is reserved: a name only in double quotes.
pub fn is_reserved(word: &str) -> bool {
    RESERVED.contains(&word)
}

const RESERVED: &[&str] = &[
    "select",
    "lateral",
    "tablesample",
    "from",
    "where",
    "group",
    "order",
    "having",
    "window",
    "limit",
    "offset",
    "join",
    "inner",
    "left",
    "right",
    "full",
    "outer",
    "cross",
    "on",
    "as",
    "and",
    "or",
    "not",
    "null",
    "true",
    "false",
    "is",
    "in",
    "between",
    "like",
    "ilike",
    "case",
    "when",
    "then",
    "else",
    "end",
    "distinct",
    "all",
    "union",
    "values",
    "into",
    "set",
    "returning",
    "asc",
    "desc",
    "using",
    "except",
    "intersect",
    "collate",
    "with",
];

/// How deep a statement may nest: parentheses, subqueries, operators
/// chained (`a OR b OR …`), joins, set operations.  The parser, and every
/// stage after it, walks a statement's tree by recursion: a bound on its
/// height bounds the stack they take (SQLite's `SQLITE_MAX_EXPR_DEPTH`
/// and DuckDB's `max_expression_depth` are 1000; PostgreSQL's
/// `max_stack_depth` bounds the stack itself).  A level of an expression
/// counts 1; a subquery [`QUERY_WEIGHT`] and a set operation
/// [`SET_OP_WEIGHT`], as they take that much more stack.  Past it a
/// statement fails with 54001.  A session's thread has
/// [`nucleus_platform::SESSION_STACK`] of stack for it.  In WebAssembly
/// the host's own stack bounds it too (a browser's is about 1 MB, which
/// the deepest statements of 850 levels exhausted once its code was
/// optimized; the deepest of 490 took 922 KB of 984 KB): there it is 450.
pub const MAX_NESTING: usize = if cfg!(target_family = "wasm") {
    450
} else {
    1000
};

/// What a (sub)query counts toward [`MAX_NESTING`]: the stack a level of
/// them takes, against an expression's (measured: about 27 KB to 4.4 KB).
pub const QUERY_WEIGHT: usize = 8;

/// What a set operation (`UNION` …) counts toward [`MAX_NESTING`] (about
/// 11 KB of stack to an operator's 3.7 KB).
pub const SET_OP_WEIGHT: usize = 3;

/// The variables a statement of PL/pgSQL may name.
pub(crate) trait Variables {
    /// The one `names` (`x`, `x.field`, `label.x`, …) mean, if one.
    fn meant(&mut self, names: &[&str]) -> Option<Place>;
    /// The routine's argument `$n` (1-based).
    fn argument(&mut self, n: usize) -> Result<usize>;
    /// The fields of the record `name`, if it is one.
    fn fields(&mut self, name: &str) -> Option<Result<Vec<(String, usize)>>>;
    fn conflict(&self) -> crate::plpgsql::Conflict;
}

/// Which parameter (0-based) of the statement a variable is.
pub(crate) type Place = std::result::Result<usize, Box<Error>>;

/// [`parse_body`] of a statement of PL/pgSQL.
pub(crate) fn parse_with_variables(
    sql: &str,
    variables: &mut dyn Variables,
) -> Result<(Statement, usize)> {
    let mut p = Parser::new(sql)?;
    // (Another statement's names are a definition's.)
    let of = |w: &str| p.toks.first().is_some_and(|(t, _)| t.is(w));
    let made_of_a_query = of("create")
        && p.toks
            .iter()
            .take_while(|(t, _)| *t != Token::Op("("))
            .any(|(t, _)| t.is("as"));
    let words = [
        "select", "with", "values", "table", "insert", "update", "delete", "merge", "call",
        "explain",
    ];
    if made_of_a_query
        || words.iter().any(|w| of(w))
        || matches!(p.toks.first(), Some((Token::Op("("), _)))
    {
        p.variables = Some(variables);
    }
    let s = p.top_statement()?;
    p.eat_op(";");
    match p.at_end() {
        true => Ok((s, p.inner.max(p.links))),
        false => Err(p.error("expected the end of the statement")),
    }
}

struct Parser<'a> {
    sql: &'a str,
    /// What its names may mean beside columns.
    variables: Option<&'a mut dyn Variables>,
    toks: Vec<(Token, usize)>,
    /// For each `(` among `toks`, where its `)` is (`usize::MAX` when it
    /// has none): found once, so [`query_at`](Self::query_at) looks it
    /// up — scanning for it at each parenthesis made a fuzzed `SELECT
    /// ((((…1))))` of 3000 levels quadratic.
    closes: Vec<usize>,
    pos: usize,
    /// The frames (expressions, queries, FROM items) being parsed.
    depth: usize,
    /// The nodes the current frame has chained (operators, postfix
    /// casts and subscripts, joins, set operations).
    links: usize,
    /// The greatest height of the frames finished inside the current one.
    inner: usize,
    /// How many queries deep the parse is (1: the statement's own).
    queries: usize,
    /// `SELECT … INTO name`'s table: the statement is a `CREATE TABLE AS`.
    into: Option<String>,
    /// Whether the statement's query has a locking clause, at any level.
    locks: bool,
    /// Where an expression was found not to parse, and its error, when a
    /// form that may be another is tried again from before it
    /// ([`group_element`](Self::group_element)): read again at once, not
    /// parsed again — nested, each try doubled the parse (a fuzzed
    /// `GROUP BY cube((((SELECT … GROUP BY cube((((SELECT …` took
    /// seconds).  An expression at a position fails or not whatever the
    /// frames around it (deeper ones only fail sooner).
    failed: Vec<(usize, Error)>,
    /// The tokens naming something without a schema ([`mentions`]), while
    /// they are asked for.
    noted: Option<Vec<(usize, Names)>>,
    /// The relations read ([`relations_read`]), while they are asked for.
    read: Option<ReadSpans>,
    /// The `WITH` queries in scope: their names are no tables'.
    with: Vec<String>,
    /// An expression kept with its table: `schema.table.column` means the
    /// table's own column, whatever schema the table is in by now.
    stored: bool,
}

/// A relation a query's `FROM` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadRelation {
    /// The name's place in the text, its schema's too, `[start, end)`.
    pub start: usize,
    /// See `start`.
    pub end: usize,
    /// The name, as the engine has it.
    pub name: String,
    /// Whether an alias follows.
    pub aliased: bool,
}

/// A `schema.table.` before a column (or `*`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Qualified {
    /// Where `schema.` is in the text.
    pub schema: std::ops::Range<usize>,
    /// The end of the table's name.
    pub end: usize,
    /// The table, as the engine has it.
    pub name: String,
}

/// Tokens while parsing: each relation's first, the one past its last,
/// its name and whether it has an alias; and the first of each
/// `schema.table.column`.
#[derive(Default)]
struct ReadSpans {
    relations: Vec<(usize, usize, String, bool)>,
    qualified: Vec<usize>,
}

/// A view's query, and how high it is of [`MAX_NESTING`].
pub fn parse_view(sql: &str) -> Result<(Query, usize)> {
    let mut p = Parser::new(sql)?;
    let q = p.query()?;
    if !p.at_end() {
        return Err(p.error("expected the end of the query"));
    }
    Ok((q, p.inner.max(p.links)))
}

/// The statements of a routine's body, and how high the highest is of
/// [`MAX_NESTING`].
pub fn parse_body(sql: &str) -> Result<(Vec<Statement>, usize)> {
    let mut p = Parser::new(sql)?;
    let mut out = Vec::new();
    loop {
        while p.eat_op(";") {}
        if p.at_end() {
            return Ok((out, p.inner.max(p.links)));
        }
        out.push(p.top_statement()?);
        if !p.at_end() && !p.eat_op(";") {
            return Err(p.error("expected ; or end of input"));
        }
    }
}

/// What a query's text reads: the relations its `FROM`s name, and where
/// a column (or `*`) is named with its table's schema, `schema.` — all in
/// order.
pub fn relations_read(sql: &str) -> Result<(Vec<ReadRelation>, Vec<Qualified>)> {
    let mut p = Parser::new(sql)?;
    p.read = Some(ReadSpans::default());
    p.query()?;
    if !p.at_end() {
        return Err(p.error("expected the end of the query"));
    }
    let read = p.read.take().unwrap_or_default();
    let ends: Vec<usize> = crate::lexer::tokenize_spans(sql)?
        .into_iter()
        .map(|(_, r)| r.end)
        .collect();
    // (A form tried twice is there twice: the last reading holds.)
    let mut relations = std::collections::BTreeMap::new();
    for (from, to, name, aliased) in read.relations {
        relations.insert(from, (to, name, aliased));
    }
    let relations = relations
        .into_iter()
        .map(|(from, (to, name, aliased))| ReadRelation {
            start: p.toks[from].1,
            end: ends[to - 1],
            name,
            aliased,
        })
        .collect();
    let qualified: std::collections::BTreeSet<usize> = read.qualified.into_iter().collect();
    let qualified = qualified
        .into_iter()
        .map(|at| {
            let mut name = Parser {
                pos: at,
                ..Parser::new(sql)?
            };
            Ok(Qualified {
                schema: p.toks[at].1..p.toks[at + 2].1,
                end: ends[at + 2],
                name: name.own_name()?,
            })
        })
        .collect::<Result<_>>()?;
    Ok((relations, qualified))
}

/// What a frame saves of the one around it.
struct Nesting {
    weight: usize,
    links: usize,
    inner: usize,
}

/// The fields of an interval literal's qualifier.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum IntervalField {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
}

/// `INTERVAL 's' … last`: a bare number counts `last`s, anything else is
/// read as an interval; either cut below `last` (as PostgreSQL does).
fn qualified_interval(s: &str, last: IntervalField) -> Result<crate::datetime::Interval> {
    use IntervalField as F;
    let unit = match last {
        F::Year => "year",
        F::Month => "month",
        F::Day => "day",
        F::Hour => "hour",
        F::Minute => "minute",
        F::Second => "second",
    };
    let t = s.trim();
    let mut iv = if t.parse::<f64>().is_ok() {
        crate::datetime::parse_interval(&format!("{t} {unit}"))?
    } else {
        crate::datetime::parse_interval(s)?
    };
    const HOUR: i64 = 3_600_000_000;
    match last {
        F::Year => {
            iv.months -= iv.months % 12;
            iv.days = 0;
            iv.micros = 0;
        }
        F::Month => {
            iv.days = 0;
            iv.micros = 0;
        }
        F::Day => iv.micros = 0,
        F::Hour => iv.micros -= iv.micros % HOUR,
        F::Minute => iv.micros -= iv.micros % 60_000_000,
        F::Second => {}
    }
    Ok(iv)
}

impl<'a> Parser<'a> {
    fn new(sql: &'a str) -> Result<Self> {
        let toks = tokenize(sql)?;
        let mut closes = vec![usize::MAX; toks.len()];
        let mut open = Vec::new();
        for (i, (t, _)) in toks.iter().enumerate() {
            match t {
                Token::Op("(") => open.push(i),
                Token::Op(")") => {
                    if let Some(o) = open.pop() {
                        closes[o] = i;
                    }
                }
                _ => {}
            }
        }
        Ok(Self {
            sql,
            variables: None,
            toks,
            closes,
            pos: 0,
            depth: 0,
            links: 0,
            inner: 0,
            queries: 0,
            into: None,
            locks: false,
            failed: Vec::new(),
            noted: None,
            with: Vec::new(),
            stored: false,
            read: None,
        })
    }

    /// Enters a frame (an expression, a query, a FROM item): fails past
    /// [`MAX_NESTING`] before the stack grows deeper.
    fn enter(&mut self, weight: usize) -> Result<Nesting> {
        self.depth += weight;
        if self.depth > MAX_NESTING {
            self.depth -= weight;
            return Err(too_deep());
        }
        Ok(Nesting {
            weight,
            links: std::mem::take(&mut self.links),
            inner: std::mem::take(&mut self.inner),
        })
    }

    /// Leaves a frame: the height of what it built — its chained nodes
    /// over the highest frame inside it — must be within [`MAX_NESTING`].
    fn leave<T>(&mut self, outer: Nesting, r: Result<T>) -> Result<T> {
        self.depth -= outer.weight;
        let height = self.inner + self.links + outer.weight;
        self.links = outer.links;
        self.inner = outer.inner.max(height);
        let v = r?;
        if height > MAX_NESTING {
            return Err(too_deep());
        }
        Ok(v)
    }

    /// One more node chained in the current frame, of `weight`.
    fn link(&mut self, weight: usize) -> Result<()> {
        self.links += weight;
        if self.inner + self.links >= MAX_NESTING {
            return Err(too_deep());
        }
        Ok(())
    }

    fn at_end(&self) -> bool {
        self.pos >= self.toks.len()
    }

    fn peek(&self) -> Option<&Token> {
        self.toks.get(self.pos).map(|(t, _)| t)
    }

    fn peek_at(&self, n: usize) -> Option<&Token> {
        self.toks.get(self.pos + n).map(|(t, _)| t)
    }

    /// At `(`: whether the parentheses hold, at their own depth, one of
    /// the keywords `kws` or the operators `ops` — a call's special form
    /// (`trim(… FROM …)`, `position(… IN …)`) told from a plain call
    /// without parsing it.  Trying the form and parsing the call again
    /// when it was not one doubled the work at each depth of calls nested
    /// in calls: a fuzzer's 768 bytes of nested `trim(` took 6 s.
    fn holds_at_depth(&self, kws: &[&str], ops: &[&str]) -> bool {
        let mut depth = 0usize;
        for (t, _) in &self.toks[self.pos.min(self.toks.len())..] {
            match t {
                Token::Op("(" | "[") => depth += 1,
                Token::Op(")" | "]") => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return false;
                    }
                }
                Token::Op(o) if depth == 1 && ops.contains(o) => return true,
                Token::Word(w) if depth == 1 && kws.contains(&w.as_str()) => return true,
                _ => {}
            }
        }
        false
    }

    fn offset(&self) -> usize {
        self.toks.get(self.pos).map_or(self.sql.len(), |(_, o)| *o)
    }

    fn error(&self, msg: &str) -> Error {
        match self.peek() {
            None => Error::syntax(format!("syntax error at end of input: {msg}")),
            Some(t) => Error::syntax(format!(
                "syntax error at or near {} (position {}): {msg}",
                show(t),
                self.offset() + 1
            )),
        }
    }

    fn next(&mut self) -> Option<Token> {
        let t = self.toks.get(self.pos).map(|(t, _)| t.clone());
        self.pos += 1;
        t
    }

    fn peek_kw(&self, kw: &str) -> bool {
        self.peek().is_some_and(|t| t.is(kw))
    }

    fn peek_kw_at(&self, n: usize, kw: &str) -> bool {
        self.peek_at(n).is_some_and(|t| t.is(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.peek_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_kws(&mut self, kws: &[&str]) -> bool {
        if kws
            .iter()
            .enumerate()
            .all(|(i, k)| self.peek_at(i).is_some_and(|t| t.is(k)))
        {
            self.pos += kws.len();
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.error(&format!("expected {}", kw.to_uppercase())))
        }
    }

    fn expect_kws(&mut self, kws: &[&str]) -> Result<()> {
        for kw in kws {
            self.expect_kw(kw)?;
        }
        Ok(())
    }

    fn peek_op(&self, op: &str) -> bool {
        matches!(self.peek(), Some(Token::Op(o)) if *o == op)
    }

    fn eat_op(&mut self, op: &str) -> bool {
        if self.peek_op(op) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_op(&mut self, op: &str) -> Result<()> {
        if self.eat_op(op) {
            Ok(())
        } else {
            Err(self.error(&format!("expected {op}")))
        }
    }

    /// A `CONNECTION LIMIT`'s number (`-1`: none).
    fn connection_limit(&mut self) -> Result<Option<u32>> {
        let neg = self.eat_op("-");
        match self.next() {
            Some(Token::Number(n)) => n
                .parse::<u32>()
                .map(|n| (!neg).then_some(n))
                .map_err(|_| Error::syntax("bad connection limit")),
            _ => Err(self.error("expected a number")),
        }
    }

    /// `CREATE DATABASE`, after the words.
    fn create_database(&mut self) -> Result<Statement> {
        let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
        let name = self.ident()?;
        let (mut owner, mut limit) = (None, None);
        self.eat_kw("with");
        while let Some(Token::Word(w)) = self.peek() {
            let w = w.clone();
            self.pos += 1;
            if w == "connection" {
                self.expect_kw("limit")?;
                self.eat_op("=");
                limit = self.connection_limit()?;
                continue;
            }
            self.eat_op("=");
            if w == "owner" {
                owner = Some(self.ident()?).filter(|o| o != "default");
                continue;
            }
            // What PostgreSQL's tools write, where it says what is so here.
            let value = match self.next() {
                Some(Token::Word(v) | Token::Quoted(v) | Token::Str(v)) => v.to_ascii_lowercase(),
                _ => return Err(self.error("expected a value")),
            };
            let same = value == "default"
                || match w.as_str() {
                    "encoding" => matches!(value.as_str(), "utf8" | "utf-8" | "unicode"),
                    "template" => matches!(value.as_str(), "template0" | "template1"),
                    "lc_collate" | "lc_ctype" | "locale" => {
                        matches!(value.as_str(), "c" | "c.utf-8" | "c.utf8" | "posix")
                    }
                    _ => return Err(Error::syntax(format!("unknown option \"{w}\""))),
                };
            if !same {
                return Err(Error::feature(format!(
                    "{} {value}: a database is made empty, in UTF-8, ordered by its bytes",
                    w.to_uppercase()
                )));
            }
        }
        Ok(Statement::Database(Databases::Create {
            name,
            owner,
            limit,
            if_not_exists,
        }))
    }

    /// `[WITH] option …` of `CREATE ROLE` / `ALTER ROLE`.
    fn role_options(&mut self) -> Result<Vec<RoleOption>> {
        self.eat_kw("with");
        let mut out = Vec::new();
        while let Some(Token::Word(w)) = self.peek() {
            let w = w.clone();
            self.pos += 1;
            out.push(match w.as_str() {
                "superuser" => RoleOption::Superuser(true),
                "nosuperuser" => RoleOption::Superuser(false),
                "login" => RoleOption::Login(true),
                "nologin" => RoleOption::Login(false),
                "inherit" => RoleOption::Inherit(true),
                "noinherit" => RoleOption::Inherit(false),
                "createrole" => RoleOption::CreateRole(true),
                "nocreaterole" => RoleOption::CreateRole(false),
                "createdb" => RoleOption::CreateDb(true),
                "nocreatedb" => RoleOption::CreateDb(false),
                "replication" => RoleOption::Replication(true),
                "noreplication" => RoleOption::Replication(false),
                "connection" => {
                    self.expect_kw("limit")?;
                    RoleOption::ConnectionLimit(self.connection_limit()?)
                }
                "password" | "encrypted" => {
                    if w == "encrypted" {
                        self.expect_kw("password")?;
                    }
                    if self.eat_kw("null") {
                        RoleOption::Password(None)
                    } else {
                        RoleOption::Password(Some(self.string()?))
                    }
                }
                "valid" => {
                    self.expect_kw("until")?;
                    RoleOption::ValidUntil(self.string()?)
                }
                "in" => {
                    let _ = self.eat_kw("role") || self.eat_kw("group");
                    let mut roles = vec![self.ident()?];
                    while self.eat_op(",") {
                        roles.push(self.ident()?);
                    }
                    RoleOption::InRole(roles)
                }
                _ => {
                    self.pos -= 1;
                    break;
                }
            });
        }
        Ok(out)
    }

    /// Whether `ON` comes before `TO` / `FROM` at depth 0: a `GRANT` or
    /// `REVOKE` of privileges on objects (else of roles).
    fn names_privileges(&self) -> bool {
        let mut depth = 0i32;
        for (t, _) in &self.toks[self.pos..] {
            match t {
                Token::Op("(") => depth += 1,
                Token::Op(")") => depth -= 1,
                Token::Word(w) if depth == 0 && (w == "to" || w == "from") => return false,
                Token::Word(w) if depth == 0 && w == "on" => return true,
                _ => {}
            }
        }
        false
    }

    /// `privilege [(columns)], …` or `ALL [PRIVILEGES]`.
    fn privilege_items(&mut self) -> Result<Vec<crate::privileges::Item>> {
        let mut items = Vec::new();
        loop {
            // Privilege names are often reserved words (SELECT, ALL, …).
            let word = match self.next() {
                Some(Token::Word(w)) => w,
                _ => return Err(self.error("expected a privilege")),
            };
            let privilege = if word == "all" {
                self.eat_kw("privileges");
                None
            } else {
                Some(crate::privileges::by_name(&word).ok_or_else(|| {
                    Error::syntax(format!("unrecognized privilege type \"{word}\""))
                })?)
            };
            let columns = if self.peek_op("(") {
                self.ident_list()?
            } else {
                Vec::new()
            };
            items.push(crate::privileges::Item { privilege, columns });
            if !self.eat_op(",") {
                break;
            }
        }
        Ok(items)
    }

    /// Privileges, `ON`, and the objects.
    fn privileges_on(
        &mut self,
    ) -> Result<(Vec<crate::privileges::Item>, crate::privileges::Target)> {
        use crate::privileges::{Kind, Target};
        let items = self.privilege_items()?;
        self.expect_kw("on")?;
        let target = if self.eat_kw("all") {
            let kind = if self.eat_kw("sequences") {
                Kind::Sequence
            } else if self.eat_kw("functions")
                || self.eat_kw("routines")
                || self.eat_kw("procedures")
            {
                Kind::Function
            } else {
                self.expect_kw("tables")?;
                Kind::Table
            };
            self.expect_kw("in")?;
            self.expect_kw("schema")?;
            Target {
                kind,
                objects: Vec::new(),
                routines: Vec::new(),
                all_in_schema: Some(self.ident()?),
            }
        } else {
            if let Some(kind) = self.routine_word() {
                let mut routines = vec![self.routine_named(kind)?];
                while self.eat_op(",") {
                    routines.push(self.routine_named(kind)?);
                }
                let target = Target {
                    kind: Kind::Function,
                    objects: Vec::new(),
                    routines,
                    all_in_schema: None,
                };
                return Ok((items, target));
            }
            let kind = if self.eat_kw("schema") {
                Kind::Schema
            } else if self.eat_kw("type") || self.eat_kw("domain") {
                Kind::Type
            } else if self.eat_kw("database") {
                Kind::Database
            } else if self.peek_kw("secret")
                // `ON secret TO …`: a table called `secret`.
                && matches!(self.peek_at(1), Some(Token::Word(w) | Token::Quoted(w)) if w != "to" && w != "from")
            {
                self.pos += 1;
                Kind::Secret
            } else if self.peek_kw("model")
                && matches!(self.peek_at(1), Some(Token::Word(w) | Token::Quoted(w)) if w != "to" && w != "from")
            {
                self.pos += 1;
                Kind::Model
            } else if self.peek_kw("foreign") && self.peek_at(1).is_some_and(|t| t.is("server")) {
                self.pos += 2;
                Kind::Server
            } else if self.peek_kw("server")
                && matches!(self.peek_at(1), Some(Token::Word(w) | Token::Quoted(w)) if w != "to" && w != "from")
            {
                self.pos += 1;
                Kind::Server
            } else if self.peek_kw("foreign") && self.peek_at(1).is_some_and(|t| t.is("table")) {
                self.pos += 2;
                Kind::Table
            } else if self.peek_kw("sequence")
                && matches!(self.peek_at(1), Some(Token::Word(w) | Token::Quoted(w)) if w != "to" && w != "from")
            {
                self.pos += 1;
                Kind::Sequence
            } else {
                self.eat_kw("table");
                Kind::Table
            };
            let mut objects = Vec::new();
            loop {
                objects.push(match kind {
                    Kind::Table | Kind::Sequence => self.relation()?,
                    Kind::Type => self.relation_as(Names::Type)?,
                    _ => self.ident()?,
                });
                if !self.eat_op(",") {
                    break;
                }
            }
            Target {
                kind,
                objects,
                routines: Vec::new(),
                all_in_schema: None,
            }
        };
        Ok((items, target))
    }

    /// Roles, or `PUBLIC` (as `public`).
    fn grantees(&mut self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        loop {
            self.eat_kw("group");
            out.push(self.ident()?);
            if !self.eat_op(",") {
                break;
            }
        }
        Ok(out)
    }

    /// The privileges part of `GRANT` / `REVOKE` (after the keyword).
    fn grant_privileges(&mut self, revoke: bool, option_for: bool) -> Result<Statement> {
        let (items, target) = self.privileges_on()?;
        self.expect_kw(if revoke { "from" } else { "to" })?;
        let grantees = self.grantees()?;
        let grant_option = if revoke {
            let _ = self.eat_kw("cascade") || self.eat_kw("restrict");
            option_for
        } else {
            self.eat_kws(&["with", "grant", "option"])
        };
        Ok(Statement::Grant {
            items,
            target,
            grantees,
            grant_option,
            revoke,
        })
    }

    /// `GRANT role, … TO role, … [WITH ADMIN OPTION]`.
    fn grant(&mut self) -> Result<Statement> {
        self.expect_kw("grant")?;
        if self.names_privileges() {
            return self.grant_privileges(false, false);
        }
        let roles = self.name_list()?;
        self.expect_kw("to")?;
        let members = self.name_list()?;
        let admin_option = self.eat_kws(&["with", "admin", "option"]);
        let condition = if self.eat_kw("when") {
            self.expect_op("(")?;
            let (_, text) = self.text_of(|p| p.expr())?;
            self.expect_op(")")?;
            Some(text)
        } else {
            None
        };
        Ok(Statement::GrantRole {
            roles,
            members,
            admin_option,
            condition,
        })
    }

    /// `REVOKE [ADMIN OPTION FOR] role, … FROM role, …`.
    fn revoke(&mut self) -> Result<Statement> {
        self.expect_kw("revoke")?;
        if self.eat_kws(&["grant", "option", "for"]) {
            return self.grant_privileges(true, true);
        }
        if self.names_privileges() {
            return self.grant_privileges(true, false);
        }
        let admin_option_only = self.eat_kws(&["admin", "option", "for"]);
        let roles = self.name_list()?;
        self.expect_kw("from")?;
        let members = self.name_list()?;
        let _ = self.eat_kw("cascade") || self.eat_kw("restrict");
        Ok(Statement::RevokeRole {
            roles,
            members,
            admin_option_only,
        })
    }

    /// `CREATE POLICY name ON table [AS PERMISSIVE | RESTRICTIVE] [FOR
    /// command] [TO roles] [USING (expr)] [WITH CHECK (expr)]`.
    /// `ENABLE REPLICA`, `ENABLE ALWAYS`: nothing here writes as a replica
    /// does.
    fn enabled_plainly(&mut self) -> Result<()> {
        if self.eat_kw("always") || self.eat_kw("replica") {
            return Err(Error::feature("triggers enabled ALWAYS or for a REPLICA"));
        }
        Ok(())
    }

    /// `EXECUTE FUNCTION | PROCEDURE name(argument, …)`.
    fn trigger_function(&mut self) -> Result<(String, Vec<String>)> {
        self.expect_kw("execute")?;
        if !self.eat_kw("function") {
            self.expect_kw("procedure")?;
        }
        let function = self.relation_as(Names::Routine)?;
        self.expect_op("(")?;
        let mut args = Vec::new();
        if !self.eat_op(")") {
            loop {
                args.push(match self.next() {
                    Some(Token::Str(s) | Token::Word(s) | Token::Quoted(s)) => s,
                    Some(Token::Number(n)) => n.to_string(),
                    _ => return Err(self.error("expected a constant")),
                });
                if !self.eat_op(",") {
                    break;
                }
            }
            self.expect_op(")")?;
        }
        Ok((function, args))
    }

    /// What `CREATE SCHEDULE name` and `ALTER SCHEDULE name` say, in any
    /// order; `AS statement` last.
    fn schedule_options(&mut self) -> Result<crate::schedules::Options> {
        let mut o = crate::schedules::Options::default();
        loop {
            let again = if self.eat_kw("cron") {
                o.cron.replace(self.string()?).is_some()
            } else if self.eat_kw("every") {
                o.every.replace(self.string()?).is_some()
            } else if self.eat_kws(&["time", "zone"]) {
                o.zone.replace(self.string()?).is_some()
            } else if self.eat_kws(&["time", "limit"]) {
                o.limit.replace(self.string()?).is_some()
            } else if self.eat_kws(&["on", "branch"]) {
                o.branch.replace(self.ident()?).is_some()
            } else if self.eat_kws(&["on", "missed"]) {
                let run = self.eat_kw("run");
                if !run {
                    self.expect_kw("skip")?;
                }
                o.make_up.replace(run).is_some()
            } else if self.eat_kw("as") {
                let (_, text) = self.text_of(|p| p.statement())?;
                o.statement = Some(text);
                return Ok(o);
            } else if self.peek_kw("set") {
                match self.routine_option()? {
                    Some(RoutineOption::Set(name, value)) => o.settings.push((name, value)),
                    _ => return Err(self.error("expected SET name = value")),
                }
                false
            } else {
                return Ok(o);
            };
            if again {
                return Err(Error::syntax("conflicting or redundant options"));
            }
        }
    }

    /// `ALTER SCHEDULE name …` after its first two words.
    fn alter_schedule(&mut self) -> Result<Statement> {
        let name = self.ident()?;
        Ok(schedule(if self.eat_kws(&["rename", "to"]) {
            Schedules::Rename(name, self.ident()?)
        } else if self.eat_kws(&["owner", "to"]) {
            Schedules::Owner(name, self.role_or_self()?)
        } else if self.eat_kw("enable") {
            Schedules::Enabled(name, true)
        } else if self.eat_kw("disable") {
            Schedules::Enabled(name, false)
        } else {
            let o = self.schedule_options()?;
            if o == Default::default() {
                return Err(self.error("expected what to change of the schedule"));
            }
            Schedules::Alter(name, o)
        }))
    }

    /// `CREATE EVENT TRIGGER name ON event [WHEN TAG IN (…)] EXECUTE …`.
    fn create_event_trigger(&mut self) -> Result<Statement> {
        use crate::triggers::events::{EventTrigger, On};
        let name = self.ident()?;
        self.expect_kw("on")?;
        let on = On::named(&self.ident()?)?;
        let mut tags = Vec::new();
        if self.eat_kw("when") {
            loop {
                let variable = self.ident()?;
                if variable != "tag" {
                    return Err(Error::syntax(format!(
                        "unrecognized filter variable \"{variable}\""
                    )));
                }
                if !tags.is_empty() {
                    return Err(Error::syntax(
                        "filter variable \"tag\" specified more than once",
                    ));
                }
                self.expect_kw("in")?;
                self.expect_op("(")?;
                loop {
                    tags.push(self.string()?.to_uppercase());
                    if !self.eat_op(",") {
                        break;
                    }
                }
                self.expect_op(")")?;
                if !self.eat_kw("and") {
                    break;
                }
            }
        }
        let (function, _) = self.trigger_function()?;
        Ok(Statement::Trigger(Triggers::CreateEvent(EventTrigger {
            name,
            on,
            tags,
            function,
            owner: String::new(),
            enabled: true,
            comment: None,
        })))
    }

    /// After `CREATE [OR REPLACE] [CONSTRAINT] TRIGGER`.
    fn create_trigger(&mut self, replace: bool, constraint: bool) -> Result<Statement> {
        use crate::triggers::{Event, Timing, Trigger, Waits};
        let name = self.ident()?;
        let timing = if self.eat_kw("before") {
            Timing::Before
        } else if self.eat_kws(&["instead", "of"]) {
            Timing::Instead
        } else {
            self.expect_kw("after")?;
            Timing::After
        };
        let (mut events, mut columns) = (0, Vec::new());
        loop {
            let e = if self.eat_kw("insert") {
                Event::Insert
            } else if self.eat_kw("delete") {
                Event::Delete
            } else if self.eat_kw("truncate") {
                Event::Truncate
            } else {
                self.expect_kw("update")?;
                if self.eat_kw("of") {
                    columns = vec![self.ident()?];
                    while self.eat_op(",") {
                        columns.push(self.ident()?);
                    }
                }
                Event::Update
            };
            if events & e.bit() != 0 {
                return Err(Error::syntax("duplicate trigger events specified"));
            }
            events |= e.bit();
            if !self.eat_kw("or") {
                break;
            }
        }
        self.expect_kw("on")?;
        let table = self.relation()?;
        let mut waits = Waits::default();
        if constraint {
            if self.eat_kw("from") {
                self.relation()?;
            }
            if self.eat_kws(&["not", "deferrable"]) {
                waits.deferrable = false;
            } else {
                waits.deferrable = self.eat_kw("deferrable");
            }
            if self.eat_kws(&["initially", "deferred"]) {
                (waits.deferrable, waits.deferred) = (true, true);
            } else {
                self.eat_kws(&["initially", "immediate"]);
            }
        }
        let (mut old_table, mut new_table) = (None, None);
        if self.eat_kw("referencing") {
            loop {
                let new = self.eat_kw("new");
                if !new && !self.eat_kw("old") {
                    if old_table.is_none() && new_table.is_none() {
                        return Err(self.error("expected OLD TABLE or NEW TABLE"));
                    }
                    break;
                }
                if !self.eat_kw("table") {
                    return Err(
                        Error::feature("ROW variable naming in the REFERENCING clause")
                            .with_hint("Use OLD TABLE or NEW TABLE for naming transition tables."),
                    );
                }
                self.eat_kw("as");
                let place = if new { &mut new_table } else { &mut old_table };
                if place.is_some() {
                    return Err(Error::invalid_object_definition(format!(
                        "{} TABLE cannot be specified multiple times",
                        if new { "NEW" } else { "OLD" }
                    )));
                }
                *place = Some(self.ident()?);
            }
        }
        let mut each_row = false;
        if self.eat_kw("for") {
            self.eat_kw("each");
            each_row = self.eat_kw("row");
            if !each_row {
                self.expect_kw("statement")?;
            }
        }
        if constraint && (timing != Timing::After || !each_row) {
            return Err(self.error("a constraint trigger is AFTER … FOR EACH ROW"));
        }
        let when = if self.eat_kw("when") {
            self.expect_op("(")?;
            let (_, text) = self.text_of(|p| p.expr())?;
            self.expect_op(")")?;
            Some(text)
        } else {
            None
        };
        let (function, args) = self.trigger_function()?;
        Ok(Statement::Trigger(Triggers::Create {
            trigger: Box::new(Trigger {
                name,
                table,
                timing,
                events,
                columns,
                each_row,
                when,
                function,
                args,
                old_table,
                new_table,
                constraint: constraint.then_some(waits),
                enabled: true,
                comment: None,
            }),
            replace,
        }))
    }

    fn create_policy(&mut self) -> Result<Statement> {
        use crate::policies::{Command, Policy};
        let name = self.ident()?;
        self.expect_kw("on")?;
        let table = self.relation()?;
        let permissive = if self.eat_kw("as") {
            if self.eat_kw("restrictive") {
                false
            } else {
                self.expect_kw("permissive")?;
                true
            }
        } else {
            true
        };
        let command = if self.eat_kw("for") {
            match self.next() {
                Some(Token::Word(w)) => match w.as_str() {
                    "all" => Command::All,
                    "select" => Command::Select,
                    "insert" => Command::Insert,
                    "update" => Command::Update,
                    "delete" => Command::Delete,
                    _ => return Err(self.error("expected ALL, SELECT, INSERT, UPDATE or DELETE")),
                },
                _ => return Err(self.error("expected a command")),
            }
        } else {
            Command::All
        };
        let roles = if self.eat_kw("to") {
            self.grantees()?
        } else {
            vec![crate::privileges::PUBLIC.into()]
        };
        let condition = |p: &mut Self| -> Result<String> {
            p.expect_op("(")?;
            let (_, text) = p.text_of(|p| p.expr())?;
            p.expect_op(")")?;
            Ok(text)
        };
        let using = if self.eat_kw("using") {
            Some(condition(self)?)
        } else {
            None
        };
        let check = if self.eat_kws(&["with", "check"]) {
            Some(condition(self)?)
        } else {
            None
        };
        Ok(Statement::CreatePolicy(Policy {
            name,
            table,
            permissive,
            command,
            roles,
            using,
            check,
        }))
    }

    /// `CREATE [OR REPLACE] [RECURSIVE] VIEW …` after those words.
    fn create_view(&mut self, or_replace: bool, recursive: bool) -> Result<Statement> {
        use crate::definitions::ident;
        let name = self.new_relation()?;
        let columns = if recursive || self.peek_op("(") {
            self.ident_list()?
        } else {
            Vec::new()
        };
        let options = self.table_options()?;
        self.expect_kw("as")?;
        // A recursive one's name is, inside, its own rows'.
        let own = crate::schemas::plain(&name).to_string();
        if recursive {
            self.with.push(own.clone());
        }
        let parsed = self.text_of(|p| p.query());
        if recursive {
            self.with.pop();
        }
        let (mut query, mut text) = parsed?;
        if self.into.take().is_some() {
            return Err(Error::syntax("views must not contain SELECT INTO"));
        }
        let check = if self.eat_kw("with") {
            let check = if self.eat_kw("local") {
                crate::views::Check::Local
            } else {
                self.eat_kw("cascaded");
                crate::views::Check::Cascaded
            };
            self.expect_kw("check")?;
            self.expect_kw("option")?;
            if recursive {
                return Err(Error::feature(
                    "WITH CHECK OPTION not supported on recursive views",
                ));
            }
            Some(check)
        } else {
            None
        };
        if recursive {
            let cols = columns
                .iter()
                .map(|c| ident(c))
                .collect::<Vec<_>>()
                .join(", ");
            let own = ident(&own);
            text = format!("WITH RECURSIVE {own} ({cols}) AS ({text}) SELECT {cols} FROM {own}");
            query = match parse_one(&text)? {
                Statement::Query(q) => q,
                _ => return Err(Error::internal("a recursive view's query")),
            };
        }
        Ok(Statement::CreateView(Box::new(crate::ast::CreateView {
            name,
            or_replace,
            columns,
            options,
            query: Box::new(query),
            text,
            check,
        })))
    }

    /// `ALTER VIEW …` after those words.
    fn alter_view(&mut self) -> Result<Statement> {
        use crate::ast::ViewChange;
        let if_exists = self.eat_kws(&["if", "exists"]);
        let name = self.relation()?;
        let change = if self.eat_kws(&["rename", "to"]) {
            ViewChange::Rename(beside(&name, &self.ident()?))
        } else if self.eat_kw("rename") {
            self.eat_kw("column");
            let from = self.ident()?;
            self.expect_kw("to")?;
            let to = self.ident()?;
            ViewChange::RenameColumn { from, to }
        } else if self.eat_kws(&["set", "schema"]) {
            ViewChange::SetSchema(self.ident()?)
        } else if self.eat_kws(&["owner", "to"]) {
            ViewChange::Owner(
                if ["current_user", "current_role", "session_user"]
                    .iter()
                    .any(|w| self.eat_kw(w))
                {
                    None
                } else {
                    Some(self.ident()?)
                },
            )
        } else if self.eat_kw("set") {
            ViewChange::Set(self.option_list()?)
        } else if self.eat_kw("reset") {
            ViewChange::Reset(self.ident_list()?)
        } else {
            return Err(Error::feature(
                "ALTER VIEW supports RENAME TO, RENAME COLUMN, SET SCHEMA, OWNER TO, SET (…) and RESET (…)",
            )
            .with_hint("CREATE OR REPLACE VIEW changes its query."));
        };
        Ok(Statement::AlterView {
            name,
            if_exists,
            change,
        })
    }

    /// `CREATE ACCESS RULE name …` after its first three words.
    fn create_access_rule(&mut self) -> Result<Statement> {
        use crate::rules::{Action, Place, Rule};
        let name = self.ident()?;
        let mut rule = Rule {
            name,
            position: 0,
            roles: Vec::new(),
            from: Vec::new(),
            via: Vec::new(),
            auth: Vec::new(),
            tls: None,
            action: Action::Reject,
        };
        loop {
            if self.eat_kw("for") {
                if !self.eat_kw("all") {
                    rule.roles = self.name_list()?;
                }
            } else if self.eat_kw("from") {
                rule.from.push(self.string()?);
                while self.eat_op(",") {
                    rule.from.push(self.string()?);
                }
            } else if self.eat_kw("via") {
                rule.via = self.name_list()?;
            } else if self.eat_kw("auth") {
                rule.auth = self.name_list()?;
            } else if self.eat_kws(&["with", "tls"]) {
                rule.tls = Some(true);
            } else if self.eat_kws(&["without", "tls"]) {
                rule.tls = Some(false);
            } else {
                break;
            }
        }
        if self.eat_kw("reject") {
            rule.action = Action::Reject;
        } else {
            self.expect_kw("allow")?;
            let read_only = self.eat_kws(&["read", "only"]);
            let as_role = if self.eat_kws(&["as", "role"]) {
                Some(self.ident()?)
            } else {
                None
            };
            rule.action = Action::Allow { read_only, as_role };
        }
        let place = if self.eat_kw("before") {
            Place::Before(self.ident()?)
        } else if self.eat_kw("after") {
            Place::After(self.ident()?)
        } else {
            Place::Last
        };
        Ok(Statement::CreateAccessRule(rule, place))
    }

    /// `name, name, …` (no parentheses).
    fn name_list(&mut self) -> Result<Vec<String>> {
        let mut out = vec![self.ident()?];
        while self.eat_op(",") {
            out.push(self.ident()?);
        }
        Ok(out)
    }

    /// A string literal's text.
    fn string(&mut self) -> Result<String> {
        match self.peek() {
            Some(Token::Str(s)) => {
                let s = s.clone();
                self.pos += 1;
                Ok(s)
            }
            _ => Err(self.error("expected a string")),
        }
    }

    fn ident(&mut self) -> Result<String> {
        match self.peek() {
            Some(Token::Word(w)) if !RESERVED.contains(&w.as_str()) => {
                let w = w.clone();
                self.pos += 1;
                Ok(w)
            }
            Some(Token::Quoted(q)) => {
                let q = q.clone();
                self.pos += 1;
                Ok(q)
            }
            _ => Err(self.error("expected a name")),
        }
    }

    /// Notes a `schema.table.column` that begins at token `at`.
    fn read_qualified(&mut self, at: usize) {
        if let Some(r) = &mut self.read {
            r.qualified.push(at);
        }
    }

    /// Notes token `at` as a name without a schema.
    fn note(&mut self, at: usize, names: Names) {
        if let Some(n) = &mut self.noted {
            n.push((at, names));
        }
    }

    /// Notes what `function`'s first argument, the tokens from `at` to
    /// here, names, where it takes a relation by text.
    fn note_text_name(&mut self, function: &str, at: usize) {
        let (literal, open) = if crate::schemas::NAMED_BY_TEXT.contains(&function) {
            (Names::Text, Names::Open)
        } else if crate::schemas::NAMED_EXACTLY.contains(&function) {
            (Names::Exact, Names::OpenExact)
        } else {
            return;
        };
        if self.pos == at + 1 && matches!(self.toks[at].0, Token::Str(_)) {
            self.note(at, literal);
        } else {
            self.note(at, open);
            self.note(self.pos - 1, Names::Close);
        }
    }

    /// A table to write or alter: `name` or `schema.name`, as the engine
    /// names it ([`crate::schemas`]).
    fn relation(&mut self) -> Result<String> {
        self.relation_as(Names::Relation)
    }

    /// A table whose rows a statement writes: `name`, `schema.name`, or
    /// `database.schema.name`, the database apart.
    fn written_relation(&mut self) -> Result<(Option<String>, String)> {
        let name = |t: Option<&Token>| matches!(t, Some(Token::Word(_) | Token::Quoted(_)));
        let dot = |t: Option<&Token>| matches!(t, Some(Token::Op(o)) if *o == ".");
        let whole = name(self.peek())
            && dot(self.peek_at(1))
            && name(self.peek_at(2))
            && dot(self.peek_at(3));
        let database = if whole {
            let d = self.ident()?;
            self.expect_op(".")?;
            Some(d)
        } else {
            None
        };
        Ok((database, self.relation()?))
    }

    /// The name of what a statement makes: `name` or `schema.name`.
    fn new_relation(&mut self) -> Result<String> {
        self.relation_as(Names::New)
    }

    fn relation_as(&mut self, names: Names) -> Result<String> {
        let at = self.pos;
        let first = self.ident()?;
        if !self.eat_op(".") {
            self.note(at, names);
            return Ok(first);
        }
        let name = self.ident()?;
        if self.peek_op(".") && matches!(self.peek_at(1), Some(Token::Word(_) | Token::Quoted(_))) {
            return Err(elsewhere("a table named with its database here"));
        }
        match first.as_str() {
            "pg_catalog" | "information_schema" | "nc_catalog" => {
                Err(Error::insufficient_privilege(format!(
                    "permission denied: \"{first}.{name}\" is a system catalog"
                )))
            }
            _ => Ok(qualified(&first, &name)),
        }
    }

    /// The table a column's `schema.table` names, for
    /// [`crate::schemas::column_of`].
    fn table_of(&self, schema: &str, table: String) -> String {
        if self.stored {
            table
        } else {
            format!("{schema}{}{table}", crate::schemas::SEPARATOR)
        }
    }

    /// `table.column` or `schema.table.column`.
    fn relation_column(&mut self) -> Result<(String, String)> {
        let at = self.pos;
        let mut parts = vec![self.ident()?];
        while self.eat_op(".") {
            parts.push(self.ident()?);
        }
        match parts.as_slice() {
            [t, c] => {
                self.note(at, Names::Relation);
                Ok((t.clone(), c.clone()))
            }
            [s, t, c] => Ok((qualified(s, t), c.clone())),
            _ => Err(self.error("expected table.column")),
        }
    }

    /// A name that goes in the schema of a table named later: as written,
    /// with its own schema if it has one.
    fn own_name(&mut self) -> Result<String> {
        let first = self.ident()?;
        if self.eat_op(".") {
            let name = self.ident()?;
            return Ok(qualified(&first, &name));
        }
        Ok(first)
    }

    /// The names of `table`'s indexes, keys and sequences among its
    /// columns and constraints, in its schema.
    fn beside_table(table: &str, columns: &mut [ColumnSpec], constraints: &mut [TableConstraint]) {
        let fix = |n: &mut Option<String>| {
            if let Some(n) = n {
                *n = beside(table, n);
            }
        };
        for c in columns {
            fix(&mut c.primary_key_name);
            fix(&mut c.unique_name);
            if let Some(Auto::Identity { name, .. }) = &mut c.auto {
                fix(name);
            }
        }
        for c in constraints {
            if let TableConstraint::PrimaryKey(n, _) | TableConstraint::Unique(n, _) = c {
                fix(n);
            }
        }
    }

    fn ident_list(&mut self) -> Result<Vec<String>> {
        self.expect_op("(")?;
        let mut out = vec![self.ident()?];
        while self.eat_op(",") {
            out.push(self.ident()?);
        }
        self.expect_op(")")?;
        Ok(out)
    }

    /// The source text of the tokens consumed by `f`.
    fn text_of<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<(T, String)> {
        let start = self.offset();
        let v = f(self)?;
        let end = self.offset();
        // The lexer's spaces are ASCII's (as PostgreSQL's): another space
        // (U+2006, say) is part of an identifier, and stays.
        let text = self.sql[start..end].trim_matches(|c: char| c.is_ascii_whitespace());
        Ok((v, text.to_string()))
    }

    // ------------------------------------------------------------ statements

    /// `COPY t [(columns)] FROM STDIN [[WITH] (option [value], …)]`, or
    /// the older `[WITH] [CSV] [HEADER] [DELIMITER [AS] 'c'] [NULL [AS]
    /// 'n'] [QUOTE [AS] 'q'] [ESCAPE [AS] 'e']`.
    fn copy(&mut self) -> Result<Statement> {
        self.pos += 1;
        if self.eat_op("(") {
            let query = self.query()?;
            self.expect_op(")")?;
            self.expect_kw("to")?;
            return self.copy_to(CopySource::Query(Box::new(query)));
        }
        let (database, table) = self.written_relation()?;
        let columns = if self.peek_op("(") {
            Some(self.ident_list()?)
        } else {
            None
        };
        if self.eat_kw("to") {
            if database.is_some() {
                return Err(elsewhere("COPY … TO of a table of another database")
                    .with_hint("COPY (SELECT … FROM database.schema.table) TO STDOUT."));
            }
            return self.copy_to(CopySource::Table { table, columns });
        }
        self.expect_kw("from")?;
        if !self.eat_kw("stdin") {
            return Err(Error::feature(
                "COPY FROM supports STDIN: the client sends the data",
            ));
        }
        let options = self.copy_options()?;
        in_database(
            database,
            Statement::Copy {
                table,
                columns,
                options,
            },
        )
    }

    /// After `COPY … TO`.
    fn copy_to(&mut self, source: CopySource) -> Result<Statement> {
        if !self.eat_kw("stdout") {
            return Err(Error::feature(
                "COPY TO supports STDOUT: the client receives the data",
            ));
        }
        let options = self.copy_options()?;
        Ok(Statement::CopyTo { source, options })
    }

    /// `COPY`'s options, new (`[WITH] (FORMAT csv, …)`) or old (`[WITH]
    /// CSV HEADER …`).
    fn copy_options(&mut self) -> Result<CopyOptions> {
        let mut options = crate::ast::CopyOptions::default();
        let (mut delimiter, mut null) = (None, None);
        let byte = |p: &mut Self, what: &str| -> Result<u8> {
            let s = p.string()?;
            match s.as_bytes() {
                [b] if b.is_ascii() => Ok(*b),
                _ => Err(Error::feature(format!(
                    "COPY {what} must be a single one-byte character"
                ))),
            }
        };
        let with = self.eat_kw("with");
        if self.eat_op("(") {
            loop {
                // An option's name may be a reserved word (`NULL`).
                let name = match self.peek() {
                    Some(Token::Word(w)) if w == "null" => {
                        self.pos += 1;
                        "null".to_string()
                    }
                    _ => self.ident()?,
                };
                match name.as_str() {
                    "format" => {
                        let f = self.ident()?;
                        options.csv = match f.as_str() {
                            "csv" => true,
                            "text" => false,
                            _ => {
                                return Err(Error::feature(format!(
                                    "COPY format \"{f}\" not recognized (text, csv)"
                                )));
                            }
                        };
                    }
                    "header" => {
                        options.header = !(self.eat_kw("false") || self.eat_kw("off"));
                        let _ = self.eat_kw("true") || self.eat_kw("on");
                    }
                    "delimiter" => delimiter = Some(byte(self, "delimiter")?),
                    "null" => null = Some(self.string()?),
                    "quote" => options.quote = byte(self, "quote")?,
                    "escape" => options.escape = byte(self, "escape")?,
                    _ => {
                        return Err(Error::feature(format!(
                            "COPY option \"{name}\" not recognized"
                        )));
                    }
                }
                if !self.eat_op(",") {
                    break;
                }
            }
            self.expect_op(")")?;
        } else {
            let _ = with;
            loop {
                if self.eat_kw("csv") {
                    options.csv = true;
                } else if self.eat_kw("header") {
                    options.header = true;
                } else if self.eat_kw("delimiter") {
                    self.eat_kw("as");
                    delimiter = Some(byte(self, "delimiter")?);
                } else if self.eat_kw("null") {
                    self.eat_kw("as");
                    null = Some(self.string()?);
                } else if self.eat_kw("quote") {
                    self.eat_kw("as");
                    options.quote = byte(self, "quote")?;
                } else if self.eat_kw("escape") {
                    self.eat_kw("as");
                    options.escape = byte(self, "escape")?;
                } else {
                    break;
                }
            }
        }
        if options.csv {
            options.delimiter = b',';
            options.null = String::new();
        }
        if let Some(d) = delimiter {
            options.delimiter = d;
        }
        if let Some(n) = null {
            options.null = n;
        }
        Ok(options)
    }

    /// A statement of the input: `SELECT … INTO` only where it makes the
    /// statement a `CREATE TABLE AS` (not in `CREATE TABLE … AS` or
    /// `INSERT … SELECT`, say).
    fn top_statement(&mut self) -> Result<Statement> {
        let s = self.statement()?;
        if self.into.take().is_some() {
            return Err(Error::syntax(
                "SELECT … INTO is not allowed here: only a statement of its own makes a table",
            ));
        }
        Ok(s)
    }

    /// `SYNC …` after its keyword (PLAN.md §M16.7).
    fn sync(&mut self) -> Result<Statement> {
        use crate::ast::Sync;
        let s = if self.eat_kw("shape") {
            let name = self.ident()?;
            self.expect_kw("as")?;
            let (_, query) = self.text_of(|p| p.query())?;
            Sync::Shape { name, query }
        } else if self.eat_kw("drop") {
            self.expect_kw("shape")?;
            Sync::DropShape(self.ident()?)
        } else if self.eat_kw("request") {
            let wait = if self.eat_kw("wait") {
                Some(self.wait_ms()?)
            } else {
                None
            };
            Sync::Request(wait)
        } else if self.eat_kw("apply") {
            Sync::Apply(self.sync_arg()?)
        } else {
            Sync::Exchange(self.sync_arg()?)
        };
        Ok(Statement::Sync(s))
    }

    /// A `SYNC` statement's argument: a string or `$n`.
    fn sync_arg(&mut self) -> Result<crate::ast::SyncArg> {
        match self.peek().cloned() {
            Some(Token::Str(s)) => {
                self.pos += 1;
                Ok(crate::ast::SyncArg::Text(s))
            }
            Some(Token::Param(n)) => {
                self.pos += 1;
                Ok(crate::ast::SyncArg::Param(self.param(n)?))
            }
            _ => Err(self.error("SYNC takes its request as a string or $n")),
        }
    }

    /// `WAIT`'s milliseconds: a number or `$n`.
    fn wait_ms(&mut self) -> Result<crate::ast::Wait> {
        Ok(match self.peek().cloned() {
            Some(Token::Number(n)) => {
                self.pos += 1;
                crate::ast::Wait::Ms(
                    n.parse()
                        .map_err(|_| self.error("WAIT takes milliseconds: a whole number"))?,
                )
            }
            Some(Token::Param(n)) => {
                self.pos += 1;
                crate::ast::Wait::Param(self.param(n)?)
            }
            _ => return Err(self.error("WAIT takes milliseconds: a number or $n")),
        })
    }

    fn statement(&mut self) -> Result<Statement> {
        let Some(Token::Word(w)) = self.peek() else {
            if self.peek_op("(") {
                return self.query_statement();
            }
            return Err(self.error("expected a statement"));
        };
        match w.as_str() {
            "select" | "values" => self.query_statement(),
            "with" => self.with_statement(),
            "summarize" => {
                self.pos += 1;
                let query = self.peek_op("(")
                    || ["select", "values", "with", "table"]
                        .iter()
                        .any(|k| self.peek_kw(k));
                let source = if query {
                    self.text_of(|p| p.query())?.1
                } else {
                    let (_, name) = self.text_of(|p| p.relation())?;
                    format!("SELECT * FROM {name}")
                };
                Ok(Statement::Summarize(source))
            }
            "describe" => {
                self.pos += 1;
                Ok(Statement::Describe(Box::new(self.statement()?)))
            }
            "remember" => self.remember(),
            "run" => {
                self.pos += 1;
                self.expect_kw("schedule")?;
                Ok(schedule(Schedules::Run(self.ident()?)))
            }
            "subscribe" => {
                self.pos += 1;
                let name = self.ident()?;
                self.expect_kw("as")?;
                let query = Box::new(self.query()?);
                Ok(Statement::Subscribe { name, query })
            }
            "changes" => {
                self.pos += 1;
                let name = self.ident()?;
                let wait = self.wait()?;
                Ok(Statement::Changes { name, wait })
            }
            "sync" => {
                self.pos += 1;
                self.sync()
            }
            "unsubscribe" => {
                self.pos += 1;
                if self.eat_kw("all") {
                    Ok(Statement::Unsubscribe(None))
                } else {
                    Ok(Statement::Unsubscribe(Some(self.ident()?)))
                }
            }
            "take" => {
                self.pos += 1;
                let mut columns = Vec::new();
                if !self.eat_op("*") && !self.peek_kw("from") {
                    columns = self.name_list()?;
                }
                self.expect_kw("from")?;
                let queue = self.relation()?;
                let mut limit = None;
                let mut lease = None;
                loop {
                    if limit.is_none() && self.eat_kw("limit") {
                        limit = Some(self.text_of(|p| p.expr())?.1);
                    } else if lease.is_none() && self.eat_kw("lease") {
                        lease = Some(self.text_of(|p| p.expr())?.1);
                    } else {
                        break;
                    }
                }
                Ok(Statement::Take {
                    columns,
                    queue,
                    limit,
                    lease,
                })
            }
            "finish" | "fail" if self.peek_at(1).is_some_and(|t| t.is("task")) => {
                let fail = self.peek_kw("fail");
                self.pos += 2;
                let id = self.text_of(|p| p.expr())?.1;
                self.expect_kw("of")?;
                let queue = self.relation()?;
                self.expect_kw("attempt")?;
                let attempt = self.text_of(|p| p.expr())?.1;
                let mut error = None;
                let mut retry_after = None;
                if fail {
                    loop {
                        if error.is_none() && self.eat_kw("error") {
                            error = Some(self.text_of(|p| p.expr())?.1);
                        } else if retry_after.is_none() && self.eat_kws(&["retry", "after"]) {
                            retry_after = Some(self.text_of(|p| p.expr())?.1);
                        } else {
                            break;
                        }
                    }
                }
                Ok(Statement::EndTask {
                    fail,
                    queue,
                    id,
                    attempt,
                    error,
                    retry_after,
                })
            }
            "consume" => {
                self.pos += 1;
                let mut columns = Vec::new();
                if !self.eat_op("*") && !self.peek_kw("from") {
                    columns = self.name_list()?;
                }
                self.expect_kw("from")?;
                let stream = self.relation()?;
                self.expect_kw("group")?;
                let group = self.ident()?;
                let limit = if self.eat_kw("limit") {
                    Some(self.expr()?)
                } else {
                    None
                };
                Ok(Statement::Consume {
                    columns,
                    stream,
                    group,
                    limit,
                })
            }
            "record" => {
                self.pos += 1;
                self.expect_kw("migration")?;
                let version = self.migration_version()?;
                self.expect_kw("name")?;
                let name = self.string()?;
                self.expect_kw("checksum")?;
                let checksum = self.string()?;
                Ok(Statement::RecordMigration {
                    version,
                    name,
                    checksum,
                })
            }
            "forget" => {
                self.pos += 1;
                if self.eat_kw("migration") {
                    return Ok(Statement::ForgetMigration {
                        version: self.migration_version()?,
                    });
                }
                self.expect_kw("subject")?;
                Ok(Statement::Forget {
                    subject: self.expr()?,
                })
            }
            "create" => self.create(),
            "import" => self.import_foreign_schema(),
            "attach" => {
                self.pos += 1;
                let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
                self.expect_kw("server")?;
                let server = self.ident()?;
                self.expect_kw("as")?;
                let name = self.ident()?;
                let options = self.foreign_options()?;
                Ok(Statement::Attach {
                    server,
                    name,
                    options,
                    if_not_exists,
                })
            }
            "detach" => {
                self.pos += 1;
                let if_exists = self.eat_kws(&["if", "exists"]);
                let name = self.ident()?;
                Ok(Statement::Detach { name, if_exists })
            }
            "refresh" => {
                self.pos += 1;
                self.expect_kw("materialized")?;
                self.expect_kw("view")?;
                // Our refresh never blocks reads: CONCURRENTLY is the way.
                self.eat_kw("concurrently");
                let name = self.relation()?;
                if self.eat_kw("with") {
                    if self.eat_kw("no") {
                        return Err(Error::feature(
                            "REFRESH MATERIALIZED VIEW … WITH NO DATA: drop its rows with DROP",
                        ));
                    }
                    self.expect_kw("data")?;
                }
                Ok(Statement::RefreshMaterializedView { name })
            }
            "drop" => self.drop(),
            "call" => {
                self.pos += 1;
                let name = self.relation_as(Names::Routine)?;
                self.expect_op("(")?;
                let mut args = Vec::new();
                if !self.eat_op(")") {
                    args = self.arguments()?;
                    self.expect_op(")")?;
                }
                Ok(Statement::Call { name, args })
            }
            "do" => {
                self.pos += 1;
                let (mut language, mut body) = (None, None);
                while !self.at_end() && !self.peek_op(";") {
                    let twice = if self.eat_kw("language") {
                        let name = match self.peek() {
                            Some(Token::Str(_)) => self.string()?.to_ascii_lowercase(),
                            _ => self.ident()?,
                        };
                        language.replace(name).is_some()
                    } else {
                        body.replace(self.string()?).is_some()
                    };
                    if twice {
                        return Err(Error::syntax("conflicting or redundant options"));
                    }
                }
                Ok(Statement::Do {
                    language: language.unwrap_or_else(|| "plpgsql".into()),
                    body: body.ok_or_else(|| Error::syntax("no inline code specified"))?,
                })
            }
            "alter" => self.alter(),
            "insert" => self.insert(),
            "update" => self.update(),
            "delete" => self.delete(),
            "merge" => self.merge(),
            "truncate" => self.truncate(),
            "begin" | "start" => {
                self.pos += 1;
                if !self.eat_kw("transaction") {
                    self.eat_kw("work");
                }
                Ok(Statement::Begin(self.txn_mode()?))
            }
            "commit" | "end" => {
                self.pos += 1;
                let _ = self.eat_kw("transaction") || self.eat_kw("work");
                Ok(Statement::Commit)
            }
            "rollback" | "abort" => {
                let abort = w == "abort";
                self.pos += 1;
                let _ = self.eat_kw("transaction") || self.eat_kw("work");
                if !abort && self.eat_kw("to") {
                    self.eat_kw("savepoint");
                    return Ok(Statement::RollbackTo(self.ident()?));
                }
                Ok(Statement::Rollback)
            }
            "savepoint" => {
                self.pos += 1;
                Ok(Statement::Savepoint(self.ident()?))
            }
            "release" => {
                self.pos += 1;
                self.eat_kw("savepoint");
                Ok(Statement::Release(self.ident()?))
            }
            "set" => self.set(),
            "grant" => self.grant(),
            "revoke" => self.revoke(),
            "discard" => {
                self.pos += 1;
                if self.eat_kw("all") {
                    return Ok(Statement::DiscardAll);
                }
                Err(Error::feature(
                    "only DISCARD ALL: the session's settings, role, live queries, presented keys and sequence values together",
                ))
            }
            "reset" if matches!(self.peek_at(1), Some(Token::Word(w)) if w == "role") => {
                self.pos += 2;
                Ok(Statement::SetRole(None))
            }
            "reset" => self.reset(),
            "show" => {
                self.pos += 1;
                if self.eat_kws(&["transaction", "isolation", "level"]) {
                    return Ok(Statement::Show("transaction_isolation".into()));
                }
                Ok(Statement::Show(self.ident()?))
            }
            "copy" => self.copy(),
            "comment" => {
                self.pos += 1;
                self.expect_kw("on")?;
                if self.eat_kw("view") {
                    let name = self.relation()?;
                    self.expect_kw("is")?;
                    let text = if self.eat_kw("null") {
                        None
                    } else {
                        Some(self.string()?)
                    };
                    return Ok(Statement::CommentView { name, text });
                }
                if self.eat_kw("schedule") {
                    let name = self.ident()?;
                    self.expect_kw("is")?;
                    let text = match self.eat_kw("null") {
                        true => None,
                        false => Some(self.string()?),
                    };
                    return Ok(schedule(Schedules::Comment(name, text)));
                }
                if self.eat_kw("database") {
                    let name = self.ident()?;
                    self.expect_kw("is")?;
                    let text = match self.eat_kw("null") {
                        true => None,
                        false => Some(self.string()?),
                    };
                    return Ok(Statement::Database(Databases::Comment(name, text)));
                }
                let event = self.eat_kws(&["event", "trigger"]);
                if event || self.eat_kw("trigger") {
                    let name = self.ident()?;
                    let table = match event {
                        true => None,
                        false => {
                            self.expect_kw("on")?;
                            Some(self.relation()?)
                        }
                    };
                    self.expect_kw("is")?;
                    let text = match self.eat_kw("null") {
                        true => None,
                        false => Some(self.string()?),
                    };
                    return Ok(Statement::Trigger(match table {
                        Some(table) => Triggers::Comment { table, name, text },
                        None => Triggers::AlterEvent(
                            name,
                            crate::triggers::events::Change::Comment(text),
                        ),
                    }));
                }
                if let Some(kind) = self.routine_word() {
                    let routine = self.routine_named(kind)?;
                    self.expect_kw("is")?;
                    let text = match self.eat_kw("null") {
                        true => None,
                        false => Some(self.string()?),
                    };
                    return Ok(Statement::CommentRoutine { routine, text });
                }
                if self.eat_kw("domain") || self.eat_kw("type") {
                    let name = self.relation_as(Names::Type)?;
                    self.expect_kw("is")?;
                    let text = if self.eat_kw("null") {
                        None
                    } else {
                        Some(self.string()?)
                    };
                    return Ok(Statement::CommentType { name, text });
                }
                let (table, column) = if self.eat_kw("table") {
                    (self.relation()?, None)
                } else if self.eat_kw("column") {
                    let (table, column) = self.relation_column()?;
                    (table, Some(column))
                } else {
                    return Err(Error::feature(
                        "COMMENT ON supports TABLE, VIEW, COLUMN, DOMAIN and TYPE",
                    ));
                };
                self.expect_kw("is")?;
                let text = if self.eat_kw("null") {
                    None
                } else {
                    Some(self.string()?)
                };
                Ok(Statement::Comment {
                    table,
                    column,
                    text,
                })
            }
            "prepare" => {
                self.pos += 1;
                let name = self.ident()?;
                let mut types = Vec::new();
                if self.eat_op("(") {
                    loop {
                        types.push(self.data_type()?.0);
                        if !self.eat_op(",") {
                            break;
                        }
                    }
                    self.expect_op(")")?;
                }
                self.expect_kw("as")?;
                let (statement, text) = self.text_of(|p| p.statement())?;
                if !crate::prepared::may(&statement) {
                    return Err(Error::syntax(
                        "PREPARE takes a SELECT, INSERT, UPDATE, DELETE, MERGE or VALUES",
                    ));
                }
                Ok(Statement::Prepare {
                    name,
                    types,
                    statement: Box::new(statement),
                    text,
                })
            }
            "execute" => {
                self.pos += 1;
                let name = self.ident()?;
                let (mut args, mut text) = (Vec::new(), String::new());
                if self.eat_op("(") {
                    (args, text) = self.text_of(|p| {
                        let mut args = vec![p.expr()?];
                        while p.eat_op(",") {
                            args.push(p.expr()?);
                        }
                        Ok(args)
                    })?;
                    self.expect_op(")")?;
                }
                Ok(Statement::Execute { name, args, text })
            }
            "listen" => {
                self.pos += 1;
                Ok(Statement::Listen(self.ident()?))
            }
            "unlisten" => {
                self.pos += 1;
                Ok(Statement::Unlisten(match self.eat_op("*") {
                    true => None,
                    false => Some(self.ident()?),
                }))
            }
            "notify" => {
                self.pos += 1;
                let channel = self.ident()?;
                let payload = match self.eat_op(",") {
                    true => self.string()?,
                    false => String::new(),
                };
                Ok(Statement::Notify { channel, payload })
            }
            "notifications" => {
                self.pos += 1;
                Ok(Statement::Notifications(self.wait()?))
            }
            "deallocate" => {
                self.pos += 1;
                self.eat_kw("prepare");
                let name = match self.eat_kw("all") {
                    true => None,
                    false => Some(self.ident()?),
                };
                Ok(Statement::Deallocate(name))
            }
            "explain" => {
                self.pos += 1;
                let options = self.explain_options()?;
                Ok(Statement::Explain(Box::new(self.statement()?), options))
            }
            "backup" => {
                self.pos += 1;
                let full = self.eat_kw("full");
                self.expect_kw("to")?;
                let to = self.string()?;
                let keep = if self.eat_kw("keep") {
                    match self.next() {
                        Some(Token::Number(n)) => match n.parse::<u64>() {
                            Ok(n) if n > 0 => Some(n),
                            _ => return Err(Error::syntax("KEEP takes a whole number above 0")),
                        },
                        _ => return Err(Error::syntax("KEEP takes a whole number above 0")),
                    }
                } else {
                    None
                };
                Ok(Statement::Backup { to, full, keep })
            }
            "vacuum" => {
                self.pos += 1;
                // PostgreSQL's forms: `VACUUM (option [value], …) tables`
                // and `VACUUM [FULL] [FREEZE] [VERBOSE] [ANALYZE] tables`,
                // each table perhaps with its columns.  The whole database
                // is vacuumed either way; ANALYZE then analyzes the tables.
                let mut analyze = false;
                if self.peek_op("(") {
                    self.pos += 1;
                    while !self.at_end() && !self.peek_op(")") {
                        let on = self.peek_kw("analyze");
                        self.pos += 1;
                        if on {
                            analyze = !(self.peek_kws(&["false"])
                                || self.peek_kws(&["off"])
                                || matches!(self.peek_at(0), Some(Token::Number(n)) if n == "0"));
                        }
                    }
                    self.expect_op(")")?;
                }
                for kw in ["full", "freeze", "verbose", "analyze", "verbose"] {
                    if self.peek_kw(kw) {
                        self.pos += 1;
                        analyze |= kw == "analyze";
                    }
                }
                let mut tables = Vec::new();
                while !self.at_end() && !self.peek_op(";") {
                    tables.push(self.relation()?);
                    if self.peek_op("(") {
                        // Its columns: the table is analyzed whole.
                        while !self.at_end() && !self.peek_op(")") {
                            self.pos += 1;
                        }
                        self.expect_op(")")?;
                    }
                    if !self.peek_op(",") {
                        break;
                    }
                    self.pos += 1;
                }
                Ok(Statement::Vacuum { analyze, tables })
            }
            "checkpoint" => {
                self.pos += 1;
                Ok(Statement::Checkpoint)
            }
            "rotate" => {
                self.pos += 1;
                self.expect_kw("key")?;
                let purpose = self.ident()?;
                Ok(Statement::RotateKey { purpose })
            }
            "analyze" => {
                self.pos += 1;
                // `ANALYZE QUERY <statement>` (a table named `query` stays
                // a table).
                if self.peek_kw("query")
                    && matches!(self.peek_at(1), Some(Token::Word(w))
                        if ["select", "with", "values", "table", "update", "delete", "insert", "merge"]
                            .contains(&w.as_str()))
                {
                    self.pos += 1;
                    return Ok(Statement::Lint(Box::new(self.statement()?)));
                }
                let table = if self.at_end() || self.peek_op(";") {
                    None
                } else {
                    Some(self.relation()?)
                };
                Ok(Statement::Analyze(table))
            }
            _ => Err(self.error("expected a statement")),
        }
    }

    /// `ANALYZE`, or `( option [value], … )` with `ANALYZE` and `TIMING`
    /// (booleans: `true`, `false`, `on`, `off`, `1`, `0`; none is true).
    fn explain_options(&mut self) -> Result<ExplainOptions> {
        let mut o = ExplainOptions::default();
        if self.eat_kw("analyze") {
            o.analyze = true;
            return Ok(o);
        }
        let options = self.peek_op("(")
            && matches!(self.peek_at(1), Some(Token::Word(w)) if EXPLAIN_OPTIONS.contains(&w.as_str()));
        if !options {
            return Ok(o);
        }
        self.pos += 1;
        loop {
            let name = self.ident()?;
            let value = match self.peek() {
                Some(Token::Word(w)) if ["true", "on"].contains(&w.as_str()) => Some(true),
                Some(Token::Word(w)) if ["false", "off"].contains(&w.as_str()) => Some(false),
                Some(Token::Number(n)) if n == "1" => Some(true),
                Some(Token::Number(n)) if n == "0" => Some(false),
                _ => None,
            };
            if value.is_some() {
                self.pos += 1;
            }
            let value = value.unwrap_or(true);
            match name.as_str() {
                "analyze" => o.analyze = value,
                "timing" => o.timing = value,
                other => {
                    return Err(Error::feature(format!(
                        "EXPLAIN option {} is not supported",
                        other.to_uppercase()
                    )));
                }
            }
            if !self.eat_op(",") {
                break;
            }
        }
        self.expect_op(")")?;
        Ok(o)
    }

    /// After `AS OF`: `TIMESTAMP expr`, `SYSTEM TIME expr` or `COMMIT
    /// expr`.
    fn as_of(&mut self) -> Result<AsOf> {
        if self.eat_kw("timestamp") || self.eat_kws(&["system", "time"]) {
            Ok(AsOf::Time(self.expr()?))
        } else if self.eat_kw("commit") {
            Ok(AsOf::Commit(self.expr()?))
        } else {
            Err(self.error("expected TIMESTAMP, SYSTEM TIME or COMMIT after AS OF"))
        }
    }

    fn txn_mode(&mut self) -> Result<TxnMode> {
        let mut mode = TxnMode::default();
        loop {
            if self.eat_kws(&["isolation", "level"]) {
                mode.isolation = Some(if self.eat_kw("serializable") {
                    IsolationLevel::Serializable
                } else if self.eat_kws(&["repeatable", "read"])
                    || self.eat_kws(&["read", "committed"])
                    || self.eat_kws(&["read", "uncommitted"])
                    || self.eat_kw("snapshot")
                {
                    IsolationLevel::Snapshot
                } else {
                    return Err(self.error("expected an isolation level"));
                });
            } else if self.eat_kws(&["read", "only"]) {
                mode.read_only = Some(true);
            } else if self.eat_kws(&["read", "write"]) {
                mode.read_only = Some(false);
            } else if self.eat_kws(&["as", "of"]) {
                mode.as_of = Some(self.as_of()?);
            } else {
                return Ok(mode);
            }
            self.eat_op(",");
        }
    }

    fn set(&mut self) -> Result<Statement> {
        self.expect_kw("set")?;
        if self.eat_kw("transaction") {
            return Ok(Statement::SetTransaction(self.txn_mode()?));
        }
        if self.eat_kws(&["session", "characteristics", "as", "transaction"]) {
            let mode = self.txn_mode()?;
            if mode.as_of.is_some() {
                return Err(self.error("a session reads at a past time by SET read_as_of"));
            }
            return Ok(Statement::SetCharacteristics(mode));
        }
        if self.eat_kw("constraints") {
            let names = if self.eat_kw("all") {
                None
            } else {
                let mut names = Vec::new();
                loop {
                    let first = self.ident()?;
                    names.push(if self.eat_op(".") {
                        (Some(first), self.ident()?)
                    } else {
                        (None, first)
                    });
                    if !self.eat_op(",") {
                        break;
                    }
                }
                Some(names)
            };
            let deferred = self.eat_kw("deferred");
            if !deferred && !self.eat_kw("immediate") {
                return Err(self.error("expected DEFERRED or IMMEDIATE"));
            }
            return Ok(Statement::SetConstraints { names, deferred });
        }
        let local = !self.eat_kw("session") && self.eat_kw("local");
        if self.eat_kw("role") {
            let _ = self.eat_op("=") || self.eat_kw("to");
            let role = match self.next() {
                Some(Token::Word(w)) if w == "none" => None,
                Some(Token::Word(w) | Token::Quoted(w) | Token::Str(w)) => Some(w),
                _ => return Err(self.error("expected a role")),
            };
            return Ok(Statement::SetRole(role));
        }
        // SET TIME ZONE 'name' | LOCAL | DEFAULT | INTERVAL '…' [HOUR TO
        // MINUTE] | hours east (a number): the TimeZone setting; a number
        // or interval kept as PostgreSQL shows it (`<+05:30>-05:30`).
        if self.peek_kw("time") && self.peek_kw_at(1, "zone") {
            self.pos += 2;
            let negative = self.eat_op("-");
            let value = match self.next() {
                Some(Token::Str(s)) => s,
                Some(Token::Word(w)) if w == "local" || w == "default" => w,
                Some(Token::Word(w)) if w == "interval" => {
                    let Some(Token::Str(s)) = self.next() else {
                        return Err(self.error("expected the interval's text"));
                    };
                    if self.eat_kw("hour") {
                        self.expect_kw("to")?;
                        self.expect_kw("minute")?;
                    }
                    let iv = crate::datetime::parse_interval(&s)?;
                    if iv.months != 0 || iv.days != 0 {
                        return Err(Error::invalid_parameter(format!(
                            "invalid interval value for time zone: \"{s}\""
                        )));
                    }
                    let east = iv.micros / 1_000_000 * if negative { -1 } else { 1 };
                    east_zone(east)
                }
                Some(Token::Number(n)) => {
                    let hours: f64 = n.parse().map_err(|_| self.error("expected hours"))?;
                    let east = (hours * 3600.0).round() as i64 * if negative { -1 } else { 1 };
                    east_zone(east)
                }
                _ => return Err(self.error("expected a time zone")),
            };
            return Ok(Statement::Set {
                name: "timezone".into(),
                value,
            });
        }
        // A dotted name (`nucleus.tenant`): a custom setting.
        let mut name = self.ident()?;
        while self.eat_op(".") {
            name.push('.');
            name.push_str(&self.ident()?);
        }
        if !self.eat_op("=") {
            self.expect_kw("to")?;
        }
        if name == crate::schemas::SEARCH_PATH {
            return self.set_search_path(local);
        }
        let mut words = Vec::new();
        while !self.at_end() && !self.peek_op(";") {
            words.push(match self.next() {
                Some(Token::Word(w) | Token::Quoted(w) | Token::Str(w) | Token::Number(w)) => w,
                Some(Token::Op(",")) => ",".into(),
                Some(Token::Op("-")) => "-".into(),
                _ => return Err(self.error("unexpected SET value")),
            });
        }
        Ok(Statement::Set {
            name,
            value: words.join(" "),
        })
    }

    /// `SET name = value | RESET name | RESET ALL` of `ALTER ROLE`.
    fn role_setting(
        &mut self,
        role: Option<String>,
        database: Option<String>,
    ) -> Result<Statement> {
        let said = if self.peek_kw("set") {
            self.set()?
        } else if self.peek_kw("reset") {
            self.reset()?
        } else {
            return Err(self.error("expected SET or RESET"));
        };
        let (name, value) = match said {
            Statement::Set { name, value } if value.eq_ignore_ascii_case("default") => {
                (Some(name), None)
            }
            Statement::Set { name, value } => (Some(name), Some(value)),
            Statement::SetPath { path, local: false } => {
                (Some(crate::schemas::SEARCH_PATH.into()), path)
            }
            Statement::Reset(name) => (name, None),
            _ => return Err(self.error("expected a setting of the session")),
        };
        Ok(Statement::AlterRoleSet(crate::role_settings::Change {
            role,
            database,
            name,
            value,
        }))
    }

    /// `RESET name | ALL`.
    fn reset(&mut self) -> Result<Statement> {
        self.expect_kw("reset")?;
        if self.eat_kw("all") {
            return Ok(Statement::Reset(None));
        }
        let mut name = self.ident()?;
        while self.eat_op(".") {
            name.push('.');
            name.push_str(&self.ident()?);
        }
        if name == crate::schemas::SEARCH_PATH {
            return Ok(Statement::SetPath {
                path: None,
                local: false,
            });
        }
        Ok(Statement::Reset(Some(name)))
    }

    /// After `SET search_path =`: names, each an identifier or a string
    /// that is one name (as PostgreSQL's), or `DEFAULT`.
    fn set_search_path(&mut self, local: bool) -> Result<Statement> {
        if self.eat_kw("default") {
            return Ok(Statement::SetPath { path: None, local });
        }
        let mut names = Vec::new();
        loop {
            names.push(match self.next() {
                Some(Token::Word(w) | Token::Quoted(w) | Token::Str(w)) => w,
                _ => return Err(self.error("expected a schema")),
            });
            if !self.eat_op(",") {
                break;
            }
        }
        // (`SET search_path = ''`: nothing is searched.)
        names.retain(|n| !n.is_empty());
        Ok(Statement::SetPath {
            path: Some(crate::schemas::path_text(&names)),
            local,
        })
    }

    /// `[OPTIONS (name 'value', …)]` (SQL/MED's form), or `[WITH (name =
    /// value, …)]` (nucleus's).
    fn foreign_options(&mut self) -> Result<Vec<(String, String)>> {
        if self.peek_kw("with") {
            return self.table_options();
        }
        if !self.eat_kw("options") {
            return Ok(Vec::new());
        }
        self.expect_op("(")?;
        let mut out = Vec::new();
        if !self.eat_op(")") {
            loop {
                let k = self.ident()?;
                let v = self.string_literal()?;
                out.push((k, v));
                if !self.eat_op(",") {
                    break;
                }
            }
            self.expect_op(")")?;
        }
        Ok(out)
    }

    /// `(ADD name 'value' | SET name 'value' | DROP name, …)`.
    fn option_changes(&mut self) -> Result<Vec<crate::foreign::OptionChange>> {
        use crate::foreign::OptionChange;
        self.expect_op("(")?;
        let mut out = Vec::new();
        loop {
            let change = if self.eat_kw("set") {
                let k = self.ident()?;
                OptionChange::Set(k, self.string_literal()?)
            } else if self.eat_kw("drop") {
                OptionChange::Drop(self.ident()?)
            } else {
                self.eat_kw("add");
                let k = self.ident()?;
                OptionChange::Add(k, self.string_literal()?)
            };
            out.push(change);
            if !self.eat_op(",") {
                break;
            }
        }
        self.expect_op(")")?;
        Ok(out)
    }

    /// A user mapping's role: a name, `PUBLIC`, `CURRENT_USER`, `USER`.
    fn mapping_role(&mut self) -> Result<String> {
        for kw in [
            "public",
            "current_user",
            "current_role",
            "session_user",
            "user",
        ] {
            if self.eat_kw(kw) {
                return Ok(kw.to_string());
            }
        }
        self.ident()
    }

    /// `IMPORT FOREIGN SCHEMA remote [LIMIT TO (…) | EXCEPT (…)] FROM
    /// SERVER s INTO local [OPTIONS (…)]`.
    fn import_foreign_schema(&mut self) -> Result<Statement> {
        self.expect_kw("import")?;
        self.expect_kws(&["foreign", "schema"])?;
        let remote = self.ident()?;
        let names = |p: &mut Self| -> Result<Vec<String>> {
            p.expect_op("(")?;
            let mut v = vec![p.ident()?];
            while p.eat_op(",") {
                v.push(p.ident()?);
            }
            p.expect_op(")")?;
            Ok(v)
        };
        let filter = if self.eat_kws(&["limit", "to"]) {
            crate::foreign::ImportFilter::LimitTo(names(self)?)
        } else if self.eat_kw("except") {
            crate::foreign::ImportFilter::Except(names(self)?)
        } else {
            crate::foreign::ImportFilter::All
        };
        self.expect_kws(&["from", "server"])?;
        let server = self.ident()?;
        self.expect_kw("into")?;
        let into = self.ident()?;
        let options = self.foreign_options()?;
        Ok(Statement::ImportForeignSchema {
            remote,
            server,
            filter,
            into,
            options,
        })
    }

    fn create(&mut self) -> Result<Statement> {
        self.expect_kw("create")?;
        if self.eat_kw("schedule") {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = self.ident()?;
            let options = self.schedule_options()?;
            if options.statement.is_none() {
                return Err(self.error("expected AS and the statement to run"));
            }
            return Ok(schedule(Schedules::Create(name, options, if_not_exists)));
        }
        if self.eat_kw("branch") {
            let name = self.ident()?;
            let from = if self.eat_kw("from") {
                Some(self.ident()?)
            } else {
                None
            };
            let as_of = if self.eat_kws(&["as", "of"]) {
                Some(self.as_of()?)
            } else {
                None
            };
            return Ok(Statement::CreateBranch { name, from, as_of });
        }
        if self.eat_kw("database") {
            return self.create_database();
        }
        for replace in [false, true] {
            let words: &[&str] = if replace { &["or", "replace"] } else { &[] };
            let save = self.pos;
            if !self.eat_kws(words) && replace {
                continue;
            }
            let temp = self.eat_kw("temp") || self.eat_kw("temporary");
            let recursive = self.eat_kw("recursive");
            if self.eat_kw("view") {
                if temp {
                    return Err(Error::feature(
                        "CREATE TEMPORARY VIEW: nucleus has no temporary relations; a WITH query serves one statement",
                    ));
                }
                return self.create_view(replace, recursive);
            }
            let constraint = !temp && !recursive && self.eat_kw("constraint");
            if !temp && !recursive && self.eat_kw("trigger") {
                return self.create_trigger(replace, constraint);
            }
            self.pos = save;
        }
        if self.eat_kws(&["event", "trigger"]) {
            return self.create_event_trigger();
        }
        if self.eat_kws(&["materialized", "view"]) {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = self.new_relation()?;
            let columns = if self.peek_op("(") {
                self.ident_list()?
            } else {
                Vec::new()
            };
            let options = self.table_options()?;
            self.expect_kw("as")?;
            let (query, text) = self.text_of(|p| p.query())?;
            let with_data = if self.eat_kw("with") {
                let no = self.eat_kw("no");
                self.expect_kw("data")?;
                !no
            } else {
                true
            };
            return Ok(Statement::CreateMaterializedView {
                name,
                columns,
                query: Box::new(query),
                text,
                options,
                if_not_exists,
                with_data,
            });
        }
        if self.eat_kw("schema") {
            return self.create_schema();
        }
        let unique = self.eat_kw("unique");
        if self.eat_kw("index") {
            let concurrently = self.eat_kw("concurrently");
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = if self.peek_kw("on") {
                None
            } else {
                Some(self.own_name()?)
            };
            self.expect_kw("on")?;
            let table = self.relation()?;
            // [USING method] (column [USING ordering | opclass], …)
            // [PARTITION BY (column, …)] [WITH (option = value, …)]
            let method = if self.eat_kw("using") {
                Some(self.ident()?)
            } else {
                None
            };
            self.expect_op("(")?;
            let mut columns = Vec::new();
            let mut exprs = Vec::new();
            let mut orderings = Vec::new();
            let mut opclasses = Vec::new();
            loop {
                // A column, `(expression)` or a function's call.
                if self.eat_op("(") {
                    let (_, text) = self.text_of(|p| p.expr())?;
                    self.expect_op(")")?;
                    columns.push(String::new());
                    exprs.push(Some(text));
                } else {
                    let save = self.pos;
                    let mut name = self.ident()?;
                    let call = |p: &Self, n| p.peek_at(n) == Some(&Token::Op("("));
                    if call(self, 0) || (self.peek_op(".") && call(self, 2)) {
                        self.pos = save;
                        let (_, text) = self.text_of(|p| p.expr())?;
                        columns.push(String::new());
                        exprs.push(Some(text));
                    } else {
                        // `a.b.c`: a path in a collection's documents
                        // (PLAN.md §M15 D4), made an expression there;
                        // `tags[*]`, `items[*].sku`: each element's (D5).
                        loop {
                            if self.eat_op(".") {
                                name.push('.');
                                name.push_str(&self.ident()?);
                            } else if self.eat_op("[") {
                                self.expect_op("*")?;
                                self.expect_op("]")?;
                                name.push_str("[*]");
                            } else {
                                break;
                            }
                        }
                        columns.push(name);
                        exprs.push(None);
                    }
                }
                orderings.push(if self.eat_kw("using") {
                    Some(self.ident()?)
                } else {
                    None
                });
                opclasses.push(if self.peek_op(",") || self.peek_op(")") {
                    None
                } else {
                    Some(self.ident()?)
                });
                if !self.eat_op(",") {
                    break;
                }
            }
            self.expect_op(")")?;
            let mut partition_by = Vec::new();
            if self.eat_kws(&["partition", "by"]) {
                self.expect_op("(")?;
                loop {
                    partition_by.push(self.ident()?);
                    if !self.eat_op(",") {
                        break;
                    }
                }
                self.expect_op(")")?;
            }
            let options = self.table_options()?;
            let predicate = if self.eat_kw("where") {
                Some(self.text_of(|p| p.expr())?.1)
            } else {
                None
            };
            return Ok(Statement::CreateIndex {
                name: name.map(|n| beside(&table, &n)),
                table,
                columns,
                exprs,
                orderings,
                method,
                opclasses,
                options,
                partition_by,
                predicate,
                unique,
                constraint: false,
                if_not_exists,
                concurrently,
            });
        }
        if unique {
            return Err(self.error("expected INDEX"));
        }
        if self.eat_kws(&["property", "graph"]) {
            return self.create_graph();
        }
        if self.eat_kw("statistics") {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = self.own_name()?;
            // The kinds (ndistinct, dependencies, mcv): ANALYZE gathers
            // what it gathers for every group.
            if self.peek_op("(") {
                for kind in self.ident_list()? {
                    if !matches!(kind.as_str(), "ndistinct" | "dependencies" | "mcv") {
                        return Err(self.error(&format!("unrecognized statistics kind \"{kind}\"")));
                    }
                }
            }
            self.expect_kw("on")?;
            let mut columns = vec![self.ident()?];
            while self.eat_op(",") {
                columns.push(self.ident()?);
            }
            self.expect_kw("from")?;
            let table = self.relation()?;
            return Ok(Statement::CreateStatistics {
                name: beside(&table, &name),
                table,
                columns,
                if_not_exists,
            });
        }
        if self.eat_kw("server") {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = self.ident()?;
            // PostgreSQL's TYPE and VERSION: accepted, not kept.
            if self.eat_kw("type") || self.eat_kw("version") {
                self.string_literal()?;
            }
            if self.eat_kw("version") {
                self.string_literal()?;
            }
            self.expect_kws(&["foreign", "data", "wrapper"])?;
            let wrapper = self.ident()?;
            let options = self.foreign_options()?;
            return Ok(Statement::CreateServer {
                name,
                wrapper,
                options,
                if_not_exists,
            });
        }
        if self.eat_kws(&["user", "mapping"]) {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            self.expect_kw("for")?;
            let role = self.mapping_role()?;
            self.expect_kw("server")?;
            let server = self.ident()?;
            let options = self.foreign_options()?;
            return Ok(Statement::CreateUserMapping {
                role,
                server,
                options,
                if_not_exists,
            });
        }
        if self.eat_kws(&["foreign", "table"]) {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = self.new_relation()?;
            let mut columns = Vec::new();
            if self.eat_op("(") && !self.eat_op(")") {
                loop {
                    let col = self.ident()?;
                    let (ty, m) = self.data_type()?;
                    let mut not_null = false;
                    loop {
                        if self.eat_kws(&["not", "null"]) {
                            not_null = true;
                        } else if self.eat_kw("null") {
                            not_null = false;
                        } else {
                            break;
                        }
                    }
                    columns.push((col, ty, m, not_null));
                    if !self.eat_op(",") {
                        break;
                    }
                }
                self.expect_op(")")?;
            }
            self.expect_kw("server")?;
            let server = self.ident()?;
            let options = self.foreign_options()?;
            return Ok(Statement::CreateForeignTable {
                name,
                columns,
                server,
                options,
                if_not_exists,
            });
        }
        if self.peek_kw("role") || self.peek_kw("user") {
            let user = self.eat_kw("user");
            if !user {
                self.expect_kw("role")?;
            }
            let name = self.ident()?;
            let mut options = if user {
                vec![RoleOption::Login(true)]
            } else {
                Vec::new()
            };
            options.extend(self.role_options()?);
            return Ok(Statement::CreateRole { name, options });
        }
        if self.eat_kw("policy") {
            return self.create_policy();
        }
        if self.eat_kws(&["access", "rule"]) {
            return self.create_access_rule();
        }
        if self.eat_kw("sequence") {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = self.new_relation()?;
            let options = self.sequence_options(false)?;
            return Ok(Statement::CreateSequence {
                name,
                options,
                if_not_exists,
            });
        }
        if self.eat_kw("model") {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = self.ident()?;
            self.expect_kw("using")?;
            let provider = self.ident()?;
            let options = self.table_options()?;
            return Ok(Statement::CreateModel {
                name,
                provider,
                options,
                if_not_exists,
            });
        }
        if self.eat_kw("secret") {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = self.ident()?;
            let given = self.secret_given()?;
            return Ok(Statement::CreateSecret {
                name,
                given,
                if_not_exists,
            });
        }
        if self.eat_kw("token") {
            let name = self.ident()?;
            let (mut role, mut read_only, mut tables, mut valid_until) = (None, false, None, None);
            let mut databases = None;
            let mut budget = crate::tokens::Budgets::default();
            let number = |p: &mut Self| -> Result<u64> {
                match p.next() {
                    Some(Token::Number(n)) => {
                        n.parse().map_err(|_| Error::syntax("a whole number"))
                    }
                    _ => Err(p.error("expected a number")),
                }
            };
            loop {
                if self.eat_kw("for") {
                    role = Some(self.ident()?);
                } else if self.eat_kws(&["read", "only"]) {
                    read_only = true;
                } else if self.eat_kws(&["in", "database"]) {
                    let mut d = vec![self.ident()?];
                    while self.eat_op(",") {
                        d.push(self.ident()?);
                    }
                    databases = Some(d);
                } else if self.eat_kw("on") {
                    self.eat_kw("table");
                    let mut t = vec![self.relation()?];
                    while self.eat_op(",") {
                        t.push(self.relation()?);
                    }
                    tables = Some(t);
                } else if self.eat_kws(&["valid", "until"]) {
                    valid_until = Some(self.string()?);
                } else if self.eat_kw("rows") {
                    budget.rows = Some(number(self)?);
                } else if self.eat_kw("scan") {
                    budget.scan = Some(number(self)?);
                } else if self.eat_kw("timeout") {
                    budget.timeout = Some(crate::dbsettings::duration(&self.string()?)?);
                } else if self.eat_kw("rate") {
                    budget.rate = Some(number(self)? as u32);
                    self.expect_kw("per")?;
                    self.expect_kw("minute")?;
                } else {
                    break;
                }
            }
            return Ok(Statement::CreateToken {
                name,
                role,
                read_only,
                databases,
                tables,
                valid_until,
                budget,
            });
        }
        if self.eat_kw("domain") {
            return self.create_domain();
        }
        {
            let save = self.pos;
            let replace = self.eat_kws(&["or", "replace"]);
            if let Some(Some(kind)) = self.routine_word() {
                return self.create_routine(kind, replace);
            }
            self.pos = save;
        }
        if self.eat_kw("type") {
            let name = self.new_relation()?;
            self.expect_kw("as")?;
            if self.eat_op("(") {
                let mut attributes = Vec::new();
                if !self.eat_op(")") {
                    loop {
                        attributes.push(self.attribute()?);
                        if !self.eat_op(",") {
                            break;
                        }
                    }
                    self.expect_op(")")?;
                }
                return Ok(Statement::CreateComposite { name, attributes });
            }
            self.expect_kw("enum")?;
            self.expect_op("(")?;
            let mut labels = Vec::new();
            if !self.peek_op(")") {
                loop {
                    labels.push(self.string()?);
                    if !self.eat_op(",") {
                        break;
                    }
                }
            }
            self.expect_op(")")?;
            return Ok(Statement::CreateEnum { name, labels });
        }
        if self.eat_kw("changefeed") {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = self.new_relation()?;
            self.expect_kw("on")?;
            let table = self.relation()?;
            let options = self.table_options()?;
            return Ok(Statement::CreateChangefeed {
                name,
                table,
                if_not_exists,
                options,
            });
        }
        if self.peek_kw("stream") || self.peek_kw("queue") {
            let queue = self.eat_kw("queue");
            if !queue {
                self.expect_kw("stream")?;
            }
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = self.new_relation()?;
            let mut columns = Vec::new();
            let mut constraints = Vec::new();
            if self.eat_op("(") {
                loop {
                    if self.peek_kw("primary")
                        || self.peek_kw("unique")
                        || self.peek_kw("check")
                        || self.peek_kw("constraint")
                        || self.peek_kw("foreign")
                    {
                        constraints.push(self.table_constraint()?);
                    } else {
                        columns.push(self.column_spec()?);
                    }
                    if !self.eat_op(",") {
                        break;
                    }
                }
                self.expect_op(")")?;
            }
            let options = self.table_options()?;
            Self::beside_table(&name, &mut columns, &mut constraints);
            if queue {
                return Ok(Statement::CreateQueue {
                    name,
                    columns,
                    constraints,
                    if_not_exists,
                    options,
                });
            }
            return Ok(Statement::CreateStream {
                name,
                columns,
                constraints,
                if_not_exists,
                options,
            });
        }
        if self.eat_kw("collection") {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = self.new_relation()?;
            let options = self.table_options()?;
            return Ok(Statement::CreateCollection {
                name,
                if_not_exists,
                options,
            });
        }
        if self.eat_kws(&["memory", "store"]) {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let name = self.new_relation()?;
            self.expect_kw("using")?;
            let model = self.ident()?;
            let options = self.table_options()?;
            return Ok(Statement::CreateMemoryStore {
                name,
                if_not_exists,
                model,
                options,
            });
        }
        self.expect_kw("table")?;
        let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
        let name = self.new_relation()?;
        if self.eat_kws(&["chunks", "of"]) {
            let source = self.relation()?;
            self.expect_op("(")?;
            let column = self.ident()?;
            self.expect_op(")")?;
            self.expect_kw("by")?;
            let by = self.ident()?;
            let number = |p: &mut Self| -> Result<u32> {
                match p.next() {
                    Some(Token::Number(n)) => {
                        n.parse().map_err(|_| p.error("expected a whole number"))
                    }
                    _ => Err(p.error("expected a whole number")),
                }
            };
            self.expect_kw("size")?;
            let size = number(self)?;
            let overlap = if self.eat_kw("overlap") {
                number(self)?
            } else {
                0
            };
            let model = if self.eat_kw("using") {
                Some(self.ident()?)
            } else {
                None
            };
            return Ok(Statement::CreateChunkTable {
                name,
                if_not_exists,
                source,
                column,
                by,
                size,
                overlap,
                model,
            });
        }
        if self.eat_kws(&["partition", "of"]) {
            let parent = self.relation()?;
            let bound = self.partition_bound()?;
            let options = self.table_options()?;
            return Ok(Statement::CreatePartition {
                name,
                parent,
                bound,
                options,
                if_not_exists,
            });
        }
        // `CREATE TABLE name [(column, …)] [WITH (…)] AS query [WITH [NO] DATA]`.
        let save = self.pos;
        let names = if self.eat_op("(") {
            match self.name_list() {
                Ok(n) if self.eat_op(")") => Some(n),
                _ => None,
            }
        } else {
            Some(Vec::new())
        };
        if let Some(names) = names {
            let options = self.table_options()?;
            if self.eat_kw("as") {
                let query = self.query()?;
                let with_data = if self.eat_kw("with") {
                    let no = self.eat_kw("no");
                    self.expect_kw("data")?;
                    !no
                } else {
                    true
                };
                return Ok(Statement::CreateTableAs {
                    name,
                    columns: names,
                    query: Box::new(query),
                    if_not_exists,
                    options,
                    with_data,
                });
            }
        }
        self.pos = save;
        self.expect_op("(")?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        let mut like = Vec::new();
        loop {
            if self.peek_kw("primary")
                || self.peek_kw("unique")
                || self.peek_kw("check")
                || self.peek_kw("constraint")
                || self.peek_kw("foreign")
            {
                constraints.push(self.table_constraint()?);
            } else if self.eat_kw("like") {
                let source = self.relation()?;
                let mut parts = 0;
                loop {
                    let including = self.eat_kw("including");
                    if !including && !self.eat_kw("excluding") {
                        break;
                    }
                    let word = self.ident_or_all()?;
                    let part = crate::like::part(&word).ok_or_else(|| {
                        Error::syntax(format!("LIKE has no option {}", word.to_uppercase()))
                    })?;
                    parts = if including {
                        parts | part
                    } else {
                        parts & !part
                    };
                }
                like.push(crate::ast::Like {
                    at: columns.len(),
                    source,
                    parts,
                });
            } else {
                columns.push(self.column_spec()?);
            }
            if !self.eat_op(",") {
                break;
            }
        }
        self.expect_op(")")?;
        let partition_by = if self.eat_kws(&["partition", "by"]) {
            let kind = self.ident()?;
            self.expect_op("(")?;
            let cols = self.name_list()?;
            self.expect_op(")")?;
            Some((kind, cols))
        } else {
            None
        };
        // `EVERY (width)` or `EVERY width`: partitions made as rows arrive.
        let every = if partition_by.is_some() && self.eat_kw("every") {
            if self.eat_op("(") {
                let e = self.expr()?;
                self.expect_op(")")?;
                Some(e)
            } else {
                Some(self.expr()?)
            }
        } else {
            None
        };
        let options = self.table_options()?;
        Self::beside_table(&name, &mut columns, &mut constraints);
        Ok(Statement::CreateTable {
            name,
            columns,
            constraints,
            like,
            if_not_exists,
            options,
            partition_by,
            every,
        })
    }

    /// A word of `INCLUDING …`: `ALL` is a reserved one.
    fn ident_or_all(&mut self) -> Result<String> {
        match self.eat_kw("all") {
            true => Ok("all".into()),
            false => self.ident(),
        }
    }

    /// `[WITH (name = value, …)]`.
    /// `REMEMBER content FOR subject IN store [clauses]` (PLAN.md §M14.24
    /// R1); the clauses in any order, each once.
    fn remember(&mut self) -> Result<Statement> {
        self.expect_kw("remember")?;
        let content = self.expr()?;
        self.expect_kw("for")?;
        // Above `IN` (or a comparison): `FOR 'u1' IN notes` names the store.
        let subject = self.expr_prec(PREC_CONCAT)?;
        self.expect_kw("in")?;
        let store = self.relation()?;
        let mut r = crate::ast::Remember {
            store,
            content,
            subject,
            kind: None,
            confidence: None,
            valid_from: None,
            expires: None,
            source: None,
            replacing: None,
        };
        loop {
            let slot = if self.eat_kw("as") {
                &mut r.kind
            } else if self.eat_kw("confidence") {
                &mut r.confidence
            } else if self.eat_kws(&["valid", "from"]) {
                &mut r.valid_from
            } else if self.eat_kw("expires") {
                &mut r.expires
            } else if self.eat_kw("source") {
                &mut r.source
            } else if self.eat_kw("replacing") {
                &mut r.replacing
            } else {
                break;
            };
            if slot.is_some() {
                return Err(self.error("a REMEMBER clause given twice"));
            }
            *slot = Some(self.expr()?);
        }
        Ok(Statement::Remember(Box::new(r)))
    }

    /// A migration's version: a whole number (its file's prefix).
    fn migration_version(&mut self) -> Result<u64> {
        match self.next() {
            Some(Token::Number(n)) => n
                .parse()
                .map_err(|_| self.error("expected a migration's version, a whole number")),
            _ => Err(self.error("expected a migration's version, a whole number")),
        }
    }

    fn table_options(&mut self) -> Result<Vec<(String, String)>> {
        if self.eat_kw("with") {
            return self.option_list();
        }
        Ok(Vec::new())
    }

    /// `(key [= value], …)`: a table's options.
    fn option_list(&mut self) -> Result<Vec<(String, String)>> {
        let mut options = Vec::new();
        {
            self.expect_op("(")?;
            loop {
                let key = self.ident()?;
                // A bare option is a boolean's `true` (as PostgreSQL's).
                if !self.eat_op("=") {
                    options.push((key, "true".to_string()));
                    if !self.eat_op(",") {
                        break;
                    }
                    continue;
                }
                let value = if self.eat_kw("true") {
                    "true".to_string()
                } else if self.eat_kw("false") {
                    "false".to_string()
                } else if self.eat_kw("on") {
                    "on".to_string()
                } else {
                    match self.peek() {
                        Some(Token::Str(_)) => self.string()?,
                        Some(Token::Number(n)) => {
                            let n = n.clone();
                            self.pos += 1;
                            n
                        }
                        _ => self.ident()?,
                    }
                };
                options.push((key, value));
                if !self.eat_op(",") {
                    break;
                }
            }
            self.expect_op(")")?;
        }
        Ok(options)
    }

    /// `FOR VALUES FROM (…) TO (…) | IN (…) | WITH (MODULUS m, REMAINDER r)`
    /// or `DEFAULT`.
    fn partition_bound(&mut self) -> Result<crate::ast::PartitionBoundSpec> {
        use crate::ast::PartitionBoundSpec as B;
        if self.eat_kw("default") {
            return Ok(B::Default);
        }
        self.expect_kw("for")?;
        self.expect_kw("values")?;
        let open_list = |p: &mut Self| -> Result<Vec<Option<Expr>>> {
            p.expect_op("(")?;
            let mut out = Vec::new();
            loop {
                if p.eat_kw("minvalue") || p.eat_kw("maxvalue") {
                    out.push(None);
                } else {
                    out.push(Some(p.expr()?));
                }
                if !p.eat_op(",") {
                    break;
                }
            }
            p.expect_op(")")?;
            Ok(out)
        };
        if self.eat_kw("from") {
            let from = open_list(self)?;
            self.expect_kw("to")?;
            let to = open_list(self)?;
            return Ok(B::Range { from, to });
        }
        if self.eat_kw("in") {
            self.expect_op("(")?;
            let mut vals = vec![self.expr()?];
            while self.eat_op(",") {
                vals.push(self.expr()?);
            }
            self.expect_op(")")?;
            return Ok(B::List(vals));
        }
        self.expect_kw("with")?;
        self.expect_op("(")?;
        let mut modulus = None;
        let mut remainder = None;
        loop {
            let key = self.ident()?;
            let n: u32 = match self.next() {
                Some(Token::Number(n)) => n
                    .parse()
                    .map_err(|_| self.error("expected a whole number"))?,
                _ => return Err(self.error("expected a whole number")),
            };
            match key.as_str() {
                "modulus" => modulus = Some(n),
                "remainder" => remainder = Some(n),
                _ => return Err(self.error("expected MODULUS or REMAINDER")),
            }
            if !self.eat_op(",") {
                break;
            }
        }
        self.expect_op(")")?;
        match (modulus, remainder) {
            (Some(modulus), Some(remainder)) => Ok(B::Hash { modulus, remainder }),
            _ => Err(self.error("a hash partition needs MODULUS and REMAINDER")),
        }
    }

    fn table_constraint(&mut self) -> Result<TableConstraint> {
        let name = if self.eat_kw("constraint") {
            Some(self.ident()?)
        } else {
            None
        };
        if self.eat_kws(&["primary", "key"]) {
            let columns = self.ident_list()?;
            self.key_timing()?;
            Ok(TableConstraint::PrimaryKey(name, columns))
        } else if self.eat_kw("unique") {
            let columns = self.ident_list()?;
            self.key_timing()?;
            Ok(TableConstraint::Unique(name, columns))
        } else if self.eat_kw("check") {
            self.expect_op("(")?;
            let (_, text) = self.text_of(|p| p.expr())?;
            self.expect_op(")")?;
            if self.constraint_timing()?.is_some_and(|t| t.0) {
                return Err(Error::feature(
                    "CHECK constraints cannot be marked DEFERRABLE",
                ));
            }
            let not_valid = self.eat_kws(&["not", "valid"]);
            Ok(TableConstraint::Check(name, text, not_valid))
        } else if self.eat_kws(&["foreign", "key"]) {
            let columns = self.ident_list()?;
            self.expect_kw("references")?;
            Ok(TableConstraint::ForeignKey {
                name,
                columns,
                references: self.references(true)?,
            })
        } else {
            Err(self.error("expected PRIMARY KEY, UNIQUE, CHECK or FOREIGN KEY"))
        }
    }

    /// `[NOT] DEFERRABLE` and `INITIALLY { IMMEDIATE | DEFERRED }`, in
    /// either order: whether deferrable, and deferred at first; `None`
    /// where neither is said.  `INITIALLY DEFERRED` alone is deferrable.
    fn constraint_timing(&mut self) -> Result<Option<(bool, bool)>> {
        let (mut deferrable, mut deferred) = (None, None);
        loop {
            let slot = if self.eat_kws(&["not", "deferrable"]) {
                (&mut deferrable, false, "DEFERRABLE/NOT DEFERRABLE")
            } else if self.eat_kw("deferrable") {
                (&mut deferrable, true, "DEFERRABLE/NOT DEFERRABLE")
            } else if self.eat_kws(&["initially", "immediate"]) {
                (&mut deferred, false, "INITIALLY IMMEDIATE/DEFERRED")
            } else if self.eat_kws(&["initially", "deferred"]) {
                (&mut deferred, true, "INITIALLY IMMEDIATE/DEFERRED")
            } else {
                break;
            };
            if slot.0.replace(slot.1).is_some() {
                return Err(Error::syntax(format!(
                    "multiple {} clauses not allowed",
                    slot.2
                )));
            }
        }
        if deferrable.is_none() && deferred.is_none() {
            return Ok(None);
        }
        let deferred = deferred.unwrap_or(false);
        if deferred && deferrable == Some(false) {
            return Err(Error::syntax(
                "constraint declared INITIALLY DEFERRED must be DEFERRABLE",
            ));
        }
        Ok(Some((deferrable.unwrap_or(deferred), deferred)))
    }

    /// The same after a `PRIMARY KEY` or `UNIQUE`: only what they are
    /// (checked with each row) may be said.
    fn key_timing(&mut self) -> Result<()> {
        match self.constraint_timing()? {
            Some((true, _)) => Err(Error::feature(
                "DEFERRABLE is for foreign keys: a UNIQUE or PRIMARY KEY constraint is checked with each row",
            )),
            _ => Ok(()),
        }
    }

    /// After `REFERENCES`: `table [(columns)] [MATCH SIMPLE] [ON DELETE a]
    /// [ON UPDATE a] [[NOT] DEFERRABLE] [INITIALLY IMMEDIATE | DEFERRED]`,
    /// and, a table's (`of_table`), `[NOT VALID]`.
    fn references(&mut self, of_table: bool) -> Result<References> {
        let table = self.relation_as(Names::Referenced)?;
        let columns = if self.peek_op("(") {
            self.ident_list()?
        } else {
            Vec::new()
        };
        let mut r = References {
            table,
            columns,
            on_delete: FkAction::NoAction,
            on_update: FkAction::NoAction,
            deferrable: false,
            deferred: false,
            not_valid: false,
        };
        let mut timed = false;
        loop {
            if self.eat_kws(&["match", "simple"]) {
            } else if !timed && let Some((deferrable, deferred)) = self.constraint_timing()? {
                (r.deferrable, r.deferred, timed) = (deferrable, deferred, true);
            } else if of_table && !r.not_valid && self.eat_kws(&["not", "valid"]) {
                r.not_valid = true;
            } else if self.peek_kw("match") {
                return Err(Error::feature(
                    "only MATCH SIMPLE foreign keys are supported",
                ));
            } else if self.eat_kws(&["on", "delete"]) {
                r.on_delete = self.fk_action()?;
            } else if self.eat_kws(&["on", "update"]) {
                r.on_update = self.fk_action()?;
            } else {
                return Ok(r);
            }
        }
    }

    fn fk_action(&mut self) -> Result<FkAction> {
        Ok(if self.eat_kws(&["no", "action"]) {
            FkAction::NoAction
        } else if self.eat_kw("restrict") {
            FkAction::Restrict
        } else if self.eat_kw("cascade") {
            FkAction::Cascade
        } else if self.eat_kws(&["set", "null"]) {
            FkAction::SetNull
        } else if self.eat_kws(&["set", "default"]) {
            FkAction::SetDefault
        } else {
            return Err(
                self.error("expected NO ACTION, RESTRICT, CASCADE, SET NULL or SET DEFAULT")
            );
        })
    }

    fn peek_kws(&self, kws: &[&str]) -> bool {
        kws.iter()
            .enumerate()
            .all(|(i, k)| self.peek_at(i).is_some_and(|t| t.is(k)))
    }

    fn data_type(&mut self) -> Result<(SqlType, TypeMod)> {
        // `schema.` before a type name (the binder checks the schema).
        let mut schema = None;
        if let Some(Token::Word(w) | Token::Quoted(w)) = self.peek()
            && self.peek_at(1) == Some(&Token::Op("."))
        {
            schema = Some(w.clone());
            self.pos += 2;
        }
        let mut words: Vec<String> = Vec::new();
        while let Some(Token::Word(w)) = self.peek() {
            let candidate: Vec<&str> = words
                .iter()
                .map(String::as_str)
                .chain([w.as_str()])
                .collect();
            if !DataType::is_prefix(&candidate) {
                break;
            }
            words.push(w.clone());
            self.pos += 1;
        }
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        if words.is_empty()
            && let Some(Token::Word(w) | Token::Quoted(w)) = self.peek()
        {
            // Not a built-in name: one the registry may know.
            let name = w.clone();
            if schema.is_none() {
                self.note(self.pos, Names::Type);
            }
            self.pos += 1;
            // One modifier (`vector(3)`), which the type checks.
            let mut typmod = TypeMod::default();
            if self.eat_op("(") {
                match self.next() {
                    Some(Token::Number(n)) => {
                        typmod.max_len = Some(
                            n.parse::<u32>()
                                .map_err(|_| Error::syntax("bad type modifier"))?,
                        );
                    }
                    _ => return Err(self.error("expected a number")),
                }
                self.expect_op(")")?;
            }
            let array = self.array_suffix()?;
            if array && typmod.max_len.is_some() {
                return Err(Error::feature(format!(
                    "arrays of type {name} with a modifier are not supported; write {name}[]"
                )));
            }
            return Ok((
                SqlType::Named {
                    schema,
                    name,
                    array,
                },
                typmod,
            ));
        }
        let ty = DataType::parse(&refs).ok_or_else(|| self.error("expected a type"))?;
        let (ty, typmod) = self.builtin_rest(ty)?;
        Ok((SqlType::Builtin { schema, ty }, typmod))
    }

    /// The rest of a built-in type after its name: modifiers, `WITH TIME
    /// ZONE`, `[]`.
    fn builtin_rest(&mut self, ty: DataType) -> Result<(DataType, TypeMod)> {
        let mut typmod = TypeMod::default();
        if self.eat_op("(") {
            let number = |p: &mut Self| match p.next() {
                Some(Token::Number(n)) => n
                    .parse::<u32>()
                    .map_err(|_| Error::syntax("bad type modifier")),
                _ => Err(p.error("expected a number")),
            };
            let n = number(self)?;
            let m = if self.eat_op(",") {
                Some(number(self)?)
            } else {
                None
            };
            self.expect_op(")")?;
            match ty {
                DataType::Text | DataType::Char => typmod.max_len = Some(n),
                DataType::Numeric => {
                    let s = m.unwrap_or(0);
                    if !(1..=crate::decimal::MAX_DIGITS).contains(&n) || s > n {
                        return Err(Error::invalid_parameter(format!(
                            "NUMERIC precision {n} must be between 1 and {}, and scale {s} at most the precision",
                            crate::decimal::MAX_DIGITS
                        )));
                    }
                    typmod.numeric = Some((n, s));
                }
                // Fractional-second precision of timestamps: accepted,
                // microseconds are kept.
                _ => {}
            }
        }
        // `CHAR` alone is `CHAR(1)`.
        if ty == DataType::Char && typmod.max_len.is_none() {
            typmod.max_len = Some(1);
        }
        // `TIMESTAMP(p) WITH TIME ZONE`.
        let mut ty = ty;
        if ty == DataType::Timestamp && self.eat_kws(&["with", "time", "zone"]) {
            ty = DataType::TimestampTz;
        } else if ty == DataType::Timestamp {
            self.eat_kws(&["without", "time", "zone"]);
        } else if ty == DataType::Time && self.eat_kws(&["with", "time", "zone"]) {
            return Err(Error::feature(
                "type time with time zone is not supported; use time or timestamptz",
            ));
        } else if ty == DataType::Time {
            self.eat_kws(&["without", "time", "zone"]);
        }
        if self.array_suffix()? {
            ty = ty
                .array_of()
                .ok_or_else(|| Error::feature("arrays of arrays are not supported"))?;
        }
        Ok((ty, typmod))
    }

    /// `[]` after a type's name (any number of brackets, sizes ignored:
    /// one dimension).
    fn array_suffix(&mut self) -> Result<bool> {
        let mut array = false;
        while self.peek_op("[") {
            self.pos += 1;
            if let Some(Token::Number(_)) = self.peek() {
                self.pos += 1;
            }
            self.expect_op("]")?;
            array = true;
        }
        Ok(array)
    }

    fn column_spec(&mut self) -> Result<ColumnSpec> {
        let name = self.ident()?;
        // `serial` and its kin: an integer type, a sequence of its own.
        let serial = match self.peek() {
            Some(Token::Word(w)) => match w.as_str() {
                "serial" | "serial4" => Some(DataType::Integer),
                "bigserial" | "serial8" => Some(DataType::BigInt),
                "smallserial" | "serial2" => Some(DataType::SmallInt),
                _ => None,
            },
            _ => None,
        };
        let (ty, typmod) = match serial {
            Some(ty) => {
                self.pos += 1;
                (SqlType::builtin(ty), TypeMod::default())
            }
            None => self.data_type()?,
        };
        let mut c = ColumnSpec {
            name,
            ty,
            max_len: typmod.max_len,
            numeric: typmod.numeric,
            not_null: false,
            primary_key: false,
            unique: false,
            default: None,
            checks: Vec::new(),
            primary_key_name: None,
            unique_name: None,
            references: None,
            generated: None,
            auto: serial.map(|_| crate::ast::Auto::Serial),
        };
        let mut constraint_name = None;
        loop {
            if self.eat_kws(&["not", "null"]) {
                // (Not a constraint of its own here: nothing to name.)
                constraint_name = None;
                c.not_null = true;
            } else if self.eat_kw("null") {
                constraint_name = None;
            } else if self.eat_kws(&["primary", "key"]) {
                c.primary_key = true;
                c.primary_key_name = constraint_name.take();
                c.not_null = true;
                self.key_timing()?;
            } else if self.eat_kw("unique") {
                c.unique = true;
                c.unique_name = constraint_name.take();
                self.key_timing()?;
            } else if self.eat_kw("default") {
                let (_, text) = self.text_of(|p| p.expr_prec(PREC_ADD))?;
                if c.default.is_some() || c.auto.is_some() {
                    return Err(Error::syntax(format!(
                        "multiple default values specified for column \"{}\"",
                        c.name
                    )));
                }
                c.default = Some(text);
            } else if self.eat_kw("check") {
                self.expect_op("(")?;
                let (_, text) = self.text_of(|p| p.expr())?;
                self.expect_op(")")?;
                c.checks.push((constraint_name.take(), text));
            } else if self.eat_kw("constraint") {
                constraint_name = Some(self.ident()?);
            } else if self.eat_kw("references") {
                c.references = Some((constraint_name.take(), self.references(false)?));
            } else if self.peek_kws(&["generated", "always", "as", "identity"])
                || self.peek_kws(&["generated", "by", "default", "as", "identity"])
            {
                if c.default.is_some() || c.auto.is_some() {
                    return Err(Error::syntax(format!(
                        "multiple default values specified for column \"{}\"",
                        c.name
                    )));
                }
                c.auto = Some(self.identity_spec()?);
            } else if self.eat_kw("generated") {
                if c.generated.is_some() {
                    return Err(Error::syntax(format!(
                        "multiple generation clauses specified for column \"{}\"",
                        c.name
                    )));
                }
                c.generated = Some(self.generated()?);
            } else {
                if c.generated.is_some() && (c.default.is_some() || c.auto.is_some()) {
                    return Err(Error::syntax(format!(
                        "both default and generation expression specified for column \"{}\"",
                        c.name
                    )));
                }
                return Ok(c);
            }
        }
    }

    /// After `GENERATED`: `ALWAYS AS (expr) STORED` or `BY EMBEDDING
    /// (expr) USING model`.
    fn generated(&mut self) -> Result<crate::ast::Generated> {
        if self.eat_kws(&["by", "embedding"]) {
            self.expect_op("(")?;
            let (_, source) = self.text_of(|p| p.expr())?;
            self.expect_op(")")?;
            self.expect_kw("using")?;
            let model = self.ident()?;
            return Ok(crate::ast::Generated::Embedding {
                source,
                model,
                version: 0,
                next: None,
            });
        }
        self.expect_kw("always")?;
        self.expect_kw("as")?;
        self.expect_op("(")?;
        let (_, text) = self.text_of(|p| p.expr())?;
        self.expect_op(")")?;
        if self.eat_kw("virtual") {
            return Err(Error::feature(
                "virtual generated columns are not supported: a generated column is STORED",
            ));
        }
        self.expect_kw("stored")?;
        Ok(crate::ast::Generated::Stored(text))
    }

    /// A secret's `VALUE '…'` or `FROM ENV 'VAR'`.
    fn secret_given(&mut self) -> Result<crate::secrets::Given> {
        if self.eat_kw("value") {
            return Ok(crate::secrets::Given::Value(self.string()?));
        }
        if self.eat_kws(&["from", "env"]) {
            return Ok(crate::secrets::Given::Env(self.string()?));
        }
        if matches!(self.peek(), Some(Token::Str(_))) {
            // Not echoed: the string may be the secret itself.
            return Err(Error::syntax(
                "syntax error: expected VALUE or FROM ENV before the string",
            ));
        }
        Err(self.error("expected VALUE or FROM ENV"))
    }

    /// After `CREATE SCHEMA`: `[IF NOT EXISTS] [name] [AUTHORIZATION
    /// role]`, the role's name the schema's when none is given.
    fn create_schema(&mut self) -> Result<Statement> {
        let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
        let name = if self.peek_kw("authorization") {
            None
        } else {
            Some(self.ident()?)
        };
        let owner = if self.eat_kw("authorization") {
            Some(self.role_or_self()?)
        } else {
            None
        };
        if ["create", "grant"].iter().any(|k| self.peek_kw(k)) {
            return Err(Error::feature(
                "CREATE SCHEMA with the objects in it is not supported: write them as statements of their own",
            ));
        }
        let name = match (name, &owner) {
            (Some(n), _) => n,
            (None, Some(o)) => o.clone(),
            (None, None) => return Err(self.error("expected a name")),
        };
        Ok(Statement::CreateSchema {
            name,
            owner,
            if_not_exists,
        })
    }

    fn drop(&mut self) -> Result<Statement> {
        self.expect_kw("drop")?;
        if self.eat_kw("schema") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.ident()?];
            while self.eat_op(",") {
                names.push(self.ident()?);
            }
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropSchema {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("server") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.ident()?];
            while self.eat_op(",") {
                names.push(self.ident()?);
            }
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropServer {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_kws(&["user", "mapping"]) {
            let if_exists = self.eat_kws(&["if", "exists"]);
            self.expect_kw("for")?;
            let role = self.mapping_role()?;
            self.expect_kw("server")?;
            let server = self.ident()?;
            return Ok(Statement::DropUserMapping {
                role,
                server,
                if_exists,
            });
        }
        if self.eat_kws(&["foreign", "table"]) {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.relation()?];
            while self.eat_op(",") {
                names.push(self.relation()?);
            }
            if !self.eat_kw("cascade") {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropForeignTable { names, if_exists });
        }
        if self.eat_kw("view") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.relation()?];
            while self.eat_op(",") {
                names.push(self.relation()?);
            }
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropView {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_kws(&["materialized", "view"]) {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.relation()?];
            while self.eat_op(",") {
                names.push(self.relation()?);
            }
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropMaterializedView {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("stream") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.relation()?];
            while self.eat_op(",") {
                names.push(self.relation()?);
            }
            return Ok(Statement::DropStream { names, if_exists });
        }
        if self.eat_kw("queue") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.relation()?];
            while self.eat_op(",") {
                names.push(self.relation()?);
            }
            return Ok(Statement::DropQueue { names, if_exists });
        }
        if self.eat_kw("changefeed") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.relation()?];
            while self.eat_op(",") {
                names.push(self.relation()?);
            }
            return Ok(Statement::DropChangefeed { names, if_exists });
        }
        if self.eat_kw("collection") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.relation()?];
            while self.eat_op(",") {
                names.push(self.relation()?);
            }
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropCollection {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("branch") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            return Ok(Statement::DropBranch {
                name: self.ident()?,
                if_exists,
            });
        }
        if self.eat_kw("database") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let name = self.ident()?;
            let mut force = false;
            if self.eat_kw("with") || self.peek_op("(") {
                self.expect_op("(")?;
                self.expect_kw("force")?;
                self.expect_op(")")?;
                force = true;
            }
            return Ok(Statement::Database(Databases::Drop {
                name,
                if_exists,
                force,
            }));
        }
        if self.eat_kw("index") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            return Ok(Statement::DropIndex {
                name: self.relation_as(Names::Index)?,
                if_exists,
            });
        }
        if self.eat_kws(&["property", "graph"]) {
            let if_exists = self.eat_kws(&["if", "exists"]);
            return Ok(Statement::DropPropertyGraph {
                name: self.relation()?,
                if_exists,
            });
        }
        if self.eat_kw("statistics") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            return Ok(Statement::DropStatistics {
                name: self.relation_as(Names::Statistics)?,
                if_exists,
            });
        }
        if self.eat_kw("schedule") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.ident()?];
            while self.eat_op(",") {
                names.push(self.ident()?);
            }
            return Ok(schedule(Schedules::Drop(names, if_exists)));
        }
        if self.eat_kws(&["event", "trigger"]) {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let name = self.ident()?;
            if !self.eat_kw("cascade") {
                self.eat_kw("restrict");
            }
            return Ok(Statement::Trigger(Triggers::DropEvent(name, if_exists)));
        }
        if self.eat_kw("trigger") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let name = self.ident()?;
            self.expect_kw("on")?;
            let table = self.relation()?;
            if !self.eat_kw("cascade") {
                self.eat_kw("restrict");
            }
            return Ok(Statement::Trigger(Triggers::Drop {
                table,
                name,
                if_exists,
            }));
        }
        if self.eat_kw("policy") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let name = self.ident()?;
            self.expect_kw("on")?;
            let table = self.relation()?;
            return Ok(Statement::DropPolicy {
                name,
                table,
                if_exists,
            });
        }
        if self.eat_kws(&["access", "rule"]) {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let name = self.ident()?;
            return Ok(Statement::DropAccessRule { name, if_exists });
        }
        if self.eat_kw("token") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let name = self.ident()?;
            return Ok(Statement::DropToken { name, if_exists });
        }
        if self.eat_kw("secret") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let name = self.ident()?;
            return Ok(Statement::DropSecret { name, if_exists });
        }
        if self.eat_kw("model") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let name = self.ident()?;
            return Ok(Statement::DropModel { name, if_exists });
        }
        if self.eat_kw("sequence") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.relation()?];
            while self.eat_op(",") {
                names.push(self.relation()?);
            }
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropSequence {
                names,
                if_exists,
                cascade,
            });
        }
        if self.eat_kw("role") || self.eat_kw("user") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.ident()?];
            while self.eat_op(",") {
                names.push(self.ident()?);
            }
            return Ok(Statement::DropRole { names, if_exists });
        }
        if let Some(kind) = self.routine_word() {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut routines = vec![self.routine_named(kind)?];
            while self.eat_op(",") {
                routines.push(self.routine_named(kind)?);
            }
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropRoutine {
                routines,
                if_exists,
                cascade,
            });
        }
        if self.peek_kw("type") || self.peek_kw("domain") {
            let domain = self.eat_kw("domain");
            if !domain {
                self.expect_kw("type")?;
            }
            let if_exists = self.eat_kws(&["if", "exists"]);
            let mut names = vec![self.relation_as(Names::Type)?];
            while self.eat_op(",") {
                names.push(self.relation_as(Names::Type)?);
            }
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropType {
                names,
                domain,
                cascade,
                if_exists,
            });
        }
        self.expect_kw("table")?;
        let if_exists = self.eat_kws(&["if", "exists"]);
        let mut names = vec![self.relation()?];
        while self.eat_op(",") {
            names.push(self.relation()?);
        }
        let cascade = self.eat_kw("cascade");
        if !cascade {
            self.eat_kw("restrict");
        }
        Ok(Statement::DropTable {
            names,
            if_exists,
            cascade,
        })
    }

    /// `ALTER TYPE name ADD | ALTER ORDERING o BY mapping`, `… DROP
    /// ORDERING [IF EXISTS] o [CASCADE | RESTRICT]`.
    fn alter_type(&mut self) -> Result<Statement> {
        let type_name = self.relation_as(Names::Type)?;
        let of_type = |action| {
            Ok(Statement::AlterType {
                type_name: type_name.clone(),
                action,
            })
        };
        if self.eat_kws(&["set", "schema"]) {
            let to = qualified(&self.ident()?, plain(&type_name));
            return of_type(TypeAction::Rename(to));
        }
        if self.eat_kws(&["rename", "to"]) {
            let to = beside(&type_name, &self.ident()?);
            return of_type(TypeAction::Rename(to));
        }
        if self.eat_kws(&["owner", "to"]) {
            return of_type(TypeAction::Owner(self.role_or_self()?));
        }
        if let Some(change) = self.attribute_change()? {
            let mut changes = vec![change];
            while self.eat_op(",") {
                changes.push(
                    self.attribute_change()?
                        .ok_or_else(|| self.error("expected ADD, DROP or ALTER ATTRIBUTE"))?,
                );
            }
            return of_type(TypeAction::Attributes(changes));
        }
        let verb = self.ident()?;
        // An enum's labels.
        if verb == "add" && self.eat_kw("value") {
            let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
            let label = self.string()?;
            let place = if self.eat_kw("before") {
                crate::enums::Place::Before(self.string()?)
            } else if self.eat_kw("after") {
                crate::enums::Place::After(self.string()?)
            } else {
                crate::enums::Place::Last
            };
            return Ok(Statement::AlterType {
                type_name,
                action: TypeAction::AddValue {
                    label,
                    if_not_exists,
                    place,
                },
            });
        }
        if verb == "rename" && self.eat_kw("value") {
            let from = self.string()?;
            self.expect_kw("to")?;
            let to = self.string()?;
            return Ok(Statement::AlterType {
                type_name,
                action: TypeAction::RenameValue { from, to },
            });
        }
        if verb == "upgrade" {
            return Ok(Statement::AlterType {
                type_name,
                action: TypeAction::Upgrade,
            });
        }
        let unsupported = || {
            Error::feature(
                "ALTER TYPE supports ADD, ALTER and DROP ORDERING, ADD and DROP OPERATOR and CAST",
            )
        };
        if self.eat_kw("operator") {
            let if_exists = verb == "drop" && self.eat_kws(&["if", "exists"]);
            let symbol = match self.next() {
                Some(Token::UserOp(s)) => s,
                Some(Token::Op(o)) => {
                    return Err(Error::invalid_parameter(format!(
                        "{o} is the grammar's own operator; a type can be taught others (<->, @>, …)"
                    )));
                }
                _ => return Err(self.error("expected an operator")),
            };
            self.expect_op("(")?;
            let (left, _) = self.data_type()?;
            self.expect_op(",")?;
            let (right, _) = self.data_type()?;
            self.expect_op(")")?;
            let action = match verb.as_str() {
                "add" => {
                    if self.eat_kw("returns") {
                        self.data_type()?;
                    }
                    self.expect_kw("as")?;
                    TypeAction::AddOperator {
                        symbol,
                        left,
                        right,
                        function: self.ident()?,
                    }
                }
                "drop" => TypeAction::DropOperator {
                    symbol,
                    left,
                    right,
                    if_exists,
                },
                _ => return Err(unsupported()),
            };
            return Ok(Statement::AlterType { type_name, action });
        }
        if self.eat_kw("cast") {
            let if_exists = verb == "drop" && self.eat_kws(&["if", "exists"]);
            self.expect_kw("to")?;
            let (to, _) = self.data_type()?;
            let action = match verb.as_str() {
                "add" => {
                    self.expect_kw("as")?;
                    let function = self.ident()?;
                    let context = if self.eat_kw("implicit") {
                        2
                    } else if self.eat_kw("assignment") {
                        1
                    } else {
                        self.eat_kw("explicit");
                        0
                    };
                    TypeAction::AddCast {
                        to,
                        function,
                        context,
                    }
                }
                "drop" => TypeAction::DropCast { to, if_exists },
                _ => return Err(unsupported()),
            };
            return Ok(Statement::AlterType { type_name, action });
        }
        if !self.eat_kw("ordering") {
            return Err(unsupported());
        }
        let action = match verb.as_str() {
            "add" | "alter" => {
                let name = self.ident()?;
                self.expect_kw("by")?;
                let (_, mapping) = self.text_of(|p| p.expr())?;
                if verb == "add" {
                    TypeAction::AddOrdering { name, mapping }
                } else {
                    TypeAction::AlterOrdering { name, mapping }
                }
            }
            "drop" => {
                let if_exists = self.eat_kws(&["if", "exists"]);
                let name = self.ident()?;
                let cascade = self.eat_kw("cascade");
                if !cascade {
                    self.eat_kw("restrict");
                }
                TypeAction::DropOrdering {
                    name,
                    if_exists,
                    cascade,
                }
            }
            _ => {
                return Err(Error::feature(
                    "ALTER TYPE supports ADD, ALTER and DROP ORDERING",
                ));
            }
        };
        Ok(Statement::AlterType { type_name, action })
    }

    /// A sequence's options, in any order (`RESTART` only in `ALTER`).
    fn sequence_options(&mut self, alter: bool) -> Result<Vec<crate::sequences::SeqOption>> {
        use crate::sequences::SeqOption as O;
        let mut out = Vec::new();
        loop {
            out.push(if self.eat_kw("as") {
                O::As(self.ident()?)
            } else if self.eat_kw("increment") {
                self.eat_kw("by");
                O::Increment(self.signed_int()?)
            } else if self.eat_kws(&["no", "minvalue"]) {
                O::MinValue(None)
            } else if self.eat_kws(&["no", "maxvalue"]) {
                O::MaxValue(None)
            } else if self.eat_kws(&["no", "cycle"]) {
                O::Cycle(false)
            } else if self.eat_kw("minvalue") {
                O::MinValue(Some(self.signed_int()?))
            } else if self.eat_kw("maxvalue") {
                O::MaxValue(Some(self.signed_int()?))
            } else if self.eat_kw("start") {
                self.eat_kw("with");
                O::Start(self.signed_int()?)
            } else if alter && self.eat_kw("restart") {
                let with = self.eat_kw("with");
                if with || matches!(self.peek(), Some(Token::Number(_))) || self.peek_op("-") {
                    O::Restart(Some(self.signed_int()?))
                } else {
                    O::Restart(None)
                }
            } else if self.eat_kw("cache") {
                O::Cache(self.signed_int()?)
            } else if self.eat_kw("cycle") {
                O::Cycle(true)
            } else if self.eat_kws(&["owned", "by"]) {
                if self.eat_kw("none") {
                    O::OwnedBy(None)
                } else {
                    O::OwnedBy(Some(self.relation_column()?))
                }
            } else {
                break;
            });
        }
        Ok(out)
    }

    /// `GENERATED ALWAYS | BY DEFAULT AS IDENTITY [(SEQUENCE NAME n,
    /// options)]`.
    fn identity_spec(&mut self) -> Result<crate::ast::Auto> {
        self.expect_kw("generated")?;
        let always = self.eat_kw("always");
        if !always {
            self.expect_kw("by")?;
            self.expect_kw("default")?;
        }
        self.expect_kw("as")?;
        self.expect_kw("identity")?;
        let (mut name, mut options) = (None, Vec::new());
        if self.eat_op("(") {
            loop {
                if self.eat_kws(&["sequence", "name"]) {
                    name = Some(self.own_name()?);
                    continue;
                }
                let more = self.sequence_options(false)?;
                if more.is_empty() {
                    break;
                }
                options.extend(more);
            }
            self.expect_op(")")?;
        }
        Ok(crate::ast::Auto::Identity {
            always,
            name,
            options,
        })
    }

    /// After `ALTER [COLUMN] c`: an identity column's change, if one —
    /// `ADD GENERATED …`, `DROP IDENTITY [IF EXISTS]`, or `SET GENERATED
    /// …`, `SET option` and `RESTART [[WITH] n]` (any of them, one after
    /// another).
    fn identity_change(&mut self) -> Result<Option<crate::ast::IdentityChange>> {
        use crate::ast::IdentityChange as C;
        if self.peek_kws(&["add", "generated"]) {
            self.pos += 1;
            return Ok(Some(C::Add(self.identity_spec()?)));
        }
        if self.eat_kws(&["drop", "identity"]) {
            return Ok(Some(C::Drop {
                if_exists: self.eat_kws(&["if", "exists"]),
            }));
        }
        let at = self.pos;
        let (mut always, mut options) = (None, Vec::new());
        loop {
            if self.eat_kws(&["set", "generated"]) {
                always = Some(if self.eat_kw("always") {
                    true
                } else {
                    self.expect_kw("by")?;
                    self.expect_kw("default")?;
                    false
                });
            } else if self.peek_kws(&["restart"]) {
                options.extend(self.sequence_options(true)?);
            } else if self.peek_kw("set")
                && !self.peek_kws(&["set", "not"])
                && !self.peek_kws(&["set", "default"])
                && !self.peek_kws(&["set", "data"])
                && !self.peek_kws(&["set", "model"])
            {
                self.pos += 1;
                let more = self.sequence_options(true)?;
                if more.is_empty() {
                    self.pos -= 1;
                    break;
                }
                options.extend(more);
            } else {
                break;
            }
        }
        if self.pos == at {
            return Ok(None);
        }
        Ok(Some(C::Set { always, options }))
    }

    /// A whole number with an optional sign, as a 64-bit integer.
    fn signed_int(&mut self) -> Result<i64> {
        let neg = self.eat_op("-");
        if !neg {
            self.eat_op("+");
        }
        match self.next() {
            Some(Token::Number(n)) => {
                let text = if neg { format!("-{n}") } else { n };
                text.parse().map_err(|_| {
                    Error::invalid_parameter(format!(
                        "invalid value \"{text}\": a whole number of 64 bits"
                    ))
                })
            }
            _ => Err(self.error("expected a whole number")),
        }
    }

    /// After `CREATE DOMAIN`: `name [AS] type [DEFAULT e] [NOT NULL |
    /// NULL | [CONSTRAINT c] CHECK (e)] …`.
    fn create_domain(&mut self) -> Result<Statement> {
        let name = self.new_relation()?;
        self.eat_kw("as");
        let (ty, typmod) = self.data_type()?;
        let mut d = crate::usertypes::CreateDomain {
            name,
            ty,
            typmod,
            default: None,
            not_null: false,
            checks: Vec::new(),
        };
        let mut null = false;
        loop {
            let constraint = match self.eat_kw("constraint") {
                true => Some(self.ident()?),
                false => None,
            };
            if constraint.is_none() && self.eat_kw("default") {
                let (_, text) = self.text_of(|p| p.expr_prec(PREC_ADD))?;
                if d.default.replace(text).is_some() {
                    return Err(Error::syntax("multiple default expressions"));
                }
            } else if self.eat_kws(&["not", "null"]) {
                d.not_null = true;
            } else if self.eat_kw("null") {
                null = true;
            } else if self.eat_kw("check") {
                let text = self.check_text()?;
                let validated = !self.eat_kws(&["not", "valid"]);
                d.checks.push((constraint, text, validated));
            } else if constraint.is_some() {
                return Err(self.error("expected NOT NULL, NULL or CHECK"));
            } else {
                break;
            }
            if null && d.not_null {
                return Err(Error::syntax("conflicting NULL/NOT NULL constraints"));
            }
        }
        Ok(Statement::CreateDomain(Box::new(d)))
    }

    /// After `CHECK`: `(expression)`, its text.
    fn check_text(&mut self) -> Result<String> {
        self.expect_op("(")?;
        let (_, text) = self.text_of(|p| p.expr())?;
        self.expect_op(")")?;
        Ok(text)
    }

    /// `FUNCTION`, `PROCEDURE` or `ROUTINE` (either: `Some(None)`), if
    /// next.
    #[allow(clippy::option_option)]
    fn routine_word(&mut self) -> Option<Option<RoutineKind>> {
        let kind = match self.peek()? {
            t if t.is("function") => Some(RoutineKind::Function),
            t if t.is("procedure") => Some(RoutineKind::Procedure),
            t if t.is("routine") => None,
            _ => return None,
        };
        self.pos += 1;
        Some(kind)
    }

    /// An argument's mode, if written.
    fn mode(&mut self) -> Option<Mode> {
        // (`in integer`, but an argument may be called `out`: a mode is
        // followed by another word.)
        if !matches!(self.peek_at(1), Some(Token::Word(_) | Token::Quoted(_))) {
            return None;
        }
        if self.eat_kw("in") {
            return Some(match self.eat_kw("out") {
                true => Mode::InOut,
                false => Mode::In,
            });
        }
        for (word, mode) in [
            ("out", Mode::Out),
            ("inout", Mode::InOut),
            ("variadic", Mode::Variadic),
        ] {
            if self.eat_kw(word) {
                return Some(mode);
            }
        }
        None
    }

    /// `[mode] [name] type`, a mode after the name too.
    fn routine_argument(&mut self) -> Result<NewArgument> {
        let mut mode = self.mode();
        // A name, if a type follows it.
        let save = (self.pos, self.noted.as_ref().map(Vec::len));
        let name = self.ident()?;
        if mode.is_none() {
            mode = self.mode();
        }
        let named = match self.peek() {
            Some(Token::Word(w)) if w == "default" => None,
            Some(Token::Word(_) | Token::Quoted(_)) => self.data_type().ok(),
            _ => None,
        };
        let (name, (ty, typmod)) = match named {
            // (`double precision`, `timestamp with time zone`: a type's
            // own words.)
            Some(t) if !DataType::is_prefix(&[&name, self.word_at(save.0 + 1)]) => (Some(name), t),
            _ => {
                self.pos = save.0;
                if let (Some(n), Some(len)) = (&mut self.noted, save.1) {
                    n.truncate(len);
                }
                (None, self.data_type()?)
            }
        };
        let default = match self.eat_kw("default") || self.eat_op("=") || self.eat_op(":=") {
            true => Some(self.text_of(|p| p.expr())?.1),
            false => None,
        };
        Ok(NewArgument {
            name,
            mode: mode.unwrap_or(Mode::In),
            ty,
            typmod,
            default,
        })
    }

    fn word_at(&self, at: usize) -> &str {
        match self.toks.get(at) {
            Some((Token::Word(w), ..)) => w,
            _ => "",
        }
    }

    /// `name [(arguments)]`, a routine that is there.
    fn routine_named(&mut self, kind: Option<RoutineKind>) -> Result<Naming> {
        let name = self.relation_as(Names::Routine)?;
        let mut args = None;
        if self.eat_op("(") {
            let mut all = Vec::new();
            if !self.eat_op(")") {
                loop {
                    let a = self.routine_argument()?;
                    all.push((a.mode, a.ty));
                    if !self.eat_op(",") {
                        break;
                    }
                }
                self.expect_op(")")?;
            }
            args = Some(all);
        }
        Ok(Naming { kind, name, args })
    }

    /// After `CREATE [OR REPLACE] FUNCTION | PROCEDURE`.
    fn create_routine(&mut self, kind: RoutineKind, replace: bool) -> Result<Statement> {
        let mut r = CreateRoutine {
            kind,
            replace,
            name: self.new_relation()?,
            args: Vec::new(),
            returns: None,
            set: false,
            language: None,
            body: None,
            atomic: false,
            options: Vec::new(),
        };
        self.expect_op("(")?;
        if !self.eat_op(")") {
            loop {
                r.args.push(self.routine_argument()?);
                if !self.eat_op(",") {
                    break;
                }
            }
            self.expect_op(")")?;
        }
        if kind == RoutineKind::Function && self.eat_kw("returns") {
            if self.eat_kw("table") {
                self.expect_op("(")?;
                loop {
                    let name = Some(self.ident()?);
                    let (ty, typmod) = self.data_type()?;
                    r.args.push(NewArgument {
                        name,
                        mode: Mode::Table,
                        ty,
                        typmod,
                        default: None,
                    });
                    if !self.eat_op(",") {
                        break;
                    }
                }
                self.expect_op(")")?;
                r.set = true;
            } else {
                r.set = self.eat_kw("setof");
                r.returns = Some(self.data_type()?);
            }
        }
        loop {
            if self.eat_kw("language") {
                let name = match self.peek() {
                    Some(Token::Str(_)) => self.string()?.to_ascii_lowercase(),
                    _ => self.ident()?,
                };
                if r.language.replace(name).is_some() {
                    return Err(Error::syntax("conflicting or redundant options"));
                }
            } else if self.eat_kw("as") {
                let body = self.string()?;
                if self.peek_op(",") {
                    return Err(Error::feature(
                        "a routine of a shared library (AS file, name)",
                    ));
                }
                if r.body.replace(body).is_some() {
                    return Err(Error::syntax("conflicting or redundant options"));
                }
            } else if self.eat_kw("return") {
                let (_, text) = self.text_of(|p| p.expr())?;
                r.body = Some(format!("SELECT {text}"));
                r.atomic = true;
                break;
            } else if self.eat_kws(&["begin", "atomic"]) {
                let (_, text) = self.text_of(|p| {
                    while !p.peek_kw("end") {
                        p.statement()?;
                        p.expect_op(";")?;
                    }
                    Ok(())
                })?;
                self.expect_kw("end")?;
                r.body = Some(text);
                r.atomic = true;
                break;
            } else if let Some(o) = self.routine_option()? {
                r.options.push(o);
            } else {
                break;
            }
        }
        Ok(Statement::CreateRoutine(Box::new(r)))
    }

    /// What a routine is declared to be, if next.
    fn routine_option(&mut self) -> Result<Option<RoutineOption>> {
        use RoutineOption as O;
        self.eat_kw("external");
        Ok(Some(if self.eat_kw("immutable") {
            O::Volatility(Volatility::Immutable)
        } else if self.eat_kw("stable") {
            O::Volatility(Volatility::Stable)
        } else if self.eat_kw("volatile") {
            O::Volatility(Volatility::Volatile)
        } else if self.eat_kw("strict") || self.eat_kws(&["returns", "null", "on", "null", "input"])
        {
            O::Strict(true)
        } else if self.eat_kws(&["called", "on", "null", "input"]) {
            O::Strict(false)
        } else if self.eat_kws(&["security", "definer"]) {
            O::Definer(true)
        } else if self.eat_kws(&["security", "invoker"]) {
            O::Definer(false)
        } else if self.eat_kw("reach") {
            let word = self.ident()?;
            O::Reach(
                crate::access::Reach::named(&word)
                    .ok_or_else(|| Error::syntax("REACH is database, server or remote"))?,
            )
        } else if self.eat_kw("leakproof") || self.eat_kws(&["not", "leakproof"]) {
            O::Planner
        } else if self.eat_kw("parallel") {
            let word = self.ident()?;
            if !["safe", "unsafe", "restricted"].contains(&word.as_str()) {
                return Err(Error::syntax(
                    "parameter \"parallel\" must be SAFE, RESTRICTED, or UNSAFE",
                ));
            }
            O::Planner
        } else if self.eat_kw("cost") || self.eat_kw("rows") {
            match self.next() {
                Some(Token::Number(_)) => O::Planner,
                _ => return Err(self.error("expected a number")),
            }
        } else if self.eat_kw("set") {
            let mut name = self.ident()?;
            while self.eat_op(".") {
                name = format!("{name}.{}", self.ident()?);
            }
            if self.eat_kws(&["from", "current"]) {
                O::Set(name, None)
            } else {
                if !self.eat_op("=") {
                    self.expect_kw("to")?;
                }
                let mut values = Vec::new();
                loop {
                    let negative = self.eat_op("-");
                    let v = match self.next() {
                        Some(Token::Str(s)) if name == crate::schemas::SEARCH_PATH => {
                            crate::definitions::ident(&s)
                        }
                        Some(Token::Quoted(s)) => crate::definitions::ident(&s),
                        Some(Token::Word(s) | Token::Str(s) | Token::Number(s)) => s,
                        _ => return Err(self.error("expected a value")),
                    };
                    values.push(if negative { format!("-{v}") } else { v });
                    if !self.eat_op(",") {
                        break;
                    }
                }
                O::Set(name, Some(values.join(", ")))
            }
        } else {
            return Ok(None);
        }))
    }

    /// What `ALTER FUNCTION | PROCEDURE | ROUTINE name` changes.
    fn routine_change(&mut self, name: &str) -> Result<RoutineChange> {
        if self.eat_kws(&["rename", "to"]) {
            return Ok(RoutineChange::Rename(beside(name, &self.ident()?)));
        }
        if self.eat_kws(&["owner", "to"]) {
            return Ok(RoutineChange::Owner(self.role_or_self()?));
        }
        if self.eat_kws(&["set", "schema"]) {
            let to = qualified(&self.ident()?, plain(name));
            return Ok(RoutineChange::Rename(to));
        }
        if self.eat_kw("enable") {
            return Ok(RoutineChange::Enabled(true));
        }
        if self.eat_kw("disable") {
            return Ok(RoutineChange::Enabled(false));
        }
        let mut options = Vec::new();
        loop {
            if self.eat_kws(&["reset", "all"]) {
                options.push(RoutineOption::Reset(None));
            } else if self.eat_kw("reset") {
                options.push(RoutineOption::Reset(Some(self.ident()?)));
            } else if let Some(o) = self.routine_option()? {
                options.push(o);
            } else {
                break;
            }
        }
        if options.is_empty() {
            return Err(self.error("expected what to change"));
        }
        self.eat_kw("restrict");
        Ok(RoutineChange::Options(options))
    }

    /// An attribute of a composite type: its name and type.
    fn attribute(&mut self) -> Result<crate::composites::NewAttribute> {
        let name = self.ident()?;
        let (ty, typmod) = self.data_type()?;
        Ok(crate::composites::NewAttribute { name, ty, typmod })
    }

    /// `ADD | DROP | ALTER | RENAME ATTRIBUTE …`, if it is one.
    fn attribute_change(&mut self) -> Result<Option<crate::composites::AttributeChange>> {
        use crate::composites::{AttributeChange as Change, NewAttribute};
        let change = if self.eat_kws(&["add", "attribute"]) {
            Change::Add(self.attribute()?)
        } else if self.eat_kws(&["drop", "attribute"]) {
            Change::Drop {
                if_exists: self.eat_kws(&["if", "exists"]),
                name: self.ident()?,
            }
        } else if self.eat_kws(&["alter", "attribute"]) {
            let name = self.ident()?;
            let _ = self.eat_kws(&["set", "data"]);
            self.expect_kw("type")?;
            let (ty, typmod) = self.data_type()?;
            Change::Type(NewAttribute { name, ty, typmod })
        } else if self.eat_kws(&["rename", "attribute"]) {
            let from = self.ident()?;
            self.expect_kw("to")?;
            let to = self.ident()?;
            Change::Rename { from, to }
        } else {
            return Ok(None);
        };
        if !self.eat_kw("cascade") {
            self.eat_kw("restrict");
        }
        Ok(Some(change))
    }

    /// A role's name, `CURRENT_USER` the session's.
    fn role_or_self(&mut self) -> Result<String> {
        Ok(match self.ident()? {
            r if ["current_user", "current_role", "session_user"].contains(&r.as_str()) => {
                crate::schemas::SELF.to_string()
            }
            r => r,
        })
    }

    /// After `ALTER DOMAIN`.
    fn alter_domain(&mut self) -> Result<Statement> {
        use crate::usertypes::DomainChange as Change;
        let name = self.relation_as(Names::Type)?;
        let change = if self.eat_kws(&["set", "default"]) {
            Change::Default(Some(self.text_of(|p| p.expr())?.1))
        } else if self.eat_kws(&["drop", "default"]) {
            Change::Default(None)
        } else if self.eat_kws(&["set", "not", "null"]) {
            Change::NotNull(true)
        } else if self.eat_kws(&["drop", "not", "null"]) {
            Change::NotNull(false)
        } else if self.eat_kws(&["set", "schema"]) {
            Change::Rename(qualified(&self.ident()?, plain(&name)))
        } else if self.eat_kw("add") {
            let constraint = match self.eat_kw("constraint") {
                true => Some(self.ident()?),
                false => None,
            };
            if self.eat_kws(&["not", "null"]) {
                Change::NotNull(true)
            } else {
                self.expect_kw("check")?;
                Change::Add {
                    name: constraint,
                    text: self.check_text()?,
                    validate: !self.eat_kws(&["not", "valid"]),
                }
            }
        } else if self.eat_kws(&["drop", "constraint"]) {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let name = self.ident()?;
            if !self.eat_kw("cascade") {
                self.eat_kw("restrict");
            }
            Change::Drop { name, if_exists }
        } else if self.eat_kws(&["rename", "constraint"]) {
            let from = self.ident()?;
            self.expect_kw("to")?;
            Change::RenameConstraint {
                from,
                to: self.ident()?,
            }
        } else if self.eat_kws(&["validate", "constraint"]) {
            Change::Validate(self.ident()?)
        } else if self.eat_kws(&["rename", "to"]) {
            Change::Rename(beside(&name, &self.ident()?))
        } else {
            self.expect_kw("owner")?;
            self.expect_kw("to")?;
            Change::Owner(self.role_or_self()?)
        };
        Ok(Statement::AlterDomain { name, change })
    }

    fn alter(&mut self) -> Result<Statement> {
        self.expect_kw("alter")?;
        if self.eat_kw("domain") {
            return self.alter_domain();
        }
        if let Some(kind) = self.routine_word() {
            let routine = self.routine_named(kind)?;
            let change = self.routine_change(&routine.name)?;
            return Ok(Statement::AlterRoutine { routine, change });
        }
        if self.eat_kw("view") {
            return self.alter_view();
        }
        if self.eat_kw("schedule") {
            return self.alter_schedule();
        }
        if self.eat_kws(&["event", "trigger"]) {
            use crate::triggers::events::Change;
            let name = self.ident()?;
            let change = if self.eat_kws(&["rename", "to"]) {
                Change::Rename(self.ident()?)
            } else if self.eat_kws(&["owner", "to"]) {
                Change::Owner(self.role_or_self()?)
            } else if self.eat_kw("disable") {
                Change::Enabled(false)
            } else {
                self.expect_kw("enable")?;
                self.enabled_plainly()?;
                Change::Enabled(true)
            };
            return Ok(Statement::Trigger(Triggers::AlterEvent(name, change)));
        }
        if self.eat_kw("trigger") {
            let name = self.ident()?;
            self.expect_kw("on")?;
            let table = self.relation()?;
            self.expect_kws(&["rename", "to"])?;
            let to = self.ident()?;
            return Ok(Statement::Trigger(Triggers::Rename { table, name, to }));
        }
        if self.eat_kw("schema") {
            let name = self.ident()?;
            if self.eat_kws(&["rename", "to"]) {
                return Ok(Statement::RenameSchema {
                    name,
                    to: self.ident()?,
                });
            }
            self.expect_kw("owner")?;
            self.expect_kw("to")?;
            let owner = self.role_or_self()?;
            return Ok(Statement::SchemaOwner { name, owner });
        }
        if self.eat_kw("server") {
            let name = self.ident()?;
            if self.eat_kw("version") {
                self.string_literal()?;
            }
            self.expect_kw("options")?;
            let changes = self.option_changes()?;
            return Ok(Statement::AlterServer { name, changes });
        }
        if self.eat_kws(&["user", "mapping"]) {
            self.expect_kw("for")?;
            let role = self.mapping_role()?;
            self.expect_kw("server")?;
            let server = self.ident()?;
            self.expect_kw("options")?;
            let changes = self.option_changes()?;
            return Ok(Statement::AlterUserMapping {
                role,
                server,
                changes,
            });
        }
        if self.eat_kw("sequence") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let name = self.relation()?;
            let action = if self.eat_kws(&["rename", "to"]) {
                crate::sequences::AlterSequence::Rename(beside(&name, &self.ident()?))
            } else if self.eat_kws(&["set", "schema"]) {
                crate::sequences::AlterSequence::Rename(qualified(&self.ident()?, plain(&name)))
            } else {
                let options = self.sequence_options(true)?;
                if options.is_empty() {
                    return Err(self.error("expected a sequence option"));
                }
                crate::sequences::AlterSequence::Options(options)
            };
            return Ok(Statement::AlterSequence {
                name,
                action,
                if_exists,
            });
        }
        if self.eat_kw("stream") {
            let name = self.relation()?;
            let action = if self.eat_kw("set") {
                AlterStream::Set(self.option_list()?)
            } else if self.eat_kw("reset") {
                self.expect_op("(")?;
                let keys = self.name_list()?;
                self.expect_op(")")?;
                AlterStream::Reset(keys)
            } else if self.eat_kw("seek") {
                self.expect_kw("group")?;
                let group = self.ident()?;
                self.expect_kw("to")?;
                AlterStream::Seek {
                    group,
                    to: self.signed_int()?,
                }
            } else {
                self.expect_kw("drop")?;
                self.expect_kw("group")?;
                AlterStream::DropGroup(self.ident()?)
            };
            return Ok(Statement::AlterStream { name, action });
        }
        if self.eat_kw("queue") {
            let name = self.relation()?;
            if self.eat_kw("set") {
                let set = self.option_list()?;
                return Ok(Statement::AlterQueue {
                    name,
                    set,
                    reset: false,
                });
            }
            self.expect_kw("reset")?;
            self.expect_op("(")?;
            let keys = self.name_list()?;
            self.expect_op(")")?;
            return Ok(Statement::AlterQueue {
                name,
                set: keys.into_iter().map(|k| (k, String::new())).collect(),
                reset: true,
            });
        }
        if self.eat_kw("collection") {
            let name = self.relation()?;
            let action = if self.eat_kws(&["rename", "to"]) {
                AlterCollection::Rename(beside(&name, &self.ident()?))
            } else if self.eat_kw("reset") {
                self.expect_op("(")?;
                let key = self.ident()?;
                self.expect_op(")")?;
                if key != "schema" {
                    return Err(Error::invalid_parameter(format!(
                        "unrecognized collection option \"{key}\" (schema)"
                    )));
                }
                AlterCollection::ResetSchema
            } else {
                self.expect_kw("set")?;
                let mut options = self.option_list()?;
                match (options.len(), options.pop()) {
                    (1, Some((k, v))) if k == "schema" => AlterCollection::SetSchema(v),
                    _ => {
                        return Err(Error::invalid_parameter(
                            "ALTER COLLECTION … SET takes one option, schema",
                        ));
                    }
                }
            };
            return Ok(Statement::AlterCollection { name, action });
        }
        if self.eat_kw("branch") {
            let name = self.ident()?;
            self.expect_kw("reset")?;
            return Ok(Statement::ResetBranch { name });
        }
        if self.eat_kw("type") {
            return self.alter_type();
        }
        if self.eat_kw("secret") {
            let name = self.ident()?;
            let given = self.secret_given()?;
            return Ok(Statement::AlterSecret { name, given });
        }
        if self.eat_kw("database") {
            let database = self.ident()?;
            if self.eat_kws(&["rename", "to"]) {
                let to = self.ident()?;
                return Ok(Statement::Database(Databases::Rename(database, to)));
            }
            if self.eat_kws(&["owner", "to"]) {
                let to = self.ident()?;
                return Ok(Statement::Database(Databases::Owner(database, to)));
            }
            self.eat_kw("with");
            if self.eat_kws(&["connection", "limit"]) {
                let limit = self.connection_limit()?;
                return Ok(Statement::Database(Databases::Limit(database, limit)));
            }
            if self.eat_kw("reset") {
                let name = self.ident()?;
                return Ok(Statement::AlterDatabaseSet {
                    database,
                    name,
                    value: None,
                });
            }
            self.expect_kw("set")?;
            let name = self.ident()?;
            if !self.eat_op("=") {
                self.expect_kw("to")?;
            }
            let value = match self.next() {
                Some(Token::Word(w) | Token::Str(w) | Token::Number(w)) => w,
                _ => return Err(self.error("expected a value")),
            };
            return Ok(Statement::AlterDatabaseSet {
                database,
                name,
                value: Some(value),
            });
        }
        if self.eat_kws(&["default", "privileges"]) {
            let for_role = if self.eat_kw("for") {
                let _ = self.eat_kw("role") || self.eat_kw("user");
                Some(self.ident()?)
            } else {
                None
            };
            let schemas = if self.eat_kws(&["in", "schema"]) {
                self.name_list()?
            } else {
                Vec::new()
            };
            let revoke = self.eat_kw("revoke");
            if !revoke {
                self.expect_kw("grant")?;
            }
            let option_for = revoke && self.eat_kws(&["grant", "option", "for"]);
            let items = self.privilege_items()?;
            self.expect_kw("on")?;
            let kind = if self.eat_kw("tables") {
                crate::privileges::Kind::Table
            } else if self.eat_kw("functions") || self.eat_kw("routines") {
                crate::privileges::Kind::Function
            } else {
                return Err(Error::feature(
                    "default privileges are for TABLES and FUNCTIONS",
                ));
            };
            let privileges = items
                .iter()
                .try_fold(0u32, |acc, i| i.privilege.map(|p| acc | p));
            self.expect_kw(if revoke { "from" } else { "to" })?;
            let grantees = self.grantees()?;
            let grant_option = if revoke {
                option_for
            } else {
                self.eat_kws(&["with", "grant", "option"])
            };
            return Ok(Statement::AlterDefaultPrivileges {
                kind,
                for_role,
                schemas,
                privileges,
                grantees,
                grant_option,
                revoke,
            });
        }
        if self.eat_kw("role") || self.eat_kw("user") {
            // (`"all"`, quoted, is a role of that name.)
            let all = self.eat_kw("all");
            let name = if all { String::new() } else { self.ident()? };
            let database = match self.eat_kws(&["in", "database"]) {
                true => Some(self.ident()?),
                false => None,
            };
            if all || database.is_some() || self.peek_kw("set") || self.peek_kw("reset") {
                return self.role_setting((!all).then_some(name), database);
            }
            if self.eat_kws(&["rename", "to"]) {
                return Ok(Statement::RenameRole {
                    name,
                    to: self.ident()?,
                });
            }
            return Ok(Statement::AlterRole {
                name,
                options: self.role_options()?,
            });
        }
        if self.eat_kw("index") {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let name = self.relation_as(Names::Index)?;
            self.expect_kw("rename")?;
            self.expect_kw("to")?;
            let to = beside(&name, &self.ident()?);
            return Ok(Statement::RenameIndex {
                name,
                to,
                if_exists,
            });
        }
        self.expect_kw("table")?;
        let table = self.relation()?;
        if self.eat_kw("rename") {
            let change = if self.eat_kw("to") {
                TableChange::Rename(beside(&table, &self.ident()?))
            } else if self.eat_kw("constraint") {
                let from = self.ident()?;
                self.expect_kw("to")?;
                TableChange::RenameConstraint {
                    from,
                    to: self.ident()?,
                }
            } else {
                self.eat_kw("column");
                let from = self.ident()?;
                self.expect_kw("to")?;
                TableChange::RenameColumn {
                    from,
                    to: self.ident()?,
                }
            };
            return Ok(Statement::AlterTable { table, change });
        }
        if self.eat_kws(&["owner", "to"]) {
            return Ok(Statement::AlterTable {
                table,
                change: TableChange::Owner(self.role_or_self()?),
            });
        }
        if self.eat_kws(&["set", "schema"]) {
            return Ok(Statement::AlterTable {
                table,
                change: TableChange::SetSchema(self.ident()?),
            });
        }
        let unsplit = self.eat_kw("unsplit");
        if unsplit || self.eat_kw("split") {
            let rows = if unsplit && self.eat_kw("all") {
                Vec::new()
            } else {
                self.expect_kw("at")?;
                self.expect_kw("values")?;
                let mut rows = Vec::new();
                loop {
                    self.expect_op("(")?;
                    let mut row = vec![self.expr()?];
                    while self.eat_op(",") {
                        row.push(self.expr()?);
                    }
                    self.expect_op(")")?;
                    rows.push(row);
                    if !self.eat_op(",") {
                        break;
                    }
                }
                rows
            };
            return Ok(Statement::AlterTable {
                table,
                change: TableChange::SplitAt { rows, unsplit },
            });
        }
        for on in [true, false] {
            let word = if on { "enable" } else { "disable" };
            if !self.peek_kws(&[word, "trigger"])
                && !["always", "replica"]
                    .iter()
                    .any(|w| self.peek_kws(&[word, w, "trigger"]))
            {
                continue;
            }
            self.expect_kw(word)?;
            self.enabled_plainly()?;
            self.expect_kw("trigger")?;
            let which = match self.eat_kw("all") || self.eat_kw("user") {
                true => crate::triggers::Which::All,
                false => crate::triggers::Which::Named(self.ident()?),
            };
            return Ok(Statement::Trigger(Triggers::Switch { table, which, on }));
        }
        for (words, enable, force) in [
            (
                &["enable", "row", "level", "security"][..],
                Some(true),
                None,
            ),
            (
                &["disable", "row", "level", "security"][..],
                Some(false),
                None,
            ),
            (&["force", "row", "level", "security"][..], None, Some(true)),
            (
                &["no", "force", "row", "level", "security"][..],
                None,
                Some(false),
            ),
        ] {
            if self.eat_kws(words) {
                return Ok(Statement::SetRowSecurity {
                    table,
                    enable,
                    force,
                });
            }
        }
        if self.eat_kws(&["attach", "partition"]) {
            let partition = self.relation()?;
            let bound = self.partition_bound()?;
            return Ok(Statement::AttachPartition {
                table,
                partition,
                bound,
            });
        }
        for (words, drop) in [
            (&["detach", "partition"][..], false),
            (&["drop", "partition"][..], true),
        ] {
            if self.eat_kws(words) {
                let partition = self.relation()?;
                return Ok(Statement::DetachPartition {
                    table,
                    partition,
                    drop,
                });
            }
        }
        if self.eat_kws(&["set", "subject"]) {
            self.expect_op("(")?;
            let mut columns = vec![self.ident()?];
            while self.eat_op(",") {
                columns.push(self.ident()?);
            }
            self.expect_op(")")?;
            return Ok(Statement::SetSubject { table, columns });
        }
        if self.eat_kws(&["drop", "subject"]) {
            return Ok(Statement::SetSubject {
                table,
                columns: Vec::new(),
            });
        }
        if self.eat_kws(&["set", "expiry"]) {
            self.expect_op("(")?;
            let column = self.ident()?;
            self.expect_op(")")?;
            return Ok(Statement::SetExpiry {
                table,
                column: Some(column),
            });
        }
        if self.eat_kws(&["set", "retention"]) {
            self.expect_op("(")?;
            let after = self.expr()?;
            self.expect_op(")")?;
            return Ok(Statement::SetRetention {
                table,
                after: Some(after),
            });
        }
        if self.eat_kws(&["drop", "retention"]) {
            return Ok(Statement::SetRetention { table, after: None });
        }
        if self.eat_kws(&["drop", "expiry"]) {
            return Ok(Statement::SetExpiry {
                table,
                column: None,
            });
        }
        if self.eat_kws(&["set", "storage", "policy"]) {
            if self.eat_kw("none") {
                return Ok(Statement::SetStoragePolicy {
                    table,
                    policy: None,
                });
            }
            self.expect_op("(")?;
            let mut kinds = vec![self.ident()?];
            while self.eat_op(",") {
                kinds.push(self.ident()?);
            }
            self.expect_kw("after")?;
            let after = self.expr()?;
            self.expect_op(")")?;
            return Ok(Statement::SetStoragePolicy {
                table,
                policy: Some((kinds, after)),
            });
        }
        if self.peek_kw("set") && matches!(self.peek_at(1), Some(Token::Op("("))) {
            self.pos += 1;
            let options = self.option_list()?;
            return Ok(Statement::SetTableOptions { table, options });
        }
        if self.eat_kws(&["set", "storage"]) {
            let mut kinds = vec![self.ident()?];
            while self.eat_op(",") {
                kinds.push(self.ident()?);
            }
            let columns = if self.eat_op("(") {
                let cols = self.name_list()?;
                self.expect_op(")")?;
                Some(cols)
            } else {
                None
            };
            return Ok(Statement::SetStorage {
                table,
                kinds,
                columns,
            });
        }
        if self.eat_kws(&["validate", "constraint"]) {
            let change = TableChange::ValidateConstraint(self.ident()?);
            return Ok(Statement::AlterTable { table, change });
        }
        if self.eat_kws(&["alter", "constraint"]) {
            let name = self.ident()?;
            let timing = self.constraint_timing()?;
            if self.peek_kws(&["not", "valid"]) {
                return Err(Error::feature(
                    "constraints cannot be altered to be NOT VALID",
                ));
            }
            return Ok(Statement::AlterTable {
                table,
                change: TableChange::AlterConstraint { name, timing },
            });
        }
        if self.eat_kws(&["drop", "constraint"]) {
            let if_exists = self.eat_kws(&["if", "exists"]);
            let name = self.ident()?;
            let _ = self.eat_kw("restrict") || self.eat_kw("cascade");
            return Ok(Statement::DropConstraint {
                table,
                name,
                if_exists,
            });
        }
        if self.eat_kw("drop") {
            self.eat_kw("column");
            let if_exists = self.eat_kws(&["if", "exists"]);
            let column = self.ident()?;
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::AlterTable {
                table,
                change: TableChange::DropColumn {
                    column,
                    if_exists,
                    cascade,
                },
            });
        }
        if self.eat_kw("alter") {
            // ALTER [COLUMN] c [SET DATA] TYPE t [USING expr]
            self.eat_kw("column");
            let column = self.ident()?;
            if self.eat_kws(&["set", "default"]) {
                let (_, text) = self.text_of(|p| p.expr())?;
                return Ok(Statement::AlterTable {
                    table,
                    change: TableChange::SetDefault {
                        column,
                        default: Some(text),
                    },
                });
            }
            if self.eat_kws(&["drop", "default"]) {
                return Ok(Statement::AlterTable {
                    table,
                    change: TableChange::SetDefault {
                        column,
                        default: None,
                    },
                });
            }
            if let Some(mut change) = self.identity_change()? {
                if let IdentityChange::Add(Auto::Identity { name: Some(n), .. }) = &mut change {
                    *n = beside(&table, n);
                }
                return Ok(Statement::AlterTable {
                    table,
                    change: TableChange::Identity { column, change },
                });
            }
            for (words, not_null) in [
                (&["set", "not", "null"][..], true),
                (&["drop", "not", "null"][..], false),
            ] {
                if self.eat_kws(words) {
                    return Ok(Statement::AlterTable {
                        table,
                        change: TableChange::SetNotNull { column, not_null },
                    });
                }
            }
            // ALTER [COLUMN] v SET MODEL m: an embedding column's model.
            if self.eat_kws(&["set", "model"]) {
                let model = self.ident()?;
                return Ok(Statement::SetColumnModel {
                    table,
                    column,
                    model,
                });
            }
            let _ = self.eat_kws(&["set", "data"]);
            self.expect_kw("type")?;
            let (ty, typmod) = self.data_type()?;
            let (using, using_text) = if self.eat_kw("using") {
                let (e, text) = self.text_of(|p| p.expr())?;
                (Some(e), Some(text))
            } else {
                (None, None)
            };
            let concurrently = self.eat_kw("concurrently");
            return Ok(Statement::AlterColumnType {
                table,
                column,
                ty,
                typmod,
                using,
                using_text,
                concurrently,
            });
        }
        if !self.eat_kw("add") {
            return Err(Error::feature(
                "ALTER TABLE supports ADD, DROP, RENAME and ALTER COLUMN",
            ));
        }
        if ["constraint", "primary", "unique", "check", "foreign"]
            .iter()
            .any(|k| self.peek_kw(k))
        {
            let mut constraint = self.table_constraint()?;
            Self::beside_table(&table, &mut [], std::slice::from_mut(&mut constraint));
            return Ok(Statement::AddConstraint { table, constraint });
        }
        self.eat_kw("column");
        let if_not_exists = self.eat_kws(&["if", "not", "exists"]);
        let mut column = self.column_spec()?;
        Self::beside_table(&table, std::slice::from_mut(&mut column), &mut []);
        Ok(Statement::AddColumn {
            table,
            column,
            if_not_exists,
        })
    }

    fn returning(&mut self) -> Result<Vec<SelectItem>> {
        if self.eat_kw("returning") {
            self.select_items()
        } else {
            Ok(Vec::new())
        }
    }

    fn insert(&mut self) -> Result<Statement> {
        self.expect_kw("insert")?;
        self.expect_kw("into")?;
        let (database, table) = self.written_relation()?;
        let alias = if self.eat_kw("as") {
            Some(self.ident()?)
        } else {
            None
        };
        let columns = if self.peek_op("(") && !matches!(self.peek_at(1), Some(t) if t.is("select"))
        {
            Some(self.ident_list()?)
        } else {
            None
        };
        let overriding = self.overriding()?;
        let source = if self.eat_kws(&["default", "values"]) {
            Query {
                with: None,
                body: SetExpr::Values(vec![vec![]]),
                order_by: vec![],
                limit: None,
                offset: None,
                locking: Vec::new(),
            }
        } else {
            self.query()?
        };
        let on_conflict = if self.eat_kws(&["on", "conflict"]) {
            Some(Box::new(self.on_conflict()?))
        } else {
            None
        };
        in_database(
            database,
            Statement::Insert {
                table,
                alias,
                columns,
                overriding,
                source,
                on_conflict,
                returning: self.returning()?,
            },
        )
    }

    /// `[OVERRIDING SYSTEM | USER VALUE]`.
    fn overriding(&mut self) -> Result<Option<crate::ast::Overriding>> {
        if !self.eat_kw("overriding") {
            return Ok(None);
        }
        let o = if self.eat_kw("system") {
            crate::ast::Overriding::System
        } else {
            self.expect_kw("user")?;
            crate::ast::Overriding::User
        };
        self.expect_kw("value")?;
        Ok(Some(o))
    }

    /// `ON CONFLICT`'s rest: `[(part, …) [WHERE …] | ON CONSTRAINT name]
    /// DO NOTHING | DO UPDATE SET … [WHERE …]`.
    fn on_conflict(&mut self) -> Result<OnConflict> {
        let target = if self.eat_kws(&["on", "constraint"]) {
            ConflictTarget::Constraint(self.ident()?)
        } else if self.eat_op("(") {
            let mut parts = Vec::new();
            loop {
                // A column's name, or an expression (in parentheses, as
                // an index's).
                parts.push(self.expr()?);
                if !self.eat_op(",") {
                    break;
                }
            }
            self.expect_op(")")?;
            let filter = if self.eat_kw("where") {
                Some(self.expr()?)
            } else {
                None
            };
            ConflictTarget::Parts { parts, filter }
        } else {
            ConflictTarget::Any
        };
        self.expect_kw("do")?;
        let action = if self.eat_kw("nothing") {
            ConflictAction::Nothing
        } else {
            self.expect_kw("update")?;
            self.expect_kw("set")?;
            let assignments = self.assignments()?;
            let filter = if self.eat_kw("where") {
                Some(self.expr()?)
            } else {
                None
            };
            ConflictAction::Update {
                assignments,
                filter,
            }
        };
        Ok(OnConflict { target, action })
    }

    /// `col = expr, …` (`col[i] = x`: the column with element i replaced)
    /// of an `UPDATE`'s or an upsert's `SET`.
    fn assignments(&mut self) -> Result<Vec<(String, Expr)>> {
        let mut assignments = Vec::new();
        loop {
            if self.eat_op("(") {
                self.row_assignment(&mut assignments)?;
                if !self.eat_op(",") {
                    break;
                }
                continue;
            }
            let col = self.ident()?;
            // `col[i] = x`: the column set to itself with element i
            // replaced.
            let index = if self.eat_op("[") {
                let i = self.expr()?;
                self.expect_op("]")?;
                Some(i)
            } else {
                None
            };
            // `col.a.b = x`: the column with that field replaced, one set
            // before in the same list kept.
            let mut path = Vec::new();
            while index.is_none() && self.eat_op(".") {
                path.push(self.ident()?);
            }
            self.expect_op("=")?;
            let value = self.expr()?;
            if !path.is_empty() {
                let before = assignments
                    .iter()
                    .position(|(c, e)| *c == col && matches!(e, Expr::WithField { .. }));
                let base = match before {
                    Some(i) => assignments.remove(i).1,
                    None => Expr::Column {
                        table: Some(crate::ast::ASSIGNED.into()),
                        name: col.clone(),
                    },
                };
                assignments.push((col, with_field(base, &path, value)));
                if !self.eat_op(",") {
                    break;
                }
                continue;
            }
            let value = match index {
                Some(index) => Expr::WithElement {
                    expr: Box::new(Expr::Column {
                        table: Some(crate::ast::ASSIGNED.into()),
                        name: col.clone(),
                    }),
                    index: Box::new(index),
                    value: Box::new(value),
                },
                None => value,
            };
            assignments.push((col, value));
            if !self.eat_op(",") {
                break;
            }
        }
        Ok(assignments)
    }

    /// `a, b) = (x, y) | ROW (x, y) | (SELECT …)` after `SET (`: a value
    /// a column; a query's row made a scalar subquery a column.
    fn row_assignment(&mut self, out: &mut Vec<(String, Expr)>) -> Result<()> {
        let mut names = vec![self.ident()?];
        while self.eat_op(",") {
            names.push(self.ident()?);
        }
        self.expect_op(")")?;
        self.expect_op("=")?;
        let row = self.eat_kw("row");
        self.expect_op("(")?;
        let mismatch = || Error::syntax("number of columns does not match number of values");
        if !row && ["select", "with", "values"].iter().any(|k| self.peek_kw(k)) {
            let query = self.query()?;
            self.expect_op(")")?;
            if let SetExpr::Select(s) = &query.body
                && s.items.iter().all(|i| matches!(i, SelectItem::Expr { .. }))
                && s.items.len() != names.len()
            {
                return Err(mismatch());
            }
            let fields: Vec<String> = (1..=names.len()).map(|n| format!("\u{1}{n}")).collect();
            for (name, field) in names.into_iter().zip(&fields) {
                let one = Select {
                    items: vec![SelectItem::Expr {
                        expr: Expr::Column {
                            table: None,
                            name: field.clone(),
                        },
                        alias: None,
                    }],
                    from: vec![TableRef::Subquery {
                        query: Box::new(query.clone()),
                        alias: "\u{1}row".into(),
                        columns: fields.clone(),
                    }],
                    ..Select::default()
                };
                out.push((
                    name,
                    Expr::Subquery(Box::new(Query {
                        with: None,
                        body: SetExpr::Select(Box::new(one)),
                        order_by: vec![],
                        limit: None,
                        offset: None,
                        locking: Vec::new(),
                    })),
                ));
            }
            return Ok(());
        }
        let mut values = vec![self.expr()?];
        while self.eat_op(",") {
            values.push(self.expr()?);
        }
        self.expect_op(")")?;
        if values.len() != names.len() {
            return Err(mismatch());
        }
        out.extend(names.into_iter().zip(values));
        Ok(())
    }

    /// `item, …` of a `FROM`.
    fn table_refs(&mut self) -> Result<Vec<TableRef>> {
        let mut from = vec![self.table_ref()?];
        while self.eat_op(",") {
            from.push(self.table_ref()?);
        }
        Ok(from)
    }

    /// `MERGE INTO t [[AS] alias] USING source ON condition WHEN …`.
    fn merge(&mut self) -> Result<Statement> {
        self.expect_kw("merge")?;
        self.expect_kw("into")?;
        let (database, table) = self.written_relation()?;
        let alias = self.dml_alias("using")?;
        self.expect_kw("using")?;
        let source = Box::new(self.table_ref()?);
        self.expect_kw("on")?;
        let on = self.expr()?;
        let mut clauses = Vec::new();
        while self.eat_kw("when") {
            let kind = if self.eat_kw("matched") {
                MergeKind::Matched
            } else {
                self.expect_kw("not")?;
                self.expect_kw("matched")?;
                if self.eat_kws(&["by", "source"]) {
                    MergeKind::NotMatchedBySource
                } else {
                    let _ = self.eat_kws(&["by", "target"]);
                    MergeKind::NotMatched
                }
            };
            let condition = if self.eat_kw("and") {
                Some(self.expr()?)
            } else {
                None
            };
            self.expect_kw("then")?;
            let action = if self.eat_kws(&["do", "nothing"]) {
                MergeAction::Nothing
            } else if kind == MergeKind::NotMatched {
                self.expect_kw("insert")?;
                let columns = if self.peek_op("(") {
                    Some(self.ident_list()?)
                } else {
                    None
                };
                let overriding = self.overriding()?;
                let values = if self.eat_kws(&["default", "values"]) {
                    None
                } else {
                    self.expect_kw("values")?;
                    self.expect_op("(")?;
                    let mut values = vec![self.expr()?];
                    while self.eat_op(",") {
                        values.push(self.expr()?);
                    }
                    self.expect_op(")")?;
                    Some(values)
                };
                MergeAction::Insert {
                    columns,
                    overriding,
                    values,
                }
            } else if self.eat_kw("delete") {
                MergeAction::Delete
            } else {
                self.expect_kw("update")?;
                self.expect_kw("set")?;
                MergeAction::Update(self.assignments()?)
            };
            clauses.push(MergeWhen {
                kind,
                condition,
                action,
            });
        }
        if clauses.is_empty() {
            return Err(self.error("expected WHEN"));
        }
        in_database(
            database,
            Statement::Merge {
                table,
                alias,
                source,
                on,
                clauses,
                returning: self.returning()?,
            },
        )
    }

    fn update(&mut self) -> Result<Statement> {
        self.expect_kw("update")?;
        let (database, table) = self.written_relation()?;
        let alias = self.dml_alias("set")?;
        self.expect_kw("set")?;
        let assignments = self.assignments()?;
        let from = if self.eat_kw("from") {
            self.table_refs()?
        } else {
            Vec::new()
        };
        let filter = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        in_database(
            database,
            Statement::Update {
                table,
                alias,
                assignments,
                from,
                filter,
                returning: self.returning()?,
            },
        )
    }

    /// `[AS] alias` after `UPDATE t` / `DELETE FROM t` (not the keyword
    /// `next` that follows, nor `RETURNING`).
    fn dml_alias(&mut self, next: &str) -> Result<Option<String>> {
        if self.eat_kw("as") {
            return Ok(Some(self.ident()?));
        }
        match self.peek() {
            Some(Token::Word(w))
                if w != next
                    && !matches!(w.as_str(), "returning" | "using")
                    && !RESERVED.contains(&w.as_str()) =>
            {
                Ok(Some(self.ident()?))
            }
            Some(Token::Quoted(_)) => Ok(Some(self.ident()?)),
            _ => Ok(None),
        }
    }

    fn delete(&mut self) -> Result<Statement> {
        self.expect_kw("delete")?;
        self.expect_kw("from")?;
        let (database, table) = self.written_relation()?;
        let alias = self.dml_alias("where")?;
        let using = if self.eat_kw("using") {
            self.table_refs()?
        } else {
            Vec::new()
        };
        let filter = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        in_database(
            database,
            Statement::Delete {
                table,
                alias,
                using,
                filter,
                returning: self.returning()?,
            },
        )
    }

    /// `GROUP BY [ALL | DISTINCT] item, …`: the keys, and — when an item is
    /// `GROUPING SETS (…)`, `ROLLUP (…)`, `CUBE (…)` or `()` — the sets,
    /// each its keys' positions (the items' sets crossed, as SQL's).
    fn group_by_clause(&mut self) -> Result<(Vec<Expr>, Option<Vec<Vec<usize>>>)> {
        use crate::grouping_sets::{MOST_KEYS, MOST_SETS};
        let distinct = self.eat_kw("distinct");
        if !distinct {
            self.eat_kw("all");
        }
        let mut items = vec![self.group_item()?];
        while self.eat_op(",") {
            items.push(self.group_item()?);
        }
        if items.iter().all(|i| matches!(i, GroupItem::Key(_))) {
            let keys = items
                .into_iter()
                .map(|i| match i {
                    GroupItem::Key(e) => e,
                    GroupItem::Sets(_) => unreachable!("all keys"),
                })
                .collect();
            return Ok((keys, None));
        }
        let mut keys: Vec<Expr> = Vec::new();
        let mut sets: Vec<Vec<usize>> = vec![vec![]];
        for item in items {
            let item_sets = match item {
                GroupItem::Key(e) => vec![vec![e]],
                GroupItem::Sets(s) => s,
            };
            let mut next = Vec::new();
            for s in &sets {
                for t in &item_sets {
                    let mut u = s.clone();
                    for e in t {
                        let k = match keys.iter().position(|x| x == e) {
                            Some(k) => k,
                            None => {
                                keys.push(e.clone());
                                keys.len() - 1
                            }
                        };
                        if !u.contains(&k) {
                            u.push(k);
                        }
                    }
                    next.push(u);
                    if next.len() > MOST_SETS {
                        return Err(Error::statement_too_complex(format!(
                            "too many grouping sets present (more than {MOST_SETS})"
                        )));
                    }
                }
            }
            sets = next;
        }
        if keys.len() > MOST_KEYS {
            return Err(Error::program_limit(format!(
                "GROUP BY with grouping sets names at most {MOST_KEYS} keys"
            )));
        }
        if distinct {
            let mut seen: Vec<Vec<usize>> = Vec::new();
            sets.retain(|s| {
                let mut k = s.clone();
                k.sort_unstable();
                let new = !seen.contains(&k);
                if new {
                    seen.push(k);
                }
                new
            });
        }
        Ok((keys, Some(sets)))
    }

    /// One item of `GROUP BY`: a key, or the sets of `()`, `ROLLUP`,
    /// `CUBE` or `GROUPING SETS`.
    fn group_item(&mut self) -> Result<GroupItem> {
        let call = |p: &Self, kw: &str| p.peek_kw(kw) && p.peek_at(1) == Some(&Token::Op("("));
        if self.peek_op("(") && self.peek_at(1) == Some(&Token::Op(")")) {
            self.pos += 2;
            return Ok(GroupItem::Sets(vec![vec![]]));
        }
        if call(self, "rollup") {
            self.pos += 1;
            let elems = self.group_elements()?;
            // (a, b, c): (a, b, c), (a, b), (a), ().
            let sets = (0..=elems.len())
                .rev()
                .map(|n| elems[..n].concat())
                .collect();
            return Ok(GroupItem::Sets(sets));
        }
        if call(self, "cube") {
            self.pos += 1;
            let elems = self.group_elements()?;
            if elems.len() > 12 {
                return Err(Error::program_limit("CUBE is limited to 12 elements"));
            }
            // Every subset, the whole first.
            let n = elems.len();
            let sets = (0..1usize << n)
                .rev()
                .map(|m| {
                    (0..n)
                        .filter(|i| m & (1 << (n - 1 - i)) != 0)
                        .flat_map(|i| elems[i].clone())
                        .collect()
                })
                .collect();
            return Ok(GroupItem::Sets(sets));
        }
        if self.peek_kws(&["grouping", "sets"]) && self.peek_at(2) == Some(&Token::Op("(")) {
            self.pos += 3;
            let mut sets = Vec::new();
            loop {
                // A set of its own in parentheses is a list of keys.
                let item = if self.peek_op("(") {
                    match self.group_element()? {
                        Some(keys) => GroupItem::Sets(vec![keys]),
                        None => self.group_item()?,
                    }
                } else {
                    self.group_item()?
                };
                match item {
                    GroupItem::Key(e) => sets.push(vec![e]),
                    GroupItem::Sets(s) => sets.extend(s),
                }
                if sets.len() > crate::grouping_sets::MOST_SETS {
                    return Err(Error::statement_too_complex(
                        "too many grouping sets present",
                    ));
                }
                if !self.eat_op(",") {
                    break;
                }
            }
            self.expect_op(")")?;
            return Ok(GroupItem::Sets(sets));
        }
        Ok(GroupItem::Key(self.expr()?))
    }

    /// `ROLLUP`'s or `CUBE`'s `(element, …)`: each a key or a
    /// parenthesized list of keys.
    fn group_elements(&mut self) -> Result<Vec<Vec<Expr>>> {
        self.expect_op("(")?;
        let mut elems = Vec::new();
        loop {
            elems.push(match self.group_element()? {
                Some(keys) => keys,
                None => vec![self.expr()?],
            });
            if !self.eat_op(",") {
                break;
            }
        }
        self.expect_op(")")?;
        Ok(elems)
    }

    /// At `(`: a parenthesized list of keys (`()` none), when it is one —
    /// followed by `,` or `)` —, else `None` with nothing read (it is an
    /// expression in parentheses, `(a + b) * 2`).
    fn group_element(&mut self) -> Result<Option<Vec<Expr>>> {
        if !self.peek_op("(") {
            return Ok(None);
        }
        let save = self.pos;
        self.pos += 1;
        let mut keys = Vec::new();
        if !self.eat_op(")") {
            let first = self.pos;
            let listed = (|| -> Result<()> {
                keys.push(self.expr()?);
                while self.eat_op(",") {
                    keys.push(self.expr()?);
                }
                self.expect_op(")")
            })();
            if let Err(e) = listed {
                // Its first key not an expression: the expression in
                // parentheses tried next fails there too, read again.
                if keys.is_empty() {
                    self.failed.push((first, e));
                }
                self.pos = save;
                return Ok(None);
            }
        }
        if self.peek_op(",") || self.peek_op(")") {
            Ok(Some(keys))
        } else {
            self.pos = save;
            Ok(None)
        }
    }

    /// `TRUNCATE [TABLE] [ONLY] name [*], … [CONTINUE | RESTART IDENTITY]
    /// [CASCADE | RESTRICT]`.
    fn truncate(&mut self) -> Result<Statement> {
        self.expect_kw("truncate")?;
        self.eat_kw("table");
        let (mut tables, mut only) = (Vec::new(), false);
        loop {
            only |= self.eat_kw("only");
            tables.push(self.relation()?);
            self.eat_op("*");
            if !self.eat_op(",") {
                break;
            }
        }
        let restart =
            !self.eat_kws(&["continue", "identity"]) && self.eat_kws(&["restart", "identity"]);
        let cascade = self.eat_kw("cascade");
        if !cascade {
            self.eat_kw("restrict");
        }
        Ok(Statement::Truncate {
            tables,
            only,
            cascade,
            restart,
        })
    }

    // --------------------------------------------------------------- queries

    /// `ALL` / `DISTINCT` after a set operator: whether `ALL`.
    fn set_quantifier(&mut self) -> bool {
        let all = self.eat_kw("all");
        if !all {
            self.eat_kw("distinct");
        }
        all
    }

    fn with_clause(&mut self) -> Result<Option<With>> {
        if !self.eat_kw("with") {
            return Ok(None);
        }
        let (recursive, ctes) = self.ctes(false)?;
        let ctes = ctes
            .into_iter()
            .map(|c| match c {
                StatementCte::Query(c) => c,
                StatementCte::Modifying { .. } => unreachable!("refused by ctes"),
            })
            .collect();
        Ok(Some(With { recursive, ctes }))
    }

    /// After `WITH`: `[RECURSIVE]` and the CTEs — data-modifying ones only
    /// when `top` (the statement's own `WITH`, as PostgreSQL's).
    fn ctes(&mut self, top: bool) -> Result<(bool, Vec<StatementCte>)> {
        let recursive = self.eat_kw("recursive");
        let mut ctes = Vec::new();
        loop {
            let name = self.ident()?;
            // (A recursive one reads itself; any, those before it.)
            if recursive {
                self.with.push(name.clone());
            }
            let columns = self.column_aliases()?;
            let key = if self.eat_kws(&["using", "key"]) {
                Some(self.cte_key()?)
            } else {
                None
            };
            self.expect_kw("as")?;
            // Planner hints; every CTE is materialized here.
            let _ = self.eat_kw("materialized") || self.eat_kws(&["not", "materialized"]);
            self.expect_op("(")?;
            if ["insert", "update", "delete", "merge"]
                .iter()
                .any(|k| self.peek_kw(k))
            {
                if !top {
                    return Err(Error::feature(
                        "WITH clause containing a data-modifying statement must be at the top level",
                    ));
                }
                if key.is_some() {
                    return Err(Error::syntax(
                        "USING KEY is only for a recursive query's CTE",
                    ));
                }
                let statement = Box::new(self.statement()?);
                self.expect_op(")")?;
                ctes.push(StatementCte::Modifying {
                    name,
                    columns,
                    statement,
                });
            } else {
                let query = self.query()?;
                self.expect_op(")")?;
                let search = self.cte_search()?;
                let cycle = self.cte_cycle()?;
                ctes.push(StatementCte::Query(Cte {
                    name,
                    columns,
                    query: Box::new(query),
                    search,
                    cycle,
                    key,
                }));
            }
            if !recursive && let Some(c) = ctes.last() {
                self.with.push(match c {
                    StatementCte::Query(c) => c.name.clone(),
                    StatementCte::Modifying { name, .. } => name.clone(),
                });
            }
            if !self.eat_op(",") {
                return Ok((recursive, ctes));
            }
        }
    }

    /// After `USING KEY`: `(item [, item …])`, an item a column or
    /// `min(column)` / `max(column)` / `sum(column)`.
    fn cte_key(&mut self) -> Result<Vec<CteKey>> {
        self.expect_op("(")?;
        let mut out = Vec::new();
        loop {
            let first = self.ident()?;
            if self.eat_op("(") {
                let column = self.ident()?;
                self.expect_op(")")?;
                out.push(CteKey {
                    column,
                    agg: Some(first),
                });
            } else {
                out.push(CteKey {
                    column: first,
                    agg: None,
                });
            }
            if !self.eat_op(",") {
                break;
            }
        }
        self.expect_op(")")?;
        Ok(out)
    }

    /// After a CTE: `SEARCH DEPTH | BREADTH FIRST BY columns SET column`.
    fn cte_search(&mut self) -> Result<Option<CteSearch>> {
        if !self.eat_kw("search") {
            return Ok(None);
        }
        let breadth = if self.eat_kw("breadth") {
            true
        } else {
            self.expect_kw("depth")?;
            false
        };
        self.expect_kw("first")?;
        self.expect_kw("by")?;
        let by = self.names()?;
        self.expect_kw("set")?;
        let set = self.ident()?;
        Ok(Some(CteSearch { breadth, by, set }))
    }

    /// After a CTE (and its `SEARCH`): `CYCLE columns SET mark [TO value
    /// DEFAULT value] USING path`.
    fn cte_cycle(&mut self) -> Result<Option<Box<CteCycle>>> {
        if !self.eat_kw("cycle") {
            return Ok(None);
        }
        let columns = self.names()?;
        self.expect_kw("set")?;
        let set = self.ident()?;
        let (to, default) = if self.eat_kw("to") {
            let to = self.expr()?;
            self.expect_kw("default")?;
            (to, self.expr()?)
        } else {
            (
                Expr::Literal(Value::Bool(true)),
                Expr::Literal(Value::Bool(false)),
            )
        };
        self.expect_kw("using")?;
        let using = self.ident()?;
        Ok(Some(Box::new(CteCycle {
            columns,
            set,
            to,
            default,
            using,
        })))
    }

    /// `name [, name …]` (no parentheses).
    fn names(&mut self) -> Result<Vec<String>> {
        let mut out = vec![self.ident()?];
        while self.eat_op(",") {
            out.push(self.ident()?);
        }
        Ok(out)
    }

    /// A statement beginning with `WITH`: a query — or, with a
    /// data-modifying CTE or before `INSERT`, `UPDATE` or `DELETE`, a
    /// [`Statement::WithStatement`].
    fn with_statement(&mut self) -> Result<Statement> {
        let start = self.pos;
        let with = self.with.len();
        self.expect_kw("with")?;
        // Its queries are inside the statement's (`SELECT … INTO` is not
        // theirs).
        self.queries += 1;
        let parsed = self.ctes(true);
        self.queries -= 1;
        let (recursive, ctes) = parsed?;
        for (i, c) in ctes.iter().enumerate() {
            let name = |c: &StatementCte| match c {
                StatementCte::Query(c) => c.name.clone(),
                StatementCte::Modifying { name, .. } => name.clone(),
            };
            if ctes[..i].iter().any(|d| name(d) == name(c)) {
                return Err(Error::duplicate_alias(format!(
                    "WITH query name \"{}\" specified more than once",
                    name(c)
                )));
            }
        }
        let modifying = ctes
            .iter()
            .any(|c| matches!(c, StatementCte::Modifying { .. }));
        let dml = ["insert", "update", "delete", "merge"]
            .iter()
            .any(|k| self.peek_kw(k));
        if !modifying && !dml {
            // A query: parsed again, as one.
            self.pos = start;
            self.with.truncate(with);
            return self.query_statement();
        }
        let body = if dml {
            self.statement()?
        } else {
            match self.query_statement()? {
                q @ Statement::Query(_) => q,
                _ => {
                    return Err(Error::feature("SELECT … INTO after a data-modifying WITH"));
                }
            }
        };
        self.with.truncate(with);
        Ok(Statement::WithStatement {
            recursive,
            ctes,
            body: Box::new(body),
        })
    }

    /// Whether a query starts here (inside parentheses): `SELECT`,
    /// `VALUES`, `WITH`, or a parenthesised query a set operation, an
    /// `ORDER BY` or a `LIMIT` goes on from (`((SELECT 1) UNION (SELECT
    /// 2))`).
    fn at_query(&self) -> bool {
        self.query_at(0, 0)
    }

    /// [`at_query`](Self::at_query) `n` tokens ahead; `depth`: the
    /// parentheses looked into (a bound, so nesting costs no more).
    fn query_at(&self, n: usize, depth: usize) -> bool {
        if self.peek_kw_at(n, "select")
            || self.peek_kw_at(n, "values")
            || self.peek_kw_at(n, "with")
        {
            return true;
        }
        if depth >= 32 || self.peek_at(n) != Some(&Token::Op("(")) {
            return false;
        }
        // The group's closing parenthesis, and what follows it.
        let close = self.closes[self.pos + n];
        if close == usize::MAX {
            return false;
        }
        let close = close - self.pos;
        let goes_on = [
            ")",
            "union",
            "except",
            "intersect",
            "order",
            "limit",
            "offset",
            "fetch",
            "for",
        ]
        .iter()
        .any(|k| match self.peek_at(close + 1) {
            Some(Token::Op(o)) => o == k,
            Some(t) => t.is(k),
            None => false,
        });
        goes_on && self.query_at(n + 1, depth + 1)
    }

    fn query(&mut self) -> Result<Query> {
        let frame = self.enter(QUERY_WEIGHT)?;
        self.queries += 1;
        let with = self.with.len();
        let r = self.query_body();
        self.with.truncate(with);
        self.queries -= 1;
        self.leave(frame, r)
    }

    /// A statement that is a query — or, with `SELECT … INTO name`, the
    /// `CREATE TABLE name AS` of it (PostgreSQL's).
    fn query_statement(&mut self) -> Result<Statement> {
        self.locks = false;
        let query = Box::new(self.query()?);
        Ok(match self.into.take() {
            Some(name) => Statement::CreateTableAs {
                name,
                columns: vec![],
                query,
                if_not_exists: false,
                options: vec![],
                with_data: true,
            },
            None if self.locks => Statement::Locking(query),
            None => Statement::Query(*query),
        })
    }

    /// Whether a locking clause comes: `FOR UPDATE` and the like.
    fn peek_locking(&self) -> bool {
        self.peek_kw("for")
            && ["update", "no", "share", "key", "read"]
                .iter()
                .any(|k| self.peek_kw_at(1, k))
    }

    /// `FOR { UPDATE | NO KEY UPDATE | SHARE | KEY SHARE } [OF t, …]
    /// [NOWAIT | SKIP LOCKED]`, one or more, to `out` — or the standard's
    /// `FOR READ ONLY`, which says nothing.
    fn locking_clauses(&mut self, out: &mut Vec<Locking>) -> Result<()> {
        use crate::claims::Strength;
        while self.peek_locking() {
            self.pos += 1;
            if self.eat_kws(&["read", "only"]) {
                return Ok(());
            }
            let strength = if self.eat_kw("update") {
                Strength::Update
            } else if self.eat_kws(&["no", "key", "update"]) {
                Strength::NoKeyUpdate
            } else if self.eat_kw("share") {
                Strength::Share
            } else if self.eat_kws(&["key", "share"]) {
                Strength::KeyShare
            } else {
                return Err(self.error("expected UPDATE, NO KEY UPDATE, SHARE or KEY SHARE"));
            };
            let mut of = Vec::new();
            if self.eat_kw("of") {
                loop {
                    of.push(self.ident()?);
                    if self.peek() == Some(&Token::Op(".")) {
                        return Err(Error::syntax(format!(
                            "{} must specify unqualified relation names",
                            strength.sql()
                        )));
                    }
                    if !self.eat_op(",") {
                        break;
                    }
                }
            }
            let wait = if self.eat_kws(&["skip", "locked"]) {
                LockWait::Skip
            } else if self.eat_kw("nowait") {
                LockWait::Nowait
            } else {
                LockWait::Block
            };
            self.locks = true;
            out.push(Locking { strength, of, wait });
        }
        Ok(())
    }

    /// After a select list: `INTO [TABLE] name`, only in the statement's
    /// own query, once.
    fn select_into(&mut self) -> Result<()> {
        if !self.eat_kw("into") {
            return Ok(());
        }
        if self.queries != 1 || self.into.is_some() {
            return Err(self.error("SELECT … INTO is not allowed here"));
        }
        if ["temporary", "temp", "unlogged"]
            .iter()
            .any(|k| self.peek_kw(k))
        {
            return Err(Error::feature(
                "SELECT … INTO a temporary or unlogged table: nucleus has neither",
            ));
        }
        self.eat_kw("table");
        self.into = Some(self.new_relation()?);
        Ok(())
    }

    fn query_body(&mut self) -> Result<Query> {
        let with = self.with_clause()?;
        // INTERSECT binds tighter than UNION and EXCEPT (as in PostgreSQL).
        let mut body = self.intersect_term()?;
        loop {
            let op = if self.eat_kw("union") {
                SetOp::Union
            } else if self.eat_kw("except") {
                SetOp::Except
            } else {
                break;
            };
            let all = self.set_quantifier();
            let right = self.intersect_term()?;
            self.link(SET_OP_WEIGHT)?;
            body = SetExpr::SetOp {
                op,
                left: Box::new(body),
                right: Box::new(right),
                all,
            };
        }
        let order_by = if self.eat_kws(&["order", "by"]) {
            self.order_items()?
        } else {
            Vec::new()
        };
        let (mut limit, mut offset) = (None, None);
        // (A locking clause before the limits or after them.)
        let mut locking = Vec::new();
        self.locking_clauses(&mut locking)?;
        for _ in 0..2 {
            if self.eat_kw("limit") {
                limit = if self.eat_kw("all") {
                    None
                } else {
                    Some(self.expr()?)
                };
            } else if self.eat_kw("offset") {
                offset = Some(self.expr()?);
                let _ = self.eat_kw("rows") || self.eat_kw("row");
            } else if limit.is_none() && self.eat_kw("fetch") {
                // SQL's FETCH { FIRST | NEXT } [n] { ROW | ROWS } ONLY: a limit
                // (one row without n).
                if !(self.eat_kw("first") || self.eat_kw("next")) {
                    return Err(self.error("expected FIRST or NEXT"));
                }
                let n = if self.peek_kw("row") || self.peek_kw("rows") {
                    Expr::Literal(Value::Int(1))
                } else {
                    self.expr()?
                };
                if !(self.eat_kw("rows") || self.eat_kw("row")) {
                    return Err(self.error("expected ROWS"));
                }
                if self.eat_kws(&["with", "ties"]) {
                    return Err(Error::feature("FETCH … WITH TIES is not supported"));
                }
                self.expect_kw("only")?;
                limit = Some(n);
            }
        }
        if locking.is_empty() {
            self.locking_clauses(&mut locking)?;
        }
        Ok(Query {
            with,
            body,
            order_by,
            limit,
            offset,
            locking,
        })
    }

    fn intersect_term(&mut self) -> Result<SetExpr> {
        let mut body = self.set_term()?;
        while self.eat_kw("intersect") {
            let all = self.set_quantifier();
            let right = self.set_term()?;
            self.link(SET_OP_WEIGHT)?;
            body = SetExpr::SetOp {
                op: SetOp::Intersect,
                left: Box::new(body),
                right: Box::new(right),
                all,
            };
        }
        Ok(body)
    }

    fn set_term(&mut self) -> Result<SetExpr> {
        if self.eat_op("(") {
            let q = self.query()?;
            self.expect_op(")")?;
            if q.with.is_none()
                && q.order_by.is_empty()
                && q.limit.is_none()
                && q.offset.is_none()
                && q.locking.is_empty()
            {
                return Ok(q.body);
            }
            // A member with its own WITH, ORDER BY or LIMIT: the rows of
            // that query, `SELECT * FROM (query) AS __member`.
            return Ok(SetExpr::Select(Box::new(Select {
                distinct: false,
                distinct_on: Vec::new(),
                items: vec![SelectItem::Wildcard],
                from: vec![TableRef::Subquery {
                    query: Box::new(q),
                    alias: "__member".into(),
                    columns: Vec::new(),
                }],
                filter: None,
                group_by: Vec::new(),
                grouping_sets: None,
                having: None,
                windows: Vec::new(),
            })));
        }
        if self.eat_kw("values") {
            let mut rows = Vec::new();
            loop {
                self.expect_op("(")?;
                let mut row = Vec::new();
                self.item(&mut row)?;
                while self.eat_op(",") {
                    self.item(&mut row)?;
                }
                self.expect_op(")")?;
                rows.push(row);
                if !self.eat_op(",") {
                    break;
                }
            }
            return Ok(SetExpr::Values(rows));
        }
        self.expect_kw("select")?;
        let mut distinct = self.eat_kw("distinct");
        let mut distinct_on = Vec::new();
        if !distinct {
            self.eat_kw("all");
        } else if self.eat_kw("on") {
            distinct = false;
            self.expect_op("(")?;
            loop {
                distinct_on.push(self.expr()?);
                if !self.eat_op(",") {
                    break;
                }
            }
            self.expect_op(")")?;
        }
        // (`SELECT FROM t`: rows of no columns, for `EXISTS`.)
        let none = !distinct && distinct_on.is_empty() && self.at_select_end();
        let mut items = match none {
            true => Vec::new(),
            false => self.select_items()?,
        };
        self.select_into()?;
        let from = if self.eat_kw("from") {
            self.table_refs()?
        } else {
            Vec::new()
        };
        // `record.*`, where `FROM` names no such table.
        if self.variables.is_some() {
            let mut all = Vec::with_capacity(items.len());
            for i in items {
                if let SelectItem::QualifiedWildcard(t) = &i
                    && !from.iter().any(|r| names_table(r, t))
                    && let Some(fields) = self.record_fields(t)?
                {
                    all.extend(fields.into_iter().map(|(n, expr)| SelectItem::Expr {
                        expr,
                        alias: Some(n),
                    }));
                } else {
                    all.push(i);
                }
            }
            items = all;
        }
        let filter = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        let (group_by, grouping_sets) = if self.eat_kws(&["group", "by"]) {
            self.group_by_clause()?
        } else {
            (Vec::new(), None)
        };
        let having = if self.eat_kw("having") {
            Some(self.expr()?)
        } else {
            None
        };
        let mut windows = Vec::new();
        if self.eat_kw("window") {
            loop {
                let name = self.ident()?;
                self.expect_kw("as")?;
                self.expect_op("(")?;
                windows.push((name, self.window_spec()?));
                if !self.eat_op(",") {
                    break;
                }
            }
        }
        Ok(SetExpr::Select(Box::new(Select {
            distinct,
            distinct_on,
            items,
            from,
            filter,
            group_by,
            grouping_sets,
            having,
            windows,
        })))
    }

    /// A graph algorithm's call after its `(` (§M17 GR1): the graph's
    /// name, then options `name => value`.
    fn graph_call(&mut self, function: String) -> Result<TableRef> {
        let graph = match self.peek() {
            Some(Token::Str(_)) => {
                self.note(self.pos, Names::Exact);
                crate::schemas::of_exact(&self.string()?)?
            }
            _ => self.relation()?,
        };
        let mut args = Vec::new();
        while self.eat_op(",") {
            let name = self.ident()?;
            self.expect_op("=>")?;
            args.push((name, self.expr()?));
        }
        self.expect_op(")")?;
        let alias = self.alias()?;
        let columns = if alias.is_some() {
            self.column_aliases()?
        } else {
            Vec::new()
        };
        Ok(TableRef::GraphCall(Box::new(GraphCall {
            function,
            graph,
            args,
            alias,
            columns,
        })))
    }

    /// A window's contents, after its `(`, through its `)`.
    fn window_spec(&mut self) -> Result<WindowSpec> {
        let mut spec = WindowSpec::default();
        let clause = ["partition", "order", "rows", "range", "groups"];
        if let Some(Token::Word(w)) = self.peek()
            && !clause.contains(&w.as_str())
        {
            spec.base = Some(self.ident()?);
        }
        if self.eat_kws(&["partition", "by"]) {
            spec.partition.push(self.expr()?);
            while self.eat_op(",") {
                spec.partition.push(self.expr()?);
            }
        }
        if self.eat_kws(&["order", "by"]) {
            spec.order = self.order_items()?;
        }
        let units = if self.eat_kw("rows") {
            Some(FrameUnits::Rows)
        } else if self.eat_kw("range") {
            Some(FrameUnits::Range)
        } else if self.eat_kw("groups") {
            Some(FrameUnits::Groups)
        } else {
            None
        };
        if let Some(units) = units {
            let (start, end) = if self.eat_kw("between") {
                let start = self.frame_bound()?;
                self.expect_kw("and")?;
                (start, self.frame_bound()?)
            } else {
                (self.frame_bound()?, FrameBound::CurrentRow)
            };
            let exclude = if self.eat_kw("exclude") {
                if self.eat_kws(&["current", "row"]) {
                    FrameExclude::CurrentRow
                } else if self.eat_kw("group") {
                    FrameExclude::Group
                } else if self.eat_kw("ties") {
                    FrameExclude::Ties
                } else if self.eat_kws(&["no", "others"]) {
                    FrameExclude::NoOthers
                } else {
                    return Err(self.error("expected CURRENT ROW, GROUP, TIES or NO OTHERS"));
                }
            } else {
                FrameExclude::NoOthers
            };
            spec.frame = Some(Frame {
                units,
                start,
                end,
                exclude,
            });
        }
        self.expect_op(")")?;
        Ok(spec)
    }

    fn frame_bound(&mut self) -> Result<FrameBound> {
        if self.eat_kw("unbounded") {
            if self.eat_kw("preceding") {
                return Ok(FrameBound::UnboundedPreceding);
            }
            self.expect_kw("following")?;
            return Ok(FrameBound::UnboundedFollowing);
        }
        if self.eat_kws(&["current", "row"]) {
            return Ok(FrameBound::CurrentRow);
        }
        let offset = Box::new(self.expr()?);
        if self.eat_kw("preceding") {
            return Ok(FrameBound::Preceding(offset));
        }
        self.expect_kw("following")?;
        Ok(FrameBound::Following(offset))
    }

    /// Whether what is `n` tokens ahead goes on with an expression, after
    /// `t.*`: a row as a whole, not the columns of a table.
    fn goes_on(&self, n: usize) -> bool {
        match self.peek_at(n) {
            Some(Token::Op(o)) => ![",", ")", ";"].contains(o),
            Some(Token::Word(w)) => {
                ["is", "in", "and", "or", "between", "not", "as"].contains(&w.as_str())
            }
            _ => false,
        }
    }

    /// Whether a select list ends before it began.
    fn at_select_end(&self) -> bool {
        match self.peek() {
            None => true,
            Some(Token::Op(o)) => matches!(*o, ")" | ";"),
            Some(Token::Word(w)) => [
                "from",
                "where",
                "group",
                "having",
                "window",
                "union",
                "except",
                "intersect",
                "order",
                "limit",
                "offset",
                "fetch",
            ]
            .contains(&w.as_str()),
            _ => false,
        }
    }

    fn select_items(&mut self) -> Result<Vec<SelectItem>> {
        let mut items = Vec::new();
        loop {
            if self.eat_op("*") {
                items.push(SelectItem::Wildcard);
            } else if matches!(self.peek(), Some(Token::Word(_) | Token::Quoted(_)))
                && matches!(self.peek_at(1), Some(Token::Op(".")))
                && matches!(self.peek_at(2), Some(Token::Op("*")))
                && !self.goes_on(3)
            {
                let t = self.ident()?;
                self.pos += 2;
                items.push(SelectItem::QualifiedWildcard(t));
            } else if matches!(self.peek(), Some(Token::Word(_) | Token::Quoted(_)))
                && matches!(self.peek_at(1), Some(Token::Op(".")))
                && matches!(self.peek_at(2), Some(Token::Word(_) | Token::Quoted(_)))
                && matches!(self.peek_at(3), Some(Token::Op(".")))
                && matches!(self.peek_at(4), Some(Token::Op("*")))
            {
                // schema.table.*, the table as `schema.table.column` names it.
                self.read_qualified(self.pos);
                let schema = self.ident()?;
                self.pos += 1;
                let t = self.ident()?;
                self.pos += 2;
                items.push(SelectItem::QualifiedWildcard(self.table_of(&schema, t)));
            } else {
                let expr = self.expr()?;
                if self.peek_op(".") {
                    self.pos += 1;
                    self.expect_op("*")?;
                    items.push(SelectItem::Fields(expr));
                } else {
                    let alias = self.alias()?;
                    items.push(SelectItem::Expr { expr, alias });
                }
            }
            if !self.eat_op(",") {
                return Ok(items);
            }
        }
    }

    fn alias(&mut self) -> Result<Option<String>> {
        if self.eat_kw("as") {
            return Ok(Some(self.ident()?));
        }
        // `FOR UPDATE` and the like: a locking clause, not an alias `for`.
        if self.peek_locking() {
            return Ok(None);
        }
        // `ASOF JOIN` / `ASOF LEFT JOIN`: not an alias `asof`.
        if self.peek_kw("asof") && (self.peek_kw_at(1, "join") || self.peek_kw_at(1, "left")) {
            return Ok(None);
        }
        if self.peek_natural() {
            return Ok(None);
        }
        match self.peek() {
            Some(Token::Word(w)) if !RESERVED.contains(&w.as_str()) => Ok(Some(self.ident()?)),
            Some(Token::Quoted(_)) => Ok(Some(self.ident()?)),
            _ => Ok(None),
        }
    }

    fn table_ref(&mut self) -> Result<TableRef> {
        let mut left = self.table_primary()?;
        loop {
            let natural = self.peek_natural();
            if natural {
                self.pos += 1;
            }
            let kind = if self.eat_kw("join") || self.eat_kws(&["inner", "join"]) {
                JoinKind::Inner
            } else if self.eat_kws(&["left", "join"]) || self.eat_kws(&["left", "outer", "join"]) {
                JoinKind::Left
            } else if self.eat_kws(&["right", "join"]) || self.eat_kws(&["right", "outer", "join"])
            {
                JoinKind::Right
            } else if !natural && self.eat_kws(&["cross", "join"]) {
                let right = self.table_primary()?;
                self.link(1)?;
                left = TableRef::Join {
                    left: Box::new(left),
                    right: Box::new(right),
                    kind: JoinKind::Inner,
                    on: None,
                    using: vec![],
                    natural: false,
                };
                continue;
            } else if self.eat_kws(&["full", "join"]) || self.eat_kws(&["full", "outer", "join"]) {
                JoinKind::Full
            } else if self.eat_kws(&["asof", "join"]) {
                JoinKind::AsOf
            } else if self.eat_kws(&["asof", "left", "join"])
                || self.eat_kws(&["asof", "left", "outer", "join"])
            {
                JoinKind::AsOfLeft
            } else {
                return Ok(left);
            };
            let right = self.table_primary()?;
            let (on, using) = if natural {
                (None, vec![])
            } else if self.eat_kw("on") {
                (Some(self.expr()?), vec![])
            } else if self.eat_kw("using") {
                (None, self.ident_list()?)
            } else {
                return Err(self.error("expected ON or USING"));
            };
            self.link(1)?;
            left = TableRef::Join {
                left: Box::new(left),
                right: Box::new(right),
                kind,
                on,
                using,
                natural,
            };
        }
    }

    /// Whether `NATURAL [INNER | LEFT | RIGHT | FULL [OUTER]] JOIN` is next.
    fn peek_natural(&self) -> bool {
        self.peek_kw("natural")
            && (self.peek_kw_at(1, "join")
                || ["inner", "left", "right", "full"]
                    .iter()
                    .any(|k| self.peek_kw_at(1, k))
                    && (self.peek_kw_at(2, "join") || self.peek_kw_at(2, "outer")))
    }

    fn table_primary(&mut self) -> Result<TableRef> {
        let frame = self.enter(1)?;
        let r = self.table_item();
        self.leave(frame, r)
    }

    fn table_item(&mut self) -> Result<TableRef> {
        if self.eat_kw("lateral") {
            let item = self.table_primary()?;
            if !matches!(item, TableRef::Subquery { .. } | TableRef::Function { .. }) {
                return Err(self.error("LATERAL must be followed by a subquery or a function"));
            }
            return Ok(TableRef::Lateral(Box::new(item)));
        }
        if self.eat_op("(") {
            if self.at_query() {
                let query = self.query()?;
                self.expect_op(")")?;
                let alias = self
                    .alias()?
                    .ok_or_else(|| Error::syntax("subquery in FROM must have an alias"))?;
                let columns = self.column_aliases()?;
                return Ok(TableRef::Subquery {
                    query: Box::new(query),
                    alias,
                    columns,
                });
            }
            let t = self.table_ref()?;
            self.expect_op(")")?;
            return Ok(t);
        }
        // `FROM 'data/orders.csv'`: a file read by name, its connector by
        // its extension (PLAN.md §M24).
        if let Some(Token::Str(path)) = self.peek() {
            let path = path.clone();
            self.pos += 1;
            let alias = self.alias()?;
            let columns = if alias.is_some() {
                self.column_aliases()?
            } else {
                Vec::new()
            };
            return Ok(TableRef::Function {
                name: "read_file".into(),
                args: vec![Expr::Literal(Value::Text(path))],
                ordinality: false,
                alias,
                columns,
                named: Vec::new(),
            });
        }
        let mut schema = None;
        let mut database = None;
        let at = self.pos;
        let mut name = self.ident()?;
        if self.eat_op(".") {
            schema = Some(name);
            name = self.ident()?;
        }
        // A table of another database of the server.
        if self.eat_op(".") {
            database = schema.replace(name);
            name = self.ident()?;
            if self.peek_op("(") {
                return Err(elsewhere("a function of another database"));
            }
        }
        if schema.is_none() && name == "graph_table" && self.eat_op("(") {
            return self.graph_table();
        }
        if schema.is_none() && name == "json_table" && self.eat_op("(") {
            let query = self.json_table()?;
            let alias = self.alias()?.unwrap_or_else(|| "json_table".into());
            let columns = self.column_aliases()?;
            return Ok(TableRef::Lateral(Box::new(TableRef::Subquery {
                query: Box::new(query),
                alias,
                columns,
            })));
        }
        if schema.is_none()
            && crate::graph_algo::Algorithm::named(&name).is_some()
            && self.eat_op("(")
        {
            return self.graph_call(name);
        }
        if self.eat_op("(") {
            match &schema {
                None => self.note(at, Names::Routine),
                Some(s) if !self.catalog_schema(s) => name = qualified(s, &name),
                Some(_) => {}
            }
            let (mut args, mut named) = (Vec::new(), Vec::new());
            if !self.peek_op(")") {
                loop {
                    // `name => value` (a file read's option).
                    let is_named = matches!(self.peek(), Some(Token::Word(_) | Token::Quoted(_)))
                        && self
                            .peek_at(1)
                            .is_some_and(|t| matches!(t, Token::Op("=>" | ":=")));
                    if is_named {
                        let key = self.ident()?;
                        self.pos += 1;
                        named.push((key, self.expr()?));
                    } else if !named.is_empty() {
                        return Err(self.error("a positional argument cannot follow a named one"));
                    } else {
                        let at = self.pos;
                        args.push(self.argument()?);
                        if args.len() == 1 {
                            self.note_text_name(&name, at);
                        }
                    }
                    if !self.eat_op(",") {
                        break;
                    }
                }
            }
            self.expect_op(")")?;
            let ordinality = self.eat_kws(&["with", "ordinality"]);
            let alias = self.alias()?;
            let columns = if alias.is_some() {
                self.column_aliases()?
            } else {
                Vec::new()
            };
            return Ok(TableRef::Function {
                name,
                args,
                ordinality,
                alias,
                columns,
                named,
            });
        }
        let is_with = schema.is_none() && self.with.contains(&name);
        if schema.is_none() && !is_with {
            self.note(at, Names::Relation);
        }
        let past = self.pos;
        // `t AS OF …` / `t FOR SYSTEM_TIME AS OF …` before an alias.
        let as_of = if self.peek_kw("as")
            && self.peek_at(1).is_some_and(|t| t.is("of"))
            && self
                .peek_at(2)
                .is_some_and(|t| t.is("timestamp") || t.is("system") || t.is("commit"))
        {
            self.pos += 2;
            Some(Box::new(self.as_of()?))
        } else if self.eat_kws(&["for", "system_time", "as", "of"]) {
            Some(Box::new(AsOf::Time(self.expr()?)))
        } else {
            None
        };
        let alias = self.alias()?;
        let columns = if alias.is_some() {
            self.column_aliases()?
        } else {
            Vec::new()
        };
        if !is_with
            && database.is_none()
            && let Some(r) = &mut self.read
        {
            let name = crate::schemas::with_schema(schema.as_deref(), &name);
            r.relations.push((at, past, name, alias.is_some()));
        }
        let sample = if self.eat_kw("tablesample") {
            let method = self.ident()?.to_lowercase();
            self.expect_op("(")?;
            let mut args = vec![self.expr()?];
            while self.eat_op(",") {
                args.push(self.expr()?);
            }
            self.expect_op(")")?;
            let seed = if self.eat_kw("repeatable") {
                self.expect_op("(")?;
                let seed = self.expr()?;
                self.expect_op(")")?;
                Some(seed)
            } else {
                None
            };
            Some(crate::ast::TableSample { method, args, seed })
        } else {
            None
        };
        let table = TableRef::Table {
            schema,
            name,
            alias,
            columns,
            sample,
            as_of,
        };
        Ok(match database {
            Some(database) => TableRef::Beside {
                database,
                table: Box::new(table),
            },
            None => table,
        })
    }

    // --------------------------------------------- property graphs (SQL/PGQ)

    /// After `CREATE PROPERTY GRAPH`: `name VERTEX TABLES (…) [EDGE
    /// TABLES (…)]` (`NODE` and `RELATIONSHIP` too, as the standard has).
    fn create_graph(&mut self) -> Result<Statement> {
        let name = self.new_relation()?;
        let mut vertices = Vec::new();
        let mut edges = Vec::new();
        if self.eat_kws(&["vertex", "tables"]) || self.eat_kws(&["node", "tables"]) {
            vertices = self.graph_elements(false)?;
        }
        if self.eat_kws(&["edge", "tables"]) || self.eat_kws(&["relationship", "tables"]) {
            edges = self.graph_elements(true)?;
        }
        if vertices.is_empty() {
            return Err(self.error("expected VERTEX TABLES"));
        }
        Ok(Statement::CreatePropertyGraph(Box::new(CreateGraph {
            name,
            vertices,
            edges,
        })))
    }

    fn graph_elements(&mut self, edge: bool) -> Result<Vec<GraphElementDef>> {
        self.expect_op("(")?;
        let mut out = Vec::new();
        loop {
            out.push(self.graph_element(edge)?);
            if !self.eat_op(",") {
                break;
            }
        }
        self.expect_op(")")?;
        Ok(out)
    }

    fn graph_element(&mut self, edge: bool) -> Result<GraphElementDef> {
        let table = self.relation()?;
        let alias = if self.eat_kw("as") {
            Some(self.ident()?)
        } else {
            None
        };
        let key = if self.eat_kw("key") {
            Some(self.ident_list()?)
        } else {
            None
        };
        let (source, destination) = if edge {
            self.expect_kw("source")?;
            let s = self.graph_endpoint()?;
            self.expect_kw("destination")?;
            (Some(s), Some(self.graph_endpoint()?))
        } else {
            (None, None)
        };
        let mut labels = Vec::new();
        loop {
            let name = if self.eat_kw("label") {
                Some(self.ident()?)
            } else if self.eat_kws(&["default", "label"]) {
                None
            } else {
                break;
            };
            let properties = self
                .graph_properties()?
                .unwrap_or(GraphProperties::All { except: vec![] });
            labels.push(GraphLabelDef { name, properties });
        }
        if labels.is_empty()
            && let Some(properties) = self.graph_properties()?
        {
            labels.push(GraphLabelDef {
                name: None,
                properties,
            });
        }
        Ok(GraphElementDef {
            table,
            alias,
            key,
            source,
            destination,
            labels,
        })
    }

    /// `[KEY (columns) REFERENCES] vertex [(columns)]`.
    fn graph_endpoint(&mut self) -> Result<GraphEndpointDef> {
        let key = if self.eat_kw("key") {
            let k = self.ident_list()?;
            self.expect_kw("references")?;
            Some(k)
        } else {
            None
        };
        let vertex = self.ident()?;
        let references = if self.peek_op("(") {
            Some(self.ident_list()?)
        } else {
            None
        };
        Ok(GraphEndpointDef {
            key,
            vertex,
            references,
        })
    }

    /// `PROPERTIES (expr [AS name], …) | PROPERTIES ALL COLUMNS [EXCEPT
    /// (columns)] | NO PROPERTIES`, if there.
    fn graph_properties(&mut self) -> Result<Option<GraphProperties>> {
        if self.eat_kws(&["no", "properties"]) {
            return Ok(Some(GraphProperties::None));
        }
        if !self.eat_kw("properties") {
            return Ok(None);
        }
        // `PROPERTIES [ARE] ALL COLUMNS [EXCEPT (columns)]`.
        if self.eat_kws(&["are", "all", "columns"]) || self.eat_kws(&["all", "columns"]) {
            let except = if self.eat_kw("except") {
                self.ident_list()?
            } else {
                vec![]
            };
            return Ok(Some(GraphProperties::All { except }));
        }
        self.expect_op("(")?;
        let mut list = Vec::new();
        loop {
            list.push(self.named_expr_text("property")?);
            if !self.eat_op(",") {
                break;
            }
        }
        self.expect_op(")")?;
        Ok(Some(GraphProperties::List(list)))
    }

    /// `expr [AS name]`: the expression's text and its name (a column's
    /// own without `AS`).
    fn named_expr_text(&mut self, what: &str) -> Result<(String, String)> {
        let (e, text) = self.text_of(|p| p.expr())?;
        let name = if self.eat_kw("as") {
            self.ident()?
        } else {
            match e {
                Expr::Column { name, .. } => name,
                _ => return Err(self.error(&format!("a {what} expression needs AS name"))),
            }
        };
        Ok((text, name))
    }

    /// After `GRAPH_TABLE (`: `graph MATCH pattern [, pattern …] [WHERE
    /// cond] COLUMNS (expr [AS name], …) ) [AS] alias [(columns)]`.
    fn graph_table(&mut self) -> Result<TableRef> {
        let graph = self.relation()?;
        self.expect_kw("match")?;
        let mut paths = vec![self.graph_path()?];
        while self.eat_op(",") {
            paths.push(self.graph_path()?);
        }
        let filter = if self.eat_kw("where") {
            Some(self.text_of(|p| p.expr())?.1)
        } else {
            None
        };
        self.expect_kw("columns")?;
        self.expect_op("(")?;
        let mut columns = Vec::new();
        loop {
            columns.push(self.named_expr_text("COLUMNS")?);
            if !self.eat_op(",") {
                break;
            }
        }
        self.expect_op(")")?;
        self.expect_op(")")?;
        let alias = self.alias()?;
        let column_aliases = if alias.is_some() {
            self.column_aliases()?
        } else {
            Vec::new()
        };
        Ok(TableRef::GraphTable(Box::new(GraphTable {
            graph,
            paths,
            filter,
            columns,
            alias,
            column_aliases,
        })))
    }

    fn eat_user_op(&mut self, op: &str) -> bool {
        if matches!(self.peek(), Some(Token::UserOp(o)) if o == op) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// `[p =] [search prefix] [mode] [PATH[S]] (v) edge (w) …`.
    fn graph_path(&mut self) -> Result<GraphPath> {
        let var = if matches!(self.peek(), Some(Token::Word(_) | Token::Quoted(_)))
            && matches!(self.peek_at(1), Some(Token::Op("=")))
        {
            let v = self.ident()?;
            self.pos += 1;
            Some(v)
        } else {
            None
        };
        // `ANY SHORTEST`, `ALL SHORTEST`, `ANY [k]`, `SHORTEST k`, `ALL`.
        let count = |p: &mut Self| -> Result<Option<u32>> {
            match p.peek() {
                Some(Token::Number(n)) => {
                    let k = n
                        .parse::<u32>()
                        .ok()
                        .filter(|&k| k > 0)
                        .ok_or_else(|| p.error("expected a count of paths, 1 or more"))?;
                    p.pos += 1;
                    Ok(Some(k))
                }
                _ => Ok(None),
            }
        };
        let search = if self.eat_kws(&["any", "shortest"]) {
            PathSearch::AnyShortest
        } else if self.eat_kws(&["all", "shortest"]) {
            PathSearch::AllShortest
        } else if self.eat_kw("shortest") {
            let k = count(self)?.ok_or_else(|| self.error("expected SHORTEST's count"))?;
            if self.eat_kw("group") || self.eat_kw("groups") {
                return Err(Error::feature("SHORTEST k GROUP"));
            }
            PathSearch::Shortest(k)
        } else if self.eat_kw("any") {
            PathSearch::Any(count(self)?.unwrap_or(1))
        } else {
            self.eat_kw("all");
            PathSearch::All
        };
        let mode = if self.eat_kw("walk") {
            PathMode::Walk
        } else if self.eat_kw("trail") {
            PathMode::Trail
        } else if self.eat_kw("acyclic") {
            PathMode::Acyclic
        } else if self.eat_kw("simple") {
            PathMode::Simple
        } else {
            PathMode::Walk
        };
        if !self.eat_kw("paths") {
            self.eat_kw("path");
        }
        let mut elements = vec![self.graph_vertex()?];
        while let Some(edge) = self.graph_edge()? {
            elements.push(edge);
            elements.push(self.graph_vertex()?);
        }
        Ok(GraphPath {
            var,
            search,
            mode,
            elements,
        })
    }

    /// `([v] [IS | : labels] [WHERE cond])`.
    fn graph_vertex(&mut self) -> Result<GraphPattern> {
        self.expect_op("(")?;
        let mut v = self.graph_filler(None)?;
        self.expect_op(")")?;
        v.edge = None;
        Ok(v)
    }

    /// What is inside a vertex's `( )` or an edge's `[ ]`.
    fn graph_filler(&mut self, edge: Option<EdgeDirection>) -> Result<GraphPattern> {
        let var = match self.peek() {
            Some(Token::Word(w)) if w != "is" && w != "where" => Some(self.ident()?),
            Some(Token::Quoted(_)) => Some(self.ident()?),
            _ => None,
        };
        let label = if self.eat_kw("is") || self.eat_op(":") {
            Some(self.label_or()?)
        } else {
            None
        };
        let filter = if self.eat_kw("where") {
            Some(self.text_of(|p| p.expr())?.1)
        } else {
            None
        };
        Ok(GraphPattern {
            var,
            label,
            filter,
            edge,
            quantifier: None,
        })
    }

    /// An edge pattern — `-[…]->`, `<-[…]-`, `-[…]-`, or `->`, `<-`, `-`,
    /// `<->` — and its quantifier; `None` where none follows.
    fn graph_edge(&mut self) -> Result<Option<GraphPattern>> {
        let left = matches!(self.peek(), Some(Token::Op("<")))
            && matches!(self.peek_at(1), Some(Token::Op("-")));
        let mut star = false;
        let mut e = if left || self.peek_op("-") {
            self.pos += if left { 2 } else { 1 };
            let mut e = if self.eat_op("[") {
                let e = self.graph_filler(None)?;
                self.expect_op("]")?;
                e
            } else {
                self.graph_filler_empty()
            };
            // The end: `-` (or `->` after a `-`, not after `<-`).
            let right = !left
                && (self.eat_user_op("->") || {
                    star = self.eat_user_op("->*");
                    star
                });
            if !right {
                if self.eat_op("-") {
                } else if self.eat_user_op("-*") {
                    star = true;
                } else if !self.peek_op("(") || left {
                    // `(a)-(b)` and `(a)<-(b)` have no end of their own.
                    if !self.peek_op("(") {
                        return Err(self.error("expected - or -> to end the edge"));
                    }
                }
            }
            e.edge = Some(match (left, right) {
                (true, _) => EdgeDirection::Left,
                (false, true) => EdgeDirection::Right,
                (false, false) => EdgeDirection::Any,
            });
            e
        } else if self.eat_user_op("->") {
            let mut e = self.graph_filler_empty();
            e.edge = Some(EdgeDirection::Right);
            e
        } else if self.eat_user_op("<->") {
            let mut e = self.graph_filler_empty();
            e.edge = Some(EdgeDirection::Any);
            e
        } else {
            return Ok(None);
        };
        e.quantifier = if star || self.eat_op("*") {
            Some((0, None))
        } else if self.eat_op("+") {
            Some((1, None))
        } else if self.eat_op("{") {
            let number = |p: &mut Self| -> Result<Option<u32>> {
                match p.peek() {
                    Some(Token::Number(n)) => {
                        let n = n
                            .parse::<u32>()
                            .map_err(|_| p.error("expected a whole number"))?;
                        p.pos += 1;
                        Ok(Some(n))
                    }
                    _ => Ok(None),
                }
            };
            let lo = number(self)?;
            let q = if self.eat_op(",") {
                (lo.unwrap_or(0), number(self)?)
            } else {
                let n = lo.ok_or_else(|| self.error("expected a number"))?;
                (n, Some(n))
            };
            self.expect_op("}")?;
            if q.1.is_some_and(|hi| hi < q.0) {
                return Err(Error::syntax(format!(
                    "the quantifier's upper bound {} is below its lower bound {}",
                    q.1.unwrap_or(0),
                    q.0
                )));
            }
            Some(q)
        } else {
            None
        };
        Ok(Some(e))
    }

    fn graph_filler_empty(&self) -> GraphPattern {
        GraphPattern {
            var: None,
            label: None,
            filter: None,
            edge: None,
            quantifier: None,
        }
    }

    /// `a | b | …`.
    fn label_or(&mut self) -> Result<LabelExpr> {
        let mut e = self.label_and()?;
        while self.eat_user_op("|") {
            e = LabelExpr::Or(Box::new(e), Box::new(self.label_and()?));
        }
        Ok(e)
    }

    /// `a & b & …`.
    fn label_and(&mut self) -> Result<LabelExpr> {
        let mut e = self.label_unary()?;
        while self.eat_user_op("&") {
            e = LabelExpr::And(Box::new(e), Box::new(self.label_unary()?));
        }
        Ok(e)
    }

    /// `!a`, `%`, `(a | b)`, `a`.
    fn label_unary(&mut self) -> Result<LabelExpr> {
        if self.eat_user_op("!") {
            return Ok(LabelExpr::Not(Box::new(self.label_unary()?)));
        }
        if self.eat_op("%") {
            return Ok(LabelExpr::Any);
        }
        if self.eat_op("(") {
            let e = self.label_or()?;
            self.expect_op(")")?;
            return Ok(e);
        }
        Ok(LabelExpr::Name(self.ident()?))
    }

    /// `(a, b, …)` after a table alias, if present.
    fn column_aliases(&mut self) -> Result<Vec<String>> {
        if self.peek_op("(") {
            self.ident_list()
        } else {
            Ok(Vec::new())
        }
    }

    // ----------------------------------------------------------- expressions

    fn expr(&mut self) -> Result<Expr> {
        if let Some((_, e)) = self.failed.iter().find(|(at, _)| *at == self.pos) {
            return Err(e.clone());
        }
        self.expr_prec(0)
    }

    fn expr_prec(&mut self, min: u8) -> Result<Expr> {
        let frame = self.enter(1)?;
        let r = self.operators(min);
        self.leave(frame, r)
    }

    /// An operand and the operators of precedence `min` or more after it.
    fn operators(&mut self, min: u8) -> Result<Expr> {
        let mut left = self.prefix()?;
        loop {
            let Some((prec, kind)) = self.infix() else {
                return Ok(left);
            };
            if prec < min {
                return Ok(left);
            }
            self.link(1)?;
            left = self.apply_infix(left, prec, kind)?;
        }
    }

    fn prefix(&mut self) -> Result<Expr> {
        if self.eat_kw("not") {
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(self.expr_prec(PREC_NOT)?),
            });
        }
        if self.eat_op("-") {
            let e = self.expr_prec(PREC_UNARY)?;
            // Fold negative literals so i64::MIN parses.
            return Ok(match e {
                Expr::Literal(Value::Int(i)) => Expr::Literal(Value::Int(i.wrapping_neg())),
                Expr::Literal(Value::Float(f)) => Expr::Literal(Value::Float(-f)),
                e => Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(e),
                },
            });
        }
        if self.eat_op("+") {
            return Ok(Expr::Unary {
                op: UnaryOp::Plus,
                expr: Box::new(self.expr_prec(PREC_UNARY)?),
            });
        }
        // `~x`, PostgreSQL's prefix operator: it takes what binds tighter
        // than its operators (`~1 + 1` is `~(1 + 1)`).
        if self.eat_op("~") {
            return Ok(Expr::Unary {
                op: UnaryOp::BitNot,
                expr: Box::new(self.expr_prec(PREC_CONCAT + 1)?),
            });
        }
        let e = self.primary()?;
        self.postfix(e)
    }

    fn postfix(&mut self, mut e: Expr) -> Result<Expr> {
        loop {
            if self.peek_op("::") || self.peek_op("[") || self.peek_kw("collate") {
                self.link(1)?;
            }
            if self.peek_op(".") && !matches!(self.peek_at(1), Some(Token::Op("*"))) {
                self.link(1)?;
                self.pos += 1;
                e = Expr::Field {
                    expr: Box::new(e),
                    field: self.ident()?,
                };
            } else if self.eat_op("::") {
                e = self.cast_to(e)?;
            } else if self.eat_op("[") {
                let lower = if self.peek_op(":") {
                    None
                } else {
                    Some(Box::new(self.expr()?))
                };
                if self.eat_op(":") {
                    let upper = if self.peek_op("]") {
                        None
                    } else {
                        Some(Box::new(self.expr()?))
                    };
                    self.expect_op("]")?;
                    e = Expr::Slice {
                        expr: Box::new(e),
                        lower,
                        upper,
                    };
                } else {
                    self.expect_op("]")?;
                    e = Expr::Subscript {
                        expr: Box::new(e),
                        index: lower.expect("parsed above"),
                    };
                }
            } else if self.eat_kw("collate") {
                // A text ordering, maybe schema-qualified (the schema is
                // the binder's to check; the name is the ordering's).
                let mut collation = match self.next() {
                    Some(Token::Word(w) | Token::Quoted(w)) => w,
                    _ => return Err(self.error("expected a collation")),
                };
                if self.eat_op(".") {
                    collation = self.ident()?;
                }
                e = Expr::Collate {
                    expr: Box::new(e),
                    collation,
                };
            } else {
                return Ok(e);
            }
        }
    }

    /// The type of a cast (after `::` or `AS`), applied to `e`.  (A cast to
    /// a name that is no type but a cast function — `::regclass` with
    /// pg-compat — the binder makes a call.)
    fn cast_to(&mut self, e: Expr) -> Result<Expr> {
        let (ty, typmod) = self.data_type()?;
        Ok(Expr::Cast {
            expr: Box::new(e),
            ty,
            typmod,
        })
    }

    /// The parameter `$n` is.
    fn param(&mut self, n: usize) -> Result<usize> {
        match &mut self.variables {
            Some(v) => Ok(v.argument(n)? + 1),
            None => Ok(n),
        }
    }

    /// `column`, named `names`, or the variable of the name.
    fn or_variable(&mut self, names: &[&str], column: Expr) -> Expr {
        let Some(v) = &mut self.variables else {
            return column;
        };
        match v.meant(names) {
            Some(place) => Expr::Variable {
                column: Box::new(column),
                place,
                conflict: v.conflict(),
            },
            None => column,
        }
    }

    /// The fields of the record variable `name`, each by its name.
    fn record_fields(&mut self, name: &str) -> Result<Option<Vec<(String, Expr)>>> {
        let Some(v) = &mut self.variables else {
            return Ok(None);
        };
        let Some(fields) = v.fields(name) else {
            return Ok(None);
        };
        let fields = fields?.into_iter().map(|(n, i)| (n, Expr::Param(i + 1)));
        Ok(Some(fields.collect()))
    }

    /// An expression of a list, or `record.*`: each field of a variable.
    fn item(&mut self, out: &mut Vec<Expr>) -> Result<()> {
        if self.variables.is_some()
            && let Some(Token::Word(n) | Token::Quoted(n)) = self.peek().cloned()
            && matches!(self.peek_at(1), Some(Token::Op(".")))
            && matches!(self.peek_at(2), Some(Token::Op("*")))
            && matches!(self.peek_at(3), Some(Token::Op("," | ")")))
            && let Some(fields) = self.record_fields(&n)?
        {
            self.pos += 3;
            out.extend(fields.into_iter().map(|(_, x)| x));
            return Ok(());
        }
        let start = self.pos;
        let e = self.expr()?;
        // (`t.*`, alone: each field of the row.)
        let ended = &self.toks[start..self.pos];
        let all = matches!(ended, [.., (Token::Op("."), _), (Token::Op("*"), _)]);
        out.push(match all {
            true => Expr::Function {
                name: crate::rows::FIELDS.into(),
                args: vec![e],
                distinct: false,
                star: false,
                order_by: vec![],
                within_group: false,
                filter: None,
            },
            false => e,
        });
        Ok(())
    }

    fn primary(&mut self) -> Result<Expr> {
        let tok = self
            .next()
            .ok_or_else(|| self.error("expected an expression"))?;
        Ok(match tok {
            Token::Number(n) => {
                // As in PostgreSQL: integers are bigint, anything else (or
                // too big) numeric; double precision only beyond numeric's
                // range.
                let float = || -> Result<Expr> {
                    Ok(Expr::Literal(Value::Float(
                        n.parse()
                            .map_err(|_| Error::syntax(format!("bad number {n}")))?,
                    )))
                };
                let numeric = || match crate::decimal::Decimal::parse(&n) {
                    Ok(d) => Ok(Expr::Literal(Value::Numeric(d))),
                    Err(_) => float(),
                };
                if n.contains(['.', 'e', 'E']) {
                    numeric()?
                } else {
                    match n.parse::<i64>() {
                        Ok(i) => Expr::Literal(Value::Int(i)),
                        // 9223372036854775808 only makes sense negated.
                        Err(_) if n == "9223372036854775808" => Expr::Literal(Value::Int(i64::MIN)),
                        Err(_) => numeric()?,
                    }
                }
            }
            Token::Str(s) => Expr::Literal(Value::Text(s)),
            Token::Param(n) => {
                if n == 0 {
                    return Err(Error::syntax("parameters are numbered from $1"));
                }
                Expr::Param(self.param(n)?)
            }
            Token::Op("(") => {
                if self.at_query() {
                    let q = self.query()?;
                    self.expect_op(")")?;
                    return Ok(Expr::Subquery(Box::new(q)));
                }
                let e = self.expr()?;
                if self.eat_op(",") {
                    // A row constructor: `(a, b, …)`.
                    let mut fields = vec![e];
                    loop {
                        fields.push(self.expr()?);
                        if !self.eat_op(",") {
                            break;
                        }
                    }
                    self.expect_op(")")?;
                    return Ok(Expr::Row(fields));
                }
                self.expect_op(")")?;
                e
            }
            Token::Word(w) => match w.as_str() {
                "null" => Expr::Literal(Value::Null),
                "default" => Expr::Default,
                "row" if self.peek_op("(") => {
                    self.pos += 1;
                    let mut fields = Vec::new();
                    if !self.eat_op(")") {
                        loop {
                            self.item(&mut fields)?;
                            if !self.eat_op(",") {
                                break;
                            }
                        }
                        self.expect_op(")")?;
                    }
                    Expr::Row(fields)
                }
                "true" => Expr::Literal(Value::Bool(true)),
                "false" => Expr::Literal(Value::Bool(false)),
                "case" => self.case()?,
                "exists" => {
                    self.expect_op("(")?;
                    let q = self.query()?;
                    self.expect_op(")")?;
                    Expr::Exists {
                        query: Box::new(q),
                        negated: false,
                    }
                }
                "cast" => {
                    self.expect_op("(")?;
                    let e = self.expr()?;
                    self.expect_kw("as")?;
                    let e = self.cast_to(e)?;
                    self.expect_op(")")?;
                    e
                }
                "array" if self.peek_op("[") => {
                    self.pos += 1;
                    let mut items = Vec::new();
                    if !self.peek_op("]") {
                        items.push(self.expr()?);
                        while self.eat_op(",") {
                            items.push(self.expr()?);
                        }
                    }
                    self.expect_op("]")?;
                    Expr::Array(items)
                }
                "array" if self.peek_op("(") => {
                    self.pos += 1;
                    let q = self.query()?;
                    self.expect_op(")")?;
                    Expr::ArraySubquery(Box::new(q))
                }
                // `left(…)` and `right(…)` are functions, as in PostgreSQL
                // (the words reserved for joins).
                _ if RESERVED.contains(&w.as_str())
                    && !(matches!(w.as_str(), "left" | "right") && self.peek_op("(")) =>
                {
                    self.pos -= 1;
                    return Err(self.error("expected an expression"));
                }
                "current_date" | "current_timestamp" | "localtimestamp" | "localtime"
                | "current_user" | "session_user" | "current_catalog" | "current_role" | "user"
                | "current_schema"
                    if !self.peek_op("(") =>
                {
                    Expr::Function {
                        name: w,
                        args: vec![],
                        distinct: false,
                        star: false,
                        order_by: vec![],
                        within_group: false,
                        filter: None,
                    }
                }
                _ if DataType::is_prefix(&[w.as_str()]) && self.typed_literal_ahead() => {
                    self.pos -= 1;
                    let (ty, typmod) = self.data_type()?;
                    let Some(Token::Str(s)) = self.next() else {
                        return Err(self.error("expected a string"));
                    };
                    let is_interval = matches!(
                        ty,
                        SqlType::Builtin {
                            ty: DataType::Interval,
                            ..
                        }
                    );
                    if is_interval && let Some(first) = self.interval_field() {
                        // `INTERVAL '90' DAY`, `INTERVAL '1-2' YEAR TO MONTH`.
                        let last = if self.eat_kw("to") {
                            self.interval_field()
                                .ok_or_else(|| self.error("expected an interval field"))?
                        } else {
                            first
                        };
                        let iv = qualified_interval(&s, last)?;
                        Expr::Cast {
                            expr: Box::new(Expr::Literal(Value::Text(
                                Value::Interval(iv).render(),
                            ))),
                            ty,
                            typmod,
                        }
                    } else {
                        Expr::Cast {
                            expr: Box::new(Expr::Literal(Value::Text(s))),
                            ty,
                            typmod,
                        }
                    }
                }
                // `uuid '…'`: a registered type's literal.
                _ if matches!(self.peek(), Some(Token::Str(_))) => {
                    let Some(Token::Str(s)) = self.next() else {
                        unreachable!("peeked")
                    };
                    Expr::Cast {
                        expr: Box::new(Expr::Literal(Value::Text(s))),
                        ty: SqlType::Named {
                            schema: None,
                            name: w,
                            array: false,
                        },
                        typmod: TypeMod::default(),
                    }
                }
                _ => self.name_or_call(w)?,
            },
            Token::Quoted(q) => self.name_or_call(q)?,
            t => {
                self.pos -= 1;
                let _ = t;
                return Err(self.error("expected an expression"));
            }
        })
    }

    /// An interval literal's field (`YEAR` … `SECOND`), if one comes.
    fn interval_field(&mut self) -> Option<IntervalField> {
        let f = match self.peek() {
            Some(Token::Word(w)) => match w.to_ascii_lowercase().as_str() {
                "year" => IntervalField::Year,
                "month" => IntervalField::Month,
                "day" => IntervalField::Day,
                "hour" => IntervalField::Hour,
                "minute" => IntervalField::Minute,
                "second" => IntervalField::Second,
                _ => return None,
            },
            _ => return None,
        };
        self.pos += 1;
        Some(f)
    }

    /// After a type's first word (just consumed): whether the rest of a
    /// type name and then a string follow (`DATE '2024-01-01'`).
    fn typed_literal_ahead(&mut self) -> bool {
        let save = self.pos;
        self.pos -= 1;
        let ok = self.data_type().is_ok() && matches!(self.peek(), Some(Token::Str(_)));
        self.pos = save;
        ok
    }

    /// `ORDER BY` items (after the keywords).
    fn order_items(&mut self) -> Result<Vec<OrderItem>> {
        let mut out = Vec::new();
        loop {
            let expr = self.expr()?;
            let desc = if self.eat_kw("desc") {
                true
            } else {
                self.eat_kw("asc");
                false
            };
            let using = if self.eat_kw("using") {
                Some(self.ident()?)
            } else {
                None
            };
            let desc = desc || (using.is_some() && self.eat_kw("desc"));
            if using.is_some() {
                self.eat_kw("asc");
            }
            let nulls_first = if self.eat_kws(&["nulls", "first"]) {
                Some(true)
            } else if self.eat_kws(&["nulls", "last"]) {
                Some(false)
            } else {
                None
            };
            out.push(OrderItem {
                expr,
                desc,
                nulls_first,
                using,
            });
            if !self.eat_op(",") {
                return Ok(out);
            }
        }
    }

    /// After `trim(`: the function and arguments of SQL's trim forms up to
    /// the `)` (a plain `trim(s)` is not one: `name_or_call` looks first).
    fn trim_form(&mut self) -> Result<(&'static str, Vec<Expr>)> {
        let name = if self.eat_kw("leading") {
            "ltrim"
        } else if self.eat_kw("trailing") {
            "rtrim"
        } else {
            self.eat_kw("both");
            "btrim"
        };
        let list = |p: &mut Self| -> Result<Vec<Expr>> {
            let mut v = vec![p.expr()?];
            while p.eat_op(",") {
                v.push(p.expr()?);
            }
            Ok(v)
        };
        // As PostgreSQL's grammar: `chars FROM s` is (s, chars).
        let mut from = self.eat_kw("from");
        let args = if from {
            list(self)?
        } else {
            let first = self.expr()?;
            from = self.eat_kw("from");
            if from {
                let mut args = list(self)?;
                args.push(first);
                args
            } else {
                let mut args = vec![first];
                if self.eat_op(",") {
                    args.extend(list(self)?);
                }
                args
            }
        };
        self.expect_op(")")?;
        Ok((name, args))
    }

    /// An argument of a call: `value`, `name => value`, `name := value` or
    /// `VARIADIC array`.
    fn argument(&mut self) -> Result<Expr> {
        if matches!(self.peek(), Some(Token::Word(_) | Token::Quoted(_)))
            && matches!(self.peek_at(1), Some(Token::Op("=>" | ":=")))
        {
            let name = self.ident()?;
            self.pos += 1;
            return Ok(self.expr()?.marked(Some(&name)));
        }
        if self.peek_kw("variadic") && !matches!(self.peek_at(1), Some(Token::Op(_))) {
            self.pos += 1;
            return Ok(self.expr()?.marked(None));
        }
        self.expr()
    }

    fn argument_into(&mut self, out: &mut Vec<Expr>) -> Result<()> {
        out.push(self.argument()?);
        Ok(())
    }

    fn arguments(&mut self) -> Result<Vec<Expr>> {
        let mut args = vec![self.argument()?];
        while self.eat_op(",") {
            args.push(self.argument()?);
        }
        Ok(args)
    }

    /// Whether a schema is the system's: its functions are the registry's.
    fn catalog_schema(&self, name: &str) -> bool {
        matches!(name, "pg_catalog" | "information_schema" | "nc_catalog")
    }

    fn name_or_call(&mut self, first: String) -> Result<Expr> {
        if self.peek_op("(") && (self.pos < 2 || self.toks[self.pos - 2].0 != Token::Op(".")) {
            self.note(self.pos - 1, Names::Routine);
        }
        if self.peek_op("(")
            && let Some(e) = self.sql_json(&first)?
        {
            return Ok(e);
        }
        // extract(field FROM expr)
        if first == "extract" && self.peek_op("(") {
            let save = self.pos;
            self.pos += 1;
            let field = match self.next() {
                Some(Token::Word(w) | Token::Str(w) | Token::Quoted(w)) => Some(w),
                _ => None,
            };
            if let Some(field) = field
                && self.eat_kw("from")
            {
                let e = self.expr()?;
                self.expect_op(")")?;
                return Ok(Expr::Function {
                    name: "extract".into(),
                    args: vec![Expr::Literal(Value::Text(field)), e],
                    distinct: false,
                    star: false,
                    order_by: vec![],
                    within_group: false,
                    filter: None,
                });
            }
            self.pos = save;
        }
        let call = |name: &str, args: Vec<Expr>| Expr::Function {
            name: name.into(),
            args,
            distinct: false,
            star: false,
            order_by: vec![],
            within_group: false,
            filter: None,
        };
        // position(sub IN s): strpos(s, sub).  (Each special form only
        // when its keyword is there: [`Parser::holds_at_depth`].)
        if first == "position" && self.peek_op("(") && self.holds_at_depth(&["in"], &[]) {
            self.pos += 1;
            let sub = self.expr_prec(PREC_IN + 1)?;
            self.expect_kw("in")?;
            let s = self.expr()?;
            self.expect_op(")")?;
            return Ok(call("strpos", vec![s, sub]));
        }
        // overlay(s PLACING r FROM start [FOR count]).
        if first == "overlay" && self.peek_op("(") && self.holds_at_depth(&["placing"], &[]) {
            self.pos += 1;
            let s = self.expr()?;
            self.expect_kw("placing")?;
            let r = self.expr()?;
            self.expect_kw("from")?;
            let mut args = vec![s, r, self.expr()?];
            if self.eat_kw("for") {
                args.push(self.expr()?);
            }
            self.expect_op(")")?;
            return Ok(call("overlay", args));
        }
        // trim([LEADING | TRAILING | BOTH] [chars] FROM s), and
        // trim([LEADING | TRAILING | BOTH] [FROM] s [, chars]): ltrim,
        // rtrim or btrim(s [, chars]).  A plain trim(s) is left as it is.
        if first == "trim"
            && self.peek_op("(")
            && (matches!(self.peek_at(1), Some(t) if ["leading", "trailing", "both", "from"].iter().any(|k| t.is(k)))
                || self.holds_at_depth(&["from"], &[","]))
        {
            self.pos += 1;
            let (name, args) = self.trim_form()?;
            return Ok(call(name, args));
        }
        // substring(s FROM start [FOR count]), substring(s FOR count).
        if first == "substring" && self.peek_op("(") && self.holds_at_depth(&["from", "for"], &[]) {
            self.pos += 1;
            let s = self.expr()?;
            let from = if self.eat_kw("from") {
                Some(self.expr()?)
            } else {
                None
            };
            let count = if self.eat_kw("for") {
                Some(self.expr()?)
            } else {
                None
            };
            if from.is_none() && count.is_none() {
                return Err(self.error("expected FROM or FOR"));
            }
            self.expect_op(")")?;
            let start = from.unwrap_or(Expr::Literal(Value::Int(1)));
            let mut args = vec![s, start];
            args.extend(count);
            return Ok(call("substr", args));
        }
        if self.eat_op("(") {
            let mut args = Vec::new();
            let mut distinct = false;
            let mut star = false;
            let mut order_by = Vec::new();
            if self.eat_op("*") {
                star = true;
            } else if !self.peek_op(")") {
                distinct = self.eat_kw("distinct");
                let at = self.pos;
                self.argument_into(&mut args)?;
                self.note_text_name(&first, at);
                while self.eat_op(",") {
                    self.argument_into(&mut args)?;
                }
                if self.eat_kws(&["order", "by"]) {
                    order_by = self.order_items()?;
                }
            }
            self.expect_op(")")?;
            let within_group = self.eat_kws(&["within", "group"]);
            if within_group {
                if !order_by.is_empty() {
                    return Err(
                        self.error("cannot use multiple ORDER BY clauses with WITHIN GROUP")
                    );
                }
                if distinct {
                    return Err(self.error("cannot use DISTINCT with WITHIN GROUP"));
                }
                if star {
                    return Err(self.error("WITHIN GROUP does not take (*)"));
                }
                self.expect_op("(")?;
                if !self.eat_kws(&["order", "by"]) {
                    return Err(self.error("WITHIN GROUP takes (ORDER BY …)"));
                }
                order_by = self.order_items()?;
                self.expect_op(")")?;
            }
            // FILTER (WHERE …): a word of its own only before `(`.
            let filter = if self.peek_kw("filter") && self.peek_at(1) == Some(&Token::Op("(")) {
                self.pos += 2;
                self.expect_kw("where")?;
                let cond = self.expr()?;
                self.expect_op(")")?;
                Some(Box::new(cond))
            } else {
                None
            };
            let call = Expr::Function {
                name: first,
                args,
                distinct,
                star,
                order_by,
                within_group,
                filter,
            };
            // The null treatment (SQL:2011), before OVER.
            let ignore_nulls = if self.eat_kws(&["ignore", "nulls"]) {
                Some(true)
            } else if self.eat_kws(&["respect", "nulls"]) {
                Some(false)
            } else {
                None
            };
            if self.eat_kw("over") {
                let over = if self.eat_op("(") {
                    Over::Spec(self.window_spec()?)
                } else {
                    Over::Named(self.ident()?)
                };
                return Ok(Expr::Window {
                    func: Box::new(call),
                    over,
                    ignore_nulls: ignore_nulls == Some(true),
                });
            }
            if ignore_nulls.is_some() {
                return Err(self.error("IGNORE NULLS and RESPECT NULLS need OVER"));
            }
            return Ok(call);
        }
        // `t.*`: the whole of a table's row, or a variable's, as `t` alone.
        if self.peek_op(".") && matches!(self.peek_at(1), Some(Token::Op("*"))) {
            self.pos += 2;
        } else if self.eat_op(".") {
            let name = self.ident()?;
            // schema.function(…)
            if self.peek_op("(") {
                return self.name_or_call(match self.catalog_schema(&first) {
                    true => name,
                    false => qualified(&first, &name),
                });
            }
            // schema.table.column
            if self.eat_op(".") {
                self.read_qualified(self.pos - 4);
                let column = self.ident()?;
                // database.schema.table.column (or, as the binder finds,
                // a field of schema.table.column).
                if !self.stored
                    && self.peek_op(".")
                    && matches!(self.peek_at(1), Some(Token::Word(_) | Token::Quoted(_)))
                {
                    self.pos += 1;
                    let table = format!("{first}{0}{name}{0}{column}", crate::schemas::SEPARATOR);
                    return Ok(Expr::Column {
                        table: Some(table),
                        name: self.ident()?,
                    });
                }
                let names = [first.as_str(), &name, &column];
                let x = Expr::Column {
                    table: Some(self.table_of(&first, name.clone())),
                    name: column.clone(),
                };
                return Ok(self.or_variable(&names, x));
            }
            let x = Expr::Column {
                table: Some(first.clone()),
                name: name.clone(),
            };
            return Ok(self.or_variable(&[&first, &name], x));
        }
        let x = Expr::Column {
            table: None,
            name: first.clone(),
        };
        Ok(self.or_variable(&[&first], x))
    }

    /// SQL/JSON's functions written with keywords (PLAN.md §M14.15 J3b),
    /// at `name(`: desugared into calls of the functions
    /// [`crate::json::sqljson`] registers, the options as constant
    /// arguments; a `RETURNING` type as a typed `NULL` the function takes
    /// its result type from.  `None`: not one of them — `json_object` with
    /// neither `VALUE` nor `:` is PostgreSQL's older `json_object(text[])`.
    fn sql_json(&mut self, first: &str) -> Result<Option<Expr>> {
        const NAMES: [&str; 9] = [
            "json_exists",
            "json_value",
            "json_query",
            "json_object",
            "json_array",
            "json_objectagg",
            "json_arrayagg",
            "json_scalar",
            "json_serialize",
        ];
        if !NAMES.contains(&first) && first != "json" {
            return Ok(None);
        }
        let save = self.pos;
        self.pos += 1;
        let e = match first {
            "json_exists" | "json_value" | "json_query" => self.json_query_call(first)?,
            "json_object" => match self.json_object()? {
                Some(e) => e,
                None => {
                    self.pos = save;
                    return Ok(None);
                }
            },
            "json_array" => self.json_array()?,
            "json_objectagg" => {
                let k = self.expr()?;
                if !(self.eat_kw("value") || self.eat_op(":")) {
                    return Err(self.error("expected VALUE or : after the key"));
                }
                let v = self.json_input()?;
                let absent = self.json_on_null(false);
                let unique = self.json_unique();
                let returning = self.json_returning()?;
                self.expect_op(")")?;
                let f = json_call(
                    "__json_objectagg",
                    vec![k, v, boolean(absent), boolean(unique)],
                );
                returning_cast(f, returning)
            }
            "json_arrayagg" => {
                let v = self.json_input()?;
                let order_by = if self.eat_kws(&["order", "by"]) {
                    self.order_items()?
                } else {
                    vec![]
                };
                let absent = self.json_on_null(true);
                let returning = self.json_returning()?;
                self.expect_op(")")?;
                let f = Expr::Function {
                    name: "__json_arrayagg".into(),
                    args: vec![v, boolean(absent)],
                    distinct: false,
                    star: false,
                    order_by,
                    within_group: false,
                    filter: None,
                };
                returning_cast(f, returning)
            }
            "json" => {
                let x = self.expr()?;
                self.json_format();
                let unique = self.json_unique();
                self.expect_op(")")?;
                json_call("__json_parse", vec![x, boolean(unique)])
            }
            "json_scalar" => {
                let x = self.expr()?;
                self.expect_op(")")?;
                json_call("to_json", vec![x])
            }
            _ => {
                // json_serialize
                let x = self.json_input()?;
                let returning = self.json_returning()?;
                self.expect_op(")")?;
                let text = sql_cast(sql_cast(x, json_type()), SqlType::builtin(DataType::Text));
                returning_cast(text, returning)
            }
        };
        Ok(Some(e))
    }

    /// `JSON_EXISTS`, `JSON_VALUE`, `JSON_QUERY` after the `(`.
    fn json_query_call(&mut self, name: &str) -> Result<Expr> {
        let context = self.json_input()?;
        self.expect_op(",")?;
        let path = self.expr()?;
        let vars = self.json_passing()?;
        let returning = if name == "json_exists" {
            None
        } else {
            self.json_returning()?
        };
        let (wrapper, omit_quotes) = if name == "json_query" {
            let (w, q, _) = self.json_wrapper_quotes()?;
            (w, q)
        } else {
            (0, false)
        };
        let (on_empty, on_error) = self.json_behaviors(name)?;
        self.expect_op(")")?;
        let null = || Expr::Literal(Value::Null);
        if name == "json_exists" {
            let on_error = on_error.map_or(JSON_FALSE, |b| b.0);
            return Ok(json_call(
                "__json_exists",
                vec![context, path, vars, int(on_error)],
            ));
        }
        let witness = match returning {
            Some((ty, typmod)) => Expr::Cast {
                expr: Box::new(null()),
                ty,
                typmod,
            },
            None if name == "json_value" => sql_cast(null(), SqlType::builtin(DataType::Text)),
            None => sql_cast(null(), json_type()),
        };
        let (ek, ed) = on_empty.unwrap_or((JSON_NULL, null()));
        let (rk, rd) = on_error.unwrap_or((JSON_NULL, null()));
        let mut args = vec![context, path, vars, witness];
        if name == "json_query" {
            args.push(int(wrapper));
            args.push(boolean(omit_quotes));
        }
        args.extend([int(ek), ed, int(rk), rd]);
        Ok(json_call(&format!("__{name}"), args))
    }

    /// `PASSING v AS name, …`: the path's variables, as one object (`NULL`
    /// without them).
    fn json_passing(&mut self) -> Result<Expr> {
        if !self.eat_kw("passing") {
            return Ok(Expr::Literal(Value::Null));
        }
        let mut pairs = Vec::new();
        loop {
            let v = self.json_input()?;
            self.expect_kw("as")?;
            pairs.push(Expr::Literal(Value::Text(self.ident()?)));
            pairs.push(v);
            if !self.eat_op(",") {
                break;
            }
        }
        Ok(json_call("json_build_object", pairs))
    }

    /// `[WITH [CONDITIONAL | UNCONDITIONAL] [ARRAY] WRAPPER | WITHOUT
    /// [ARRAY] WRAPPER] [KEEP | OMIT QUOTES [ON SCALAR STRING]]`: the
    /// wrapper (0 none, 1 unconditional, 2 conditional), whether quotes
    /// are omitted, and whether either was written.
    fn json_wrapper_quotes(&mut self) -> Result<(i64, bool, bool)> {
        let (mut wrapper, mut omit_quotes, mut written) = (0, false, false);
        if self.eat_kw("without") {
            self.eat_kw("array");
            self.expect_kw("wrapper")?;
            written = true;
        } else if self.peek_kw("with") && !self.peek_at(1).is_some_and(|t| t.is("unique")) {
            self.pos += 1;
            wrapper = if self.eat_kw("conditional") {
                2
            } else {
                self.eat_kw("unconditional");
                1
            };
            self.eat_kw("array");
            self.expect_kw("wrapper")?;
            written = true;
        }
        if self.peek_kw("keep") || self.peek_kw("omit") {
            omit_quotes = self.eat_kw("omit");
            self.eat_kw("keep");
            self.expect_kw("quotes")?;
            if self.eat_kw("on") {
                self.expect_kw("scalar")?;
                self.expect_kw("string")?;
            }
            if wrapper != 0 && omit_quotes {
                return Err(Error::syntax(
                    "SQL/JSON QUOTES behavior must not be specified when WITH WRAPPER is used",
                ));
            }
            written = true;
        }
        Ok((wrapper, omit_quotes, written))
    }

    /// `JSON_TABLE(…)` after the `(` (PLAN.md §M14.15 J3c): a lateral
    /// subquery.  The row path's items come from `__json_table_rows`
    /// (`item`, `ord`); a column is `JSON_VALUE`, `JSON_QUERY` or
    /// `JSON_EXISTS` of the item, by the call the functions above make; a
    /// `NESTED PATH` is a lateral left join of its rows, siblings' rows
    /// unioned (PostgreSQL's default plan: parent `OUTER` child, siblings
    /// `UNION`).
    fn json_table(&mut self) -> Result<Query> {
        let context = self.json_input()?;
        self.expect_op(",")?;
        let path = self.expr()?;
        if self.eat_kw("as") {
            self.ident()?;
        }
        let vars = self.json_passing()?;
        let columns = self.json_table_columns()?;
        let error = if self.eat_kw("error") {
            self.expect_kw("on")?;
            self.expect_kw("error")?;
            true
        } else if self.eat_kw("empty") {
            self.eat_kw("array");
            self.expect_kw("on")?;
            self.expect_kw("error")?;
            false
        } else if self.peek_at(1).is_some_and(|t| t.is("on")) {
            return Err(Error::syntax(
                "invalid ON ERROR behavior for JSON_TABLE(): only ERROR or EMPTY [ARRAY]",
            ));
        } else {
            false
        };
        self.expect_op(")")?;
        let mut names = Vec::new();
        jt_names(&columns, &mut names)?;
        let mut n = 0;
        let (from, items) = jt_level(context, path, &vars, error, &columns, &mut n);
        Ok(select_query(items, from))
    }

    /// `COLUMNS (…)`.
    fn json_table_columns(&mut self) -> Result<Vec<JtColumn>> {
        self.expect_kw("columns")?;
        self.expect_op("(")?;
        let mut columns = Vec::new();
        loop {
            columns.push(self.json_table_column()?);
            if !self.eat_op(",") {
                break;
            }
        }
        self.expect_op(")")?;
        Ok(columns)
    }

    fn json_table_column(&mut self) -> Result<JtColumn> {
        let nested = self.peek_kw("nested")
            && self
                .peek_at(1)
                .is_some_and(|t| t.is("path") || matches!(t, Token::Str(_)));
        if nested {
            self.pos += 1;
            self.eat_kw("path");
            let path = self.string_literal()?;
            if self.eat_kw("as") {
                self.ident()?;
            }
            let columns = self.json_table_columns()?;
            return Ok(JtColumn::Nested { path, columns });
        }
        let name = self.ident()?;
        if self.eat_kws(&["for", "ordinality"]) {
            return Ok(JtColumn::Ordinality(name));
        }
        let (ty, typmod) = self.data_type()?;
        if self.eat_kw("exists") {
            let path = self.json_table_path()?;
            let (_, on_error) = self.json_behaviors("json_exists")?;
            return Ok(JtColumn::Exists {
                name,
                ty,
                typmod,
                path,
                on_error,
            });
        }
        let format_json = self.json_format();
        let path = self.json_table_path()?;
        let (wrapper, omit_quotes, written) = self.json_wrapper_quotes()?;
        let json_typed = matches!(&ty, SqlType::Named { name, array: false, .. } if name == "json" || name == "jsonb");
        let query = format_json || written || json_typed;
        let (on_empty, on_error) =
            self.json_behaviors(if query { "json_query" } else { "json_value" })?;
        Ok(JtColumn::Path {
            name,
            ty,
            typmod,
            query,
            path,
            wrapper,
            omit_quotes,
            on_empty,
            on_error,
        })
    }

    /// `PATH 'path'`, a string constant.
    fn json_table_path(&mut self) -> Result<Option<String>> {
        if !self.eat_kw("path") {
            return Ok(None);
        }
        self.string_literal().map(Some)
    }

    /// `[WAIT ms]`: a number, or `$n`.
    fn wait(&mut self) -> Result<Option<crate::ast::Wait>> {
        Ok(if self.eat_kw("wait") {
            Some(match self.peek().cloned() {
                Some(Token::Number(n)) => {
                    self.pos += 1;
                    crate::ast::Wait::Ms(
                        n.parse()
                            .map_err(|_| self.error("WAIT takes milliseconds: a whole number"))?,
                    )
                }
                Some(Token::Param(n)) => {
                    self.pos += 1;
                    crate::ast::Wait::Param(self.param(n)?)
                }
                _ => return Err(self.error("WAIT takes milliseconds: a number or $n")),
            })
        } else {
            None
        })
    }

    fn string_literal(&mut self) -> Result<String> {
        match self.peek() {
            Some(Token::Str(s)) => {
                let s = s.clone();
                self.pos += 1;
                Ok(s)
            }
            _ => Err(self.error("expected a string constant")),
        }
    }

    /// `… ON EMPTY` and `… ON ERROR`, in that order, as the function
    /// allows them.
    #[allow(clippy::type_complexity)]
    fn json_behaviors(&mut self, name: &str) -> Result<(Option<(i64, Expr)>, Option<(i64, Expr)>)> {
        let (mut empty, mut error) = (None, None);
        loop {
            let b = if self.eat_kw("error") {
                (JSON_ERROR, Expr::Literal(Value::Null))
            } else if self.peek_kw("null") && self.peek_at(1).is_some_and(|t| t.is("on")) {
                self.pos += 1;
                (JSON_NULL, Expr::Literal(Value::Null))
            } else if self.eat_kw("default") {
                (JSON_DEFAULT, self.expr()?)
            } else if self.eat_kw("empty") {
                if self.eat_kw("object") {
                    (JSON_EMPTY_OBJECT, Expr::Literal(Value::Null))
                } else {
                    self.eat_kw("array");
                    (JSON_EMPTY_ARRAY, Expr::Literal(Value::Null))
                }
            } else if self.eat_kw("true") {
                (JSON_TRUE, Expr::Literal(Value::Null))
            } else if self.eat_kw("false") {
                (JSON_FALSE, Expr::Literal(Value::Null))
            } else if self.eat_kw("unknown") {
                (JSON_UNKNOWN, Expr::Literal(Value::Null))
            } else {
                break;
            };
            self.expect_kw("on")?;
            let on_empty = if self.eat_kw("empty") {
                true
            } else if self.eat_kw("error") {
                false
            } else {
                return Err(self.error("expected EMPTY or ERROR after ON"));
            };
            let allowed: &[i64] = match name {
                "json_exists" => &[JSON_ERROR, JSON_TRUE, JSON_FALSE, JSON_UNKNOWN],
                "json_value" => &[JSON_ERROR, JSON_NULL, JSON_DEFAULT],
                _ => &[
                    JSON_ERROR,
                    JSON_NULL,
                    JSON_DEFAULT,
                    JSON_EMPTY_ARRAY,
                    JSON_EMPTY_OBJECT,
                ],
            };
            let clause = if on_empty { "ON EMPTY" } else { "ON ERROR" };
            if !allowed.contains(&b.0) || (on_empty && name == "json_exists") {
                return Err(Error::syntax(format!(
                    "invalid {clause} behavior for {}()",
                    name.to_uppercase()
                )));
            }
            let out_of_order = on_empty && error.is_some();
            let slot = if on_empty { &mut empty } else { &mut error };
            if slot.is_some() || out_of_order {
                return Err(Error::syntax(format!(
                    "{clause} given twice or out of order"
                )));
            }
            *slot = Some(b);
        }
        Ok((empty, error))
    }

    /// `JSON_OBJECT(…)` after the `(`; `None` when it is not the SQL/JSON
    /// constructor.
    fn json_object(&mut self) -> Result<Option<Expr>> {
        let mut args = Vec::new();
        // A key and its value — `VALUE` or `:` at the call's depth — or
        // none: else not the constructor, told before parsing (as
        // [`Parser::holds_at_depth`] tells the other forms).
        self.pos -= 1;
        let pairs = self.holds_at_depth(&["value"], &[":"]);
        self.pos += 1;
        if !self.peek_op(")") && !self.json_options_next() {
            if !pairs {
                return Ok(None);
            }
            loop {
                let k = self.expr()?;
                if !(self.eat_kw("value") || self.eat_op(":")) {
                    return Ok(None);
                }
                args.push(k);
                args.push(self.json_input()?);
                if !self.eat_op(",") {
                    break;
                }
            }
        }
        let absent = self.json_on_null(false);
        let unique = self.json_unique();
        let returning = self.json_returning()?;
        self.expect_op(")")?;
        let mut all = vec![boolean(absent), boolean(unique)];
        all.extend(args);
        Ok(Some(returning_cast(
            json_call("__json_object", all),
            returning,
        )))
    }

    /// `JSON_ARRAY(…)` after the `(`: of values, or of a query's rows.
    fn json_array(&mut self) -> Result<Expr> {
        if self.at_query() {
            let q = self.query()?;
            let returning = self.json_returning()?;
            self.expect_op(")")?;
            // (SELECT JSON_ARRAYAGG(x) FROM (query) AS q(x)), as
            // PostgreSQL reads it.
            let agg = json_call(
                "__json_arrayagg",
                vec![
                    Expr::Column {
                        table: Some("__json_array".into()),
                        name: "x".into(),
                    },
                    boolean(true),
                ],
            );
            let select = Select {
                distinct: false,
                distinct_on: Vec::new(),
                items: vec![SelectItem::Expr {
                    expr: agg,
                    alias: None,
                }],
                from: vec![TableRef::Subquery {
                    query: Box::new(q),
                    alias: "__json_array".into(),
                    columns: vec!["x".into()],
                }],
                filter: None,
                group_by: vec![],
                grouping_sets: None,
                having: None,
                windows: vec![],
            };
            let f = Expr::Subquery(Box::new(Query {
                with: None,
                body: SetExpr::Select(Box::new(select)),
                order_by: vec![],
                limit: None,
                offset: None,
                locking: Vec::new(),
            }));
            return Ok(returning_cast(f, returning));
        }
        let mut values = Vec::new();
        if !self.peek_op(")") && !self.json_options_next() {
            loop {
                values.push(self.json_input()?);
                if !self.eat_op(",") {
                    break;
                }
            }
        }
        let absent = self.json_on_null(true);
        let returning = self.json_returning()?;
        self.expect_op(")")?;
        let mut all = vec![boolean(absent)];
        all.extend(values);
        Ok(returning_cast(json_call("__json_array", all), returning))
    }

    /// Whether a constructor's options come next (`NULL ON NULL`, `WITH
    /// UNIQUE`, `RETURNING`), not a value.
    fn json_options_next(&self) -> bool {
        let then = |w: &str| self.peek_at(1).is_some_and(|t| t.is(w));
        self.peek_kw("returning")
            || ((self.peek_kw("null") || self.peek_kw("absent")) && then("on"))
            || ((self.peek_kw("with") || self.peek_kw("without")) && then("unique"))
    }

    /// A value with `FORMAT JSON` after it read as `json`.
    fn json_input(&mut self) -> Result<Expr> {
        let x = self.expr()?;
        Ok(if self.json_format() {
            sql_cast(x, json_type())
        } else {
            x
        })
    }

    /// `FORMAT JSON [ENCODING UTF8]`.
    fn json_format(&mut self) -> bool {
        if !self.eat_kws(&["format", "json"]) {
            return false;
        }
        if self.eat_kw("encoding") {
            self.pos += 1;
        }
        true
    }

    /// `NULL ON NULL` (`false`) or `ABSENT ON NULL` (`true`).
    fn json_on_null(&mut self, absent: bool) -> bool {
        if self.eat_kws(&["null", "on", "null"]) {
            false
        } else if self.eat_kws(&["absent", "on", "null"]) {
            true
        } else {
            absent
        }
    }

    /// `WITH UNIQUE [KEYS]` (`true`) or `WITHOUT UNIQUE [KEYS]`.
    fn json_unique(&mut self) -> bool {
        if self.eat_kws(&["with", "unique"]) {
            self.eat_kw("keys");
            true
        } else {
            if self.eat_kws(&["without", "unique"]) {
                self.eat_kw("keys");
            }
            false
        }
    }

    /// `RETURNING type [FORMAT JSON]`.
    fn json_returning(&mut self) -> Result<Option<(SqlType, TypeMod)>> {
        if !self.eat_kw("returning") {
            return Ok(None);
        }
        let t = self.data_type()?;
        self.json_format();
        Ok(Some(t))
    }

    fn case(&mut self) -> Result<Expr> {
        let operand = if self.peek_kw("when") {
            None
        } else {
            Some(Box::new(self.expr()?))
        };
        let mut whens = Vec::new();
        while self.eat_kw("when") {
            let cond = self.expr()?;
            self.expect_kw("then")?;
            whens.push((cond, self.expr()?));
        }
        if whens.is_empty() {
            return Err(self.error("CASE needs at least one WHEN"));
        }
        let otherwise = if self.eat_kw("else") {
            Some(Box::new(self.expr()?))
        } else {
            None
        };
        self.expect_kw("end")?;
        Ok(Expr::Case {
            operand,
            whens,
            otherwise,
        })
    }

    /// The infix operator at the cursor: its precedence and kind.
    fn infix(&self) -> Option<(u8, Infix)> {
        let t = self.peek()?;
        Some(match t {
            Token::Word(w) => match w.as_str() {
                "or" => (PREC_OR, Infix::Binary(BinaryOp::Or)),
                "and" => (PREC_AND, Infix::Binary(BinaryOp::And)),
                "is" => (PREC_IS, Infix::Is),
                "in" => (PREC_IN, Infix::In(false)),
                "at" if self.peek_kw_at(1, "time") && self.peek_kw_at(2, "zone") => {
                    (PREC_AT, Infix::AtZone(false))
                }
                "at" if self.peek_kw_at(1, "local") => (PREC_AT, Infix::AtZone(true)),
                "between" => (PREC_IN, Infix::Between(false)),
                "like" => (PREC_IN, Infix::Like(false, false)),
                "ilike" => (PREC_IN, Infix::Like(false, true)),
                "operator" if self.peek_at(1) == Some(&Token::Op("(")) => {
                    // OPERATOR([schema.]op)
                    let (op_at, len) = if matches!(self.peek_at(3), Some(Token::Op("."))) {
                        (4, 6)
                    } else {
                        (2, 4)
                    };
                    let Some(Token::Op(op)) = self.peek_at(op_at) else {
                        return None;
                    };
                    let (prec, op) = binary_operator(op)?;
                    (prec, Infix::Operator(op, len))
                }
                "not" => match self.peek_at(1)? {
                    t if t.is("in") => (PREC_IN, Infix::In(true)),
                    t if t.is("between") => (PREC_IN, Infix::Between(true)),
                    t if t.is("like") => (PREC_IN, Infix::Like(true, false)),
                    t if t.is("ilike") => (PREC_IN, Infix::Like(true, true)),
                    _ => return None,
                },
                _ => return None,
            },
            Token::Op(op) => {
                let (prec, op) = binary_operator(op)?;
                (prec, Infix::Binary(op))
            }
            Token::UserOp(o) if o == "^" => (PREC_EXP, Infix::User),
            // Any other operator: PostgreSQL's precedence for them.
            Token::UserOp(_) => (PREC_CONCAT, Infix::User),
            _ => return None,
        })
    }

    fn apply_infix(&mut self, left: Expr, prec: u8, kind: Infix) -> Result<Expr> {
        let boxed = Box::new(left);
        Ok(match kind {
            // timezone(zone, x), as PostgreSQL reads it; `AT LOCAL` the
            // session's zone.
            Infix::AtZone(local) => {
                self.pos += if local { 2 } else { 3 };
                let zone = if local {
                    Expr::Function {
                        name: "current_setting".into(),
                        args: vec![Expr::Literal(Value::Text("TimeZone".into()))],
                        distinct: false,
                        star: false,
                        order_by: Vec::new(),
                        within_group: false,
                        filter: None,
                    }
                } else {
                    self.expr_prec(prec + 1)?
                };
                Expr::Function {
                    name: "timezone".into(),
                    args: vec![zone, *boxed],
                    distinct: false,
                    star: false,
                    order_by: Vec::new(),
                    within_group: false,
                    filter: None,
                }
            }
            Infix::User => {
                let Some(Token::UserOp(op)) = self.next() else {
                    unreachable!("peeked")
                };
                Expr::Operator {
                    op,
                    left: boxed,
                    right: Box::new(self.expr_prec(prec + 1)?),
                }
            }
            Infix::Binary(op) | Infix::Operator(op, _) => {
                self.pos += match kind {
                    Infix::Operator(_, n) => n,
                    _ => 1,
                };
                // op ANY / SOME / ALL (array or subquery)
                let quantified = [("any", false), ("some", false), ("all", true)]
                    .into_iter()
                    .find(|(k, _)| self.peek_kw(k) && self.peek_at(1) == Some(&Token::Op("(")));
                if let Some((_, all)) = quantified {
                    self.pos += 2;
                    let right = if self.at_query() {
                        Expr::ArraySubquery(Box::new(self.query()?))
                    } else {
                        self.expr()?
                    };
                    self.expect_op(")")?;
                    return Ok(Expr::AnyAll {
                        left: boxed,
                        op,
                        right: Box::new(right),
                        all,
                    });
                }
                Expr::Binary {
                    op,
                    left: boxed,
                    right: Box::new(self.expr_prec(prec + 1)?),
                }
            }
            Infix::Is => {
                self.pos += 1;
                let negated = self.eat_kw("not");
                if self.eat_kw("null") {
                    Expr::IsNull {
                        expr: boxed,
                        negated,
                    }
                } else if self.eat_kw("unknown") {
                    // x IS UNKNOWN: a boolean's IS NULL — `x AND true`
                    // keeps x's truth and refuses a non-boolean.
                    Expr::IsNull {
                        expr: Box::new(Expr::Binary {
                            op: BinaryOp::And,
                            left: boxed,
                            right: Box::new(Expr::Literal(Value::Bool(true))),
                        }),
                        negated,
                    }
                } else if self.eat_kw("true") || self.eat_kw("false") {
                    let v = self.toks[self.pos - 1].0.is("true");
                    // x IS TRUE: false for NULL, unlike x = TRUE.
                    let test = Expr::Function {
                        name: "coalesce".into(),
                        args: vec![
                            Expr::Binary {
                                op: BinaryOp::Eq,
                                left: boxed,
                                right: Box::new(Expr::Literal(Value::Bool(v))),
                            },
                            Expr::Literal(Value::Bool(false)),
                        ],
                        distinct: false,
                        star: false,
                        order_by: vec![],
                        within_group: false,
                        filter: None,
                    };
                    if negated {
                        Expr::Unary {
                            op: UnaryOp::Not,
                            expr: Box::new(test),
                        }
                    } else {
                        test
                    }
                } else if self.eat_kw("distinct") {
                    self.expect_kw("from")?;
                    let right = self.expr_prec(PREC_IS + 1)?;
                    let f = Expr::Function {
                        name: "__is_distinct_from".into(),
                        args: vec![*boxed, right],
                        distinct: false,
                        star: false,
                        order_by: vec![],
                        within_group: false,
                        filter: None,
                    };
                    if negated {
                        Expr::Unary {
                            op: UnaryOp::Not,
                            expr: Box::new(f),
                        }
                    } else {
                        f
                    }
                } else if self.eat_kw("json") {
                    // x IS [NOT] JSON [VALUE | ARRAY | OBJECT | SCALAR]
                    // [WITH | WITHOUT UNIQUE [KEYS]] (PLAN.md §M14.15 J3b).
                    let kind = ["value", "array", "object", "scalar"]
                        .iter()
                        .position(|k| self.eat_kw(k))
                        .unwrap_or(0);
                    let unique = self.json_unique();
                    let f = json_call("__is_json", vec![*boxed, int(kind as i64), boolean(unique)]);
                    if negated {
                        Expr::Unary {
                            op: UnaryOp::Not,
                            expr: Box::new(f),
                        }
                    } else {
                        f
                    }
                } else {
                    return Err(
                        self.error("expected NULL, TRUE, FALSE, DISTINCT FROM or JSON after IS")
                    );
                }
            }
            Infix::In(negated) => {
                self.pos += if negated { 2 } else { 1 };
                self.expect_op("(")?;
                if self.at_query() {
                    let q = self.query()?;
                    self.expect_op(")")?;
                    return Ok(Expr::InSubquery {
                        expr: boxed,
                        query: Box::new(q),
                        negated,
                    });
                }
                let mut list = vec![self.expr()?];
                while self.eat_op(",") {
                    list.push(self.expr()?);
                }
                self.expect_op(")")?;
                Expr::InList {
                    expr: boxed,
                    list,
                    negated,
                }
            }
            Infix::Between(negated) => {
                self.pos += if negated { 2 } else { 1 };
                let low = self.expr_prec(PREC_IN + 1)?;
                self.expect_kw("and")?;
                let high = self.expr_prec(PREC_IN + 1)?;
                Expr::Between {
                    expr: boxed,
                    low: Box::new(low),
                    high: Box::new(high),
                    negated,
                }
            }
            Infix::Like(negated, case_insensitive) => {
                self.pos += if negated { 2 } else { 1 };
                let mut pattern = self.expr_prec(PREC_IN + 1)?;
                // `ESCAPE c`: the pattern rewritten with `\` its escape.
                if self.eat_kw("escape") {
                    let escape = self.expr_prec(PREC_IN + 1)?;
                    pattern = Expr::Function {
                        name: "like_escape".into(),
                        args: vec![pattern, escape],
                        distinct: false,
                        star: false,
                        order_by: Vec::new(),
                        within_group: false,
                        filter: None,
                    };
                }
                Expr::Like {
                    expr: boxed,
                    pattern: Box::new(pattern),
                    negated,
                    case_insensitive,
                }
            }
        })
    }
}

/// An item of `GROUP BY`.
enum GroupItem {
    /// A key.
    Key(Expr),
    /// Sets of keys.
    Sets(Vec<Vec<Expr>>),
}

/// A binary operator token: its precedence and operator.
fn binary_operator(op: &str) -> Option<(u8, BinaryOp)> {
    Some(match op {
        "=" => (PREC_CMP, BinaryOp::Eq),
        "<>" => (PREC_CMP, BinaryOp::NotEq),
        "<" => (PREC_CMP, BinaryOp::Lt),
        "<=" => (PREC_CMP, BinaryOp::LtEq),
        ">" => (PREC_CMP, BinaryOp::Gt),
        ">=" => (PREC_CMP, BinaryOp::GtEq),
        "||" => (PREC_CONCAT, BinaryOp::Concat),
        "~" => (PREC_CONCAT, BinaryOp::Match),
        "!~" => (PREC_CONCAT, BinaryOp::NotMatch),
        "~*" => (PREC_CONCAT, BinaryOp::IMatch),
        "!~*" => (PREC_CONCAT, BinaryOp::NotIMatch),
        "+" => (PREC_ADD, BinaryOp::Add),
        "-" => (PREC_ADD, BinaryOp::Sub),
        "*" => (PREC_MUL, BinaryOp::Mul),
        "/" => (PREC_MUL, BinaryOp::Div),
        "%" => (PREC_MUL, BinaryOp::Mod),
        _ => return None,
    })
}

#[derive(Clone, Copy)]
enum Infix {
    Binary(BinaryOp),
    /// `OPERATOR(…)`: the operator and how many tokens it takes.
    Operator(BinaryOp, usize),
    Is,
    In(bool),
    Between(bool),
    Like(bool, bool),
    /// A [`Token::UserOp`].
    User,
    /// `AT TIME ZONE zone` (false) or `AT LOCAL` (true).
    AtZone(bool),
}

const PREC_OR: u8 = 1;
const PREC_AND: u8 = 2;
const PREC_NOT: u8 = 3;
const PREC_IS: u8 = 4;
const PREC_CMP: u8 = 5;
const PREC_IN: u8 = 6;
const PREC_CONCAT: u8 = 7;
const PREC_ADD: u8 = 8;
const PREC_MUL: u8 = 9;
/// `^`: above `*` and `/`, below a sign (`-2 ^ 2` is 4), as PostgreSQL's.
const PREC_EXP: u8 = 10;
/// `AT TIME ZONE`: above `^`, below a sign.
const PREC_AT: u8 = 11;
const PREC_UNARY: u8 = 12;

fn show(t: &Token) -> String {
    match t {
        Token::Word(w) => format!("\"{w}\""),
        Token::Quoted(q) => format!("\"{q}\""),
        Token::Str(s) => format!("'{s}'"),
        Token::Number(n) => n.clone(),
        Token::Param(n) => format!("${n}"),
        Token::Op(o) => format!("\"{o}\""),
        Token::UserOp(o) => format!("\"{o}\""),
    }
}

// SQL/JSON's ON EMPTY / ON ERROR behaviors, as the functions of
// `json::sqljson` take them.
const JSON_NULL: i64 = 0;
const JSON_ERROR: i64 = 1;
const JSON_DEFAULT: i64 = 2;
const JSON_EMPTY_ARRAY: i64 = 3;
const JSON_EMPTY_OBJECT: i64 = 4;
const JSON_TRUE: i64 = 5;
const JSON_FALSE: i64 = 6;
const JSON_UNKNOWN: i64 = 7;

fn json_call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Function {
        name: name.into(),
        args,
        distinct: false,
        star: false,
        order_by: vec![],
        within_group: false,
        filter: None,
    }
}

fn int(i: i64) -> Expr {
    Expr::Literal(Value::Int(i))
}

fn boolean(b: bool) -> Expr {
    Expr::Literal(Value::Bool(b))
}

fn json_type() -> SqlType {
    SqlType::Named {
        schema: None,
        name: "json".into(),
        array: false,
    }
}

fn sql_cast(x: Expr, ty: SqlType) -> Expr {
    Expr::Cast {
        expr: Box::new(x),
        ty,
        typmod: TypeMod::default(),
    }
}

fn returning_cast(x: Expr, returning: Option<(SqlType, TypeMod)>) -> Expr {
    match returning {
        Some((ty, typmod)) => Expr::Cast {
            expr: Box::new(x),
            ty,
            typmod,
        },
        None => x,
    }
}

/// A `JSON_TABLE` column, as written.
enum JtColumn {
    /// `name FOR ORDINALITY`.
    Ordinality(String),
    /// `name type [FORMAT JSON] [PATH p] [wrapper] [quotes] [ON EMPTY]
    /// [ON ERROR]`: `JSON_QUERY`'s when `query`, else `JSON_VALUE`'s.
    Path {
        name: String,
        ty: SqlType,
        typmod: TypeMod,
        query: bool,
        path: Option<String>,
        wrapper: i64,
        omit_quotes: bool,
        on_empty: Option<(i64, Expr)>,
        on_error: Option<(i64, Expr)>,
    },
    /// `name type EXISTS [PATH p] [ON ERROR]`.
    Exists {
        name: String,
        ty: SqlType,
        typmod: TypeMod,
        path: Option<String>,
        on_error: Option<(i64, Expr)>,
    },
    /// `NESTED [PATH] p [AS name] COLUMNS (…)`.
    Nested {
        path: String,
        columns: Vec<JtColumn>,
    },
}

/// The column names, each once (`42712`, as PostgreSQL's).
fn jt_names(columns: &[JtColumn], names: &mut Vec<String>) -> Result<()> {
    for c in columns {
        let name = match c {
            JtColumn::Ordinality(n)
            | JtColumn::Path { name: n, .. }
            | JtColumn::Exists { name: n, .. } => n,
            JtColumn::Nested { columns, .. } => {
                jt_names(columns, names)?;
                continue;
            }
        };
        if names.contains(name) {
            return Err(Error::duplicate_alias(format!(
                "duplicate JSON_TABLE column or path name: {name}"
            )));
        }
        names.push(name.clone());
    }
    Ok(())
}

/// A select list item: its expression, name and type (for the `NULL`s of
/// a sibling's rows).
type JtItem = (Expr, String, SqlType, TypeMod);

/// One level of a `JSON_TABLE`: the rows of `path` over `source`, its
/// columns, its nested levels joined.
fn jt_level(
    source: Expr,
    path: Expr,
    vars: &Expr,
    error: bool,
    columns: &[JtColumn],
    n: &mut usize,
) -> (TableRef, Vec<JtItem>) {
    let k = *n;
    *n += 1;
    let rows_alias = format!("__json_table_{k}");
    let nested_alias = format!("__json_table_nested_{k}");
    let column = |table: &str, name: &str| Expr::Column {
        table: Some(table.into()),
        name: name.into(),
    };
    let item = || column(&rows_alias, "item");
    let rows = TableRef::Function {
        name: "__json_table_rows".into(),
        args: vec![source, path, vars.clone(), boolean(error)],
        ordinality: false,
        alias: Some(rows_alias.clone()),
        columns: vec!["item".into(), "ord".into()],
        named: Vec::new(),
    };
    let default_path =
        |name: &str| format!("$.\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""));
    let null = || Expr::Literal(Value::Null);
    let mut items = Vec::new();
    let mut children = Vec::new();
    for c in columns {
        match c {
            JtColumn::Ordinality(name) => items.push((
                column(&rows_alias, "ord"),
                name.clone(),
                SqlType::builtin(DataType::BigInt),
                TypeMod::default(),
            )),
            JtColumn::Path {
                name,
                ty,
                typmod,
                query,
                path,
                wrapper,
                omit_quotes,
                on_empty,
                on_error,
            } => {
                let p = path.clone().unwrap_or_else(|| default_path(name));
                let witness = Expr::Cast {
                    expr: Box::new(null()),
                    ty: ty.clone(),
                    typmod: *typmod,
                };
                let mut args = vec![item(), Expr::Literal(Value::Text(p)), vars.clone(), witness];
                if *query {
                    args.push(int(*wrapper));
                    args.push(boolean(*omit_quotes));
                }
                let (ek, ed) = on_empty.clone().unwrap_or((JSON_NULL, null()));
                let (rk, rd) = on_error.clone().unwrap_or((JSON_NULL, null()));
                args.extend([int(ek), ed, int(rk), rd]);
                let f = if *query {
                    "__json_query"
                } else {
                    "__json_value"
                };
                items.push((json_call(f, args), name.clone(), ty.clone(), *typmod));
            }
            JtColumn::Exists {
                name,
                ty,
                typmod,
                path,
                on_error,
            } => {
                let p = path.clone().unwrap_or_else(|| default_path(name));
                let rk = on_error.as_ref().map_or(JSON_FALSE, |b| b.0);
                let e = json_call(
                    "__json_exists",
                    vec![item(), Expr::Literal(Value::Text(p)), vars.clone(), int(rk)],
                );
                let e = returning_cast(e, Some((ty.clone(), *typmod)));
                items.push((e, name.clone(), ty.clone(), *typmod));
            }
            JtColumn::Nested { path, columns } => {
                let p = Expr::Literal(Value::Text(path.clone()));
                let (from, sub) = jt_level(item(), p, vars, error, columns, n);
                for (_, name, ty, typmod) in &sub {
                    items.push((
                        column(&nested_alias, name),
                        name.clone(),
                        ty.clone(),
                        *typmod,
                    ));
                }
                children.push((from, sub));
            }
        }
    }
    if children.is_empty() {
        return (rows, items);
    }
    // The children's rows, unioned: each child's columns, the others' NULL.
    let mut branches = Vec::new();
    for (i, (from, _)) in children.iter().enumerate() {
        let mut select = Vec::new();
        for (j, (_, sub)) in children.iter().enumerate() {
            for (e, name, ty, typmod) in sub {
                let e = if i == j {
                    e.clone()
                } else {
                    Expr::Cast {
                        expr: Box::new(null()),
                        ty: ty.clone(),
                        typmod: *typmod,
                    }
                };
                select.push((e, name.clone(), ty.clone(), *typmod));
            }
        }
        branches.push(select_body(select, from.clone()));
    }
    let mut body = branches.remove(0);
    for b in branches {
        body = SetExpr::SetOp {
            op: SetOp::Union,
            left: Box::new(body),
            right: Box::new(b),
            all: true,
        };
    }
    let nested = TableRef::Lateral(Box::new(TableRef::Subquery {
        query: Box::new(Query {
            with: None,
            body,
            order_by: vec![],
            limit: None,
            offset: None,
            locking: Vec::new(),
        }),
        alias: nested_alias,
        columns: vec![],
    }));
    let from = TableRef::Join {
        left: Box::new(rows),
        right: Box::new(nested),
        kind: JoinKind::Left,
        on: Some(boolean(true)),
        using: vec![],
        natural: false,
    };
    (from, items)
}

fn select_body(items: Vec<JtItem>, from: TableRef) -> SetExpr {
    SetExpr::Select(Box::new(Select {
        distinct: false,
        distinct_on: Vec::new(),
        items: items
            .into_iter()
            .map(|(expr, name, _, _)| SelectItem::Expr {
                expr,
                alias: Some(name),
            })
            .collect(),
        from: vec![from],
        filter: None,
        group_by: vec![],
        grouping_sets: None,
        having: None,
        windows: vec![],
    }))
}

fn select_query(items: Vec<JtItem>, from: TableRef) -> Query {
    Query {
        with: None,
        body: select_body(items, from),
        order_by: vec![],
        limit: None,
        offset: None,
        locking: Vec::new(),
    }
}

/// A zone `east` seconds east of UTC as a POSIX string, the form
/// PostgreSQL shows a numeric `SET TIME ZONE` in (`<+05:30>-05:30`).
fn east_zone(east: i64) -> String {
    let name = crate::tz::offset_text(east as i32);
    let west = crate::tz::offset_text(-east as i32);
    format!("<{name}>{west}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A statement's text is cut at the lexer's spaces only: a space
    /// beyond ASCII (U+2006 here, found by the `sql_parse` fuzzer) is an
    /// identifier's, as in PostgreSQL, and the text parses again the same.
    #[test]
    fn statement_text_keeps_spaces_beyond_ascii() {
        for sql in ["SELECT ', '\u{2006}", "SELECT 1 \u{a0}x;  SELECT 2\u{2006}"] {
            for (stmt, text) in parse_with_text(sql).unwrap() {
                assert_eq!(parse_one(&text).unwrap(), stmt, "{text:?}");
            }
        }
    }

    fn ok(sql: &str) -> Statement {
        parse_one(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    /// `CUBE`'s and `ROLLUP`'s parenthesized elements, nested in
    /// subqueries and not parsing, read once each (found by the
    /// `sql_parse` fuzzer: each level parsed the next twice — 2^n; 40
    /// levels would not end).  The same text closed still parses.
    #[test]
    fn grouping_elements_nested_parse_in_linear_time() {
        let t = std::time::Instant::now();
        for kw in ["cube", "rollup"] {
            let open = format!("{kw}((((SELECT x GROUP BY ");
            let sql = format!("SELECT 1 GROUP BY {}", open.repeat(40));
            assert!(parse_one(&sql).is_err());
            let closed = format!("SELECT 1 GROUP BY {}y{}", open.repeat(6), "))))".repeat(6));
            ok(&closed);
        }
        assert!(
            t.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            t.elapsed()
        );
    }

    /// Parentheses nested past the bound fail at once, however deep: each
    /// `(` looked for its `)` again, quadratic in the depth (found by the
    /// `sql_parse` fuzzer: `SELECT ((((…1))))` of 3000 levels took over
    /// its 10 s; 20000 here would take minutes).  Nested within it, a
    /// parenthesised query still parses.
    #[test]
    #[cfg_attr(target_os = "wasi", ignore = "WASI has no threads")]
    fn deep_parentheses_fail_in_linear_time() {
        // A thousand levels of expression take more than a test thread's
        // stack (a session's thread has more: `MAX_NESTING`).
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(|| {
                let t = std::time::Instant::now();
                let d = 20_000;
                let sql = format!("SELECT {}1{}", "(".repeat(d), ")".repeat(d));
                let e = parse_one(&sql).unwrap_err();
                assert_eq!(e.code, "54001", "{e}");
                assert!(
                    t.elapsed() < std::time::Duration::from_secs(5),
                    "{:?}",
                    t.elapsed()
                );
                ok("SELECT ((((SELECT 1) UNION (SELECT 2))))");
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// Calls with a special form nested in themselves parse in time linear
    /// in their depth (each was tried as its form, then parsed again as a
    /// plain call — twice the work a depth: the `sql_parse` fuzzer's
    /// nested `trim(` ran 6 s), and the forms still parse as they did.
    #[test]
    fn calls_with_special_forms_nested_parse_once() {
        for (open, close) in [
            ("trim(", ")"),
            ("position(", ")"),
            ("substring(", ", 1)"),
            ("overlay(", ")"),
            ("trim(", " , 'x')"),
            ("position('a' in ", ")"),
            ("json_object(", ")"),
            ("json_object('k' : ", ")"),
        ] {
            let sql = format!("SELECT {}x{}", open.repeat(40), close.repeat(40));
            let _ = parse_one(&sql);
        }
        let expr = |sql: &str| parse_expr(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let call = |name: &str, args: Vec<Expr>| Expr::Function {
            name: name.into(),
            args,
            distinct: false,
            star: false,
            order_by: vec![],
            within_group: false,
            filter: None,
        };
        let col = |c: &str| expr(c);
        let text = |t: &str| Expr::Literal(Value::Text(t.into()));
        let int = |i: i64| Expr::Literal(Value::Int(i));
        for (sql, want) in [
            ("trim(s)", call("trim", vec![col("s")])),
            ("trim(s, 'x')", call("btrim", vec![col("s"), text("x")])),
            (
                "trim(both 'x' from s)",
                call("btrim", vec![col("s"), text("x")]),
            ),
            ("trim(leading from s)", call("ltrim", vec![col("s")])),
            (
                "trim(trailing 'x' from s)",
                call("rtrim", vec![col("s"), text("x")]),
            ),
            (
                "trim('x' from trim(s))",
                call("btrim", vec![call("trim", vec![col("s")]), text("x")]),
            ),
            (
                "position('a' in s)",
                call("strpos", vec![col("s"), text("a")]),
            ),
            ("position(s)", call("position", vec![col("s")])),
            (
                "substring(s from 2 for 3)",
                call("substr", vec![col("s"), int(2), int(3)]),
            ),
            (
                "substring(s for 3)",
                call("substr", vec![col("s"), int(1), int(3)]),
            ),
            ("substring(s, 2)", call("substring", vec![col("s"), int(2)])),
            (
                "overlay(s placing 'x' from 2 for 1)",
                call("overlay", vec![col("s"), text("x"), int(2), int(1)]),
            ),
            (
                "overlay(s, 'x')",
                call("overlay", vec![col("s"), text("x")]),
            ),
        ] {
            assert_eq!(expr(sql), want, "{sql}");
        }
    }

    #[test]
    fn statements_parse() {
        for sql in [
            "CREATE TABLE t (id BIGINT PRIMARY KEY, name VARCHAR(20) NOT NULL DEFAULT 'x', score DOUBLE PRECISION CHECK (score >= 0))",
            "create table if not exists t2 (a int, b text, primary key (a, b), unique (b), constraint c check (a > 0))",
            "CREATE UNIQUE INDEX i ON t (name)",
            "DROP TABLE IF EXISTS a, b",
            "DROP INDEX i",
            "ALTER TABLE t ADD COLUMN extra BOOLEAN DEFAULT true",
            "INSERT INTO t (id, name) VALUES (1, 'a'), (2, 'b') RETURNING id",
            "INSERT INTO t SELECT * FROM u",
            "INSERT INTO t DEFAULT VALUES",
            "UPDATE t SET name = name || '!', score = score * 2 WHERE id IN (1, 2)",
            "DELETE FROM t WHERE NOT (id BETWEEN 1 AND 3)",
            "SELECT DISTINCT a.x, count(*) AS n FROM a JOIN b ON a.id = b.aid LEFT JOIN c USING (id) \
             WHERE a.x LIKE 'f%' GROUP BY a.x HAVING count(*) > 1 ORDER BY n DESC NULLS LAST LIMIT 10 OFFSET 2",
            "SELECT 1 UNION ALL SELECT 2 UNION SELECT 3 ORDER BY 1",
            "SELECT * FROM (SELECT 1 AS one) s, t CROSS JOIN u",
            "SELECT CASE WHEN x IS NULL THEN 0 ELSE x END, CAST(y AS TEXT), z::bigint FROM t",
            "SELECT * FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.id = t.id) AND id NOT IN (SELECT id FROM v)",
            "SELECT $1 + $2",
            "BEGIN ISOLATION LEVEL SERIALIZABLE",
            "START TRANSACTION READ ONLY",
            "COMMIT",
            "ROLLBACK WORK",
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
            "SET client_encoding TO 'UTF8'",
            "SHOW transaction isolation level",
            "EXPLAIN SELECT * FROM t",
            "ANALYZE t",
            "VALUES (1, 'a'), (2, 'b')",
        ] {
            ok(sql);
        }
        assert_eq!(parse("SELECT 1; SELECT 2;;").unwrap().len(), 2);
    }

    #[test]
    fn precedence() {
        let Statement::Query(q) = ok("SELECT 1 + 2 * 3 = 7 AND NOT false OR x IS NOT NULL") else {
            panic!()
        };
        let SetExpr::Select(s) = q.body else { panic!() };
        let SelectItem::Expr { expr, .. } = &s.items[0] else {
            panic!()
        };
        // ((1 + (2*3)) = 7 AND NOT false) OR (x IS NOT NULL)
        let Expr::Binary {
            op: BinaryOp::Or,
            left,
            right,
        } = expr
        else {
            panic!("{expr:?}")
        };
        assert!(matches!(**right, Expr::IsNull { negated: true, .. }));
        let Expr::Binary {
            op: BinaryOp::And,
            left: eq,
            ..
        } = &**left
        else {
            panic!()
        };
        let Expr::Binary {
            op: BinaryOp::Eq,
            left: sum,
            ..
        } = &**eq
        else {
            panic!()
        };
        let Expr::Binary {
            op: BinaryOp::Add,
            right: prod,
            ..
        } = &**sum
        else {
            panic!()
        };
        assert!(matches!(
            **prod,
            Expr::Binary {
                op: BinaryOp::Mul,
                ..
            }
        ));
    }

    #[test]
    fn defaults_and_checks_keep_their_text() {
        let Statement::CreateTable {
            columns,
            constraints,
            ..
        } = ok(
            "CREATE TABLE t (a INT DEFAULT 1 + 2 NOT NULL, b TEXT CHECK (length(b) > 0), CHECK (a < 100))",
        )
        else {
            panic!()
        };
        assert_eq!(columns[0].default.as_deref(), Some("1 + 2"));
        assert!(columns[0].not_null);
        assert_eq!(columns[1].checks, [(None, "length(b) > 0".to_string())]);
        assert_eq!(
            constraints,
            vec![TableConstraint::Check(None, "a < 100".into(), false)]
        );
    }

    #[test]
    fn errors_say_where() {
        let e = parse_one("SELECT FROM WHERE").unwrap_err();
        assert_eq!(e.code, "42601");
        assert!(e.message.contains("position"), "{}", e.message);
        assert!(parse_one("SELECT 1 2 3").is_err());
        assert_eq!(
            parse_one("CREATE TABLE t (a INT UNIQUE DEFERRABLE)")
                .unwrap_err()
                .code,
            "0A000"
        );
        assert_eq!(
            parse_one("SELECT -9223372036854775808").unwrap(),
            Statement::Query(Query {
                with: None,
                body: SetExpr::Select(Box::new(Select {
                    distinct: false,
                    distinct_on: Vec::new(),
                    items: vec![SelectItem::Expr {
                        expr: Expr::Literal(Value::Int(i64::MIN)),
                        alias: None
                    }],
                    from: vec![],
                    filter: None,
                    group_by: vec![],
                    grouping_sets: None,
                    having: None,
                    windows: vec![],
                })),
                order_by: vec![],
                limit: None,
                offset: None,
                locking: Vec::new(),
            })
        );
    }
}
