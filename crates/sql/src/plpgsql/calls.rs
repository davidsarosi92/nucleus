// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The routines under way on this thread, each called by the one before
//! it: what `GET DIAGNOSTICS … = PG_CONTEXT` tells (gh #84).
//!
//! A routine says where it is only as it is about to run what may call
//! another; what stands there is put into words only when asked for.

use std::cell::RefCell;
use std::sync::Arc;

use super::run::Program;
use crate::routines::Frame;

/// Where in a body a statement is: its line, and what it is called, in one
/// number — it is noted at every statement of a loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spot(u32);

/// What statements are called.
const KINDS: &[&str] = &[
    "statement block",
    "assignment",
    "IF",
    "CASE",
    "LOOP",
    "WHILE",
    "FOR with integer loop variable",
    "FOR over SELECT rows",
    "FOR over EXECUTE statement",
    "FOR over cursor",
    "FOREACH over array",
    "EXIT",
    "CONTINUE",
    "RETURN",
    "RETURN NEXT",
    "RETURN QUERY",
    "RAISE",
    "ASSERT",
    "EXECUTE",
    "PERFORM",
    "CALL",
    "SQL statement",
    "OPEN",
    "MOVE",
    "FETCH",
    "CLOSE",
    "GET DIAGNOSTICS",
    "COMMIT",
    "ROLLBACK",
    "NULL",
    DECLARING,
];

impl Spot {
    const BITS: u32 = 6;

    /// Line `line`, a statement called `kind` ([`KINDS`]).
    pub(super) fn new(line: usize, kind: &str) -> Spot {
        let kind = KINDS.iter().position(|k| *k == kind);
        debug_assert!(kind.is_some());
        let line = (line as u32).min(u32::MAX >> Spot::BITS);
        Spot(line << Spot::BITS | kind.unwrap_or(0) as u32)
    }

    pub(super) fn line(self) -> usize {
        (self.0 >> Spot::BITS) as usize
    }

    fn kind(self) -> &'static str {
        KINDS[(self.0 & ((1 << Spot::BITS) - 1)) as usize]
    }
}

/// What a statement is called while its block's variables are made.
pub(super) const DECLARING: &str = "during statement block local variable initialization";

/// The SQL a statement of a body runs.
#[derive(Clone)]
pub(super) enum Runs {
    /// None: an expression, which calls as it is evaluated.
    Expression,
    /// A piece of the body, by its number.
    Piece(usize),
    /// `EXECUTE`'s.
    Text(Arc<str>),
}

enum Call {
    Body {
        program: Arc<Program>,
        at: Spot,
        runs: Runs,
    },
    /// A routine in SQL, and which of its statements runs.
    Sql { of: Arc<Frame>, statement: usize },
}

thread_local! {
    static CALLS: RefCell<Vec<Call>> = const { RefCell::new(Vec::new()) };
}

/// A routine is under way until this is dropped.
pub(crate) struct UnderWay(());

impl UnderWay {
    pub(super) fn body(program: &Arc<Program>) -> UnderWay {
        UnderWay::by(Call::Body {
            program: program.clone(),
            at: Spot::new(1, KINDS[0]),
            runs: Runs::Expression,
        })
    }

    /// A routine in SQL ([`statement`]).
    pub(crate) fn sql(of: &Arc<Frame>) -> UnderWay {
        UnderWay::by(Call::Sql {
            of: of.clone(),
            statement: 1,
        })
    }

    fn by(c: Call) -> UnderWay {
        CALLS.with(|l| l.borrow_mut().push(c));
        UnderWay(())
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        CALLS.with(|l| l.borrow_mut().pop());
    }
}

/// The innermost routine is at `now`, about to run `sql`.
pub(super) fn at(now: Spot, sql: Runs) {
    CALLS.with(|l| {
        if let Some(Call::Body { at, runs, .. }) = l.borrow_mut().last_mut() {
            (*at, *runs) = (now, sql);
        }
    });
}

/// The innermost routine, one in SQL, runs its `n`th statement.
pub(crate) fn statement(n: usize) {
    CALLS.with(|l| {
        if let Some(Call::Sql { statement, .. }) = l.borrow_mut().last_mut() {
            *statement = n;
        }
    });
}

/// A line of a context: PL/pgSQL's `name` is at `at`.
pub(super) fn line(name: &str, at: Spot) -> String {
    let (line, kind) = (at.line(), at.kind());
    let at = if kind == DECLARING { "" } else { "at " };
    format!("PL/pgSQL function {name} line {line} {at}{kind}")
}

/// A line of a context: statement `n` of a function `name` in SQL.
pub(crate) fn sql_line(name: &str, n: usize) -> String {
    format!("SQL function \"{name}\" statement {n}")
}

/// The routines under way, a line each and one for the SQL that called the
/// next, the innermost first: itself, at `here`.
pub(super) fn context(here: Spot) -> String {
    /// The most told, as of an error's ([`crate::Error::with_context`]).
    const MOST: usize = 64 << 10;
    CALLS.with(|l| {
        let mut out = String::new();
        let mut say = |what: &str| {
            let fits = out.len() + what.len() < MOST;
            if fits {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(what);
            }
            fits
        };
        for (i, c) in l.borrow().iter().rev().enumerate() {
            let fits = match c {
                Call::Body { program, .. } if i == 0 => say(&line(program.name(), here)),
                Call::Body { program, at, runs } => {
                    // (A loop's and a cursor's query is read ahead of it, not
                    // by it: as PostgreSQL tells it.)
                    let ahead = at.kind().starts_with("FOR ") || at.kind() == "OPEN";
                    let sql = match runs {
                        Runs::Piece(n) if !ahead => Some(program.sql(*n).statement()),
                        Runs::Text(t) if !ahead => Some((&**t).into()),
                        _ => None,
                    };
                    sql.is_none_or(|t| say(&format!("SQL statement \"{}\"", t.trim_end())))
                        && say(&line(program.name(), *at))
                }
                Call::Sql { of, statement } => say(&sql_line(of.name(), *statement)),
            };
            if !fits {
                break;
            }
        }
        out
    })
}
