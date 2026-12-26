// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Set-returning functions in a select list (PLAN.md §M30 A9): `SELECT
//! id, unnest(tags) FROM t`.
//!
//! Each call is taken out of its expression before that is bound, a
//! column's reference left in its place; the functions then run for each
//! row of what the list is computed from — after grouping and window
//! functions, before `DISTINCT` and `LIMIT` — as a lateral function of
//! `FROM` does.  Those of one depth run side by side, a row from each at
//! a time, the shorter ones padded with NULL; one that is another's
//! argument runs before it.  What this means is PostgreSQL 10's rule
//! (its documentation, "SQL Functions Returning Sets").

use super::{Binder, Typed, WINDOW_MARK, any_node, arg_info, default_name};
use crate::ast;
use crate::error::{Error, Result};
use crate::expr::Expr;
use crate::ext::TableFnRef;
use crate::plan::{JoinAlgo, JoinType, Plan, TableFunc};
use crate::types::DataType;

/// Where a call's column is numbered from while binding, up to
/// [`WINDOW_MARK`].
pub(super) const SET_MARK: usize = usize::MAX / 8;

/// The table a call's reference names: no other's.
const TABLE: &str = "\u{1}set";

/// A call taken out of its expression.
pub(super) struct Taken {
    /// The call as written.
    pub(super) call: ast::Expr,
    pub(super) name: String,
    /// Its arguments, the calls in them taken out too.
    pub(super) args: Vec<ast::Expr>,
    given: super::stored::Given,
    level: usize,
}

/// A call bound.
pub(super) struct Set {
    func: TableFnRef,
    pub(super) args: Vec<Expr>,
    level: usize,
}

/// Whether `e` calls a set-returning function (not looking into
/// subqueries).
pub(super) fn contains_set(r: &Binder, e: &ast::Expr) -> bool {
    any_node(
        e,
        &|n| matches!(n, ast::Expr::Function { name, args, .. } if is_set(r, name, args.len())),
    )
}

/// Whether `name` is a set-returning function (and no other).
pub(super) fn is_set(r: &Binder, name: &str, args: usize) -> bool {
    let reg = r.registry;
    if reg.has_function(name) {
        return reg.function(name).is_none() && reg.aggregate(name).is_none();
    }
    // (An error reading them is met again as the call is bound.)
    crate::routines::named(r.txn, name)
        .is_ok_and(|all| all.iter().any(|f| f.set && f.may_take(args)))
}

const HINT: &str = "You might be able to move the set-returning function into a LATERAL FROM item.";

/// Takes the calls out of `e`.  `reuse`: a call written as one taken
/// before is that one (`ORDER BY`'s, which means the select list's).
/// `keys`: calls that are columns already (`GROUP BY`'s).
pub(super) fn take(
    r: &Binder,
    e: &mut ast::Expr,
    taken: &mut Vec<Taken>,
    keys: &[(ast::Expr, ast::Expr)],
    reuse: bool,
) -> Result<()> {
    use ast::Expr as A;
    if !contains_set(r, e) {
        return Ok(());
    }
    if let Some((_, column)) = keys.iter().find(|(k, _)| k == e) {
        *e = column.clone();
        return Ok(());
    }
    let refused = |what: &str| Err(Error::feature(what.to_string()).with_hint(HINT));
    match e {
        A::Function { name, .. } if r.registry.aggregate(name).is_some() => {
            return refused("aggregate function calls cannot contain set-returning function calls");
        }
        A::Window { .. } => {
            return refused("window function calls cannot contain set-returning function calls");
        }
        A::Case { .. } => {
            return refused("set-returning functions are not allowed in CASE");
        }
        A::Between { .. }
        | A::Binary {
            op: ast::BinaryOp::And | ast::BinaryOp::Or,
            ..
        }
        | A::Unary {
            op: ast::UnaryOp::Not,
            ..
        } => {
            return Err(Error::type_mismatch(
                "argument of AND, OR and NOT must not return a set",
            ));
        }
        A::Function { name, .. } if name == "coalesce" => {
            return refused("set-returning functions are not allowed in COALESCE");
        }
        A::Function {
            name,
            args,
            distinct,
            star,
            order_by,
            within_group,
            filter,
        } if is_set(r, name, args.len()) => {
            if *distinct || *star || *within_group || !order_by.is_empty() || filter.is_some() {
                return Err(Error::syntax(format!(
                    "{name}(*), DISTINCT, ORDER BY and FILTER are only for aggregates"
                )));
            }
            if reuse && let Some(i) = taken.iter().position(|t| t.call == *e) {
                *e = reference(i);
                return Ok(());
            }
            let call = e.clone();
            let A::Function { name, args, .. } = e else {
                unreachable!("a function call");
            };
            let (given, values) = super::stored::given(args)?;
            *args = values.into_iter().cloned().collect();
            for a in args.iter_mut() {
                take(r, a, taken, keys, reuse)?;
            }
            let level = 1 + args.iter().map(|a| depth(a, taken)).max().unwrap_or(0);
            taken.push(Taken {
                call,
                name: name.clone(),
                args: std::mem::take(args),
                given,
                level,
            });
            *e = reference(taken.len() - 1);
            return Ok(());
        }
        _ => {}
    }
    for c in children(e) {
        take(r, c, taken, keys, reuse)?;
    }
    Ok(())
}

