// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `INSERT`, `UPDATE` and `DELETE` of a view whose `INSTEAD OF` triggers do
//! the write: the rows the statement names are found by the view's query
//! (any view's, not only one simple enough to be written through), and
//! the triggers run for each.

use super::*;
use crate::ast::{self, SelectItem, Statement, TableRef};
use crate::binder::{Binder, GivenCte, Scope};
use crate::dml::Written;
use crate::plan::Plan;
use crate::privileges::{DELETE, INSERT, Kind, UPDATE};
use crate::session::OutColumn;

/// The view `name`, whose `INSTEAD OF` triggers do `event`.
pub(crate) struct Instead {
    /// Its columns, as a table's.
    table: Table,
    on: Arc<OnTable>,
    event: Event,
}

/// View `name`, if triggers of its own do `event` to it.
pub(crate) fn of(
    txn: &dyn KvTxn,
    reg: &Registry,
    name: &str,
    event: Event,
) -> Result<Option<Instead>> {
    let Some(v) = crate::views::get(txn, name)? else {
        return Ok(None);
    };
    let Some(on) = on_view(txn, reg, &v)? else {
        return Ok(None);
    };
    Ok(on.any(Timing::Instead, true, event).then(|| Instead {
        table: Table::shape(&v.name, crate::catalog::plain_columns(&v.columns)),
        on,
        event,
    }))
}

/// The table's columns and those of what is joined to it.
type Read = (Plan, Scope, usize);

type Returned = Option<(Vec<Expr>, Vec<OutColumn>)>;

impl Instead {
    fn begin(&self, txn: &dyn KvTxn, reg: &Registry, set: Vec<usize>) -> Result<Operation> {
        let on = Some(self.on.clone());
        Operation::start(txn, reg, on, &self.table.name, &[self.event], set, 0)
    }

    fn require(&self, binder: &Binder, privilege: u32, columns: &[usize]) -> Result<()> {
        let Some(c) = binder.checker() else {
            return Ok(());
        };
        let name = &self.table.name;
        if columns.is_empty() {
            return c.require(binder.txn(), Kind::Table, name, privilege, None);
        }
        for &i in columns {
            let column = Some(self.table.columns[i].name.as_str());
            c.require(binder.txn(), Kind::Table, name, privilege, column)?;
        }
        Ok(())
    }

    /// The view's rows that match, beside `others`'.
    fn read(
        &self,
        binder: &mut Binder,
        alias: Option<&str>,
        others: &[TableRef],
        filter: Option<&ast::Expr>,
    ) -> Result<Read> {
        let mut from = vec![TableRef::Table {
            schema: None,
            name: self.table.name.clone(),
            alias: alias.map(str::to_string),
            columns: Vec::new(),
            sample: None,
            as_of: None,
        }];
        from.extend_from_slice(others);
        let bound = binder.from(&from)?;
        let mut plan = bound.plan;
        if let Some(f) = filter {
            plan = Plan::Filter {
                predicate: binder.condition(f, &bound.scope)?,
                input: Box::new(plan),
            };
        }
        Ok((plan, bound.scope, self.table.columns.len()))
    }

    /// `SET`'s columns and values.
    fn sets(
        &self,
        binder: &mut Binder,
        assignments: &[(String, ast::Expr)],
        scope: &Scope,
    ) -> Result<Vec<(usize, Expr)>> {
        let mut sets: Vec<(usize, Expr)> = Vec::with_capacity(assignments.len());
        for (name, e) in assignments {
            let c = self.table.column(name).ok_or_else(|| {
                Error::undefined_column(format!(
                    "column \"{name}\" of relation \"{}\" does not exist",
                    shown(&self.table.name)
                ))
            })?;
            if sets.iter().any(|(x, _)| *x == c) {
                return Err(Error::syntax(format!(
                    "multiple assignments to same column \"{name}\""
                )));
            }
            let e = match e {
                ast::Expr::Default => &ast::Expr::Literal(Value::Null),
                e => e,
            };
            if let ast::Expr::Param(n) = e {
                binder.note_param(n - 1, Some(self.table.columns[c].ty));
            }
            sets.push((c, binder.expr(e, scope)?.0));
        }
        Ok(sets)
    }

