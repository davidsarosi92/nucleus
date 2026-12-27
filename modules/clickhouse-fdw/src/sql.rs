// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! ClickHouse's SQL, where it means what nucleus's does.
//!
//! What differs, and what is done about it: an aggregate of no rows is 0
//! or an empty text there (asked by its `OrNull` form), a sum goes round
//! at the end of its type (made in 256 bits), `NaN` is above nothing and
//! equal to nothing (asked for beside), a `DateTime64` may have more than
//! microseconds (compared without them), an `Enum` is ordered by its
//! numbers (compared by its text) — and a number written to a column too
//! narrow for it is stored as another, without a word: what is written is
//! checked here first, against the columns' types there.

use nucleus_sql::ext::foreign::{AggFunc, Change, Op, Options, SourceColumn};
use nucleus_sql::ext::{DataType, Error, Result, TypeRef, Value};
use nucleus_sql_fdw::dialect::{Dialect, one_of};
use nucleus_sql_fdw::link::{Link, Target};

use crate::client::Client;

/// ClickHouse.
#[derive(Default)]
pub struct ClickHouse {
    /// Texts are compared as texts alone.  A column of another type (an
    /// `Enum`, a `UUID`) may refuse a constant that is none of its values:
    /// then it is asked so.
    by_text: bool,
}

/// A text's literal.
fn text(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// A whole number or one with digits after the point, of at most 38.
fn digits(s: &str) -> Option<&str> {
    let n = s.bytes().filter(u8::is_ascii_digit).count();
    (n <= 38
        && n > 0
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'.')))
    .then_some(s)
}

fn decimal(s: &str) -> Option<String> {
    let s = digits(s)?;
    if !s.contains('.') && s.len() < 18 {
        return Some(s.to_string());
    }
    let scale = s.split_once('.').map_or(0, |(_, f)| f.len());
    Some(format!("toDecimal256('{s}', {scale})"))
}

/// (A number read from a statement's text is not always the nearest one.)
fn float(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e15 && (f != 0.0 || f.is_sign_positive()) {
        return format!("toFloat64({f:.0})");
    }
    format!("reinterpretAsFloat64(toUInt64({}))", f.to_bits())
}

/// The year of a date's or time stamp's text, within `years`.
fn within(s: String, years: std::ops::RangeInclusive<u32>) -> Option<String> {
    let year: u32 = s.split('-').next()?.parse().ok()?;
    (years.contains(&year) && !s.ends_with("BC")).then_some(s)
}

/// 2000, from which time stamps are counted here, from 1970 on.
const UNIX: i64 = 946_684_800_000_000;

/// The years a time stamp may be compared at: what `DateTime64(9)` has.
const YEARS: std::ops::RangeInclusive<u32> = 1901..=2261;

/// The type within `Nullable(…)` and `LowCardinality(…)`.
fn bare(mut t: &str) -> &str {
    loop {
        let inner = ["Nullable(", "LowCardinality("]
            .iter()
            .find_map(|p| t.strip_prefix(p)?.strip_suffix(')'));
        match inner {
            Some(i) => t = i,
            None => return t,
        }
    }
}

fn nullable(t: &str) -> bool {
    t.starts_with("Nullable(") || t.starts_with("LowCardinality(Nullable(")
}

/// The most and the least of a whole number type, as text; `None`:
/// another type.
fn whole(t: &str) -> Option<(i128, i128)> {
    let (signed, bits) = match (t.strip_prefix("UInt"), t.strip_prefix("Int")) {
        (Some(b), _) => (false, b),
        (_, Some(b)) => (true, b),
        _ => return None,
    };
    Some(match (signed, bits.parse::<u32>().ok()?) {
        (true, b @ 1..=64) => (-(1 << (b - 1)), (1 << (b - 1)) - 1),
        (false, b @ 1..=64) => (0, (1 << b) - 1),
        (false, _) => (0, i128::MAX),
        (true, _) => (i128::MIN, i128::MAX),
    })
}