/// The references in `e` made those of `keys`' columns.
pub(super) fn place_keys(e: &mut ast::Expr, keys: &[(ast::Expr, ast::Expr)]) {
    if let Some((_, column)) = referred(e).and_then(|i| keys.get(i)) {
        *e = column.clone();
        return;
    }
    for c in children(e) {
        place_keys(c, keys);
    }
}

/// The deepest call `e` refers to.
fn depth(e: &ast::Expr, taken: &[Taken]) -> usize {
    let deepest = std::cell::Cell::new(0);
    any_node(e, &|n| {
        if let Some(i) = referred(n)
            && let Some(t) = taken.get(i)
        {
            deepest.set(deepest.get().max(t.level));
        }
        false
    });
    deepest.get()
}

fn reference(i: usize) -> ast::Expr {
    ast::Expr::Column {
        table: Some(TABLE.into()),
        name: i.to_string(),
    }
}

/// The call `e` is the reference of.
pub(super) fn referred(e: &ast::Expr) -> Option<usize> {
    match e {
        ast::Expr::Column {
            table: Some(t),
            name,
        } if t == TABLE => name.parse().ok(),
        _ => None,
    }
}

/// The expressions right below `e` (none of a subquery's).
fn children(e: &mut ast::Expr) -> Vec<&mut ast::Expr> {
    use ast::Expr as A;
    match e {
        A::Function { args, order_by, .. } => args
            .iter_mut()
            .chain(order_by.iter_mut().map(|o| &mut o.expr))
            .collect(),
        A::Unary { expr, .. }
        | A::IsNull { expr, .. }
        | A::Cast { expr, .. }
        | A::Collate { expr, .. }
        | A::InSubquery { expr, .. } => vec![expr],
        A::Binary { left, right, .. }
        | A::Operator { left, right, .. }
        | A::AnyAll { left, right, .. } => vec![left, right],
        A::Between {
            expr, low, high, ..
        } => vec![expr, low, high],
        A::InList { expr, list, .. } => {
            let mut v: Vec<&mut A> = vec![expr];
            v.extend(list);
            v
        }
        A::Like { expr, pattern, .. } => vec![expr, pattern],
        A::Array(items) | A::Row(items) => items.iter_mut().collect(),
        A::Subscript { expr, index } => vec![expr, index],
        A::Slice { expr, lower, upper } => {
            let mut v: Vec<&mut A> = vec![expr];
            v.extend(lower.as_deref_mut());
            v.extend(upper.as_deref_mut());
            v
        }
        A::WithElement { expr, index, value } => vec![expr, index, value],
        A::Field { expr, .. } => vec![expr],
        A::WithField { expr, value, .. } => vec![expr, value],
        // Refused before, or without any below.
        A::Case { .. }
        | A::Window { .. }
        | A::Literal(_)
        | A::Column { .. }
        | A::Variable { .. }
        | A::Param(_)
        | A::Default
        | A::Exists { .. }
        | A::Subquery(_)
        | A::ArraySubquery(_) => vec![],
    }
}

