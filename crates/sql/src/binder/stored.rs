// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Calls of stored functions and procedures (PLAN.md §M30 A8): which
//! routine a call means, and its arguments as it takes them.

use std::sync::Arc;

use super::{Binder, Scope, Typed, arg_info, convert};
use crate::ast;
use crate::error::{Error, Result};
use crate::expr::Expr;
use crate::ext::{FnRef, TableFnRef, Volatility};
use crate::routines::{Called, Mode, RoutineKind, callable, choose, named};

/// A call's arguments, each as it was given: by name, as `VARIADIC`.
pub(super) struct Given {
    names: Vec<Option<String>>,
    array: bool,
}

/// The values of a call's arguments, and how they were given.
pub(super) fn given(args: &[ast::Expr]) -> Result<(Given, Vec<&ast::Expr>)> {
    let mut g = Given {
        names: Vec::with_capacity(args.len()),
        array: false,
    };
    let mut values = Vec::with_capacity(args.len());
    for a in args {
        let (name, variadic, value) = a.as_argument();
        if name.is_none() && g.names.last().is_some_and(Option::is_some) {
            return Err(Error::syntax(
                "positional argument cannot follow named argument",
            ));
        }
        g.names.push(name.map(str::to_string));
        g.array |= variadic;
        values.push(value);
    }
    Ok((g, values))
}

