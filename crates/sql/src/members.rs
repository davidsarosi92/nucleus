// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Whether a value is one of a list that is the same for every row — `x =
//! ANY ($1)`, `x <> ALL ($1)`, `x [NOT] IN (…)` of constants or of an
//! uncorrelated subquery's rows (gh #88).  The list is evaluated once a
//! statement ([`Cache`]) and looked up by hash, or in sorted order
//! ([`Set`]), so a row costs the same however long it is; compared one at
//! a time, as before, where a comparison is not one of a kind (a date with
//! a timestamp, a record).
//!
//! The answer is always the comparisons' own: [`Set::find`] says nothing
//! of a value of another kind than the list's, which is then compared.

use std::cell::{OnceCell, RefCell};
use std::collections::HashSet;
use std::mem::discriminant;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use crate::error::Result;
use crate::expr::{Expr, SubKind};
use crate::ext::{TypeRef, Volatility};
use crate::fasthash::FastBuild;
use crate::types::{Value, unpadded};
use crate::vector::{Sel, TimeKind, Vector, text_at, text_view};

/// A list of at most this many is compared one at a time.
pub(crate) const SCAN: usize = 8;

/// The lists kept of one statement, the oldest dropped first.
const KEPT: usize = 16;

/// A list's values, none `NULL`, for looking one up.
enum Set {
    /// Too few, or not of one kind.
    None,
    Ints(HashSet<i64, FastBuild>),
    /// Of one kind of date or time.
    Times(TimeKind, HashSet<i64, FastBuild>),
    /// Text as a comparison sees it: a `char(n)` without its trailing blanks.
    Texts(HashSet<Box<[u8]>, FastBuild>),
    /// A registered type's (a `uuid`'s), equal by their bytes.
    Ext(TypeRef, HashSet<Arc<[u8]>, FastBuild>),
    /// Of one kind with an order, in it.
    Sorted(Vec<Value>),
}

/// Whether two values of `v`'s kind always compare, by one total order.
fn ordered(v: &Value) -> bool {
    matches!(
        v,
        Value::Bool(_)
            | Value::Real(_)
            | Value::Float(_)
            | Value::Bytea(_)
            | Value::Numeric(_)
            | Value::Interval(_)
            | Value::Inet(_)
            | Value::Cidr(_)
    )
}

impl Set {
    fn of(items: &[Value]) -> Set {
        let mut items = items.iter().filter(|v| !v.is_null());
        if items.clone().nth(SCAN).is_none() {
            return Set::None;
        }
        let Some(first) = items.clone().next() else {
            return Set::None;
        };
        let set = match first {
            Value::Int(_) => items
                .map(|v| match v {
                    Value::Int(i) => Some(*i),
                    _ => None,
                })
                .collect::<Option<_>>()
                .map(Set::Ints),
            Value::Text(_) | Value::Char(_) => items
                .map(|v| Some(Box::from(text(v)?)))
                .collect::<Option<_>>()
                .map(Set::Texts),
            Value::Ext(t, _) => items
                .map(|v| match v {
                    Value::Ext(u, b) if u == t => Some(b.clone()),
                    _ => None,
                })
                .collect::<Option<_>>()
                .map(|s| Set::Ext(*t, s)),
            v if TimeKind::of(v).is_some() => {
                let kind = TimeKind::of(v).expect("a time").0;
                items
                    .map(|v| TimeKind::of(v).filter(|t| t.0 == kind).map(|t| t.1))
                    .collect::<Option<_>>()
                    .map(|s| Set::Times(kind, s))
            }
            v if ordered(v) => items
                .all(|w| discriminant(v) == discriminant(w))
                .then(Vec::new)
                .map(Set::Sorted),
            _ => None,
        };
        set.unwrap_or(Set::None)
    }

    /// Whether `v`, not `NULL`, is one of them; `None`: to be compared with
    /// each.
    fn find(&self, v: &Value) -> Option<bool> {
        match (self, v) {
            (Set::Ints(s), Value::Int(i)) => Some(s.contains(i)),
            (Set::Texts(s), v) => Some(s.contains(text(v)?)),
            (Set::Ext(t, s), Value::Ext(u, b)) if t == u => Some(s.contains(b)),
            (Set::Times(kind, s), v) => {
                let (k, t) = TimeKind::of(v)?;
                (k == *kind).then(|| s.contains(&t))
            }
            (Set::Sorted(s), v)
                if s.first()
                    .is_some_and(|w| discriminant(w) == discriminant(v)) =>
            {
                Some(s.binary_search_by(|w| w.sort_cmp(v)).is_ok())
            }
            _ => None,
        }
    }
}

fn text(v: &Value) -> Option<&[u8]> {
    match v {
        Value::Text(s) => Some(s.as_bytes()),
        Value::Char(s) => Some(unpadded(s).as_bytes()),
        _ => None,
    }
}

