// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Writes to a foreign table (PLAN.md §M24.5 Y4): `INSERT`'s rows made
//! here and sent; `UPDATE` and `DELETE` sent whole — every condition one
//! the connector decides exactly, the values set constants — so the
//! source changes the rows it holds, in the remote transaction the local
//! one holds ([`crate::foreign::Held`]).  A value computed from the row is
//! sent where it is a column, or one plus, minus or times a value (`SET n
//! = n + 1`), and `RETURNING` where the source has it
//! ([`crate::foreign::More`], §M30).  Not taken: `ON CONFLICT`, any other
//! value computed, a condition the source cannot decide (`0A000`, nothing
//! written).

use nucleus_kv::KvTxn;

use crate::ast::{BinaryOp, SelectItem, Statement};
use crate::binder::{Binder, GivenCte, Scope, ScopeCol};
use crate::error::{Error, Result};
use crate::expr::{Ctx, Expr};
use crate::ext::{CallContext, Registry};
use crate::foreign::{
    Arith, Attached, Change, Computed, Conjunct, ForeignTable, More, Source, Support,
};
use crate::privileges::{self, Kind};
use crate::types::{DataType, Value};

/// The scope of a foreign table's columns.
pub(crate) fn scope(t: &ForeignTable, alias: Option<&str>) -> Scope {
    let table = alias.unwrap_or(&t.name);
    Scope {
        cols: t
            .columns
            .iter()
            .map(|c| ScopeCol {
                table: Some(table.to_string()),
                name: c.name.clone(),
                ty: Some(c.ty),
                hidden: false,
                origin: Some((t.name.clone(), c.name.clone())),
                denied: None,
                not_null: !c.nullable,
            })
            .collect(),
        star: Vec::new(),
    }
}

/// The table `stmt` writes, by its name.
fn written(stmt: &Statement) -> Option<&str> {
    match stmt {
        Statement::Insert { table, .. }
        | Statement::Update { table, .. }
        | Statement::Delete { table, .. }
        | Statement::Merge { table, .. } => Some(table),
        _ => None,
    }
}

/// A table of another system a statement writes.
pub(crate) struct Target {
    table: ForeignTable,
    /// An attached server's (`ATTACH SERVER`), as asked of it: it has no
    /// rights of its own, the server's `USAGE` was asked for.
    attached: Option<Source>,
}

/// The attachment whose table `name` is, and the table's name there.
fn attachment<'n>(txn: &dyn KvTxn, name: &'n str) -> Result<Option<(Attached, &'n str)>> {
    let (schema, table) = crate::schemas::split(name);
    if schema == crate::schemas::PUBLIC {
        return Ok(None);
    }
    Ok(crate::foreign::attached(txn, schema)?.map(|a| (a, table)))
}

/// Whether `stmt` writes a table of another system (nothing asked of it).
pub(crate) fn elsewhere(txn: &dyn KvTxn, stmt: &Statement) -> Result<bool> {
    let Some(name) = written(stmt) else {
        return Ok(false);
    };
    Ok(crate::foreign::table(txn, name)?.is_some() || attachment(txn, name)?.is_some())
}

/// The table of another system `stmt` writes, if it writes one: a foreign
/// table, or an attached server's — `0A000` unless it was attached to be
/// written (gh #77).
pub(crate) fn target(call: &CallContext, stmt: &Statement) -> Result<Option<Target>> {
    let txn = call.txn();
    let Some(name) = written(stmt) else {
        return Ok(None);
    };
    if let Some(table) = crate::foreign::table(txn, name)? {
        not_in_a_routine(name)?;
        return Ok(Some(Target {
            table,
            attached: None,
        }));
    }
    let Some((a, table)) = attachment(txn, name)? else {
        return Ok(None);
    };
    not_in_a_routine(name)?;
    let source = crate::foreign::attached_source(call, &a, table)?
        .ok_or_else(|| crate::foreign::not_attached(&a, table))?;
    if !a.writable() {
        let e = Error::feature(format!(
            "\"{}\" is a table of the attached server \"{}\", which is only read",
            source.name, a.server
        ));
        if !source.writes() {
            return Err(e.with_hint(format!(
                "{} servers are not written from here: write it there.",
                source.wrapper
            )));
        }
        return Err(e.with_hint(format!(
            "Attach it to be written (ATTACH SERVER … OPTIONS (writable 'true')), or import the \
             table: IMPORT FOREIGN SCHEMA {} LIMIT TO ({}) FROM SERVER {} INTO public.",
            crate::definitions::ident(a.schema()),
            crate::definitions::ident(table),
            crate::definitions::ident(&a.server)
        )));
    }
    Ok(Some(Target {
        table: ForeignTable {
            name: name.to_string(),
            server: a.server.clone(),
            owner: a.owner.clone(),
            columns: source.columns.clone(),
            options: source.options.clone(),
        },
        attached: Some(source),
    }))
}

