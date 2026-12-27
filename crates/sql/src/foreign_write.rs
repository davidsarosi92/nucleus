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
use crate::foreign::{Arith, Change, Computed, Conjunct, ForeignTable, More, Source, Support};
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

/// The foreign table `stmt` writes, if it writes one.
pub(crate) fn target(txn: &dyn KvTxn, stmt: &Statement) -> Result<Option<ForeignTable>> {
    match stmt {
        Statement::Insert { table, .. }
        | Statement::Update { table, .. }
        | Statement::Delete { table, .. }
        | Statement::Merge { table, .. } => crate::foreign::table(txn, table),
        _ => Ok(None),
    }
}

/// A routine reads other systems and writes none: what it wrote there no
/// rollback here would undo, and its caller may not know that it does
/// (PLAN.md §M30 A8).
fn not_in_a_routine(t: &ForeignTable) -> Result<()> {
    from_a_session(|| format!("foreign table \"{}\"", crate::schemas::shown(&t.name)))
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
    match target(txn, stmt)? {
        Some(t) => not_in_a_routine(&t),
        None => Ok(()),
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

fn require(txn: &dyn KvTxn, t: &ForeignTable, privilege: u32) -> Result<()> {
    privileges::Checker::new().require(txn, Kind::Table, &t.name, privilege, None)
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
    let Some(t) = target(ro, stmt)? else {
        return Ok(None);
    };
    not_in_a_routine(&t)?;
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
            let ret = returning(&mut binder, &t, alias, items)?;
            let mut read = vec![false; t.columns.len()];
            for (e, _, _) in &ret {
                reads(e, &mut read)?;
            }
            if read.contains(&true) {
                require(ro, &t, privileges::SELECT)?;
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
            require(ro, &t, privileges::INSERT)?;
            let targets: Vec<usize> = match columns {
                None => (0..t.columns.len()).collect(),
                Some(names) => names.iter().map(|n| column(&t, n)).collect::<Result<_>>()?,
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
            require(ro, &t, privileges::UPDATE)?;
            if filter.is_some() {
                require(ro, &t, privileges::SELECT)?;
            }
            let sc = scope(&t, alias.as_deref());
            let mut set = Vec::with_capacity(assignments.len());
            for (name, e) in assignments {
                let c = column(&t, name)?;
                if set.iter().any(|(s, _)| *s == c) || more.computed.iter().any(|x| x.target == c) {
                    return Err(Error::syntax(format!(
                        "multiple assignments to same column \"{name}\""
                    )));
                }
                let mut binder = Binder::new(ro, reg).checked();
                let (bound, _) = binder.expr(e, &sc)?;
                let bound = constant_folded(ro, bound, params);
                let Expr::Literal(v) = bound else {
                    let Some(x) = computed(&t, c, &bound) else {
                        return Err(Error::feature(format!(
                            "SET {name} on a foreign table takes a value, a column of its type, or a \
                             whole number or numeric column of it plus, minus or times a value"
                        )));
                    };
                    require(ro, &t, privileges::SELECT)?;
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
                conjuncts: conditions(ro, reg, &t, &sc, filter.as_ref(), params)?,
            }
        }
        Statement::Delete { filter, alias, .. } => {
            require(ro, &t, privileges::DELETE)?;
            if filter.is_some() {
                require(ro, &t, privileges::SELECT)?;
            }
            Change::Delete {
                conjuncts: conditions(
                    ro,
                    reg,
                    &t,
                    &scope(&t, alias.as_deref()),
                    filter.as_ref(),
                    params,
                )?,
            }
        }
        _ => return Ok(None),
    };
    let source = Source::of_table(ro, &t)?;
    let call = CallContext::new(ro, reg);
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
    t: &ForeignTable,
    alias: Option<&str>,
    items: &[SelectItem],
) -> Result<Returning> {
    let sc = scope(t, alias);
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
    t: &ForeignTable,
    stmt: &Statement,
) -> Result<Option<Vec<(String, Option<DataType>)>>> {
    not_in_a_routine(t)?;
    let (alias, items) = returned(stmt);
    let sc = scope(t, alias);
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
    let ret = returning(binder, t, alias, items)?;
    Ok(Some(ret.into_iter().map(|(_, n, ty)| (n, ty)).collect()))
}
