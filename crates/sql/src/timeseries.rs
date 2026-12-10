// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Time series (PLAN.md §M17 TS1): buckets of any width and the time
//! aggregates.
//!
//! - `time_bucket(width, ts [, origin | offset])` — TimescaleDB's: the
//!   start of the bucket of `width` that `ts` falls in, buckets laid from
//!   `origin` (by default 2000-01-03, a Monday, so weeks start on Mondays;
//!   2000-01-01 for widths of months), or from the default moved by
//!   `offset`.  A width of months (and years) counts calendar months; one
//!   of days and time counts microseconds — the two are not mixed.
//!   Timestamps, `timestamptz` (in UTC) and dates (a date's bucket is a
//!   date); integers too (`time_bucket(10, n [, offset])`).
//! - `date_bin(stride, source, origin)` — PostgreSQL's: the same without
//!   months, the origin given.
//! - `first(value, time)` / `last(value, time)` — the value of the row of
//!   the least / greatest `time` (rows whose `time` is `NULL` left out; a
//!   `NULL` value is a value).
//!
//! Every bucket is the floor: a time before the origin is in the bucket
//! that starts at or before it.

use std::cmp::Ordering;
use std::ops::RangeInclusive;
use std::sync::Arc;

use crate::datetime::{self as dt, Interval, USECS_PER_DAY};
use crate::error::{Error, Result};
use crate::ext::{
    Accumulator, Aggregate, Arg, ArgInfo, CallContext, GroupAccumulator, Registry, Returns,
    ScalarFunction, Signature, Volatility,
};
use crate::types::{DataType, Value};
use crate::vector::Vector;

/// Registers the functions and aggregates.
pub fn register(r: &mut Registry) -> Result<()> {
    r.add_function(&["time_bucket"], Arc::new(Bucket::TimeBucket))?;
    r.add_function(&["date_bin"], Arc::new(Bucket::DateBin))?;
    r.add_function(&["time_bucket_gapfill"], Arc::new(Gapfill))?;
    r.add_function(&["locf"], Arc::new(Filled(crate::gapfill::FillMode::Locf)))?;
    r.add_function(
        &["interpolate"],
        Arc::new(Filled(crate::gapfill::FillMode::Interpolate)),
    )?;
    r.add_aggregate(&["first"], Arc::new(FirstLast(Side::First)))?;
    r.add_aggregate(&["last"], Arc::new(FirstLast(Side::Last)))?;
    Ok(())
}

/// TimescaleDB's default origin for widths of days and time: Monday
/// 2000-01-03.
const MONDAY: i64 = 2 * USECS_PER_DAY;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bucket {
    TimeBucket,
    DateBin,
}

impl Bucket {
    fn name(self) -> &'static str {
        match self {
            Bucket::TimeBucket => "time_bucket",
            Bucket::DateBin => "date_bin",
        }
    }
}

fn no_such(name: &str, args: &[ArgInfo]) -> Error {
    let types: Vec<String> = args
        .iter()
        .map(|a| match a.ty {
            Some(t) if !a.text_literal => t.to_string(),
            Some(_) | None => "unknown".to_string(),
        })
        .collect();
    Error::undefined_function(format!(
        "function {name}({}) does not exist",
        types.join(", ")
    ))
}

impl ScalarFunction for Bucket {
    fn name(&self) -> &str {
        Bucket::name(*self)
    }

    fn arity(&self) -> RangeInclusive<usize> {
        match self {
            Bucket::TimeBucket => 2..=3,
            Bucket::DateBin => 3..=3,
        }
    }