impl Target {
    /// The scope of its columns: an attached table's are read by the
    /// server's `USAGE`, not by a right to the table.
    fn scope(&self, alias: Option<&str>) -> Scope {
        let mut sc = scope(&self.table, alias);
        if self.attached.is_some() {
            sc.cols.iter_mut().for_each(|c| c.origin = None);
        }
        sc
    }

    /// The current user's right to it.
    fn require(&self, txn: &dyn KvTxn, privilege: u32) -> Result<()> {
        if self.attached.is_some() {
            return Ok(());
        }
        privileges::Checker::new().require(txn, Kind::Table, &self.table.name, privilege, None)
    }
}

/// A routine reads other systems and writes none: what it wrote there no
/// rollback here would undo, and its caller may not know that it does
/// (PLAN.md §M30 A8).
fn not_in_a_routine(name: &str) -> Result<()> {
    from_a_session(|| format!("foreign table \"{}\"", crate::schemas::shown(name)))
}

/// Refuses to write to `what`, another system or database, from a routine
/// or a schedule.
pub(crate) fn from_a_session(written: impl Fn() -> String) -> Result<()> {
    // Nor does a schedule (§M30 A10): a run lost in the middle is not to
    // leave another system half written, with nobody there to see.
    let (what, hint) = if crate::routines::frame().is_some() {
        (
            "a function or procedure",
            "Run the statement itself, outside the routine.",
        )
    } else if crate::access::current().context.front_end == crate::schedules::FRONT_END {
        ("a schedule", "Run the statement itself, from a session.")
    } else {
        return Ok(());
    };
    Err(Error::feature(format!(
        "{what} cannot write to {}: it may only read other systems",
        written()
    ))
    .with_hint(hint))
}

/// `0A000` if `stmt`, of a routine's body, writes a foreign table.
pub(crate) fn refused(txn: &dyn KvTxn, stmt: &Statement) -> Result<()> {
    if let Statement::WithStatement { ctes, body, .. } = stmt {
        for c in ctes {
            if let crate::ast::StatementCte::Modifying { statement, .. } = c {
                refused(txn, statement)?;
            }
        }
        return refused(txn, body);
    }
    if let Statement::Beside { database, .. } = stmt {
        if crate::databases::here(txn)? == *database {
            return Ok(());
        }
        return from_a_session(|| format!("database \"{database}\""));
    }
    match written(stmt) {
        Some(name) if elsewhere(txn, stmt)? => not_in_a_routine(name),
        _ => Ok(()),
    }
}

fn refuse(asked: bool, what: &str) -> Result<()> {
    if asked {
        return Err(Error::feature(format!(
            "{what} is not supported on a foreign table"
        )));
    }
    Ok(())
}

fn column(t: &ForeignTable, name: &str) -> Result<usize> {
    t.columns
        .iter()
        .position(|c| c.name == name)
        .ok_or_else(|| {
            Error::undefined_column(format!(
                "column \"{name}\" of relation \"{}\" does not exist",
                t.name
            ))
        })
}

/// `e` with its parameters' values in, and what is constant folded.
fn constant_folded(txn: &dyn KvTxn, mut e: Expr, params: &[Value]) -> Expr {
    e.walk_mut(&mut |x| {
        if let Expr::Param(n) = x
            && let Some(v) = params.get(*n)
        {
            *x = Expr::Literal(v.clone());
        }
    });
    crate::optimizer::folded(e, &crate::stats::Stats::new(txn))
}

