// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `CREATE TABLE t (LIKE source [INCLUDING …])` (PLAN.md §M30): the
//! columns of a table, a view or a foreign table — names, types and `NOT
//! NULL` —, and what is asked for beside them, as PostgreSQL's.  The new
//! table is its own: no change of the source's reaches it.

use nucleus_kv::KvTxn;

use crate::ast::{Auto, ColumnSpec, Like, Statement, TableConstraint};
use crate::catalog::{Column, Index, Table};
use crate::error::{Error, Result};

const DEFAULTS: u32 = 1;
const CONSTRAINTS: u32 = 1 << 1;
const GENERATED: u32 = 1 << 2;
const IDENTITY: u32 = 1 << 3;
const INDEXES: u32 = 1 << 4;
const COMMENTS: u32 = 1 << 5;
const STATISTICS: u32 = 1 << 6;
/// PostgreSQL's `STORAGE` and `COMPRESSION`, settings of a column that
/// nucleus's have not: taken, and nothing to do.
const NOTHING: u32 = 1 << 7;

/// The bits of `INCLUDING word`.
pub(crate) fn part(word: &str) -> Option<u32> {
    Some(match word {
        "defaults" => DEFAULTS,
        "constraints" => CONSTRAINTS,
        "generated" => GENERATED,
        "identity" => IDENTITY,
        "indexes" => INDEXES,
        "comments" => COMMENTS,
        "statistics" => STATISTICS,
        "storage" | "compression" => NOTHING,
        "all" => u32::MAX,
        _ => return None,
    })
}

/// A new table with what its `LIKE`s take.
pub(crate) struct Taken {
    /// Its columns, theirs in their places.
    pub columns: Vec<ColumnSpec>,
    /// Its constraints.
    pub constraints: Vec<TableConstraint>,
    /// Its columns' comments.
    pub comments: Vec<(String, String)>,
    /// Statements to run once it is there: its indexes and statistics.
    pub after: Vec<Statement>,
}

fn one(sql: &str) -> Result<Statement> {
    (crate::parser::parse(sql)?.into_iter().next())
        .ok_or_else(|| Error::internal("no statement in LIKE's"))
}

/// `c` as a column written in `CREATE TABLE`.
fn spec(txn: &dyn KvTxn, c: &Column, parts: u32) -> Result<ColumnSpec> {
    let mut c = c.clone();
    let identity = c.identity.take();
    // (The default of an identity column calls its sequence.)
    if identity.is_some() || parts & DEFAULTS == 0 {
        c.default = None;
    }
    if parts & GENERATED == 0 {
        c.generated = None;
    }
    let sql = format!("CREATE TABLE t ({})", crate::definitions::column_sql(&c));
    let Statement::CreateTable { mut columns, .. } = one(&sql)? else {
        return Err(Error::internal("LIKE's column"));
    };
    let mut spec = columns.remove(0);
    if let Some(i) = identity.filter(|_| parts & IDENTITY != 0) {
        let options = match crate::sequences::get(txn, &i.sequence)? {
            Some(s) => crate::schema_diff::sequence_options(&s),
            None => String::new(),
        };
        let sql = format!(
            "CREATE TABLE t (c bigint GENERATED {} AS IDENTITY ({options}))",
            if i.always { "ALWAYS" } else { "BY DEFAULT" },
        );
        if let Statement::CreateTable { columns, .. } = one(&sql)? {
            spec.auto = columns.into_iter().next().and_then(|c| c.auto);
            debug_assert!(matches!(spec.auto, Some(Auto::Identity { name: None, .. })));
        }
    }
    Ok(spec)
}