    fn resolve(&self, args: &[ArgInfo]) -> Result<Signature> {
        use DataType::*;
        let ts = if args[1].text_literal {
            Some(Timestamp)
        } else {
            args[1].ty
        };
        // Integers: time_bucket's other form.
        if *self == Bucket::TimeBucket && ts.is_some_and(DataType::is_integer) {
            let int = |a: &ArgInfo| a.ty.is_none_or(DataType::is_integer) && !a.text_literal;
            if !args.iter().all(int) {
                return Err(no_such(self.name(), args));
            }
            let mut sig = vec![Arg::Untyped(BigInt), Arg::Keep];
            if args.len() == 3 {
                sig.push(Arg::Untyped(BigInt));
            }
            return Ok(Signature::new(sig, Returns::Type(ts)));
        }
        let ts = ts.unwrap_or(TimestampTz);
        let ok = match self {
            Bucket::TimeBucket => matches!(ts, Timestamp | TimestampTz | Date),
            Bucket::DateBin => matches!(ts, Timestamp | TimestampTz),
        };
        let width_ok = args[0].text_literal || args[0].ty.is_none_or(|t| t == Interval);
        if !ok || !width_ok {
            return Err(no_such(self.name(), args));
        }
        let mut sig = vec![Arg::Untyped(Interval), Arg::Untyped(ts)];
        if let Some(third) = args.get(2) {
            // An interval: an offset; else an origin of the time's type.
            if third.ty == Some(Interval) && !third.text_literal {
                if *self == Bucket::DateBin {
                    return Err(no_such(self.name(), args));
                }
                sig.push(Arg::Keep);
            } else {
                sig.push(Arg::Untyped(ts));
            }
        }
        Ok(Signature::new(sig, Returns::Type(Some(ts))))
    }

    fn volatility(&self) -> Volatility {
        Volatility::Immutable
    }

    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        bucket_of(*self, args)
    }
}

/// `time_bucket` / `date_bin` of these argument values.
pub(crate) fn bucket_of(f: Bucket, args: &[Value]) -> Result<Value> {
    {
        let width = &args[0];
        match (&args[1], args.get(2)) {
            (Value::Int(_), _) => {
                let w = int_of(width)?;
                let t = int_of(&args[1])?;
                let offset = args.get(2).map(int_of).transpose()?.unwrap_or(0);
                if w <= 0 {
                    return Err(Error::invalid_parameter(
                        "the bucket width must be greater than zero",
                    ));
                }
                let b = i128::from(t - offset).div_euclid(i128::from(w)) * i128::from(w)
                    + i128::from(offset);
                i64::try_from(b)
                    .map(Value::Int)
                    .map_err(|_| Error::out_of_range("bucket out of range"))
            }
            (v, third) => {
                let Value::Interval(w) = width else {
                    return Err(Error::internal("a bucket's width not an interval"));
                };
                let (t, kind) = match v {
                    Value::Timestamp(t) => (*t, Kind::Timestamp),
                    Value::TimestampTz(t) => (*t, Kind::TimestampTz),
                    Value::Date(d) => (dt::date_to_ts(*d), Kind::Date),
                    v => {
                        return Err(Error::undefined_function(format!(
                            "function {}(interval, {}) does not exist",
                            f.name(),
                            crate::types::type_name(v)
                        )));
                    }
                };
                let (origin, offset) = match third {
                    None => (None, None),
                    Some(Value::Interval(o)) => (None, Some(*o)),
                    Some(Value::Timestamp(o) | Value::TimestampTz(o)) => (Some(*o), None),
                    Some(Value::Date(d)) => (Some(dt::date_to_ts(*d)), None),
                    Some(v) => {
                        return Err(Error::undefined_function(format!(
                            "an origin of type {} for {}",
                            crate::types::type_name(v),
                            f.name()
                        )));
                    }
                };
                let b = bucket(f, *w, t, origin, offset)?;
                Ok(match kind {
                    Kind::Timestamp => Value::Timestamp(b),
                    Kind::TimestampTz => Value::TimestampTz(b),
                    Kind::Date => Value::Date(dt::ts_to_date(b)),
                })
            }
        }
    }
}

/// `time_bucket_gapfill(width, ts [, start, finish])` (§M17 TS2): a
/// row's bucket, as `time_bucket(width, ts)`; in a query's `GROUP BY` the
/// binder fills the buckets no row fell in ([`crate::gapfill`]), from
/// `start` (or the `WHERE`'s lower bound on `ts`) to `finish` (or its
/// upper bound).
struct Gapfill;

impl ScalarFunction for Gapfill {
    fn name(&self) -> &str {
        "time_bucket_gapfill"
    }

    fn arity(&self) -> RangeInclusive<usize> {
        2..=4
    }

    fn resolve(&self, args: &[ArgInfo]) -> Result<Signature> {
        if args.len() == 3 {
            return Err(Error::undefined_function(
                "time_bucket_gapfill takes its range's start and finish both, or neither",
            ));
        }
        let mut sig = Bucket::TimeBucket.resolve(&args[..2])?;
        let ts = sig.args[1];
        for _ in 2..args.len() {
            sig.args.push(match ts {
                Arg::Untyped(t) => Arg::Untyped(t),
                _ => Arg::Keep,
            });
        }
        Ok(sig)
    }

