// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Range types (PLAN.md §M30 A6), as PostgreSQL's documentation describes
//! them: `int4range`, `int8range`, `numrange`, `daterange`, `tsrange`,
//! `tstzrange`.
//!
//! A range's canonical bytes are its key: `00` the empty range, else `01`,
//! the lower bound and the upper one —
//!
//! ```text
//! lower:  00 none      01 key 00 inclusive   01 key 01 exclusive
//! upper:  02 none      01 key 00 exclusive   01 key 01 inclusive
//! ```
//!
//! — `key` being the element's own (self-delimiting) key.  Their bytewise
//! order is the ranges': the empty one, then by lower bound, then by upper.
//! So comparing, hashing and indexing need nothing more, and the operators
//! compare bounds without decoding them.  Ranges of whole numbers and days
//! are kept as `[a,b)`.

use std::cmp::Ordering;
use std::ops::RangeInclusive;
use std::sync::Arc;

use crate::encoding::{decode_key_value, encode_key_value};
use crate::error::{Error, Result};
use crate::ext::{
    Arg, ArgInfo, Arithmetic, CallContext, CanonicalBytes, Equality, Hashing, KeyEncoding,
    Registry, Returns, ScalarFunction, Signature, TotalOrder, Type, TypeRef, Volatility,
};
use crate::types::{DataType, Value};

/// The range types and their elements'.
const RANGES: &[(&str, DataType)] = &[
    ("int4range", DataType::Integer),
    ("int8range", DataType::BigInt),
    ("numrange", DataType::Numeric),
    ("daterange", DataType::Date),
    ("tsrange", DataType::Timestamp),
    ("tstzrange", DataType::TimestampTz),
];

/// The element type of the range type `t`; `None`: not one.
pub fn element(t: DataType) -> Option<DataType> {
    let DataType::Ext(t) = t else { return None };
    (RANGES.iter().find(|r| r.0 == t.name())).map(|r| r.1)
}

/// A bound with a value: it, and whether the range holds it.
pub type Bound = Option<(Value, bool)>;

/// The range of type `t` from `lower` to `upper` (`None`: unbounded there).
pub fn make(t: TypeRef, lower: Bound, upper: Bound) -> Result<Value> {
    let elem = element(DataType::Ext(t)).ok_or_else(|| Error::internal("not a range type"))?;
    let (mut lower, mut upper) = (lower, upper);
    if let (Some((a, a_in)), Some((b, b_in))) = (&lower, &upper) {
        match key(a).cmp(&key(b)) {
            Ordering::Greater => {
                return Err(Error::data_exception(
                    "range lower bound must be less than or equal to range upper bound",
                ));
            }
            Ordering::Equal if !(*a_in && *b_in) => return Ok(empty(t)),
            _ => {}
        }
    }
    // Whole numbers and days: `[a,b)`.
    if matches!(elem, DataType::Integer | DataType::BigInt | DataType::Date) {
        if let Some((v, inc @ false)) = &mut lower {
            (*v, *inc) = (next(v, elem)?, true);
        }
        if let Some((v, inc @ true)) = &mut upper {
            (*v, *inc) = (next(v, elem)?, false);
        }
        if let (Some((a, _)), Some((b, _))) = (&lower, &upper)
            && key(a) == key(b)
        {
            return Ok(empty(t));
        }
    }
    let side = |b: &Bound, lower| {
        b.as_ref().map(|(v, inc)| End {
            key: key(v),
            inclusive: *inc,
            lower,
        })
    };
    let (lower, upper) = (side(&lower, true), side(&upper, false));
    Ok(join(
        t,
        lower.as_ref().map(End::cut),
        upper.as_ref().map(End::cut),
    ))
}

/// A range's bounds; `None`: the empty range.
pub fn bounds(v: &Value) -> Result<Option<(Bound, Bound)>> {
    let Some((lower, upper)) = cuts(v)? else {
        return Ok(None);
    };
    let bound = |c: Option<Cut<'_>>| {
        c.map(|c| Ok::<_, Error>((decode_key_value(c.key)?.0, c.inclusive)))
            .transpose()
    };
    Ok(Some((bound(lower)?, bound(upper)?)))
}

/// The empty range of type `t`.
pub fn empty(t: TypeRef) -> Value {
    Value::ext(t, vec![0x00])
}