/// The select list with its calls taken out, each item keeping the name
/// it had.
pub(super) fn take_items(
    r: &Binder,
    items: &mut [ast::SelectItem],
    taken: &mut Vec<Taken>,
    keys: &[(ast::Expr, ast::Expr)],
) -> Result<()> {
    for i in items {
        if let ast::SelectItem::Expr { expr, alias } = i
            && contains_set(r, expr)
        {
            alias.get_or_insert_with(|| default_name(expr));
            take(r, expr, taken, keys, false)?;
        }
    }
    Ok(())
}

impl Binder<'_> {
    /// The call `t`, its arguments bound: what it is run with, and the
    /// type of its column.
    pub(super) fn set_call(
        &mut self,
        t: &Taken,
        args: Vec<Typed>,
    ) -> Result<(Set, Option<DataType>)> {
        let name = &t.name;
        if self.is_stored(name)? {
            let (func, args) = self.stored_rows(name, &t.given, args, true)?;
            let sig = func.resolve(&[])?;
            let ty = sig.columns.first().and_then(|c| c.1);
            let level = t.level;
            return Ok((Set { func, args, level }, ty));
        }
        let func = self
            .registry()
            .table_function(name)
            .cloned()
            .ok_or_else(|| Error::undefined_function(format!("function {name} does not exist")))?;
        if !func.arity().contains(&args.len()) {
            return Err(Error::undefined_function(format!(
                "function {name} with {} arguments does not exist",
                args.len()
            )));
        }
        let sig = func.resolve(&arg_info(&args))?;
        let [(_, ty)] = sig.columns.as_slice() else {
            return Err(Error::feature(format!(
                "{name} in a select list: it returns {} columns",
                sig.columns.len()
            ))
            .with_hint(format!("Call it in FROM: SELECT … FROM t, {name}(…).")));
        };
        let ty = *ty;
        let (args, _) = self.apply_signature(name, sig.args, args)?;
        Ok((
            Set {
                func,
                args,
                level: t.level,
            },
            ty,
        ))
    }
}

/// `plan`'s rows, each with the calls' beside it; the calls' references
/// in `targets` are then those columns.
pub(super) fn expand(mut plan: Plan, sets: Vec<Set>, targets: &mut [&mut Expr]) -> Plan {
    let mut at = vec![0; sets.len()];
    let place = |e: &mut Expr, at: &[usize]| {
        e.walk_mut(&mut |x| {
            if let Expr::Column(i) = x
                && (SET_MARK..WINDOW_MARK).contains(i)
            {
                *i = at[*i - SET_MARK];
            }
        });
    };
    let deepest = sets.iter().map(|s| s.level).max().unwrap_or(0);
    let mut sets: Vec<Option<Set>> = sets.into_iter().map(Some).collect();
    for level in 1..=deepest {
        // An argument that is not a column or a value is computed before.
        let width = plan.width();
        let mut computed: Vec<Expr> = Vec::new();
        let mut funcs = Vec::new();
        let mut args = Vec::new();
        let mut run = Vec::new();
        for (i, s) in sets.iter_mut().enumerate() {
            if s.as_ref().is_none_or(|s| s.level != level) {
                continue;
            }
            let Some(s) = s.take() else { continue };
            run.push(i);
            funcs.push((s.func, s.args.len()));
            for mut a in s.args {
                place(&mut a, &at);
                args.push(match a {
                    Expr::Literal(_) | Expr::Param(_) => a,
                    Expr::Column(index) => Expr::Outer { depth: 1, index },
                    a => {
                        computed.push(a);
                        Expr::Outer {
                            depth: 1,
                            index: width + computed.len() - 1,
                        }
                    }
                });
            }
        }
        if !computed.is_empty() {
            plan = Plan::Project {
                input: Box::new(plan),
                exprs: (0..width).map(Expr::Column).chain(computed).collect(),
            };
        }
        let width = plan.width();
        for (k, i) in run.into_iter().enumerate() {
            at[i] = width + k;
        }
        let n = funcs.len();
        let func = match funcs.len() {
            1 => TableFunc::Call(funcs.remove(0).0),
            _ => TableFunc::Together(funcs),
        };
        plan = Plan::Join {
            left: Box::new(plan),
            right: Box::new(Plan::Function {
                func,
                args,
                width: n,
                ordinality: false,
            }),
            kind: JoinType::Inner,
            on: None,
            algo: JoinAlgo::Lookup,
        };
    }
    for t in targets {
        place(t, &at);
    }
    plan
}
