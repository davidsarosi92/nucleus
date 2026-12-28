// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `INSERT`, `UPDATE` and `DELETE` through a view (PLAN.md §M30 A9), as
//! PostgreSQL's documentation describes its automatically updatable views:
//! one table, or one such view, in `FROM`, nothing that makes a row of
//! several or leaves some out but `WHERE`.
//!
//! The write is the table's own: [`Through`] tells it by what names the
//! statement knows the table's columns, which rows the view shows — a
//! condition that runs before the statement's, as a row policy does — and
//! whose rights count where: the statement's role on the view, its owner
//! (or, `security_invoker`, the same role) on what lies beneath.

use std::sync::Arc;

use super::{Binder, Scope, ScopeCol, contains_agg, contains_window, rename_columns};
use crate::access::Who;
use crate::ast::{SelectItem, SetExpr, TableRef};
use crate::catalog::{self, Table};
use crate::error::{Error, Result};
use crate::exec;
use crate::expr::{Ctx, Expr};
use crate::privileges::{Checker, Kind};
use crate::types::{DataType, Value};
use crate::views::{Check, View};

/// A relation the write goes through, and as whom.
#[derive(Clone)]
struct Level {
    /// Who needs the right (`None`: the statement's role).
    who: Option<Arc<Who>>,
    /// The view's name, or the table's.
    relation: String,
    /// What it calls each of the table's columns.
    names: Vec<Option<String>>,
}

/// A column a view gives.
#[derive(Clone)]
struct Given {
    name: String,
    ty: DataType,
    /// Its value, over the table's row.
    value: Expr,
}

/// A write through a view: the table's, seen as the view shows it.
pub(crate) struct Through {
    /// The table written.
    pub table: Table,
    /// The table's row by the view's names, then the columns the view
    /// gives beside: computed ones, a column given twice.
    scope: Scope,
    view: String,
    columns: Vec<Given>,
    /// The values of the scope's columns past the table's.
    beside: Vec<Expr>,
    /// The views' conditions, each by its view.
    shows: Vec<(String, Expr)>,
    /// `WITH CHECK OPTION`: by view, what a new row must hold.
    checks: Vec<(String, Expr)>,
    levels: Vec<Level>,
}

fn as_who<T>(who: &Option<Arc<Who>>, f: impl FnOnce() -> T) -> T {
    match who {
        Some(w) => crate::access::with_who(w, f),
        None => f(),
    }
}

/// `55000`: `view` is not one a write can go through.
fn not_simple(view: &str, why: &str) -> Error {
    Error::prerequisite(format!("cannot write through view \"{view}\"")).with_hint(format!(
        "{why} INSERT, UPDATE and DELETE go through a view of one table (or one such view) \
         with plain columns; write the table itself."
    ))
}

/// `e` over a row of `width` columns, those past them the values `beside`.
fn lowered(e: Expr, width: usize, beside: &[Expr], view: &str) -> Result<Expr> {
    if beside.is_empty() {
        return Ok(e);
    }
    let mut ok = true;
    e.walk(&mut |x| {
        if let Expr::Subquery(s) = x {
            ok &= crate::expr::outer_reads(&s.plan)
                .is_some_and(|r| r.iter().all(|&(level, c)| level != 1 || c < width));
        }
    });
    if !ok {
        return Err(Error::feature(format!(
            "a subquery that reads a computed column of view \"{view}\" in a write through it"
        )));
    }
    Ok(e.map_columns(&|c| match c.checked_sub(width) {
        Some(i) => beside[i].clone(),
        None => Expr::Column(c),
    }))
}

impl Through {
    /// The scope the statement's expressions are bound over, the view
    /// called `alias` if given.
    pub fn scope_as(&self, alias: Option<&str>) -> Scope {
        let mut s = self.scope.clone();
        let qual = alias.unwrap_or(crate::schemas::plain(&self.view));
        for c in &mut s.cols {
            c.table = Some(qual.to_string());
        }
        s
    }

    /// An expression bound over [`Self::scope_as`], over the table's row.
    pub fn over_row(&self, e: Expr) -> Result<Expr> {
        lowered(e, self.table.columns.len(), &self.beside, &self.view)
    }