/// The whole number or day after `v`.
fn next(v: &Value, elem: DataType) -> Result<Value> {
    match v {
        Value::Int(i) => i
            .checked_add(1)
            .filter(|i| elem != DataType::Integer || *i <= i64::from(i32::MAX))
            .map(Value::Int)
            .ok_or_else(|| Error::out_of_range(format!("{elem} out of range"))),
        Value::Date(d) => d
            .checked_add(1)
            .map(Value::Date)
            .ok_or_else(|| Error::datetime_overflow("date out of range")),
        _ => Err(Error::internal("a range of no whole steps")),
    }
}

fn key(v: &Value) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    encode_key_value(&mut out, v);
    out
}

/// A bound being made.
struct End {
    key: Vec<u8>,
    inclusive: bool,
    lower: bool,
}

impl End {
    fn cut(&self) -> Cut<'_> {
        Cut {
            key: &self.key,
            inclusive: self.inclusive,
            lower: self.lower,
        }
    }
}

/// A bound with a value, as it lies in a range's bytes.
#[derive(Clone, Copy)]
struct Cut<'a> {
    key: &'a [u8],
    inclusive: bool,
    lower: bool,
}

impl<'a> Cut<'a> {
    /// Its place on the line: at its value, just before it (an upper bound
    /// without it) or just after (a lower one without it).
    fn place(self) -> (&'a [u8], i8) {
        let off = match (self.inclusive, self.lower) {
            (true, _) => 0,
            (false, true) => 1,
            (false, false) => -1,
        };
        (self.key, off)
    }

    /// The other side's bound that begins or ends where this one does.
    fn other_side(self) -> Cut<'a> {
        Cut {
            key: self.key,
            inclusive: !self.inclusive,
            lower: !self.lower,
        }
    }
}

type Ends<'a> = (Option<Cut<'a>>, Option<Cut<'a>>);

/// How two lower bounds lie (none: before every other).
fn by_lower(a: Option<Cut<'_>>, b: Option<Cut<'_>>) -> Ordering {
    a.map(Cut::place).cmp(&b.map(Cut::place))
}

/// How two upper bounds lie (none: after every other).
fn by_upper(a: Option<Cut<'_>>, b: Option<Cut<'_>>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => a.place().cmp(&b.place()),
        (a, b) => a.is_none().cmp(&b.is_none()),
    }
}

/// Whether a range ending at `upper` ends before one beginning at `lower`.
fn ends_before(upper: Option<Cut<'_>>, lower: Option<Cut<'_>>) -> bool {
    matches!((upper, lower), (Some(u), Some(l)) if u.place() < l.place())
}

/// Whether nothing lies between `upper` and `lower`, nor in both.
fn meet(upper: Option<Cut<'_>>, lower: Option<Cut<'_>>) -> bool {
    matches!((upper, lower), (Some(u), Some(l)) if u.key == l.key && u.inclusive != l.inclusive)
}

/// The length of the element's key at the start of `b`.
fn key_len(b: &[u8]) -> Result<usize> {
    let len = match b.first() {
        Some(0x02 | 0x07 | 0x08) => 9,
        Some(0x06) => 5,
        _ => decode_key_value(b)?.1,
    };
    (len <= b.len()).then_some(len).ok_or_else(malformed)
}

fn malformed() -> Error {
    Error::internal("malformed range")
}

/// The bounds in the bytes at the start of `b`, and how many they take;
/// `None` for the bounds: the empty range.
fn read(b: &[u8]) -> Result<(Option<Ends<'_>>, usize)> {
    match b.first() {
        Some(0x00) => return Ok((None, 1)),
        Some(0x01) => {}
        _ => return Err(malformed()),
    }
    let mut at = 1;
    let mut side = |lower: bool| -> Result<Option<Cut<'_>>> {
        let tag = *b.get(at).ok_or_else(malformed)?;
        at += 1;
        if tag != 0x01 {
            return Ok(None);
        }
        let end = at + key_len(&b[at..])?;
        let flag = *b.get(end).ok_or_else(malformed)?;
        let key = &b[at..end];
        at = end + 1;
        Ok(Some(Cut {
            key,
            inclusive: (flag == 0x00) == lower,
            lower,
        }))
    };
    let ends = (side(true)?, side(false)?);
    Ok((Some(ends), at))
}

fn cuts(v: &Value) -> Result<Option<Ends<'_>>> {
    Ok(read(v.ext_bytes().ok_or_else(malformed)?)?.0)
}

