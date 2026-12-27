// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The SQL every system with an ODBC driver takes, and no more.
//!
//! What a system does its own way is marked, for the bridge to write or to
//! bind ([`wire`](crate::wire)).  Nobody here knows how its collation
//! compares texts, so those are compared here: an equality is sent to skip
//! rows by, and tested again on what comes.

use nucleus_sql::ext::foreign::{AggFunc, Arith, Options};
use nucleus_sql::ext::{DataType, Error, Result, TypeRef, Value};
use nucleus_sql_fdw::dialect::{Dialect, one_of};
use nucleus_sql_fdw::link::Target;

use crate::client::Client;
use crate::wire::{self, Kind};

/// Begins what is asked of the columns, in place of a query.
pub(crate) const COLUMNS: &str = "\u{1}columns\u{1}";

/// Whatever a bridge reaches.
#[derive(Default)]
pub struct Odbc {
    /// No text in a condition: a source that takes none with a column of
    /// its type (Oracle's `CLOB`).
    no_texts: bool,
}

/// A date or time stamp of the years ODBC's have four digits for.
fn dated(s: String) -> Option<String> {
    let year = s.split('-').next()?;
    (year.len() == 4 && year.bytes().all(|b| b.is_ascii_digit()) && !s.ends_with("BC")).then_some(s)
}

fn digits(v: &Value) -> Option<String> {
    let s = v.render();
    let n = s.bytes().filter(u8::is_ascii_digit).count();
    let plain = (s.bytes()).all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'.'));
    (plain && n <= 38).then_some(s)
}

impl Dialect for Odbc {
    type Link = Client;