    /// The table's column that the view's `name` is; `verb` is what is done
    /// to it (`insert into`, `update`).
    pub fn column(&self, name: &str, verb: &str) -> Result<usize> {
        let c = self
            .columns
            .iter()
            .find(|c| c.name == name)
            .ok_or_else(|| {
                Error::undefined_column(format!(
                    "column \"{name}\" of relation \"{}\" does not exist",
                    self.view
                ))
            })?;
        match c.value {
            Expr::Column(i) => Ok(i),
            _ => Err(Error::feature(format!(
                "cannot {verb} column \"{name}\" of view \"{}\"",
                self.view
            ))
            .with_hint("The view computes it: only a column of its table can be written.")),
        }
    }

    /// The table's columns an `INSERT` with the list `columns` (none: the
    /// view's, in order) gives.
    pub fn targets(&self, columns: &Option<Vec<String>>) -> Result<Vec<usize>> {
        let all: Vec<String>;
        let names = match columns {
            Some(n) => n,
            None => {
                all = self.columns.iter().map(|c| c.name.clone()).collect();
                &all
            }
        };
        let mut out = Vec::with_capacity(names.len());
        for n in names {
            let c = self.column(n, "insert into")?;
            if out.contains(&c) {
                return Err(Error::duplicate_column(format!(
                    "column \"{n}\" specified more than once"
                )));
            }
            if self.table.columns[c].generated.is_some() {
                return Err(crate::dml::generated_given(&self.table, c));
            }
            out.push(c);
        }
        Ok(out)
    }

    /// `42501` unless every one the write goes through may do `privilege`
    /// (to the table's column `c`).
    pub fn require(&self, binder: &Binder, privilege: u32, c: Option<usize>) -> Result<()> {
        if binder.checker().is_none() {
            return Ok(());
        }
        for l in &self.levels {
            let column = c.and_then(|c| l.names[c].as_deref());
            as_who(&l.who, || {
                Checker::new().require(binder.txn(), Kind::Table, &l.relation, privilege, column)
            })?;
        }
        Ok(())
    }

    /// `f` as the one the table is written as: its row policies are the
    /// ones that apply.
    pub fn as_writer<T>(&self, f: impl FnOnce() -> T) -> T {
        as_who(&self.levels.last().and_then(|l| l.who.clone()), f)
    }

    /// The rows the view shows, those `policy` lets through alone.
    pub fn shown(&self, policy: Option<Expr>) -> Option<Expr> {
        super::conjunction(policy.into_iter().chain(self.shows().cloned()).collect())
    }

    /// The views' conditions: an access path may use them.
    pub fn shows(&self) -> impl Iterator<Item = &Expr> {
        self.shows.iter().map(|(_, e)| e)
    }

    /// `44000` unless the new row is one the views with `CHECK OPTION`
    /// would show.
    pub fn admit(&self, row: &[Value], ctx: &Ctx) -> Result<()> {
        for (view, e) in &self.checks {
            if !e.holds(&exec::env(row, ctx, None))? {
                return Err(Error::check_option(format!(
                    "new row violates check option for view \"{view}\""
                )));
            }
        }
        Ok(())
    }

    /// What `*` gives, over the table's row; the reading role's right to
    /// each column checked.
    pub fn whole(&self, binder: &Binder) -> Result<Vec<(Expr, String, DataType)>> {
        self.columns
            .iter()
            .map(|c| {
                if let Some(ch) = binder.checker() {
                    ch.require(
                        binder.txn(),
                        Kind::Table,
                        &self.view,
                        crate::privileges::SELECT,
                        Some(&c.name),
                    )?;
                }
                Ok((c.value.clone(), c.name.clone(), c.ty))
            })
            .collect()
    }
}

impl<'a> Binder<'a> {
    /// The write through the view called `name`; `None`: it is not a view.
    pub(crate) fn through(&self, name: &str) -> Result<Option<Through>> {
        if catalog::get_table(self.txn, name)?.is_some() {
            return Ok(None);
        }
        let Some(view) = crate::views::get(self.txn, name)? else {
            return Ok(None);
        };
        let mut t = self.through_view(&view, 0)?;
        // (The view the statement names first, the table last.)
        t.levels.reverse();
        Ok(Some(t))
    }