/// The range between two bounds that do not cross.
fn join(t: TypeRef, lower: Option<Cut<'_>>, upper: Option<Cut<'_>>) -> Value {
    let mut out = Vec::with_capacity(24);
    out.push(0x01);
    match lower {
        None => out.push(0x00),
        Some(c) => {
            out.push(0x01);
            out.extend_from_slice(c.key);
            out.push(u8::from(!c.inclusive));
        }
    }
    match upper {
        None => out.push(0x02),
        Some(c) => {
            out.push(0x01);
            out.extend_from_slice(c.key);
            out.push(u8::from(c.inclusive));
        }
    }
    Value::ext(t, out)
}

fn type_of(v: &Value) -> Result<TypeRef> {
    match v {
        Value::Ext(t, _) => Ok(*t),
        _ => Err(malformed()),
    }
}

// ----------------------------------------------------------- the type

struct RangeType(&'static str, DataType);

/// A bound's text, and what ended it.
fn bound_text(chars: &mut std::str::Chars<'_>) -> Option<(Option<String>, char)> {
    let (mut s, mut given, mut quoted) = (String::new(), false, false);
    loop {
        match chars.next()? {
            '\\' => s.push(chars.next()?),
            '"' if quoted && chars.clone().next() == Some('"') => {
                chars.next();
                s.push('"');
            }
            '"' => quoted = !quoted,
            c @ (',' | ')' | ']') if !quoted => return Some((given.then_some(s), c)),
            '(' | '[' if !quoted => return None,
            c => s.push(c),
        }
        given = true;
    }
}

/// A bound as a range's text writes it: quoted where it must be.
fn quote(s: &str) -> String {
    let plain = !s.is_empty()
        && !s
            .chars()
            .any(|c| c.is_whitespace() || "\"\\()[],".contains(c));
    if plain {
        return s.to_string();
    }
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\"\""))
}

/// A range literal's parts: each bound's text and whether it is held.
type Written = (Option<(String, bool)>, Option<(String, bool)>);

/// A range literal, taken apart; `None`: the empty range.
fn parse(text: &str) -> Option<Option<Written>> {
    let s = text.trim();
    if s.eq_ignore_ascii_case("empty") {
        return Some(None);
    }
    let mut chars = s.chars();
    let lower_in = match chars.next()? {
        '[' => true,
        '(' => false,
        _ => return None,
    };
    let (lower, ',') = bound_text(&mut chars)? else {
        return None;
    };
    let (upper, end @ (')' | ']')) = bound_text(&mut chars)? else {
        return None;
    };
    if chars.next().is_some() {
        return None;
    }
    Some(Some((
        lower.map(|s| (s, lower_in)),
        upper.map(|s| (s, end == ']')),
    )))
}

impl RangeType {
    fn itself(&self) -> TypeRef {
        TypeRef::named(self.0).expect("the built-in module registers it")
    }
}