    /// `INSERT`'s columns, its rows, and what it returns.
    fn inserted(
        &self,
        binder: &mut Binder,
        alias: Option<&str>,
        columns: &Option<Vec<String>>,
        source: &ast::Query,
        items: &[SelectItem],
    ) -> Result<(Vec<usize>, Plan, Returned)> {
        let t = &self.table;
        let targets = crate::dml::target_columns(t, columns)?;
        self.require(binder, INSERT, &targets)?;
        let (source, _) = crate::dml::insert_source(binder.txn(), t, &targets, None, source)?;
        if let ast::SetExpr::Values(rows) = &source.body {
            for row in rows {
                for (e, &c) in row.iter().zip(&targets) {
                    if let ast::Expr::Param(n) = e {
                        binder.note_param(n - 1, Some(t.columns[c].ty));
                    }
                }
            }
        }
        let types = targets.iter().map(|&c| t.columns[c].ty).collect();
        let plan = binder.insert_source(&source, types)?.plan;
        let width = plan.width();
        if width > targets.len() {
            return Err(Error::syntax(
                "INSERT has more expressions than target columns",
            ));
        }
        if columns.is_some() && width < targets.len() && width > 0 {
            return Err(Error::syntax(
                "INSERT has more target columns than expressions",
            ));
        }
        let scope = crate::dml::table_scope_as(t, alias);
        let all: Vec<usize> = (0..t.columns.len()).collect();
        let ret = crate::joined::returning(binder, items, &scope, &all)?;
        Ok((targets, plan, ret))
    }