/// `INSERT`, `UPDATE` or `DELETE` on a foreign table: `None` when `stmt`
/// writes no foreign table.
pub(crate) fn modify(
    txn: &mut dyn KvTxn,
    reg: &Registry,
    stmt: &Statement,
    params: &[Value],
    given: &[GivenCte],
) -> Result<Option<crate::dml::Written>> {
    let ro: &dyn KvTxn = &*txn;
    let call = CallContext::new(ro, reg);
    let Some(to) = target(&call, stmt)? else {
        return Ok(None);
    };
    let t = &to.table;
    match stmt {
        Statement::Merge { .. } => refuse(true, "MERGE")?,
        Statement::Update { from, .. } => refuse(!from.is_empty(), "UPDATE … FROM")?,
        Statement::Delete { using, .. } => refuse(!using.is_empty(), "DELETE … USING")?,
        _ => {}
    }
    // `RETURNING`, bound before anything is sent.
    let (alias, items) = returned(stmt);
    let mut more = More::default();
    let ret = match items.is_empty() {
        true => None,
        false => {
            let mut binder = Binder::new(ro, reg).checked();
            let ret = returning(&mut binder, &to, alias, items)?;
            let mut read = vec![false; t.columns.len()];
            for (e, _, _) in &ret {
                reads(e, &mut read)?;
            }
            if read.contains(&true) {
                to.require(ro, privileges::SELECT)?;
            }
            more.returning = Some((0..read.len()).filter(|&c| read[c]).collect());
            Some(ret)
        }
    };
    let change = match stmt {
        Statement::Insert {
            columns,
            source,
            on_conflict,
            ..
        } => {
            refuse(on_conflict.is_some(), "ON CONFLICT")?;
            to.require(ro, privileges::INSERT)?;
            let targets: Vec<usize> = match columns {
                None => (0..t.columns.len()).collect(),
                Some(names) => names.iter().map(|n| column(t, n)).collect::<Result<_>>()?,
            };
            if let Some((i, _)) = targets
                .iter()
                .enumerate()
                .find(|(i, c)| targets[..*i].contains(c))
            {
                return Err(Error::duplicate_column(format!(
                    "column \"{}\" specified more than once",
                    t.columns[targets[i]].name
                )));
            }
            let mut binder = Binder::new(ro, reg).checked();
            binder.give_ctes(given)?;
            let types = targets.iter().map(|&c| t.columns[c].ty).collect();
            let bound = binder.insert_source(source, types)?;
            if bound.scope.cols.len() != targets.len() {
                return Err(Error::syntax(if bound.scope.cols.len() > targets.len() {
                    "INSERT has more expressions than target columns"
                } else {
                    "INSERT has more target columns than expressions"
                }));
            }
            let plan = crate::optimizer::optimize(bound.plan, ro);
            let mut ctx = Ctx::new(ro, reg, params);
            ctx.needed = crate::prune::needed(&plan);
            let mut rows = crate::exec::collect(&plan, &ctx, None)?;
            for row in &mut rows {
                for (v, &c) in row.iter_mut().zip(&targets) {
                    let ty = t.columns[c].ty;
                    if matches!(v, Value::Null) || v.data_type() == Some(ty) {
                        continue;
                    }
                    *v = std::mem::replace(v, Value::Null).cast(ty)?;
                }
            }
            Change::Insert {
                columns: targets,
                rows,
            }
        }
        Statement::Update {
            assignments,
            filter,
            alias,
            ..
        } => {
            to.require(ro, privileges::UPDATE)?;
            if filter.is_some() {
                to.require(ro, privileges::SELECT)?;
            }
            let sc = to.scope(alias.as_deref());
            let mut set = Vec::with_capacity(assignments.len());
            for (name, e) in assignments {
                let c = column(t, name)?;
                if set.iter().any(|(s, _)| *s == c) || more.computed.iter().any(|x| x.target == c) {
                    return Err(Error::syntax(format!(
                        "multiple assignments to same column \"{name}\""
                    )));
                }
                let mut binder = Binder::new(ro, reg).checked();
                let (bound, _) = binder.expr(e, &sc)?;
                let bound = constant_folded(ro, bound, params);
                let Expr::Literal(v) = bound else {
                    let Some(x) = computed(t, c, &bound) else {
                        return Err(Error::feature(format!(
                            "SET {name} on a foreign table takes a value, a column of its type, or a \
                             whole number or numeric column of it plus, minus or times a value"
                        )));
                    };
                    to.require(ro, privileges::SELECT)?;
                    more.computed.push(x);
                    continue;
                };
                let ty = t.columns[c].ty;
                let v = if matches!(v, Value::Null) || v.data_type() == Some(ty) {
                    v
                } else {
                    v.cast(ty)?
                };
                set.push((c, v));
            }
            Change::Update {
                set,
                conjuncts: conditions(ro, reg, t, &sc, filter.as_ref(), params)?,
            }
        }
        Statement::Delete { filter, alias, .. } => {
            to.require(ro, privileges::DELETE)?;
            if filter.is_some() {
                to.require(ro, privileges::SELECT)?;
            }
            Change::Delete {
                conjuncts: conditions(
                    ro,
                    reg,
                    t,
                    &to.scope(alias.as_deref()),
                    filter.as_ref(),
                    params,
                )?,
            }
        }
        _ => return Ok(None),
    };
    let source = match to.attached {
        Some(s) => s,
        None => Source::of_table(ro, &to.table)?,
    };
    let (count, rows) = source.modify(&call, &change, &more)?;
    let returning = match ret {
        None => None,
        Some(ret) => {
            let ctx = Ctx::new(ro, reg, params);
            let (exprs, cols): (Vec<Expr>, _) =
                ret.into_iter().map(|(e, n, t)| (e, (n, t))).unzip();
            let rows = rows.iter().map(|r| crate::dml::project(&exprs, r, &ctx));
            Some((cols, rows.collect::<Result<_>>()?))
        }
    };
    Ok(Some(crate::dml::Written { count, returning }))
}