/// `s`, a number's text, with `scale` digits after the point, rounded
/// half away from zero as `numeric` is.
fn rounded(s: &str, scale: usize) -> String {
    let (sign, s) = s.strip_prefix('-').map_or(("", s), |s| ("-", s));
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if frac.len() <= scale {
        return format!("{sign}{s}");
    }
    let up = frac.as_bytes()[scale] >= b'5';
    let mut d: Vec<u8> = [b"0", int.as_bytes(), &frac.as_bytes()[..scale]].concat();
    if up {
        for b in d.iter_mut().rev() {
            if *b != b'9' {
                *b += 1;
                break;
            }
            *b = b'0';
        }
    }
    let (int, frac) = d.split_at(d.len() - scale);
    let int = String::from_utf8_lossy(int);
    let int = match int.trim_start_matches('0') {
        "" => "0",
        i => i,
    };
    match frac {
        [] => format!("{sign}{int}"),
        f => format!("{sign}{int}.{}", String::from_utf8_lossy(f)),
    }
}

/// The numbers in a type's parentheses (`Decimal(18, 2)`).
fn arguments(t: &str) -> Vec<usize> {
    let inside = t.split_once('(').map_or("", |(_, r)| r);
    (inside.trim_end_matches(')').split(','))
        .filter_map(|a| a.trim().parse().ok())
        .collect()
}

/// `v` as a column of type `there` takes it, as it is; an error for one it
/// would store as another.
fn fitting(v: &Value, there: &str) -> Result<Value> {
    let t = bare(there);
    let not = || {
        Error::out_of_range(format!(
            "ClickHouse has no value for {} in a column of type {there}",
            v.render()
        ))
    };
    if matches!(v, Value::Null) {
        return match nullable(there) {
            true => Ok(Value::Null),
            false => Err(Error::with_state(
                "23502",
                format!("ClickHouse's column is not nullable: its type is {there}"),
            )),
        };
    }
    let said = match v {
        Value::Bool(b) => u8::from(*b).to_string(),
        Value::TimestampTz(us) => Value::Timestamp(*us).render(),
        v => v.render(),
    };
    let number = matches!(v, Value::Int(_) | Value::Numeric(_));
    if let Some((least, most)) = whole(t) {
        if !number && !matches!(v, Value::Bool(_)) {
            return Err(not());
        }
        let n: i128 = rounded(&said, 0).parse().map_err(|_| not())?;
        return match (least..=most).contains(&n) {
            true => Ok(Value::Text(n.to_string())),
            false => Err(not()),
        };
    }
    if t.starts_with("Decimal(") {
        let [precision, scale] = arguments(t)[..] else {
            return Err(not());
        };
        if !number {
            return Err(not());
        }
        let s = rounded(&said, scale);
        let whole = s.split('.').next().unwrap_or("").trim_matches(['-', '0']);
        // (Zeros on the left alone say nothing.)
        let whole = match whole.is_empty() {
            true => 0,
            false => s
                .split('.')
                .next()
                .unwrap_or("")
                .trim_start_matches(['-', '0'])
                .len(),
        };
        return match whole + scale <= precision {
            true => Ok(Value::Text(s)),
            false => Err(not()),
        };
    }
    let dated = matches!(
        v,
        Value::Date(_) | Value::Timestamp(_) | Value::TimestampTz(_)
    );
    let years = match t.split('(').next().unwrap_or("") {
        "Date" => 1970..=2148,
        "Date32" => 1900..=2299,
        "DateTime" => 1970..=2105,
        "DateTime64" if arguments(t).first().is_none_or(|p| *p < 9) => 1900..=2299,
        "DateTime64" => YEARS,
        _ => return Ok(v.clone()),
    };
    if !dated {
        return Err(not());
    }
    within(said, years).ok_or_else(not)?;
    Ok(match v {
        // (Its own form for a constant is the seconds since 1970.)
        Value::Timestamp(us) | Value::TimestampTz(us)
            if t.starts_with("DateTime") && !t.starts_with("DateTime64") =>
        {
            Value::Int((us + UNIX).div_euclid(1_000_000))
        }
        v => v.clone(),
    })
}

impl ClickHouse {
    fn stamped(&self, t: DataType) -> bool {
        matches!(t, DataType::Timestamp | DataType::TimestampTz)
    }
}