/// A list, and what looks a value up in it.
pub(crate) struct Members {
    /// `None`: a `NULL` array.
    items: Option<Vec<Value>>,
    /// One of them is `NULL`: a value not among the others may be it.
    null: bool,
    set: OnceLock<Set>,
    /// A value was compared with it: made for one alone, the set would
    /// cost more than it saves.
    used: AtomicBool,
}

impl Members {
    pub(crate) fn new(items: Option<Vec<Value>>) -> Members {
        Members {
            null: items.iter().flatten().any(Value::is_null),
            items,
            set: OnceLock::new(),
            used: AtomicBool::new(false),
        }
    }

    fn set(&self, items: &[Value]) -> &Set {
        self.set.get_or_init(|| match Set::of(items) {
            Set::Sorted(_) => {
                let mut all: Vec<Value> = items.iter().filter(|v| !v.is_null()).cloned().collect();
                all.sort_unstable_by(Value::sort_cmp);
                Set::Sorted(all)
            }
            s => s,
        })
    }

    /// `v IN` the list, `NOT IN` it `negated`: as [`crate::expr::in_values`].
    pub(crate) fn test(&self, v: &Value, negated: bool) -> Result<Value> {
        let Some(items) = &self.items else {
            return Ok(Value::Null);
        };
        if !items.is_empty()
            && !v.is_null()
            && (self.used.load(Relaxed) || self.set.get().is_some())
        {
            match self.set(items).find(v) {
                Some(false) if self.null => return Ok(Value::Null),
                Some(hit) => return Ok(Value::Bool(hit != negated)),
                None => {}
            }
        }
        if !self.used.load(Relaxed) {
            self.used.store(true, Relaxed);
        }
        crate::expr::in_values(v, items.iter(), negated)
    }

    /// [`test`](Self::test) of the rows `sel` of `x`.
    pub(crate) fn over(&self, x: &Vector, negated: bool, len: usize, sel: &Sel) -> Result<Vector> {
        let Some(items) = &self.items else {
            return Ok(Vector::Const(Value::Null));
        };
        if items.is_empty() {
            return Ok(Vector::Const(Value::Bool(negated)));
        }
        let mut out = vec![false; len];
        let nulls = match (self.set(items), x) {
            (Set::Ints(s), Vector::Int(d, n)) => {
                sel.iter().for_each(|i| out[i] = s.contains(&d[i]));
                n
            }
            (Set::Times(kind, s), Vector::Time(k, d, n)) if k == kind => {
                sel.iter().for_each(|i| out[i] = s.contains(&d[i]));
                n
            }
            (Set::Texts(s), x) if text_view(x).is_some() => {
                let (o, b, n, char) = text_view(x).expect("text");
                sel.iter()
                    .for_each(|i| out[i] = s.contains(text_at(o, b, char, i)));
                n
            }
            _ => {
                self.used.store(true, Relaxed);
                let mut out = vec![Value::Null; len];
                for i in sel.iter() {
                    out[i] = match x {
                        Vector::Values(vs) => self.test(&vs[i], negated)?,
                        x => self.test(&x.value(i), negated)?,
                    };
                }
                return Ok(Vector::typed(out));
            }
        };
        let mut nulls = nulls.clone();
        if self.null {
            let n = nulls.get_or_insert_with(|| vec![false; len]);
            sel.iter().for_each(|i| n[i] |= !out[i]);
        }
        if negated {
            out.iter_mut().for_each(|v| *v = !*v);
        }
        Ok(Vector::Bool(out, nulls))
    }
}

/// What a list is known by within a statement.  Never by its address: a
/// plan's copy dropped leaves it to another's list.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Key {
    /// A list or array of the statement's ([`crate::expr::List::id`]).
    List(u64),
    /// An uncorrelated subquery's rows ([`crate::expr::SubPlan::id`]).
    Rows(u64),
}

/// Lists kept, the oldest first.
type Lists = Vec<(Key, Arc<Members>)>;

/// The lists a statement's workers share.
pub(crate) type Shared = Arc<Mutex<Lists>>;

/// The lists of a statement's `ANY`, `ALL` and `IN`: this thread's own, and
/// those of all its workers, where it has any.
#[derive(Default)]
pub(crate) struct Cache {
    near: RefCell<Lists>,
    shared: OnceCell<Shared>,
}