impl Type for RangeType {
    fn name(&self) -> &str {
        self.0
    }
    fn category(&self) -> &str {
        "range"
    }
    fn input(&self, text: &str) -> Result<Value> {
        let t = self.itself();
        let parts = parse(text)
            .ok_or_else(|| Error::invalid_text(format!("malformed range literal: \"{text}\"")))?;
        let Some((lower, upper)) = parts else {
            return Ok(empty(t));
        };
        let bound = |b: Option<(String, bool)>| -> Result<Bound> {
            b.map(|(s, inc)| Ok((Value::Text(s).cast(self.1)?, inc)))
                .transpose()
        };
        make(t, bound(lower)?, bound(upper)?)
    }
    fn output(&self, v: &Value) -> String {
        match bounds(v) {
            Ok(None) => "empty".into(),
            Ok(Some((lower, upper))) => {
                let text = |b: &Bound| b.as_ref().map_or(String::new(), |b| quote(&b.0.render()));
                let held = |b: &Bound| b.as_ref().is_some_and(|b| b.1);
                format!(
                    "{}{},{}{}",
                    if held(&lower) { '[' } else { '(' },
                    text(&lower),
                    text(&upper),
                    if held(&upper) { ']' } else { ')' },
                )
            }
            Err(_) => "?".into(),
        }
    }
    fn equality(&self) -> Option<&dyn Equality> {
        Some(&CanonicalBytes)
    }
    fn hashing(&self) -> Option<&dyn Hashing> {
        Some(&CanonicalBytes)
    }
    fn ordering(&self) -> Option<&dyn TotalOrder> {
        Some(&Bytewise)
    }
    fn key_encoding(&self) -> Option<&dyn KeyEncoding> {
        Some(self)
    }
    fn arithmetic(&self) -> Option<&dyn Arithmetic> {
        Some(&Sets)
    }
    fn function(&self, name: &str) -> Option<Arc<dyn ScalarFunction>> {
        let f = match name {
            "lower" => F::Lower,
            "upper" => F::Upper,
            _ => return None,
        };
        Some(Arc::new(RangeFn(
            f,
            if f == F::Lower { "lower" } else { "upper" },
        )))
    }
    fn travels_as_text(&self) -> bool {
        true
    }
    fn wire_output(&self, v: &Value) -> Option<Vec<u8>> {
        Some(self.output(v).into_bytes())
    }
    fn wire_input(&self, b: &[u8]) -> Option<Result<Value>> {
        Some(match std::str::from_utf8(b) {
            Ok(s) => self.input(s),
            Err(_) => Err(Error::invalid_text(format!(
                "invalid input syntax for type {}: not UTF-8",
                self.0
            ))),
        })
    }
    fn examples(&self) -> Vec<Value> {
        let t = self.itself();
        let v = |i: i64| match self.1 {
            DataType::Date => Value::Date(i as i32),
            DataType::Timestamp => Value::Timestamp(i),
            DataType::TimestampTz => Value::TimestampTz(i),
            DataType::Numeric => Value::Numeric(crate::decimal::Decimal::from_i64(i)),
            _ => Value::Int(i),
        };
        let mut out = vec![empty(t)];
        let sides = [None, Some((-3, true)), Some((-3, false)), Some((0, true))];
        for lower in sides {
            for upper in [None, Some((0, true)), Some((0, false)), Some((700, true))] {
                let side = |s: Option<(i64, bool)>| s.map(|(i, inc)| (v(i), inc));
                out.extend(make(t, side(lower), side(upper)));
            }
        }
        out
    }
}

struct Bytewise;

impl TotalOrder for Bytewise {
    fn compare(&self, a: &Value, b: &Value) -> Result<Ordering> {
        Ok(a.ext_bytes().cmp(&b.ext_bytes()))
    }
}

/// The bytes as they are: self-delimiting, and in the ranges' order.
impl KeyEncoding for RangeType {
    fn encode(&self, v: &Value, out: &mut Vec<u8>) {
        out.extend_from_slice(v.ext_bytes().unwrap_or_default());
    }
    fn decode(&self, b: &[u8]) -> Result<(Value, usize)> {
        let used = read(b)?.1;
        Ok((Value::ext(self.itself(), b[..used].to_vec()), used))
    }
}

/// `+` the union, `*` what both hold, `-` what the second does not hold.
struct Sets;

impl Arithmetic for Sets {
    fn operators(&self) -> &[&str] {
        &["+", "-", "*"]
    }

    fn apply(&self, op: &str, a: &Value, b: &Value) -> Result<Value> {
        let t = type_of(a)?;
        let (x, y) = (cuts(a)?, cuts(b)?);
        let (Some(x), Some(y)) = (x, y) else {
            return Ok(match op {
                "*" => empty(t),
                "+" if x.is_none() => b.clone(),
                _ => a.clone(),
            });
        };
        let apart = ends_before(x.1, y.0) || ends_before(y.1, x.0);
        match op {
            "+" => {
                if apart && !meet(x.1, y.0) && !meet(y.1, x.0) {
                    return Err(Error::data_exception(
                        "result of range union would not be contiguous",
                    ));
                }
                Ok(around(t, x, y))
            }
            "*" if apart => Ok(empty(t)),
            "*" => Ok(join(
                t,
                if by_lower(x.0, y.0).is_lt() { y.0 } else { x.0 },
                if by_upper(x.1, y.1).is_lt() { x.1 } else { y.1 },
            )),
            _ if apart => Ok(a.clone()),
            _ => match (by_lower(x.0, y.0).is_lt(), by_upper(x.1, y.1).is_gt()) {
                (true, true) => Err(Error::data_exception(
                    "result of range difference would not be contiguous",
                )),
                (false, false) => Ok(empty(t)),
                (true, false) => Ok(join(t, x.0, y.0.map(Cut::other_side))),
                (false, true) => Ok(join(t, y.1.map(Cut::other_side), x.1)),
            },
        }
    }
}