    fn name(&self) -> &'static str {
        "odbc"
    }

    fn title(&self) -> &'static str {
        "the ODBC source"
    }

    fn port(&self, _: bool) -> u16 {
        wire::PORT
    }

    fn instead(&self, e: &Error) -> Option<Odbc> {
        (!self.no_texts && matches!(e.code, "42601" | "22P02" | "HV000"))
            .then_some(Odbc { no_texts: true })
    }

    fn connect(&self, to: Target) -> Result<Client> {
        Client::connect(&to)
    }

    fn beyond(&self) -> bool {
        true
    }

    fn table(&self, o: &Options) -> Result<(Option<String>, String)> {
        match (o.get("table_name"), o.get("table")) {
            (None, Some(t)) => Ok(match t.split_once('.') {
                Some((s, n)) => (Some(s.into()), n.into()),
                None => (None, t.into()),
            }),
            (Some(t), _) => Ok((o.get("schema_name").map(str::to_string), t.into())),
            (None, None) => Err(Error::invalid_parameter(
                "an odbc foreign table needs OPTIONS (table_name '…' [, schema_name '…'])",
            )),
        }
    }

    fn ident(&self, name: &str) -> String {
        wire::name(name)
    }

    fn shares(&self, t: DataType) -> bool {
        use DataType as T;
        matches!(
            t,
            T::SmallInt | T::Integer | T::BigInt | T::Numeric | T::Date | T::Timestamp
        )
    }

    fn literal(&self, v: &Value, t: DataType) -> Option<String> {
        Some(match (v, t) {
            (Value::Int(i), _) if t.is_integer() => wire::constant(Kind::Int, &i.to_string()),
            (Value::Numeric(_), DataType::Numeric) => wire::constant(Kind::Numeric, &digits(v)?),
            (Value::Date(_), DataType::Date) => wire::constant(Kind::Date, &dated(v.render())?),
            (Value::Timestamp(_), DataType::Timestamp) => {
                wire::constant(Kind::Timestamp, &dated(v.render())?)
            }
            _ => return None,
        })
    }

    fn narrowed(&self, column: &str, values: &[Value], t: DataType) -> Option<String> {
        if t != DataType::Text || self.no_texts {
            return None;
        }
        // (Equal bytes are equal under any collation, but for Oracle's
        // empty text, which is NULL.)
        let texts = (values.iter())
            .map(|v| match v {
                Value::Text(s) if !s.is_empty() && s.len() <= 1000 && !s.contains('\0') => {
                    Some(wire::constant(Kind::Text, s))
                }
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        Some(one_of(column, &texts))
    }

    fn order(&self, by: &str, desc: bool, nulls_first: bool) -> String {
        // (Where a NULL goes is each system's own.)
        let (null, other) = if nulls_first { (0, 1) } else { (1, 0) };
        format!(
            "CASE WHEN {by} IS NULL THEN {null} ELSE {other} END, {by} {}",
            if desc { "DESC" } else { "ASC" }
        )
    }

    fn limited(&self, sql: &str, n: u64, _: bool) -> String {
        format!("{}{sql}", wire::first(n))
    }

    fn aggregate(&self, f: AggFunc, t: Option<DataType>) -> Option<DataType> {
        match f {
            AggFunc::Count => Some(DataType::BigInt),
            // (A sum's type, and its end, are each system's own.)
            AggFunc::Min | AggFunc::Max => t.filter(|t| self.shares(*t)),
            _ => None,
        }
    }

    fn insert_most(&self) -> (usize, usize) {
        // (Oracle before 23 takes one.)
        (1, 1)
    }

    fn written(&self, v: &Value, t: DataType) -> Result<String> {
        let none = || {
            Error::out_of_range(format!(
                "no value of ODBC's for {} (of type {t})",
                v.render()
            ))
        };
        Ok(match v {
            Value::Bool(b) => wire::constant(Kind::Int, if *b { "1" } else { "0" }),
            Value::Int(i) => wire::constant(Kind::Int, &i.to_string()),
            Value::Real(f) if f.is_finite() => {
                wire::constant(Kind::Float, &f64::from(*f).to_string())
            }
            Value::Float(f) if f.is_finite() => wire::constant(Kind::Float, &f.to_string()),
            Value::Bytea(b) => wire::constant(
                Kind::Bytes,
                &b.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            ),
            Value::Text(s) | Value::Char(s) => wire::constant(Kind::Text, s),
            Value::Time(_) => {
                let s = v.render();
                match s.contains('.') {
                    // (ODBC's has whole seconds.)
                    true => return Err(none()),
                    false => wire::constant(Kind::Time, &s),
                }
            }
            Value::Numeric(_) | Value::Date(_) | Value::Timestamp(_) => {
                self.literal(v, t).ok_or_else(none)?
            }
            Value::Real(_) | Value::Float(_) | Value::Array(_) | Value::Record(_) => {
                return Err(none());
            }
            v => wire::constant(Kind::Text, &v.render()),
        })
    }

    /// (What a system behind a driver computes past a type's end is not
    /// known: SQLite goes on in floating point.)
    fn computes(&self, _: DataType, _: Arith) -> bool {
        false
    }

    fn columns_query(&self, schema: Option<&str>, table: Option<&str>) -> String {
        let of = |n: Option<&str>| n.map_or(String::new(), |n| format!("={n}"));
        format!("{COLUMNS}{}\0{}", of(schema), of(table))
    }

    fn data_type(&self, named: &str) -> DataType {
        use DataType as T;
        // (The numbers ODBC has for its types.)
        match named.trim().parse::<i32>() {
            Ok(-7) => T::Bool,
            Ok(-6 | 5) => T::SmallInt,
            Ok(4) => T::Integer,
            Ok(-5) => T::BigInt,
            Ok(2 | 3) => T::Numeric,
            Ok(7) => T::Real,
            Ok(6 | 8) => T::Float,
            Ok(9 | 91) => T::Date,
            Ok(10 | 92) => T::Time,
            Ok(11 | 93) => T::Timestamp,
            Ok(-4..=-2) => T::Bytea,
            Ok(-11) => TypeRef::named("uuid").map_or(T::Text, T::Ext),
            _ => T::Text,
        }
    }
}
