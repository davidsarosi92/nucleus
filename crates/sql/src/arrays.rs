// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! PostgreSQL's array functions beside the grammar's own (PLAN.md §M30
//! A6): `array_prepend`, `array_cat`, `array_position(s)`,
//! `array_remove`, `array_replace`, `trim_array`, `array_reverse`,
//! `string_to_array`, as its documentation describes them.

use std::ops::RangeInclusive;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::ext::{
    Arg, ArgInfo, CallContext, Registry, Returns, ScalarFunction, Signature, Volatility,
};
use crate::types::{DataType, Value};

#[derive(Clone, Copy, PartialEq, Eq)]
enum F {
    Prepend,
    Cat,
    Position,
    Positions,
    Remove,
    Replace,
    Trim,
    Reverse,
    Split,
}

struct ArrayFn(F, &'static str);

/// Whether two elements are the same, a `NULL` one as another.
fn same(a: &Value, b: &Value) -> Result<bool> {
    if a.is_null() || b.is_null() {
        return Ok(a.is_null() && b.is_null());
    }
    let eq = crate::expr::binary(crate::ast::BinaryOp::Eq, a.clone(), b.clone())?;
    Ok(eq.truth()? == Some(true))
}

fn items(v: &Value) -> Result<&[Value]> {
    match v {
        Value::Array(items) => Ok(items),
        _ => Err(Error::internal("an array function of no array")),
    }
}

/// `string_to_array`: at each `by`; whole with an empty one, by characters
/// with a `NULL` one.
fn split(s: &str, by: &Value, null: &Value) -> Vec<Value> {
    let part = |p: &str| match null {
        Value::Text(n) if n == p => Value::Null,
        _ => Value::Text(p.to_string()),
    };
    if s.is_empty() {
        return Vec::new();
    }
    match by {
        Value::Text(d) if d.is_empty() => vec![part(s)],
        Value::Text(d) => s.split(d.as_str()).map(part).collect(),
        _ => s
            .chars()
            .map(|c| part(c.encode_utf8(&mut [0; 4])))
            .collect(),
    }
}

impl ScalarFunction for ArrayFn {
    fn name(&self) -> &str {
        self.1
    }

    fn arity(&self) -> RangeInclusive<usize> {
        match self.0 {
            F::Reverse => 1..=1,
            F::Prepend | F::Cat | F::Positions | F::Remove | F::Trim => 2..=2,
            F::Position | F::Split => 2..=3,
            F::Replace => 3..=3,
        }
    }

    fn resolve(&self, args: &[ArgInfo]) -> Result<Signature> {
        let returns = |t| Returns::Type(Some(t));
        if self.0 == F::Split {
            return Ok(Signature::new(
                vec![Arg::Untyped(DataType::Text); args.len()],
                returns(DataType::Array(&DataType::Text)),
            ));
        }
        let typed = |i: usize| args[i].ty.filter(|_| !args[i].text_literal);
        let refused = || {
            let given: Vec<String> = args
                .iter()
                .map(|a| a.ty.map_or("unknown".into(), |t| t.to_string()))
                .collect();
            Error::undefined_function(format!(
                "function {}({}) does not exist",
                self.1,
                given.join(", ")
            ))
        };
        // The array's type, or by its element's.
        let arrays: &[usize] = match self.0 {
            F::Prepend => &[1],
            F::Cat => &[0, 1],
            _ => &[0],
        };
        let by_element = || {
            (0..args.len())
                .filter(|i| !arrays.contains(i) && self.0 != F::Trim)
                .find_map(typed)
                .and_then(DataType::array_of)
        };
        let array = arrays
            .iter()
            .find_map(|i| typed(*i))
            .or_else(by_element)
            .ok_or_else(|| {
                Error::undefined_function(format!(
                    "could not determine the array type of {}()",
                    self.1
                ))
                .with_hint("Cast an argument.")
            })?;
        let elem = array.element().ok_or_else(refused)?;
        let mut want = Vec::with_capacity(args.len());
        for i in 0..args.len() {
            let t = match self.0 {
                _ if arrays.contains(&i) => array,
                F::Trim => DataType::Integer,
                F::Position if i == 2 => DataType::Integer,
                _ => elem,
            };
            // An element of another number type, or of char(n), is the
            // array's; an array is not converted.
            let fits = typed(i).is_none_or(|g| {
                g == t || (t != array && ((g.is_number() && t.is_number()) || g == DataType::Char))
            });
            if !fits {
                return Err(refused());
            }
            want.push(if typed(i).is_some_and(|g| g != t) {
                Arg::Convert(t)
            } else {
                Arg::Untyped(t)
            });
        }
        Ok(Signature::new(
            want,
            returns(match self.0 {
                F::Position => DataType::Integer,
                F::Positions => DataType::Array(&DataType::Integer),
                _ => array,
            }),
        ))
    }

    /// (A `NULL` element is one to look for.)
    fn strict(&self) -> bool {
        matches!(self.0, F::Trim | F::Reverse)
    }

    fn volatility(&self) -> Volatility {
        Volatility::Immutable
    }

    fn call(&self, _: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        let array = |v: Vec<Value>| Ok(Value::Array(v));
        match self.0 {
            F::Prepend => {
                let mut out = vec![args[0].clone()];
                if !args[1].is_null() {
                    out.extend_from_slice(items(&args[1])?);
                }
                return array(out);
            }
            F::Cat => {
                return match (&args[0], &args[1]) {
                    (Value::Null, b) => Ok(b.clone()),
                    (a, Value::Null) => Ok(a.clone()),
                    (a, b) => array([items(a)?, items(b)?].concat()),
                };
            }
            _ if args[0].is_null() => return Ok(Value::Null),
            F::Split => {
                let Value::Text(s) = &args[0] else {
                    return Err(Error::internal("string_to_array of no text"));
                };
                return array(split(s, &args[1], args.get(2).unwrap_or(&Value::Null)));
            }
            _ => {}
        }
        let all = items(&args[0])?;
        let at = |from: usize| -> Result<Vec<Value>> {
            let mut found = Vec::new();
            for (i, v) in all.iter().enumerate().skip(from) {
                if same(v, &args[1])? {
                    found.push(Value::Int(i as i64 + 1));
                    if self.0 == F::Position {
                        break;
                    }
                }
            }
            Ok(found)
        };
        match self.0 {
            F::Position => {
                let from = match args.get(2) {
                    None => 1,
                    Some(Value::Int(i)) => *i,
                    Some(_) => {
                        return Err(Error::null_value("initial position must not be null"));
                    }
                };
                let from = usize::try_from(from - 1).unwrap_or(0);
                Ok(at(from)?.pop().unwrap_or(Value::Null))
            }
            F::Positions => array(at(0)?),
            F::Remove | F::Replace => {
                let mut out = Vec::with_capacity(all.len());
                for v in all {
                    if !same(v, &args[1])? {
                        out.push(v.clone());
                    } else if let Some(new) = args.get(2) {
                        out.push(new.clone());
                    }
                }
                array(out)
            }
            F::Reverse => array(all.iter().rev().cloned().collect()),
            _ => {
                let n = match args[1] {
                    Value::Int(n) => usize::try_from(n).ok().filter(|n| *n <= all.len()),
                    _ => None,
                };
                let n = n.ok_or_else(|| {
                    Error::array_subscript(format!(
                        "number of elements to trim must be between 0 and {}",
                        all.len()
                    ))
                })?;
                array(all[..all.len() - n].to_vec())
            }
        }
    }
}

/// Registers the functions.
pub(crate) fn register(r: &mut Registry) -> Result<()> {
    for (f, name) in [
        (F::Prepend, "array_prepend"),
        (F::Cat, "array_cat"),
        (F::Position, "array_position"),
        (F::Positions, "array_positions"),
        (F::Remove, "array_remove"),
        (F::Replace, "array_replace"),
        (F::Trim, "trim_array"),
        (F::Reverse, "array_reverse"),
        (F::Split, "string_to_array"),
    ] {
        r.add_function(&[name], Arc::new(ArrayFn(f, name)))?;
    }
    Ok(())
}