    /// Levels: the table's, then the views' from the lowest.
    fn through_view(&self, view: &View, within: usize) -> Result<Through> {
        let refuse = |why: &str| not_simple(&view.name, why);
        let (query, height) = crate::parser::parse_view(&view.query)?;
        let within = within + height + crate::parser::QUERY_WEIGHT;
        if within > crate::views::MAX_HEIGHT {
            return Err(Error::statement_too_complex(format!(
                "view \"{}\" is read through too many views",
                view.name
            )));
        }
        let SetExpr::Select(s) = &query.body else {
            return Err(refuse("Its query is not one SELECT."));
        };
        if query.with.is_some() || query.limit.is_some() || query.offset.is_some() {
            return Err(refuse("Its query has WITH, LIMIT or OFFSET."));
        }
        if s.distinct
            || !s.distinct_on.is_empty()
            || !s.group_by.is_empty()
            || s.grouping_sets.is_some()
            || s.having.is_some()
        {
            return Err(refuse("Its query has DISTINCT, GROUP BY or HAVING."));
        }
        let [
            TableRef::Table {
                schema,
                name,
                alias,
                columns,
                sample: None,
                as_of: None,
            },
        ] = &s.from[..]
        else {
            return Err(refuse("Its query does not read exactly one table."));
        };

        // As the one it reads as, by the names it was made with.
        let who = match self.checker {
            Some(_) => crate::views::reader(self.txn, view)?,
            None => None,
        };
        // (A function is called as the statement's role, also here.)
        let callers = match &self.callers {
            Some(c) => c.clone(),
            None => std::rc::Rc::new(Checker::new()),
        };
        as_who(&who.clone(), || {
            let mut inner = Binder::new(self.txn, self.registry);
            inner.viewing = Some(super::Viewing {
                bases: std::cell::RefCell::new(view.bases.clone()),
                recording: false,
            });
            inner.within = within;
            inner.expanded = self.expanded.clone();
            if self.checker.is_some() {
                inner.checker = Some(Checker::new());
                inner.callers = Some(callers);
            }
            let written = crate::schemas::with_schema(schema.as_deref(), name);
            let now = inner
                .meant(&written)
                .ok_or_else(|| refuse("It reads a catalog view."))?;
            let mut below = match catalog::get_table(self.txn, &now)? {
                Some(t) => {
                    let names = t.columns.iter().map(|c| Some(c.name.clone())).collect();
                    Through {
                        scope: crate::dml::table_scope(&t),
                        view: t.name.clone(),
                        columns: Vec::new(),
                        beside: Vec::new(),
                        shows: Vec::new(),
                        checks: Vec::new(),
                        levels: vec![Level {
                            who: who.clone(),
                            relation: t.name.clone(),
                            names,
                        }],
                        table: t,
                    }
                }
                None => match crate::views::get(self.txn, &now)? {
                    Some(v) => {
                        let mut t = inner.through_view(&v, within)?;
                        // Whoever this view reads as needs the rights on
                        // the next, and on what that reads as the same.
                        for l in &mut t.levels {
                            l.who = l.who.take().or_else(|| who.clone());
                        }
                        t
                    }
                    None => return Err(refuse("It reads a foreign table.")),
                },
            };
            let width = below.table.columns.len();
            let qual = alias
                .clone()
                .unwrap_or_else(|| crate::schemas::plain(name).to_string());
            let mut scope = below.scope_as(Some(&qual));
            inner.viewed(&written, &now, &mut scope, false);
            rename_columns(&mut scope, &qual, columns)?;

            let lower = |e: Expr| lowered(e, width, &below.beside, &view.name);
            let mut values: Vec<(Expr, bool)> = Vec::new();
            for item in &s.items {
                match item {
                    SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                        for (i, c) in scope.cols.iter().enumerate().filter(|(_, c)| !c.hidden) {
                            inner.read_column(c)?;
                            values.push((lower(Expr::Column(i))?, c.not_null));
                        }
                    }
                    SelectItem::Fields(_) => {
                        return Err(refuse("Its query takes a composite value apart."));
                    }
                    SelectItem::Expr { expr, .. } => {
                        if contains_agg(self.registry, expr) || contains_window(expr) {
                            return Err(refuse("Its query has an aggregate or a window function."));
                        }
                        if super::sets::contains_set(self, expr) {
                            return Err(refuse("Its query has a set-returning function."));
                        }
                        let (e, _) = inner.expr(expr, &scope)?;
                        let not_null = matches!(e, Expr::Column(i) if scope.cols[i].not_null);
                        values.push((lower(e)?, not_null));
                    }
                }
            }
            if values.len() != view.columns.len() {
                return Err(super::changed(view));
            }
            let shows = match &s.filter {
                Some(f) => Some((view.name.clone(), lower(inner.condition(f, &scope)?)?)),
                None => None,
            };

            // This view's own names over the table's row.
            let mut out = Scope {
                cols: (0..width)
                    .map(|_| ScopeCol {
                        table: None,
                        name: "\u{1}unseen".into(),
                        ty: None,
                        hidden: true,
                        origin: None,
                        denied: None,
                        not_null: false,
                    })
                    .collect(),
                star: Vec::new(),
            };
            let mut names = vec![None; width];
            let (mut given, mut beside) = (Vec::new(), Vec::new());
            for ((name, ty), (value, not_null)) in view.columns.iter().zip(values) {
                let col = ScopeCol {
                    table: None,
                    name: name.clone(),
                    ty: Some(*ty),
                    hidden: false,
                    origin: Some((view.name.clone(), name.clone())),
                    denied: None,
                    not_null,
                };
                match value {
                    Expr::Column(i) if out.cols[i].hidden => {
                        out.cols[i] = col;
                        names[i] = Some(name.clone());
                    }
                    _ => {
                        out.cols.push(col);
                        beside.push(value.clone());
                    }
                }
                given.push(Given {
                    name: name.clone(),
                    ty: *ty,
                    value,
                });
            }
            match (view.check, &shows) {
                // Those beneath too, whatever they say themselves.
                (Some(Check::Cascaded), _) => {
                    below.checks = below.shows.iter().chain(&shows).cloned().collect();
                }
                (Some(Check::Local), Some(e)) => below.checks.push(e.clone()),
                _ => {}
            }
            below.shows.extend(shows);
            below.levels.push(Level {
                who: None,
                relation: view.name.clone(),
                names,
            });
            Ok(Through {
                table: below.table,
                scope: out,
                view: view.name.clone(),
                columns: given,
                beside,
                shows: below.shows,
                checks: below.checks,
                levels: below.levels,
            })
        })
    }

    /// `through`, or the error that says what cannot go through a view.
    pub(crate) fn through_only(
        &self,
        name: &str,
        asked: bool,
        what: &str,
    ) -> Result<Option<Through>> {
        let t = self.through(name)?;
        if asked && t.is_some() {
            return Err(Error::feature(format!("{what} through a view"))
                .with_hint(format!("\"{name}\" is a view: name its table.")));
        }
        Ok(t)
    }
}

/// `UPDATE … SET`'s expression over the view's columns.
pub(crate) fn scope_of(via: Option<&Through>, t: &Table, alias: Option<&str>) -> Scope {
    match via {
        Some(v) => v.scope_as(alias),
        None => crate::dml::table_scope_as(t, alias),
    }
}

/// `e` bound over [`scope_of`], over the table's row.
pub(crate) fn over_row(via: Option<&Through>, e: Expr) -> Result<Expr> {
    match via {
        Some(v) => v.over_row(e),
        None => Ok(e),
    }
}

/// Whether a plain view: what `INSERT`, `UPDATE` and `DELETE` go through.
/// (Asked without anyone's rights.)
pub fn updatable(
    txn: &dyn nucleus_kv::KvTxn,
    reg: &crate::ext::Registry,
    v: &View,
) -> Result<bool> {
    match Binder::new(txn, reg).through(&v.name) {
        Ok(t) => {
            Ok(t.is_some_and(|t| t.columns.iter().any(|c| matches!(c.value, Expr::Column(_)))))
        }
        // A view that no longer binds (54001, 42P16) is not one either.
        Err(e) if matches!(e.code, "58030" | "53100") => Err(e),
        Err(_) => Ok(false),
    }
}