    fn strict(&self) -> bool {
        false
    }

    fn volatility(&self) -> Volatility {
        Volatility::Immutable
    }

    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        if args[..2].iter().any(Value::is_null) {
            return Ok(Value::Null);
        }
        bucket_of(Bucket::TimeBucket, &args[..2])
    }
}

/// `locf(x)` / `interpolate(x)` (§M17 TS2): in the select list of a query
/// grouped by `time_bucket_gapfill`, `x` with the filled buckets' values
/// carried forward / interpolated; the binder makes each a column of the
/// gap filling ([`crate::gapfill`]), so a call left is one outside such a
/// query.
struct Filled(crate::gapfill::FillMode);

impl ScalarFunction for Filled {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn arity(&self) -> RangeInclusive<usize> {
        1..=1
    }

    fn resolve(&self, args: &[ArgInfo]) -> Result<Signature> {
        let t = if args[0].text_literal {
            Some(DataType::Text)
        } else {
            args[0].ty
        };
        if self.0 == crate::gapfill::FillMode::Interpolate
            && t.is_some_and(|t| {
                !matches!(
                    t,
                    DataType::SmallInt
                        | DataType::Integer
                        | DataType::BigInt
                        | DataType::Real
                        | DataType::Float
                        | DataType::Numeric
                )
            })
        {
            return Err(Error::undefined_function(format!(
                "function interpolate({}) does not exist: it interpolates numbers",
                t.map(|t| t.to_string()).unwrap_or_default()
            )));
        }
        Ok(Signature::new(vec![Arg::Keep], Returns::Type(t)))
    }

    fn strict(&self) -> bool {
        false
    }

    fn volatility(&self) -> Volatility {
        Volatility::Immutable
    }

    fn call(&self, _: &CallContext<'_>, _: &[Value]) -> Result<Value> {
        Err(Error::feature(format!(
            "{} is allowed only in the select list of a query grouped by time_bucket_gapfill",
            self.0.name()
        )))
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Timestamp,
    TimestampTz,
    Date,
}

fn int_of(v: &Value) -> Result<i64> {
    match v {
        Value::Int(i) => Ok(*i),
        v => Err(Error::type_mismatch(format!(
            "an integer bucket of {}",
            crate::types::type_name(v)
        ))),
    }
}

/// The start of `t`'s bucket of `width` (microseconds since 2000-01-01).
pub(crate) fn bucket(
    f: Bucket,
    width: Interval,
    t: i64,
    origin: Option<i64>,
    offset: Option<Interval>,
) -> Result<i64> {
    let months = width.months != 0;
    if months && (width.days != 0 || width.micros != 0) {
        return Err(Error::feature(
            "a bucket's width of months cannot have days or time as well",
        ));
    }
    if months && f == Bucket::DateBin {
        return Err(Error::feature(
            "timestamps cannot be binned into intervals containing months or years",
        ));
    }
    // An offset moves the time back, buckets it, and moves it on.
    let (t, back) = match offset {
        Some(o) => (dt::ts_add(t, o.checked_neg()?)?, Some(o)),
        None => (t, None),
    };
    let b = if months {
        if width.months < 0 {
            return Err(Error::invalid_parameter(
                "the bucket width must be greater than zero",
            ));
        }
        let origin = origin.unwrap_or(0);
        let n = i64::from(width.months);
        let (ty, tm) = month_of(t);
        let (oy, om) = month_of(origin);
        let mut d = (ty * 12 + tm) - (oy * 12 + om);
        // Whole months from the origin to the time, floored.
        if add_months(origin, d)? > t {
            d -= 1;
        }
        add_months(origin, d.div_euclid(n) * n)?
    } else {
        let w = i128::from(width.days) * i128::from(USECS_PER_DAY) + i128::from(width.micros);
        if w <= 0 {
            return Err(Error::invalid_parameter(match f {
                Bucket::DateBin => "stride must be greater than zero",
                Bucket::TimeBucket => "the bucket width must be greater than zero",
            }));
        }
        let origin = i128::from(origin.unwrap_or(MONDAY));
        let b = (i128::from(t) - origin).div_euclid(w) * w + origin;
        i64::try_from(b).map_err(|_| Error::datetime_overflow("timestamp out of range"))?
    };
    match back {
        Some(o) => dt::ts_add(b, o),
        None => Ok(b),
    }
}

/// A timestamp's year and month (1–12).
fn month_of(t: i64) -> (i64, i64) {
    let f = dt::fields(t);
    (f.year, i64::from(f.month))
}

fn add_months(t: i64, months: i64) -> Result<i64> {
    let months =
        i32::try_from(months).map_err(|_| Error::datetime_overflow("timestamp out of range"))?;
    dt::ts_add(
        t,
        Interval {
            months,
            days: 0,
            micros: 0,
        },
    )
}

// ------------------------------------------------------------ first, last

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    First,
    Last,
}