/// The smallest range that holds both.
fn around(t: TypeRef, x: Ends<'_>, y: Ends<'_>) -> Value {
    join(
        t,
        if by_lower(x.0, y.0).is_lt() { x.0 } else { y.0 },
        if by_upper(x.1, y.1).is_lt() { y.1 } else { x.1 },
    )
}

// ------------------------------------------------- functions, operators

#[derive(Clone, Copy, PartialEq, Eq)]
enum F {
    Lower,
    Upper,
    IsEmpty,
    LowerInc,
    UpperInc,
    LowerInf,
    UpperInf,
    Merge,
    Contains,
    Within,
    Has,
    In,
    Overlaps,
    Before,
    After,
    NotRight,
    NotLeft,
    Adjacent,
}

struct RangeFn(F, &'static str);

impl ScalarFunction for RangeFn {
    fn name(&self) -> &str {
        self.1
    }

    fn arity(&self) -> RangeInclusive<usize> {
        use F::*;
        match self.0 {
            Lower | Upper | IsEmpty | LowerInc | UpperInc | LowerInf | UpperInf => 1..=1,
            _ => 2..=2,
        }
    }

    fn resolve(&self, args: &[ArgInfo]) -> Result<Signature> {
        let side = usize::from(self.0 == F::In);
        let known = |a: &ArgInfo| a.ty.filter(|t| element(*t).is_some());
        let named = |a: &ArgInfo| a.ty.map_or("unknown".to_string(), |t| t.to_string());
        let refused = || {
            let given: Vec<String> = args.iter().map(named).collect();
            Error::undefined_function(format!(
                "function {}({}) does not exist",
                self.1,
                given.join(", ")
            ))
        };
        // The range is the first argument known to be one.
        let range = known(&args[side])
            .or_else(|| args.iter().find_map(known))
            .ok_or_else(refused)?;
        let elem = element(range).expect("a range type");
        let returns = match self.0 {
            F::Lower | F::Upper => elem,
            F::Merge => range,
            _ => DataType::Bool,
        };
        let args = args.iter().enumerate().map(|(i, a)| {
            let want = match self.0 {
                F::Has if i == 1 => elem,
                F::In if i == 0 => elem,
                _ => range,
            };
            // (An integer of any width is looked for in either range.)
            let fits = a.text_literal
                || a.ty.is_none_or(|t| {
                    t == want || (want == elem && t.int_range().is_some() && elem.is_number())
                });
            if fits {
                Ok(Arg::Untyped(want))
            } else {
                Err(refused())
            }
        });
        Ok(Signature::new(
            args.collect::<Result<_>>()?,
            Returns::Type(Some(returns)),
        ))
    }

    fn volatility(&self) -> Volatility {
        Volatility::Immutable
    }

    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        self.of(args)
    }
}