    /// Runs the triggers for each of `rows`: `[old…, others'…, new…]`, the
    /// parts there are.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        txn: &mut dyn KvTxn,
        reg: &Registry,
        params: &[Value],
        rows: Stash,
        others: usize,
        ret: Returned,
    ) -> Result<Written> {
        crate::routines::settle(txn)?;
        let width = self.table.columns.len();
        let (mut count, mut out) = (0, Stash::new());
        for r in rows.seal()? {
            let mut old = r?;
            let (mut beside, mut new) = (Vec::new(), None);
            if self.event == Event::Insert {
                new = Some(std::mem::take(&mut old));
            } else {
                beside = old.split_off(width);
                let rest = beside.split_off(others);
                new = (self.event == Event::Update).then_some(rest).or(new);
            }
            let was = (self.event != Event::Insert).then_some(&old);
            let made = row_by_row(txn, reg, &self.on, Timing::Instead, self.event, was, new)?;
            let Some(mut row) = made else { continue };
            count += 1;
            if ret.is_some() {
                row.append(&mut beside);
                out.push(row)?;
            }
        }
        let returning = crate::joined::projected(&*txn, reg, params, ret, out)?;
        Ok(Written { count, returning })
    }

    /// `INSERT`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert(
        &self,
        txn: &mut dyn KvTxn,
        reg: &Registry,
        alias: Option<&str>,
        columns: &Option<Vec<String>>,
        source: &ast::Query,
        items: &[SelectItem],
        params: &[Value],
        given: &[GivenCte],
    ) -> Result<Written> {
        let mut rows = Stash::new();
        let (ret, _op) = {
            let ro: &dyn KvTxn = &*txn;
            let mut binder = Binder::new(ro, reg).checked();
            binder.give_ctes(given)?;
            let (targets, plan, ret) = self.inserted(&mut binder, alias, columns, source, items)?;
            let plan = crate::optimizer::optimize(plan, ro);
            let op = self.begin(ro, reg, Vec::new())?;
            let ctx = Ctx::new(ro, reg, params);
            for src in crate::exec::build(&plan, &ctx, None)? {
                let mut row = vec![Value::Null; self.table.columns.len()];
                for (&c, v) in targets.iter().zip(src?) {
                    row[c] = crate::dml::assign(ro, v, &self.table, c)?;
                }
                rows.push(row)?;
            }
            (ret, op)
        };
        self.run(txn, reg, params, rows, 0, ret)
    }

    /// `UPDATE` (`assignments`), or `DELETE`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn change(
        &self,
        txn: &mut dyn KvTxn,
        reg: &Registry,
        alias: Option<&str>,
        assignments: &[(String, ast::Expr)],
        from: &[TableRef],
        filter: Option<&ast::Expr>,
        items: &[SelectItem],
        params: &[Value],
        given: &[GivenCte],
    ) -> Result<Written> {
        let mut rows = Stash::new();
        let (ret, others, _op) = {
            let ro: &dyn KvTxn = &*txn;
            let mut binder = Binder::new(ro, reg).checked();
            binder.give_ctes(given)?;
            let (plan, scope, width) = self.read(&mut binder, alias, from, filter)?;
            let sets = self.sets(&mut binder, assignments, &scope)?;
            let set: Vec<usize> = sets.iter().map(|s| s.0).collect();
            match self.event {
                Event::Update => self.require(&binder, UPDATE, &set)?,
                _ => self.require(&binder, DELETE, &[])?,
            }
            let all: Vec<usize> = (0..scope.cols.len()).collect();
            let ret = crate::joined::returning(&mut binder, items, &scope, &all)?;
            let plan = crate::optimizer::optimize(plan, ro);
            let op = self.begin(ro, reg, set)?;
            let ctx = Ctx::new(ro, reg, params);
            for r in crate::exec::build(&plan, &ctx, None)? {
                let mut row = r?;
                if self.event == Event::Update {
                    let mut new = row[..width].to_vec();
                    let env = crate::exec::env(&row, &ctx, None);
                    for (c, e) in &sets {
                        new[*c] = crate::dml::assign(ro, e.eval(&env)?, &self.table, *c)?;
                    }
                    row.append(&mut new);
                }
                rows.push(row)?;
            }
            (ret, scope.cols.len() - width, op)
        };
        self.run(txn, reg, params, rows, others, ret)
    }
}

/// The columns `stmt` returns, its parameters' types noted (`None`: not one
/// that `INSTEAD OF` triggers do).
pub(crate) fn describe(binder: &mut Binder, stmt: &Statement) -> Result<Option<Returned>> {
    let reg = binder.registry();
    let (table, event) = match stmt {
        Statement::Insert { table, .. } => (table, Event::Insert),
        Statement::Update { table, .. } => (table, Event::Update),
        Statement::Delete { table, .. } => (table, Event::Delete),
        _ => return Ok(None),
    };
    let Some(i) = of(binder.txn(), reg, table, event)? else {
        return Ok(None);
    };
    let whole = |s: &Scope| (0..s.cols.len()).collect::<Vec<_>>();
    Ok(Some(match stmt {
        Statement::Insert {
            alias,
            columns,
            source,
            returning,
            ..
        } => {
            i.inserted(binder, alias.as_deref(), columns, source, returning)?
                .2
        }
        Statement::Update {
            alias,
            assignments,
            from,
            filter,
            returning,
            ..
        } => {
            let (_, scope, _) = i.read(binder, alias.as_deref(), from, filter.as_ref())?;
            i.sets(binder, assignments, &scope)?;
            crate::joined::returning(binder, returning, &scope, &whole(&scope))?
        }
        Statement::Delete {
            alias,
            using,
            filter,
            returning,
            ..
        } => {
            let (_, scope, _) = i.read(binder, alias.as_deref(), using, filter.as_ref())?;
            crate::joined::returning(binder, returning, &scope, &whole(&scope))?
        }
        _ => None,
    }))
}