impl Binder<'_> {
    /// Whether `name` is a stored routine, no built-in function having the
    /// name.
    pub(super) fn is_stored(&self, name: &str) -> Result<bool> {
        Ok(!self.registry.has_function(name) && !named(self.txn, name)?.is_empty())
    }

    /// The routine of `kind` a call of `name` means, and its arguments as
    /// it takes them: converted, its defaults in the places left out.
    pub(super) fn stored_call(
        &mut self,
        kind: RoutineKind,
        name: &str,
        given: &Given,
        args: Vec<Typed>,
    ) -> Result<(Arc<crate::routines::Routine>, Vec<Typed>)> {
        let routines = named(self.txn, name)?;
        let info = arg_info(&args);
        let c = choose(&routines, name, &info, &given.names, given.array)?;
        let r = c.routine.clone();
        crate::routine_uses::note(&r);
        if r.kind != kind {
            let e = Error::wrong_object_type(format!(
                "{} is {}",
                r.signature(),
                match r.kind {
                    RoutineKind::Function => "not a procedure",
                    RoutineKind::Procedure => "a procedure",
                }
            ));
            return Err(e.with_hint(match r.kind {
                RoutineKind::Function => "To call a function, use SELECT.",
                RoutineKind::Procedure => "To call a procedure, use CALL.",
            }));
        }
        callable(&r)?;
        self.execute(&r.object())?;
        if r.volatility == Volatility::Volatile {
            crate::routines::may_write()?;
        }
        let types = c.types(args.len())?;
        let mut taken: Vec<Option<Typed>> = Vec::with_capacity(args.len());
        for ((x, t), ty) in args.into_iter().zip(types) {
            let (x, t) = self.coerce(Some(ty), x, t)?.1;
            taken.push(Some((convert(x, t, Some(ty)), Some(ty))));
        }
        let mut out = Vec::with_capacity(c.from.len());
        for (a, from) in r.called().zip(&c.from) {
            if !a.mode.given() {
                continue;
            }
            let (mut x, _) = match (from, &a.default) {
                (_, _) if c.spread && a.mode == Mode::Variadic => {
                    let first = from.unwrap_or(taken.len());
                    let items = taken[first..].iter_mut().filter_map(Option::take);
                    (Expr::Array(items.map(|(x, _)| x).collect()), Some(a.ty))
                }
                (Some(i), _) => taken
                    .get_mut(*i)
                    .and_then(Option::take)
                    .ok_or_else(|| Error::internal("a routine's argument"))?,
                (None, Some(text)) => {
                    let e = crate::parser::parse_expr(text)?;
                    let mut apart = Binder::new(self.txn, self.registry);
                    apart.params.clear();
                    let (x, t) = apart.expr(&e, &Scope::default())?;
                    let (x, t) = apart.coerce(Some(a.ty), x, t)?.1;
                    (convert(x, t, Some(a.ty)), Some(a.ty))
                }
                (None, None) => return Err(Error::internal("a routine's argument")),
            };
            if let Some(d) = &a.domain {
                x = crate::usertypes::cast_to(self.txn, self.registry, d, x)?;
            }
            out.push((x, Some(a.ty)));
        }
        Ok((r, out))
    }

    /// A call of the stored function `name` in an expression.
    pub(super) fn stored_scalar(
        &mut self,
        name: &str,
        given: &Given,
        args: Vec<Typed>,
    ) -> Result<Typed> {
        let (r, args) = self.stored_call(RoutineKind::Function, name, given, args)?;
        if r.set {
            return Err(Error::feature(format!(
                "set-returning functions are not allowed here: {}",
                r.signature()
            ))
            .with_hint("Call it in the select list, or in FROM."));
        }
        let ty = r.returns.unwrap_or(crate::types::DataType::Text);
        let domain = r.domain.clone();
        let args: Vec<Expr> = args.into_iter().map(|(x, _)| x).collect();
        let mut x = match self.in_place(&r, &args) {
            Some(x) => x,
            None => Expr::Call(FnRef::new(Arc::new(Called::new(self.txn, r, false)?)), args),
        };
        if let Some(d) = domain {
            x = crate::usertypes::cast_to(self.txn, self.registry, &d, x)?;
        }
        Ok((x, Some(ty)))
    }

    /// The body of `r` in place of its call, if it is one expression that
    /// means the same there (as PostgreSQL's planner does): it runs with
    /// the caller's rights and settings, reads no table, varies no more
    /// than declared, and evaluates no argument twice that costs anything
    /// or never one that has an effect.  An expression kept — an index's —
    /// is checked by what is declared, so only an `IMMUTABLE` one's is put
    /// there.
    fn in_place(&self, r: &crate::routines::Routine, args: &[Expr]) -> Option<Expr> {
        const LARGEST: usize = 64;
        let kept = self.checker.is_none();
        if r.definer
            || !r.settings.is_empty()
            || (kept && r.volatility != Volatility::Immutable)
            || args.iter().any(Expr::has_subquery)
        {
            return None;
        }
        let ty = r.returns?;
        let (body, t) = crate::routines::expression(self.txn, self.registry, r, !kept)?;
        let size = |x: &Expr| {
            let mut n = 0;
            x.walk(&mut |_| n += 1);
            n
        };
        let mut uses = vec![0usize; args.len()];
        let (mut fits, mut n) = (!body.has_subquery(), 0);
        body.walk(&mut |x| {
            n += 1;
            match x {
                Expr::Param(i) => match uses.get_mut(*i) {
                    Some(u) => *u += 1,
                    None => fits = false,
                },
                Expr::Column(_) | Expr::Outer { .. } => fits = false,
                Expr::Call(f, _) => {
                    // (One of our own is left a call: it may be this one.)
                    fits &= f.volatility() <= r.volatility && f.routine().is_none();
                }
                _ => {}
            }
        });
        let varies = |x: &Expr| {
            let mut v = false;
            x.walk(&mut |x| {
                v |= matches!(x, Expr::Call(f, _) if f.volatility() == Volatility::Volatile);
            });
            v
        };
        let mut all = n;
        for (a, uses) in args.iter().zip(&uses) {
            let uses = uses + usize::from(r.strict);
            let cheap = matches!(
                a,
                Expr::Literal(_) | Expr::Column(_) | Expr::Param(_) | Expr::Outer { .. }
            );
            fits &= cheap || uses == 1 || (uses == 0 && !varies(a));
            all += uses * size(a);
        }
        if !fits || all > LARGEST {
            return None;
        }
        let mut x = body;
        x.walk_mut(&mut |x| {
            if let Expr::Param(i) = x {
                *x = args[*i].clone();
            }
        });
        let mut x = match t {
            t if t == ty => x,
            _ => convert(x, Some(t), Some(ty)),
        };
        if r.strict && !args.is_empty() {
            let null = args
                .iter()
                .map(|a| Expr::IsNull(Box::new(a.clone()), false));
            x = Expr::Case {
                operand: None,
                whens: null
                    .map(|c| (c, Expr::Literal(crate::types::Value::Null)))
                    .collect(),
                otherwise: Some(Box::new(x)),
            };
        }
        Some(x)
    }

    /// The same whose rows are read: in `FROM`, or (`whole`) each as one
    /// value, in a select list.
    pub(super) fn stored_rows(
        &mut self,
        name: &str,
        given: &Given,
        args: Vec<Typed>,
        whole: bool,
    ) -> Result<(TableFnRef, Vec<Expr>)> {
        let (r, args) = self.stored_call(RoutineKind::Function, name, given, args)?;
        let f = TableFnRef::new(Arc::new(Called::new(self.txn, r, whole)?));
        Ok((f, args.into_iter().map(|(x, _)| x).collect()))
    }
}