/// The alias and the `RETURNING` of a write.
fn returned(stmt: &Statement) -> (Option<&str>, &[SelectItem]) {
    match stmt {
        Statement::Insert {
            alias, returning, ..
        }
        | Statement::Update {
            alias, returning, ..
        }
        | Statement::Delete {
            alias, returning, ..
        } => (alias.as_deref(), returning),
        _ => (None, &[]),
    }
}

/// A `RETURNING` list's values over a row, their names and types.
type Returning = Vec<(Expr, String, Option<DataType>)>;

fn returning(
    binder: &mut Binder,
    to: &Target,
    alias: Option<&str>,
    items: &[SelectItem],
) -> Result<Returning> {
    let t = &to.table;
    let sc = to.scope(alias);
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Expr { expr, alias } => {
                let (e, ty) = binder.expr(expr, &sc)?;
                let name = alias
                    .clone()
                    .unwrap_or_else(|| crate::binder::default_name(expr));
                out.push((e, name, ty));
            }
            SelectItem::Fields(e) => {
                let fields = binder.fields_of(e, |b, e| b.expr(e, &sc))?;
                out.extend(fields.into_iter().map(|(e, n, t)| (e, n, Some(t))));
            }
            SelectItem::QualifiedWildcard(of) if !sc.has_table(of) => {
                return Err(Error::undefined_table(format!(
                    "missing FROM-clause entry for table \"{of}\""
                )));
            }
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                let all = t.columns.iter().enumerate();
                out.extend(all.map(|(i, c)| (Expr::Column(i), c.name.clone(), Some(c.ty))));
            }
        }
    }
    Ok(out)
}

/// Notes the columns `e` reads.
fn reads(e: &Expr, read: &mut [bool]) -> Result<()> {
    let mut inner = false;
    e.walk(&mut |x| match x {
        Expr::Column(c) => read[*c] = true,
        Expr::Subquery(_) => inner = true,
        _ => {}
    });
    // (A subquery may read the row too: every column is asked for.)
    if inner {
        read.fill(true);
    }
    Ok(())
}

