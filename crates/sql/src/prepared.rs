// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `PREPARE`, `EXECUTE`, `DEALLOCATE` (PLAN.md §M30 A7), as PostgreSQL's
//! documentation describes them: a statement kept by the session under a
//! name, run with values for its parameters.
//!
//! What is kept is the statement and its text; its plan is where every
//! statement's is, by the text ([`crate::catalog_cache`]), and so follows
//! the catalog.  The names are the session's, apart from those a protocol's
//! own prepared statements have; a rollback keeps them.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use crate::ast::{Expr, Statement};
use crate::error::{Error, Result};
use crate::session::OutColumn;
use crate::types::{DataType, Value};

/// A statement kept.
#[derive(Debug)]
pub struct Prepared {
    /// The statement …
    pub statement: Statement,
    /// … its text …
    pub text: String,
    /// … and that of the `PREPARE`.
    pub whole: String,
    /// Its parameters' types (`None`: not known, a text's).
    pub params: Vec<Option<DataType>>,
    /// Its result's columns, if it has rows.
    pub columns: Option<Vec<OutColumn>>,
    /// When (µs since 2000).
    pub at: i64,
}

/// A session's prepared statements, by name.
#[derive(Clone, Debug, Default)]
pub struct Statements(Arc<Mutex<BTreeMap<String, Arc<Prepared>>>>);

thread_local! {
    static LENT: RefCell<Option<Statements>> = const { RefCell::new(None) };
}

impl Statements {
    fn with<R>(&self, f: impl FnOnce(&mut BTreeMap<String, Arc<Prepared>>) -> R) -> R {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The one called `name`.
    pub fn get(&self, name: &str) -> Result<Arc<Prepared>> {
        self.with(|m| m.get(name).cloned())
            .ok_or_else(|| missing(name))
    }

    /// Keeps `p` under a name not taken.
    pub fn keep(&self, name: &str, p: Prepared) -> Result<()> {
        self.with(|m| {
            if m.contains_key(name) {
                return Err(Error::duplicate_prepared(format!(
                    "prepared statement \"{name}\" already exists"
                )));
            }
            m.insert(name.to_string(), Arc::new(p));
            Ok(())
        })
    }

    /// Forgets the one called `name`, or all.
    pub fn forget(&self, name: Option<&str>) -> Result<()> {
        self.with(|m| match name {
            None => {
                m.clear();
                Ok(())
            }
            Some(n) => m.remove(n).map(|_| ()).ok_or_else(|| missing(n)),
        })
    }

    /// Runs `f` with these the session's.
    pub fn lend<R>(&self, f: impl FnOnce() -> R) -> R {
        let before = LENT.with(|l| l.replace(Some(self.clone())));
        let r = f();
        LENT.with(|l| l.replace(before));
        r
    }
}

fn missing(name: &str) -> Error {
    Error::undefined_prepared(format!("prepared statement \"{name}\" does not exist"))
}

/// The running session's prepared statements, by name.
pub fn all() -> Vec<(String, Arc<Prepared>)> {
    let lent = LENT.with(|l| l.borrow().clone());
    lent.map_or(Vec::new(), |s| {
        s.with(|m| m.iter().map(|(n, p)| (n.clone(), Arc::clone(p))).collect())
    })
}

/// Whether `PREPARE` takes the statement: one that reads or writes rows.
pub fn may(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Query(_)
            | Statement::Locking(_)
            | Statement::Insert { .. }
            | Statement::Update { .. }
            | Statement::Delete { .. }
            | Statement::Merge { .. }
            | Statement::WithStatement { .. }
            | Statement::Beside { .. }
    )
}

/// The value of an argument that needs no evaluation.
pub fn plain(e: &Expr, params: &[Value]) -> Option<Value> {
    match e {
        Expr::Literal(v) => Some(v.clone()),
        Expr::Param(n) => params.get(n.checked_sub(1)?).cloned(),
        _ => None,
    }
}

impl Prepared {
    /// Arguments as its parameters' types take them.
    /// `cast` converts one the catalog knows the type of (an enum's).
    pub fn arguments(
        &self,
        name: &str,
        values: Vec<Value>,
        cast: impl Fn(Value, DataType) -> Result<Value>,
    ) -> Result<Vec<Value>> {
        self.takes(name, values.len())?;
        (values.into_iter().zip(&self.params))
            .map(|(v, t)| match t {
                Some(t) if !v.is_null() => cast(v, *t),
                _ => Ok(v),
            })
            .collect()
    }

    /// Refuses a number of arguments other than its parameters'.
    pub fn takes(&self, name: &str, n: usize) -> Result<()> {
        if n == self.params.len() {
            return Ok(());
        }
        Err(Error::syntax(format!(
            "wrong number of parameters for prepared statement \"{name}\""
        ))
        .with_hint(format!(
            "Expected {} parameters but got {n}.",
            self.params.len()
        )))
    }
}