/// The columns and constraints of a new table `name` with `like`'s among
/// them; `None`: it has no `LIKE`.
pub(crate) fn take(
    txn: &dyn KvTxn,
    name: &str,
    like: &[Like],
    columns: &[ColumnSpec],
    constraints: &[TableConstraint],
) -> Result<Option<Taken>> {
    if like.is_empty() {
        return Ok(None);
    }
    let mut out = Taken {
        columns: Vec::new(),
        constraints: constraints.to_vec(),
        comments: Vec::new(),
        after: Vec::new(),
    };
    let mut written = columns.iter().cloned();
    let mut before = 0;
    for l in like {
        out.columns.extend(written.by_ref().take(l.at - before));
        before = l.at;
        let source = l.source.as_str();
        let checker = crate::privileges::Checker::new();
        let read = |kind| checker.require(txn, kind, source, crate::privileges::SELECT, None);
        let theirs = if let Some(t) = crate::catalog::get_table(txn, source)? {
            read(crate::privileges::Kind::Table)?;
            of_table(name, &t, l.parts, &mut out)?;
            t.columns
        } else if let Some(v) = crate::views::get(txn, source)? {
            read(crate::privileges::Kind::Table)?;
            (v.columns.iter())
                .map(|(n, t)| Column::plain(n, *t, None, None))
                .collect()
        } else if let Some(t) = crate::foreign::table(txn, source)? {
            read(crate::privileges::Kind::Table)?;
            (t.columns.iter())
                .map(|c| {
                    let mut to = Column::plain(&c.name, c.ty, None, None);
                    to.nullable = c.nullable;
                    to
                })
                .collect()
        } else {
            return Err(Error::undefined_table(format!(
                "relation \"{source}\" does not exist"
            )));
        };
        for c in &theirs {
            out.columns.push(spec(txn, c, l.parts)?);
        }
    }
    out.columns.extend(written);
    Ok(Some(out))
}

/// What table `t` has beside its columns.
fn of_table(name: &str, t: &Table, parts: u32, out: &mut Taken) -> Result<()> {
    let names = |cols: &[usize]| -> Vec<String> {
        cols.iter().map(|&c| t.columns[c].name.clone()).collect()
    };
    if parts & CONSTRAINTS != 0 {
        for (n, text) in &t.checks {
            let check = TableConstraint::Check(Some(n.clone()), text.clone(), false);
            out.constraints.push(check);
        }
    }
    if parts & INDEXES != 0 {
        if !t.primary_key.is_empty() {
            let key = TableConstraint::PrimaryKey(None, names(&t.primary_key));
            out.constraints.push(key);
        }
        for ix in &t.indexes {
            if ix.constraint {
                let unique = TableConstraint::Unique(None, names(&ix.columns));
                out.constraints.push(unique);
                continue;
            }
            out.after.push(index(name, t, ix)?);
        }
    }
    if parts & COMMENTS != 0 {
        for c in &t.columns {
            if let Some(text) = &c.comment {
                out.comments.push((c.name.clone(), text.clone()));
            }
        }
    }
    if parts & STATISTICS != 0 {
        for s in &t.statistics {
            let columns = names(&s.columns);
            out.after.push(Statement::CreateStatistics {
                name: format!("{name}_{}_stat", columns.join("_")),
                table: name.to_string(),
                columns,
                if_not_exists: false,
            });
        }
    }
    Ok(())
}

/// Index `ix` of `t` as one of table `name`, its name made up.
fn index(name: &str, t: &Table, ix: &Index) -> Result<Statement> {
    let mut s = one(&crate::definitions::index_sql(t, ix))?;
    let Statement::CreateIndex { name: n, table, .. } = &mut s else {
        return Err(Error::internal("LIKE's index"));
    };
    *n = None;
    *table = name.to_string();
    Ok(s)
}

/// The comments of the new table's columns.
pub(crate) fn finish(txn: &mut dyn KvTxn, name: &str, comments: &[(String, String)]) -> Result<()> {
    if comments.is_empty() {
        return Ok(());
    }
    let mut t = crate::catalog::table(&*txn, name)?;
    for (column, text) in comments {
        if let Some(c) = t.column(column) {
            t.columns[c].comment = Some(text.clone());
        }
    }
    crate::catalog::update_table(txn, &t)
}