/// `first(value, time)` / `last(value, time)`.
struct FirstLast(Side);

impl Aggregate for FirstLast {
    fn name(&self) -> &str {
        match self.0 {
            Side::First => "first",
            Side::Last => "last",
        }
    }

    fn arity(&self) -> RangeInclusive<usize> {
        2..=2
    }

    // A NULL value is a value; a NULL time is left out by the state.
    fn keeps_nulls(&self) -> bool {
        true
    }

    fn infallible(&self) -> bool {
        true
    }

    fn resolve(&self, args: &[ArgInfo]) -> Result<Signature> {
        Ok(Signature::new(
            vec![Arg::Keep, Arg::Keep],
            Returns::Type(if args[0].text_literal {
                Some(DataType::Text)
            } else {
                args[0].ty
            }),
        ))
    }

    fn start(&self) -> Box<dyn Accumulator> {
        let mut g = Picks {
            side: self.0,
            groups: Vec::new(),
        };
        g.resize(1);
        Box::new(OnePick(g))
    }

    fn grouped(&self) -> Option<Box<dyn GroupAccumulator>> {
        Some(Box::new(Picks {
            side: self.0,
            groups: Vec::new(),
        }))
    }
}

/// Each group's pick so far: its time and value.
struct Picks {
    side: Side,
    groups: Vec<Option<(Value, Value)>>,
}

impl Picks {
    fn offer(&mut self, g: usize, time: Value, value: impl FnOnce() -> Value) -> Result<()> {
        if time.is_null() {
            return Ok(());
        }
        let better = match &self.groups[g] {
            None => true,
            Some((t, _)) => {
                let o = time.sql_cmp(t)?.unwrap_or(Ordering::Equal);
                match self.side {
                    Side::First => o == Ordering::Less,
                    Side::Last => o == Ordering::Greater,
                }
            }
        };
        if better {
            self.groups[g] = Some((time, value()));
        }
        Ok(())
    }
}

impl GroupAccumulator for Picks {
    fn resize(&mut self, groups: usize) {
        if groups > self.groups.len() {
            self.groups.resize(groups, None);
        }
    }

    fn update(&mut self, rows: &[u32], groups: &[u32], args: &[&Vector]) -> Result<()> {
        for (&r, &g) in rows.iter().zip(groups) {
            let r = r as usize;
            if args[1].is_null(r) {
                continue;
            }
            self.offer(g as usize, args[1].value(r), || args[0].value(r))?;
        }
        Ok(())
    }

    fn combinable(&self) -> bool {
        true
    }

    fn partial(&mut self, group: usize) -> Result<Value> {
        Ok(match self.groups[group].take() {
            None => Value::Null,
            Some((t, v)) => Value::Record(Arc::from(vec![t, v])),
        })
    }

    fn combine(&mut self, group: usize, partial: Value) -> Result<()> {
        if let Value::Record(r) = partial
            && let [t, v] = &r[..]
        {
            let v = v.clone();
            self.offer(group, t.clone(), || v)?;
        }
        Ok(())
    }

    fn finish(&mut self, group: usize) -> Result<Value> {
        Ok(self.groups[group]
            .as_ref()
            .map_or(Value::Null, |(_, v)| v.clone()))
    }

    fn finish_keeps_state(&self) -> bool {
        true
    }
}

struct OnePick(Picks);

impl Accumulator for OnePick {
    fn add(&mut self, args: &[Value]) -> Result<()> {
        let v = args[0].clone();
        self.0.offer(0, args[1].clone(), || v)
    }