impl Dialect for ClickHouse {
    type Link = Client;

    fn name(&self) -> &'static str {
        "clickhouse"
    }

    fn title(&self) -> &'static str {
        "ClickHouse"
    }

    fn port(&self, encrypted: bool) -> u16 {
        if encrypted { 8443 } else { 8123 }
    }

    fn instead(&self, e: &Error) -> Option<ClickHouse> {
        (e.code == "22P02" && !self.by_text).then_some(ClickHouse { by_text: true })
    }

    fn connect(&self, to: Target) -> Result<Client> {
        Client::connect(to)
    }

    fn transactions(&self) -> bool {
        false
    }

    fn ident(&self, name: &str) -> String {
        format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`"))
    }

    fn shares(&self, t: DataType) -> bool {
        use DataType as T;
        matches!(
            t,
            T::Bool
                | T::SmallInt
                | T::Integer
                | T::BigInt
                | T::Numeric
                | T::Real
                | T::Float
                | T::Text
                | T::Date
                | T::Timestamp
                | T::TimestampTz
        )
    }

    fn literal(&self, v: &Value, t: DataType) -> Option<String> {
        let stamp = |us: i64| {
            let s = within(Value::Timestamp(us).render(), YEARS)?;
            Some(format!("toDateTime64('{s}', 6, 'UTC')"))
        };
        Some(match (v, t) {
            (Value::Bool(b), DataType::Bool) => u8::from(*b).to_string(),
            (Value::Int(i), _) if t.is_integer() => i.to_string(),
            (Value::Numeric(_), DataType::Numeric) => decimal(&v.render())?,
            (Value::Real(f), DataType::Real) if f.is_finite() => float(f64::from(*f)),
            (Value::Float(f), DataType::Float) if f.is_finite() => float(*f),
            (Value::Text(s), DataType::Text) => text(s),
            (Value::Date(_), DataType::Date) => {
                format!("toDate32('{}')", within(v.render(), 1900..=2299)?)
            }
            (Value::Timestamp(us) | Value::TimestampTz(us), _) if self.stamped(t) => stamp(*us)?,
            _ => return None,
        })
    }

    fn exact(&self, column: &str, t: DataType) -> String {
        match t {
            DataType::Text => format!("toString({column})"),
            DataType::Bool => format!("({column} <> 0)"),
            _ if self.stamped(t) => format!("toDateTime64({column}, 6, 'UTC')"),
            _ => column.to_string(),
        }
    }

    fn read(&self, column: &str, t: DataType) -> String {
        match t {
            DataType::Bytea => column.to_string(),
            DataType::Date => format!("toDate32({column})"),
            _ if self.shares(t) => self.exact(column, t),
            _ => format!("toString({column})"),
        }
    }

    fn equals(&self, column: &str, literals: &[String], t: DataType) -> String {
        let exact = one_of(&self.exact(column, t), literals);
        match t {
            // The column itself is what the table's order answers.
            DataType::Text if !self.by_text => {
                format!("({} AND {exact})", one_of(column, literals))
            }
            _ if self.stamped(t) && literals.len() == 1 => format!(
                "({column} >= {l} - toIntervalMicrosecond(1) AND \
                 {column} <= {l} + toIntervalMicrosecond(1) AND {exact})",
                l = literals[0]
            ),
            _ => exact,
        }
    }

    fn compare(&self, column: &str, op: Op, literal: &str, t: DataType) -> String {
        let exact = format!("{} {} {literal}", self.exact(column, t), op.sql());
        match (t, op) {
            // `NaN` is the greatest here.
            (DataType::Real | DataType::Float, Op::Gt | Op::Ge) => {
                format!("({exact} OR isNaN({column}))")
            }
            (_, Op::Gt | Op::Ge) if self.stamped(t) => {
                format!("({column} >= {literal} - toIntervalMicrosecond(1) AND {exact})")
            }
            (_, Op::Lt | Op::Le) if self.stamped(t) => {
                format!("({column} <= {literal} + toIntervalMicrosecond(1) AND {exact})")
            }
            _ => exact,
        }
    }

    fn like(&self, column: &str, pattern: &str) -> Option<String> {
        // A backslash before any other character is itself there.
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            if c == '\\' && !matches!(chars.next(), Some('%' | '_' | '\\')) {
                return None;
            }
        }
        Some(format!("toString({column}) LIKE {}", text(pattern)))
    }

    fn sorts(&self, t: DataType) -> bool {
        // (`NaN` goes with the NULLs there.)
        !matches!(t, DataType::Real | DataType::Float)
    }

    fn chance(&self, p: f64) -> Option<String> {
        Some(format!("rand() / 4294967296 < {:e}", p.clamp(0.0, 1.0)))
    }

    fn count_query(&self, schema: Option<&str>, table: &str) -> Option<String> {
        Some(format!(
            "SELECT toFloat64(ifNull(total_rows, 0)) FROM system.tables \
             WHERE database = {} AND name = {}",
            schema.map_or("currentDatabase()".into(), text),
            text(table)
        ))
    }

    fn aggregated(&self, f: AggFunc, expr: &str, t: DataType) -> String {
        match f {
            AggFunc::Sum if t.is_integer() => format!("sumOrNull(toInt256({expr}))"),
            AggFunc::Sum => format!("sumOrNull({expr} * toDecimal256(1, 0))"),
            AggFunc::Min | AggFunc::Max => format!("{}OrNull({expr})", f.sql()),
            _ => format!("{}({expr})", f.sql()),
        }
    }

    fn written(&self, v: &Value, t: DataType) -> Result<String> {
        Ok(match v {
            Value::Bool(b) => u8::from(*b).to_string(),
            Value::Int(i) => i.to_string(),
            Value::Bytea(b) => {
                use std::fmt::Write;
                let mut s = String::with_capacity(b.len() * 2 + 9);
                for b in b.iter() {
                    let _ = write!(s, "{b:02x}");
                }
                format!("unhex('{s}')")
            }
            Value::Real(f) if f.is_nan() => "nan".into(),
            Value::Float(f) if f.is_nan() => "nan".into(),
            Value::Real(f) if f.is_infinite() => format!("{f}"),
            Value::Float(f) if f.is_infinite() => format!("{f}"),
            Value::Real(f) => float(f64::from(*f)),
            Value::Float(f) => float(*f),
            Value::Text(s) | Value::Char(s) => text(s),
            Value::Timestamp(us) | Value::TimestampTz(us) => {
                format!(
                    "toDateTime64('{}', 6, 'UTC')",
                    Value::Timestamp(*us).render()
                )
            }
            Value::Array(_) | Value::Record(_) => {
                return Err(Error::feature(format!(
                    "a value of type {t} is not written to ClickHouse"
                )));
            }
            v => text(&v.render()),
        })
    }

    fn insert_most(&self) -> (usize, usize) {
        // One block, which a table takes whole or not at all (within a
        // partition).
        (1 << 20, 64 << 20)
    }

    fn writes(&self, rows: bool) -> bool {
        !rows
    }

    fn prepared(
        &self,
        link: &mut Client,
        o: &Options,
        cols: &[SourceColumn],
        change: &Change,
    ) -> Result<Option<Change>> {
        let Change::Insert { columns, rows } = change else {
            return Ok(None);
        };
        if columns.is_empty() {
            return Err(Error::feature(
                "ClickHouse has no INSERT of defaults alone: name a column and its value",
            ));
        }
        let (schema, table) = self.table(o)?;
        link.query(&format!(
            "SELECT name, type FROM system.columns WHERE database = {} AND table = {}",
            schema.map_or("currentDatabase()".into(), |s| text(&s)),
            text(&table)
        ))?;
        let mut types = std::collections::HashMap::new();
        while let Some(r) = link.row(&[DataType::Text; 2])? {
            if let [Value::Text(n), Value::Text(t)] = &r[..] {
                types.insert(n.clone(), t.clone());
            }
        }
        let there = columns
            .iter()
            .map(|&c| {
                types.get(&cols[c].name).ok_or_else(|| {
                    Error::undefined_column(format!(
                        "ClickHouse's table \"{table}\" has no column \"{}\"",
                        cols[c].name
                    ))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let rows = rows
            .iter()
            .map(|r| r.iter().zip(&there).map(|(v, t)| fitting(v, t)).collect())
            .collect::<Result<_>>()?;
        Ok(Some(Change::Insert {
            columns: columns.clone(),
            rows,
        }))
    }

    fn schema_query(&self, schema: &str) -> Option<String> {
        Some(format!(
            "SELECT name FROM system.databases WHERE name = {}",
            text(schema)
        ))
    }

    fn columns_query(&self, schema: Option<&str>, table: Option<&str>) -> String {
        let of = match table {
            Some(t) => format!(" AND table = {}", text(t)),
            None => String::new(),
        };
        format!(
            "SELECT table, name, type, if(type LIKE 'Nullable(%' OR type LIKE 'LowCardinality(Nullable(%', 'YES', 'NO') \
             FROM system.columns WHERE database = {}{of} ORDER BY table, position",
            schema.map_or("currentDatabase()".into(), text)
        )
    }

    fn data_type(&self, named: &str) -> DataType {
        use DataType as T;
        let t = bare(named);
        let ext = |n: &str| TypeRef::named(n).map_or(T::Text, T::Ext);
        match t.split('(').next().unwrap_or_default() {
            "Bool" => T::Bool,
            "Int8" | "UInt8" | "Int16" => T::SmallInt,
            "UInt16" | "Int32" => T::Integer,
            "UInt32" | "Int64" => T::BigInt,
            "UInt64" | "Int128" | "UInt128" | "Int256" | "UInt256" | "Decimal" => T::Numeric,
            "Float32" | "BFloat16" => T::Real,
            "Float64" => T::Float,
            "Date" | "Date32" => T::Date,
            "DateTime" | "DateTime64" => T::TimestampTz,
            "FixedString" => T::Bytea,
            "UUID" => ext("uuid"),
            "JSON" => ext("json"),
            _ => T::Text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_that_does_not_fit_is_refused() {
        let int = Value::Int;
        let num = |s: &str| Value::from_text(s, DataType::Numeric).unwrap();
        let day = |s: &str| Value::from_text(s, DataType::Date).unwrap();
        let ok = |v: Value, t: &str| fitting(&v, t).map(|v| v.render()).ok();
        let some = |s: &str| Some(s.to_string());
        assert_eq!(ok(int(255), "UInt8"), some("255"));
        assert_eq!(ok(int(256), "UInt8"), None);
        assert_eq!(ok(int(-1), "UInt64"), None);
        assert_eq!(ok(int(-128), "Nullable(Int8)"), some("-128"));
        assert_eq!(ok(int(-129), "LowCardinality(Nullable(Int8))"), None);
        assert_eq!(
            ok(num("18446744073709551615"), "UInt64"),
            some("18446744073709551615")
        );
        assert_eq!(ok(num("18446744073709551616"), "UInt64"), None);
        assert_eq!(ok(num("1.5"), "Int32"), some("2"));
        assert_eq!(ok(num("1.235"), "Decimal(9, 2)"), some("1.24"));
        assert_eq!(ok(num("-9.995"), "Decimal(3, 2)"), None);
        assert_eq!(ok(num("-9.994"), "Decimal(3, 2)"), some("-9.99"));
        assert_eq!(ok(num("0.005"), "Decimal(2, 2)"), some("0.01"));
        assert_eq!(ok(num("100"), "Decimal(3, 0)"), some("100"));
        assert_eq!(ok(num("1000"), "Decimal(3, 0)"), None);
        assert_eq!(ok(day("1969-12-31"), "Date"), None);
        assert_eq!(ok(day("1969-12-31"), "Date32"), some("1969-12-31"));
        assert_eq!(ok(day("2300-01-01"), "DateTime64(3, 'UTC')"), None);
        assert_eq!(ok(Value::Null, "Int32"), None);
        assert_eq!(
            ok(Value::Null, "LowCardinality(Nullable(String))"),
            some("NULL")
        );
        assert_eq!(ok(Value::Text("x".into()), "Int8"), None);
    }
}