impl RangeFn {
    fn of(&self, args: &[Value]) -> Result<Value> {
        let is = |b: bool| Ok(Value::Bool(b));
        let holds = |r: &Value, v: &Value| -> Result<bool> {
            let Some((lower, upper)) = cuts(r)? else {
                return Ok(false);
            };
            let v = match (v, element(DataType::Ext(type_of(r)?))) {
                (Value::Int(i), Some(DataType::Numeric)) => {
                    key(&Value::Numeric(crate::decimal::Decimal::from_i64(*i)))
                }
                _ => key(v),
            };
            let at = (v.as_slice(), 0);
            Ok(lower.is_none_or(|c| c.place() <= at) && upper.is_none_or(|c| c.place() >= at))
        };
        match self.0 {
            F::Has => return is(holds(&args[0], &args[1])?),
            F::In => return is(holds(&args[1], &args[0])?),
            _ => {}
        }
        let a = cuts(&args[0])?;
        if args.len() == 1 {
            let Some((lower, upper)) = a else {
                return Ok(match self.0 {
                    F::Lower | F::Upper => Value::Null,
                    f => Value::Bool(f == F::IsEmpty),
                });
            };
            let value = |c: Option<Cut<'_>>| match c {
                Some(c) => Ok(decode_key_value(c.key)?.0),
                None => Ok(Value::Null),
            };
            return match self.0 {
                F::Lower => value(lower),
                F::Upper => value(upper),
                F::LowerInc => is(lower.is_some_and(|c| c.inclusive)),
                F::UpperInc => is(upper.is_some_and(|c| c.inclusive)),
                F::LowerInf => is(lower.is_none()),
                F::UpperInf => is(upper.is_none()),
                _ => is(false),
            };
        }
        let b = cuts(&args[1])?;
        let (Some(x), Some(y)) = (a, b) else {
            return match self.0 {
                F::Contains => is(b.is_none()),
                F::Within => is(a.is_none()),
                F::Merge => Ok(args[usize::from(a.is_none())].clone()),
                _ => is(false),
            };
        };
        let within =
            |x: Ends<'_>, y: Ends<'_>| by_lower(x.0, y.0).is_ge() && by_upper(x.1, y.1).is_le();
        match self.0 {
            F::Contains => is(within(y, x)),
            F::Within => is(within(x, y)),
            F::Overlaps => is(!ends_before(x.1, y.0) && !ends_before(y.1, x.0)),
            F::Before => is(ends_before(x.1, y.0)),
            F::After => is(ends_before(y.1, x.0)),
            F::NotRight => is(by_upper(x.1, y.1).is_le()),
            F::NotLeft => is(by_lower(x.0, y.0).is_ge()),
            F::Adjacent => is(meet(x.1, y.0) || meet(y.1, x.0)),
            F::Merge => Ok(around(type_of(&args[0])?, x, y)),
            _ => Err(Error::internal("a range function of one argument")),
        }
    }
}

/// `int4range(lower, upper [, bounds])` and the others.
struct Construct(&'static str, DataType);

impl ScalarFunction for Construct {
    fn name(&self) -> &str {
        self.0
    }

    fn arity(&self) -> RangeInclusive<usize> {
        2..=3
    }

    fn resolve(&self, args: &[ArgInfo]) -> Result<Signature> {
        let mut want = vec![Arg::Convert(self.1); 2];
        if args.len() == 3 {
            want.push(Arg::Convert(DataType::Text));
        }
        let t = TypeRef::named(self.0).ok_or_else(|| Error::internal("no such range type"))?;
        Ok(Signature::new(want, Returns::Type(Some(DataType::Ext(t)))))
    }

    /// (`NULL`: unbounded.)
    fn strict(&self) -> bool {
        false
    }

    fn volatility(&self) -> Volatility {
        Volatility::Immutable
    }

    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        let (lower_in, upper_in) = match args.get(2) {
            None => (true, false),
            Some(Value::Text(s)) => match s.as_str() {
                "[)" => (true, false),
                "[]" => (true, true),
                "()" => (false, false),
                "(]" => (false, true),
                _ => {
                    return Err(Error::syntax("invalid range bound flags")
                        .with_hint("Valid values are \"[]\", \"[)\", \"(]\", and \"()\"."));
                }
            },
            _ => {
                return Err(Error::data_exception(
                    "range constructor flags argument must not be null",
                ));
            }
        };
        let side = |v: &Value, inc| (!v.is_null()).then(|| (v.clone(), inc));
        let t = TypeRef::named(self.0).ok_or_else(malformed)?;
        make(t, side(&args[0], lower_in), side(&args[1], upper_in))
    }
}