/// An expression that is the same for every row: of the statement's
/// parameters, constants, uncorrelated subqueries and what immutable
/// functions make of them.
pub(crate) fn same_for_all(e: &Expr) -> bool {
    match e {
        Expr::Param(_) | Expr::Literal(_) => true,
        Expr::Cast(e, _) => same_for_all(e),
        Expr::Call(f, args) => {
            f.volatility() == Volatility::Immutable && args.iter().all(same_for_all)
        }
        Expr::Array(items) => all_given(items),
        Expr::Subquery(s) => !s.correlated && matches!(s.kind, SubKind::Array | SubKind::Scalar),
        _ => false,
    }
}

/// Whether each of a list is a constant or a parameter, cast or not.
pub(crate) fn all_given(list: &[Expr]) -> bool {
    fn given(e: &Expr) -> bool {
        match e {
            Expr::Literal(_) | Expr::Param(_) => true,
            Expr::Cast(e, _) => given(e),
            _ => false,
        }
    }
    list.iter().all(given)
}

impl Cache {
    fn with<R>(
        &self,
        key: Key,
        make: impl FnOnce() -> Result<Option<Vec<Value>>>,
        f: impl FnOnce(&Members) -> R,
    ) -> Result<R> {
        // (Not counted up a row at a time: every worker would write it.)
        if let Some((_, m)) = self.near.borrow().iter().find(|(k, _)| *k == key) {
            return Ok(f(m));
        }
        let held = || {
            let s = self.shared.get()?;
            Some(s.lock().unwrap_or_else(|e| e.into_inner()))
        };
        let found = held().and_then(|l| l.iter().find(|(k, _)| *k == key).cloned());
        let l = match found {
            Some(l) => l,
            None => {
                let l = (key, Arc::new(Members::new(make()?)));
                if let Some(mut lists) = held() {
                    keep(&mut lists, l.clone());
                }
                l
            }
        };
        let out = f(&l.1);
        keep(&mut self.near.borrow_mut(), l);
        Ok(out)
    }

    /// `f` of the list `id`, its values made by `make` if they were not
    /// yet (`None`: a `NULL` array).
    pub(crate) fn list<R>(
        &self,
        id: u64,
        make: impl FnOnce() -> Result<Option<Vec<Value>>>,
        f: impl FnOnce(&Members) -> R,
    ) -> Result<R> {
        self.with(Key::List(id), make, f)
    }

    /// `f` of the first column of `rows`, subquery `id`'s.
    pub(crate) fn rows<R>(
        &self,
        id: u64,
        rows: &[crate::types::Row],
        f: impl FnOnce(&Members) -> R,
    ) -> Result<R> {
        let values = || Ok(Some(rows.iter().map(|r| r[0].clone()).collect()));
        self.with(Key::Rows(id), values, f)
    }

    /// What its workers share, the lists made so far in it.
    pub(crate) fn shared(&self) -> Shared {
        let made = || Arc::new(Mutex::new(self.near.borrow().clone()));
        self.shared.get_or_init(made).clone()
    }

    /// A worker's, of the lists its statement shares.
    pub(crate) fn of(shared: &Shared) -> Cache {
        Cache {
            near: RefCell::default(),
            shared: OnceCell::from(shared.clone()),
        }
    }
}

fn keep(kept: &mut Lists, l: (Key, Arc<Members>)) {
    if kept.len() == KEPT {
        kept.remove(0);
    }
    kept.push(l);
}