    fn finish(&mut self) -> Result<Value> {
        GroupAccumulator::finish(&mut self.0, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> i64 {
        dt::parse_timestamp(s, false).unwrap()
    }

    fn iv(s: &str) -> Interval {
        dt::parse_interval(s).unwrap()
    }

    fn tb(w: &str, t: &str) -> String {
        dt::format_timestamp(
            bucket(Bucket::TimeBucket, iv(w), ts(t), None, None).unwrap(),
            false,
        )
    }

    #[test]
    fn buckets_floor_from_the_origin() {
        assert_eq!(
            tb("5 minutes", "2026-12-11 10:07:59"),
            "2026-12-11 10:05:00"
        );
        assert_eq!(
            tb("1 hour", "2026-12-11 10:59:59.999999"),
            "2026-12-11 10:00:00"
        );
        // Weeks start on Mondays (2026-12-07 is one).
        assert_eq!(tb("7 days", "2026-12-11 10:00:00"), "2026-12-07 00:00:00");
        // Before the origin: still the floor.
        assert_eq!(tb("1 day", "1999-12-31 23:00:00"), "1999-12-31 00:00:00");
        assert_eq!(tb("7 days", "1999-12-29 00:00:00"), "1999-12-27 00:00:00");
        // Months, by the calendar.
        assert_eq!(tb("1 month", "2026-12-31 23:59:59"), "2026-12-01 00:00:00");
        assert_eq!(tb("3 months", "2026-11-15 00:00:00"), "2026-10-01 00:00:00");
        assert_eq!(tb("1 year", "2026-06-01 00:00:00"), "2026-01-01 00:00:00");
        assert_eq!(tb("1 month", "1999-12-15 00:00:00"), "1999-12-01 00:00:00");
        assert_eq!(tb("1 month", "1999-12-01 00:00:00"), "1999-12-01 00:00:00");
    }

    #[test]
    fn origins_and_offsets() {
        let b = bucket(
            Bucket::TimeBucket,
            iv("1 hour"),
            ts("2026-12-11 10:20:00"),
            Some(ts("2026-01-01 00:30:00")),
            None,
        )
        .unwrap();
        assert_eq!(dt::format_timestamp(b, false), "2026-12-11 09:30:00");
        let b = bucket(
            Bucket::TimeBucket,
            iv("1 day"),
            ts("2026-12-11 01:00:00"),
            None,
            Some(iv("2 hours")),
        )
        .unwrap();
        assert_eq!(dt::format_timestamp(b, false), "2026-12-10 02:00:00");
        let b = bucket(
            Bucket::TimeBucket,
            iv("1 month"),
            ts("2026-12-01 10:00:00"),
            Some(ts("2026-01-15 00:00:00")),
            None,
        )
        .unwrap();
        assert_eq!(dt::format_timestamp(b, false), "2026-11-15 00:00:00");
    }

    #[test]
    fn widths_refused() {
        assert!(bucket(Bucket::TimeBucket, iv("1 month 1 day"), 0, None, None).is_err());
        assert!(bucket(Bucket::DateBin, iv("1 month"), 0, Some(0), None).is_err());
        assert!(bucket(Bucket::TimeBucket, iv("0 seconds"), 0, None, None).is_err());
        assert!(bucket(Bucket::TimeBucket, iv("-1 hour"), 0, None, None).is_err());
    }

    /// Against a brute force: the latest bucket start at or before `t`.
    #[test]
    fn as_a_walk_from_the_origin_finds() {
        let mut seed = 7u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as i64
        };
        for _ in 0..2000 {
            let w = Interval {
                months: 0,
                days: (next() % 3) as i32,
                micros: next() % (5 * USECS_PER_DAY),
            };
            if w.days == 0 && w.micros <= 0 {
                continue;
            }
            let span = i64::from(w.days) * USECS_PER_DAY + w.micros;
            let origin = next() % (400 * USECS_PER_DAY) - 200 * USECS_PER_DAY;
            let t = next() % (400 * USECS_PER_DAY) - 200 * USECS_PER_DAY;
            let b = bucket(Bucket::TimeBucket, w, t, Some(origin), None).unwrap();
            assert!(b <= t && t < b + span, "{t} in [{b}, +{span})");
            assert_eq!((b - origin).rem_euclid(span), 0);
        }
    }
}