/// Registers the types, their functions and operators.
pub(crate) fn register(r: &mut Registry) -> Result<()> {
    let ranges: Vec<DataType> = RANGES
        .iter()
        .map(|(name, elem)| {
            r.add_type(Arc::new(RangeType(name, *elem)))?;
            r.add_function(&[name], Arc::new(Construct(name, *elem)))?;
            r.type_named(name)
                .ok_or_else(|| Error::internal("a range type not registered"))
        })
        .collect::<Result<_>>()?;
    for (f, name) in [
        (F::IsEmpty, "isempty"),
        (F::LowerInc, "lower_inc"),
        (F::UpperInc, "upper_inc"),
        (F::LowerInf, "lower_inf"),
        (F::UpperInf, "upper_inf"),
        (F::Merge, "range_merge"),
    ] {
        r.add_function(&[name], Arc::new(RangeFn(f, name)))?;
    }
    for (f, op, name) in [
        (F::Contains, "@>", "range_contains"),
        (F::Within, "<@", "range_contained_by"),
        (F::Overlaps, "&&", "range_overlaps"),
        (F::Before, "<<", "range_before"),
        (F::After, ">>", "range_after"),
        (F::NotRight, "&<", "range_overleft"),
        (F::NotLeft, "&>", "range_overright"),
        (F::Adjacent, "-|-", "range_adjacent"),
    ] {
        let fun: Arc<dyn ScalarFunction> = Arc::new(RangeFn(f, name));
        r.add_function(&[name], fun.clone())?;
        for t in &ranges {
            r.add_operator(op, *t, *t, fun.clone())?;
        }
    }
    let has: Arc<dyn ScalarFunction> = Arc::new(RangeFn(F::Has, "range_contains_elem"));
    let within: Arc<dyn ScalarFunction> = Arc::new(RangeFn(F::In, "elem_contained_by_range"));
    r.add_function(&["range_contains_elem"], has.clone())?;
    r.add_function(&["elem_contained_by_range"], within.clone())?;
    for t in &ranges {
        let elem = element(*t).expect("a range type");
        let mut elems = vec![elem];
        if elem.is_number() {
            let whole = [DataType::SmallInt, DataType::Integer, DataType::BigInt];
            elems.extend(whole.into_iter().filter(|t| *t != elem));
        }
        for e in elems {
            r.add_operator("@>", *t, e, has.clone())?;
            r.add_operator("<@", e, *t, within.clone())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(t: &str, s: &str) -> Value {
        crate::ext::Registry::builtin();
        TypeRef::named(t).unwrap().imp().input(s).unwrap()
    }

    /// The operators against the sets they stand for, over every range of
    /// a few points: numbers with halves between them.
    #[test]
    fn ranges_are_the_sets_they_stand_for() {
        let mut all = vec![r("numrange", "empty")];
        for lower in ["(", "[0", "(0", "[1", "(1", "[2", "(2"] {
            for upper in [")", "0)", "0]", "1)", "1]", "2)", "2]"] {
                let t = TypeRef::named("numrange").unwrap();
                all.extend(t.imp().input(&format!("{lower},{upper}")));
            }
        }
        assert!(all.len() > 30);
        // -0.5, 0, 0.5, … 2.5: a range is which of them it holds.
        let points: Vec<Value> = (-1..=5)
            .map(|h| Value::Text(format!("{:.1}", f64::from(h) / 2.0)))
            .map(|v| v.cast(DataType::Numeric).unwrap())
            .collect();
        let call = |f: F, a: &Value, b: &Value| {
            let v = RangeFn(f, "f").of(&[a.clone(), b.clone()]).unwrap();
            v == Value::Bool(true)
        };
        let set = |v: &Value| -> u32 {
            (points.iter().enumerate())
                .map(|(i, p)| u32::from(call(F::Has, v, p)) << i)
                .sum()
        };
        // A set of points with none missing in the middle.
        let whole = |s: u32| s == 0 || (s >> s.trailing_zeros()).wrapping_add(1).is_power_of_two();
        for a in &all {
            for b in &all {
                let (x, y) = (set(a), set(b));
                assert_eq!(a == b, x == y, "{} = {}", a.render(), b.render());
                assert_eq!(call(F::Contains, a, b), x & y == y);
                assert_eq!(call(F::Within, a, b), x & y == x);
                assert_eq!(call(F::Overlaps, a, b), x & y != 0);
                let some = x != 0 && y != 0;
                let top = |s: u32| 31 - s.leading_zeros();
                assert_eq!(call(F::Before, a, b), some && top(x) < y.trailing_zeros());
                assert_eq!(call(F::After, a, b), some && top(y) < x.trailing_zeros());
                assert_eq!(call(F::NotRight, a, b), some && top(x) <= top(y));
                assert_eq!(
                    call(F::NotLeft, a, b),
                    some && x.trailing_zeros() >= y.trailing_zeros()
                );
                assert_eq!(call(F::Adjacent, a, b), some && x & y == 0 && whole(x | y));
                let both = Sets.apply("*", a, b).unwrap();
                assert_eq!(set(&both), x & y);
                for (op, want) in [("+", x | y), ("-", x & !y)] {
                    match Sets.apply(op, a, b) {
                        Ok(v) => assert_eq!(set(&v), want, "{} {op} {}", a.render(), b.render()),
                        Err(e) => {
                            assert_eq!(e.code, "22000");
                            assert!(!whole(want), "{} {op} {}", a.render(), b.render());
                        }
                    }
                }
            }
        }
    }
}
