// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Whether a query's conditions imply a partial index's predicate
//! (PLAN.md §M30 A1): then every row the query wants has an entry in it.
//!
//! A proof, not a search: what it cannot show is "no", and the index is
//! not used.  It shows a condition that is there word for word (as
//! bound), an `AND` whose parts are shown and an `OR` one of whose is;
//! `x IS NOT NULL` from any comparison of `x` (which no `NULL` passes);
//! and a comparison of `x` with a constant from one of `x` with another
//! (`x > 5` from `x = 7`, `x >= 6` or `x IN (7, 8)`) — what PostgreSQL's
//! documentation says of its partial indexes ("simple inequality
//! implications"), and `IS NOT NULL`.  A parameter is no constant: a plan
//! kept for every value must hold for every value.

use crate::ast::{BinaryOp, UnaryOp};
use crate::expr::Expr;
use crate::types::Value;
use std::cmp::Ordering;

/// Whether `given` (conjuncts, their constants evaluated) imply every one
/// of `wanted`.
pub(crate) fn all(wanted: &[Expr], given: &[Expr]) -> bool {
    wanted.iter().all(|w| one(w, given))
}

fn one(w: &Expr, given: &[Expr]) -> bool {
    if given.contains(w) || matches!(w, Expr::Literal(Value::Bool(true))) {
        return true;
    }
    match w {
        Expr::Binary(BinaryOp::And, a, b) => return one(a, given) && one(b, given),
        Expr::Binary(BinaryOp::Or, a, b) => return one(a, given) || one(b, given),
        Expr::IsNull(x, true) => return given.iter().any(|g| rejects_null(g, x)),
        _ => {}
    }
    // `x IN (…)`: every value `x` may have is on the list.
    if let Expr::InList(x, list, false) = w {
        let on = |v: &Value| {
            list.iter()
                .any(|l| matches!(l, Expr::Literal(l) if order(v, l) == Some(Ordering::Equal)))
        };
        return given
            .iter()
            .any(|g| values(g, x).is_some_and(|vs| vs.iter().all(on)));
    }
    let Some((x, op, bound)) = comparison(w) else {
        return false;
    };
    given.iter().any(|g| {
        if let Some(vs) = values(g, x) {
            return vs
                .iter()
                .all(|v| order(v, &bound).is_some_and(|o| passes(op, o)));
        }
        let Some((y, have, at)) = comparison(g) else {
            return false;
        };
        y == x && order(&at, &bound).is_some_and(|o| follows(have, o, op))
    })
}

/// Whether `x op bound` follows from `x have at`, `at` being `o` to
/// `bound`.
fn follows(have: BinaryOp, o: Ordering, op: BinaryOp) -> bool {
    use BinaryOp::{Eq, Gt, GtEq, Lt, LtEq, NotEq};
    match (have, op) {
        (Eq, _) => passes(op, o),
        (Gt, Gt | GtEq | NotEq) | (GtEq, GtEq) => o != Ordering::Less,
        (GtEq, Gt | NotEq) => o == Ordering::Greater,
        (Lt, Lt | LtEq | NotEq) | (LtEq, LtEq) => o != Ordering::Greater,
        (LtEq, Lt | NotEq) => o == Ordering::Less,
        (NotEq, NotEq) => o == Ordering::Equal,
        _ => false,
    }
}

fn passes(op: BinaryOp, o: Ordering) -> bool {
    match op {
        BinaryOp::Eq => o == Ordering::Equal,
        BinaryOp::NotEq => o != Ordering::Equal,
        BinaryOp::Lt => o == Ordering::Less,
        BinaryOp::LtEq => o != Ordering::Greater,
        BinaryOp::Gt => o == Ordering::Greater,
        BinaryOp::GtEq => o != Ordering::Less,
        _ => false,
    }
}

/// How two constants of one kind compare: of two kinds, not told (an
/// integer against a float compares rounded, which no chain of
/// comparisons follows from).
fn order(a: &Value, b: &Value) -> Option<Ordering> {
    if std::mem::discriminant(a) != std::mem::discriminant(b) {
        return None;
    }
    a.sql_cmp(b).ok().flatten()
}

/// `x op constant`, the constant on either side; a boolean `x` alone is
/// `x = true`, `NOT x` is `x = false`.
fn comparison(e: &Expr) -> Option<(&Expr, BinaryOp, Value)> {
    use BinaryOp::{Eq, Gt, GtEq, Lt, LtEq, NotEq};
    match e {
        Expr::Column(_) => Some((e, Eq, Value::Bool(true))),
        Expr::Unary(UnaryOp::Not, x) if matches!(**x, Expr::Column(_)) => {
            Some((x, Eq, Value::Bool(false)))
        }
        Expr::Binary(op @ (Eq | NotEq | Lt | LtEq | Gt | GtEq), a, b) => match (&**a, &**b) {
            (Expr::Literal(_), Expr::Literal(_)) => None,
            (x, Expr::Literal(v)) => Some((x, *op, v.clone())),
            (Expr::Literal(v), x) => Some((
                x,
                match op {
                    Lt => Gt,
                    LtEq => GtEq,
                    Gt => Lt,
                    GtEq => LtEq,
                    op => *op,
                },
                v.clone(),
            )),
            _ => None,
        },
        _ => None,
    }
}