/// `e` as what column `target` of `t` is computed by at the source, where
/// it is a column of its type, or one plus, minus or times a value of it.
fn computed(t: &ForeignTable, target: usize, e: &Expr) -> Option<Computed> {
    let ty = t.columns[target].ty;
    let column = |e: &Expr| match e {
        Expr::Column(c) if t.columns[*c].ty == ty => Some(*c),
        _ => None,
    };
    if let Some(column) = column(e) {
        return Some(Computed {
            target,
            column,
            then: None,
        });
    }
    // (The number a whole one is checked to fit its type.)
    let e = match e {
        // (A smallint's is an integer.)
        Expr::Cast(e, to) if to.is_integer() && ty.is_integer() => e,
        e => e,
    };
    let Expr::Binary(op, l, r) = e else {
        return None;
    };
    let op = match op {
        BinaryOp::Add => Arith::Add,
        BinaryOp::Sub => Arith::Sub,
        BinaryOp::Mul => Arith::Mul,
        _ => return None,
    };
    let value = |e: &Expr| match e {
        Expr::Literal(v @ Value::Int(i)) if ty.is_integer() => {
            let (least, most) = ty.int_range()?;
            (least..=most).contains(i).then(|| v.clone())
        }
        Expr::Literal(v @ Value::Int(_)) if ty == DataType::Numeric => v.clone().cast(ty).ok(),
        Expr::Literal(v @ Value::Numeric(_)) if ty == DataType::Numeric => Some(v.clone()),
        _ => None,
    };
    let (column, value) = match (column(l), value(r)) {
        (Some(c), Some(v)) => (c, v),
        _ if op != Arith::Sub => (column(r)?, value(l)?),
        _ => return None,
    };
    Some(Computed {
        target,
        column,
        then: Some((op, value)),
    })
}

/// `filter` as conjuncts the table's connector decides exactly — else
/// refused, nothing written.
fn conditions(
    txn: &dyn KvTxn,
    reg: &Registry,
    t: &ForeignTable,
    sc: &Scope,
    filter: Option<&crate::ast::Expr>,
    params: &[Value],
) -> Result<Vec<Conjunct>> {
    let Some(f) = filter else {
        return Ok(Vec::new());
    };
    let mut binder = Binder::new(txn, reg).checked();
    let e = constant_folded(txn, binder.condition(f, sc)?, params);
    let mut parts = Vec::new();
    crate::binder::conjuncts(e, &mut parts);
    let source = Source::of_table(txn, t)?;
    let names: Vec<String> = t.columns.iter().map(|c| c.name.clone()).collect();
    let mut out = Vec::with_capacity(parts.len());
    for p in parts {
        let c = crate::foreign::conjunct(&p, &t.columns).filter(|c| {
            matches!(
                source.bid(std::slice::from_ref(c)).first(),
                Some(Support::Exact)
            )
        });
        let Some(c) = c else {
            return Err(Error::feature(format!(
                "a condition the source of {} cannot decide: {} (UPDATE and DELETE on a foreign table send their whole WHERE)",
                t.name,
                crate::plan::show_with(&p, &|i| names
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| format!("#{i}")))
            )));
        };
        out.push(c);
    }
    Ok(out)
}

/// A prepared `INSERT`, `UPDATE` or `DELETE` on a foreign table: its
/// parameters' types (from the columns they meet) and its `RETURNING`'s
/// columns.
pub(crate) fn describe(
    binder: &mut Binder,
    to: &Target,
    stmt: &Statement,
) -> Result<Option<Vec<(String, Option<DataType>)>>> {
    let t = &to.table;
    let (alias, items) = returned(stmt);
    let sc = to.scope(alias);
    match stmt {
        Statement::Insert {
            columns, source, ..
        } => {
            let targets: Vec<usize> = match columns {
                None => (0..t.columns.len()).collect(),
                Some(names) => names.iter().map(|n| column(t, n)).collect::<Result<_>>()?,
            };
            if let crate::ast::SetExpr::Values(rows) = &source.body {
                for row in rows {
                    for (j, e) in row.iter().enumerate() {
                        if let (crate::ast::Expr::Param(n), Some(&c)) = (e, targets.get(j)) {
                            binder.note_param(n - 1, Some(t.columns[c].ty));
                        }
                    }
                }
            }
            let types = targets.iter().map(|&c| t.columns[c].ty).collect();
            binder.insert_source(source, types)?;
        }
        Statement::Update {
            assignments,
            filter,
            ..
        } => {
            for (name, e) in assignments {
                let c = column(t, name)?;
                if let crate::ast::Expr::Param(n) = e {
                    binder.note_param(n - 1, Some(t.columns[c].ty));
                }
                binder.expr(e, &sc)?;
            }
            if let Some(f) = filter {
                binder.condition(f, &sc)?;
            }
        }
        Statement::Delete {
            filter: Some(f), ..
        } => {
            binder.condition(f, &sc)?;
        }
        _ => {}
    }
    if items.is_empty() {
        return Ok(None);
    }
    let ret = returning(binder, to, alias, items)?;
    Ok(Some(ret.into_iter().map(|(_, n, ty)| (n, ty)).collect()))
}