/// An array's items (`None`: it is `NULL`), what `op ANY|ALL` takes.
pub(crate) fn items_of(v: Value) -> Result<Option<Vec<Value>>> {
    match v {
        Value::Null => Ok(None),
        Value::Array(items) => Ok(Some(items)),
        v => Err(crate::error::Error::type_mismatch(format!(
            "op ANY/ALL (array) requires an array, not {}",
            crate::types::type_name(&v)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_platform::{Rng, SplitMix64};

    /// Values of each kind, some equal in another form.
    fn kinds() -> Vec<fn(u64) -> Value> {
        vec![
            |i| Value::Int(i as i64 - 20),
            |i| Value::Text(format!("s{i}")),
            |i| Value::Char(format!("s{i}{}", " ".repeat(i as usize % 3))),
            |i| Value::Date(i as i32),
            |i| Value::Time(i as i64),
            |i| Value::Timestamp(i as i64 * 86_400_000_000),
            |i| Value::TimestampTz(i as i64 * 86_400_000_000),
            |i| Value::Bool(i % 2 == 0),
            |i| Value::Real(i as f32 / 4.0),
            |i| match i {
                0 => Value::Float(-0.0),
                1 => Value::Float(0.0),
                2 => Value::Float(f64::NAN),
                _ => Value::Float(i as f64 / 4.0),
            },
            |i| Value::Bytea(vec![i as u8; 3].into()),
            |i| {
                let s = if i % 2 == 0 { "0" } else { "" };
                let ty = crate::types::DataType::Numeric;
                Value::Text(format!("{}.5{s}", i / 2)).cast(ty).unwrap()
            },
        ]
    }

    #[test]
    fn a_list_answers_as_its_comparisons() {
        let rng = SplitMix64::new(88);
        let kinds = kinds();
        let (mut answers, mut errors) = (0, 0);
        for round in 0..4000 {
            let kind = kinds[round % kinds.len()];
            let value = |mixed: bool| match rng.below(if mixed { 12 } else { 40 }) {
                0 if mixed => Value::Null,
                1 if mixed => kinds[rng.below(kinds.len() as u64) as usize](rng.below(40)),
                _ => kind(rng.below(40)),
            };
            let n = [0, 1, SCAN, SCAN + 1, 30][round / kinds.len() % 5];
            let items: Vec<Value> = (0..n).map(|_| value(round % 3 == 0)).collect();
            let xs: Vec<Value> = (0..20).map(|_| value(round % 2 == 0)).collect();
            for negated in [false, true] {
                let m = Members::new(Some(items.clone()));
                let want: Vec<Result<Value>> = xs
                    .iter()
                    .map(|x| crate::expr::in_values(x, items.iter(), negated))
                    .collect();
                // The first is compared, the others looked up.
                for (x, want) in xs.iter().zip(&want) {
                    match (m.test(x, negated), want) {
                        (Ok(got), Ok(want)) => {
                            answers += 1;
                            assert_eq!(&got, want, "{x:?} in {items:?}");
                        }
                        (Err(_), Err(_)) => errors += 1,
                        (got, want) => panic!("{x:?} in {items:?}: {got:?}, not {want:?}"),
                    }
                }
                let sel = Sel::Rows((0..20).filter(|i| i % 3 != 1).collect());
                let some_fail = sel.iter().any(|i| want[i].is_err());
                match m.over(&Vector::typed(xs.clone()), negated, xs.len(), &sel) {
                    Ok(v) => {
                        assert!(!some_fail, "{xs:?} in {items:?}");
                        for i in sel.iter() {
                            assert_eq!(&v.value(i), want[i].as_ref().unwrap(), "{:?}", xs[i]);
                        }
                    }
                    Err(e) => assert!(some_fail, "{xs:?} in {items:?}: {e:?}"),
                }
            }
        }
        assert!(answers > 50_000 && errors > 500, "{answers} {errors}");
    }

    /// None of these is compared with each of the list (gh #88).
    #[test]
    fn every_kind_is_looked_up() {
        let uuid = |i: u64| {
            let ty = crate::ext::Registry::shared_builtin()
                .type_named("uuid")
                .expect("uuid");
            Value::Text(format!("{i:032x}")).cast(ty).unwrap()
        };
        for kind in kinds().into_iter().chain([uuid as fn(u64) -> Value]) {
            let items: Vec<Value> = (0..30).map(kind).collect();
            let m = Members::new(Some(items.clone()));
            for v in &items {
                assert_eq!(m.set(&items).find(v), Some(true), "{v:?}");
            }
            // (Every boolean is there.)
            let other = kind(35);
            let there = matches!(other, Value::Bool(_));
            assert_eq!(m.set(&items).find(&other), Some(there), "{other:?}");
        }
    }

    #[test]
    fn a_list_is_known_again_and_evaluated_once() {
        let cache = Cache::default();
        let made = std::cell::Cell::new(0);
        let of = |c: &Cache, id: u64| {
            let values = || {
                made.set(made.get() + 1);
                Ok(Some(vec![Value::Int(id as i64)]))
            };
            let test = |m: &Members| m.test(&Value::Int(id as i64), false);
            assert_eq!(
                c.list(id, values, test).unwrap().unwrap(),
                Value::Bool(true)
            );
            made.get()
        };
        assert_eq!((of(&cache, 1), of(&cache, 1), of(&cache, 2)), (1, 1, 2));
        // A subquery's of the same number is another.
        let rows = [vec![Value::Int(5)]];
        let test = |m: &Members| m.test(&Value::Int(5), false);
        let got = cache.rows(1, &rows, test).unwrap().unwrap();
        assert_eq!(got, Value::Bool(true));
        // A worker's is the statement's, and the other way round.
        let worker = Cache::of(&cache.shared());
        assert_eq!((of(&worker, 1), of(&worker, 3), of(&cache, 3)), (2, 3, 3));
        // No more are kept than KEPT.
        (100..100 + 3 * KEPT as u64).for_each(|i| {
            of(&cache, i);
        });
        assert_eq!(cache.near.borrow().len(), KEPT);
        // Changed in place, a list is another; a copy is the same.
        let mut l = crate::expr::List::from(vec![Expr::Param(0)]);
        let (id, copy) = (l.id(), l.clone());
        l[0] = Expr::Param(1);
        assert!(l.id() != id && copy.id() == id);
    }
}