/// The values `g` leaves `x` (`x IN (constants)`), if it says so.
fn values(g: &Expr, x: &Expr) -> Option<Vec<Value>> {
    let Expr::InList(y, list, false) = g else {
        let (y, op, v) = comparison(g)?;
        return (op == BinaryOp::Eq && y == x).then(|| vec![v]);
    };
    if **y != *x {
        return None;
    }
    // A `NULL` on the list matches nothing.
    list.iter()
        .filter(|l| !matches!(l, Expr::Literal(Value::Null)))
        .map(|l| match l {
            Expr::Literal(v) => Some(v.clone()),
            _ => None,
        })
        .collect()
}

/// Whether `g` is true of no row where `x` is `NULL`.
fn rejects_null(g: &Expr, x: &Expr) -> bool {
    use BinaryOp::{Eq, Gt, GtEq, Lt, LtEq, NotEq};
    match g {
        Expr::Column(_) => g == x,
        Expr::Unary(UnaryOp::Not, y) => **y == *x && matches!(**y, Expr::Column(_)),
        Expr::Binary(Eq | NotEq | Lt | LtEq | Gt | GtEq, a, b) => **a == *x || **b == *x,
        Expr::Binary(BinaryOp::Or, a, b) => rejects_null(a, x) && rejects_null(b, x),
        Expr::Binary(BinaryOp::And, a, b) => rejects_null(a, x) || rejects_null(b, x),
        Expr::InList(y, _, false) => **y == *x,
        Expr::Like { expr, .. } => **expr == *x,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmp(op: BinaryOp, v: i64) -> Expr {
        Expr::Binary(
            op,
            Box::new(Expr::Column(0)),
            Box::new(Expr::Literal(Value::Int(v))),
        )
    }

    /// Every pair of comparisons over a small domain: what is said to
    /// follow holds of every value, and nothing that does is missed
    /// where the domain's edges play no part.
    #[test]
    fn comparisons_follow_as_their_values_do() {
        use BinaryOp::{Eq, Gt, GtEq, Lt, LtEq, NotEq};
        let ops = [Eq, NotEq, Lt, LtEq, Gt, GtEq];
        for have in ops {
            for op in ops {
                for a in 3..8 {
                    for b in 3..8 {
                        // Halves, so that `x > 3` is not `x >= 4`.
                        let truth = (0..24).all(|x: i64| {
                            !passes(have, x.cmp(&(2 * a))) || passes(op, x.cmp(&(2 * b)))
                        });
                        let said = one(&cmp(op, b), &[cmp(have, a)]);
                        assert_eq!(said, truth, "{have:?} {a} => {op:?} {b}");
                    }
                }
            }
        }
    }

    #[test]
    fn lists_nulls_and_booleans() {
        let list = |vs: &[i64]| {
            Expr::InList(
                Box::new(Expr::Column(0)),
                vs.iter().map(|&v| Expr::Literal(Value::Int(v))).collect(),
                false,
            )
        };
        assert!(one(&list(&[1, 2, 3]), &[list(&[1, 3])]));
        assert!(!one(&list(&[1, 2]), &[list(&[1, 3])]));
        assert!(one(&cmp(BinaryOp::Gt, 0), &[list(&[1, 3])]));
        let not_null = Expr::IsNull(Box::new(Expr::Column(0)), true);
        let null = Expr::IsNull(Box::new(Expr::Column(0)), false);
        assert!(one(&not_null, &[cmp(BinaryOp::NotEq, 1)]));
        assert!(!one(&null, &[cmp(BinaryOp::Eq, 1)]));
        assert!(!one(&not_null, std::slice::from_ref(&null)));
        // A parameter is no constant, but it is no NULL that passes.
        let param = Expr::Binary(
            BinaryOp::Eq,
            Box::new(Expr::Column(0)),
            Box::new(Expr::Param(0)),
        );
        assert!(one(&not_null, std::slice::from_ref(&param)));
        assert!(!one(&cmp(BinaryOp::Eq, 1), &[param]));
        let is_true = Expr::Binary(
            BinaryOp::Eq,
            Box::new(Expr::Column(0)),
            Box::new(Expr::Literal(Value::Bool(true))),
        );
        assert!(one(&is_true, &[Expr::Column(0)]));
        assert!(one(&Expr::Column(0), &[is_true]));
    }
}
