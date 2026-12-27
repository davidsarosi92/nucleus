// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Trino's SQL, where it means what nucleus's does.
//!
//! What differs, and what is done about it: `NaN` is above nothing and
//! equal to nothing in a condition (asked for beside), a time stamp may
//! have more than microseconds (compared as it is read, rounded to them),
//! a `char(n)` is filled up with blanks (compared and read without them).

use nucleus_sql::ext::foreign::{AggFunc, Arith, Change, Op, Options, SourceColumn};
use nucleus_sql::ext::{DataType, Error, Result, TypeRef, Value};
use nucleus_sql_fdw::dialect::{Dialect, one_of, quoted};
use nucleus_sql_fdw::link::Target;

use crate::client::Client;

/// Trino.
#[derive(Default)]
pub struct Trino;

/// A date's or time stamp's text whose year has four digits.
fn dated(s: String) -> Option<String> {
    let year = s.split('-').next()?;
    (year.len() == 4 && !s.ends_with("BC")).then_some(s)
}

fn decimal(s: &str) -> Option<String> {
    let n = s.bytes().filter(u8::is_ascii_digit).count();
    (n > 0
        && n <= 38
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'.')))
    .then(|| format!("DECIMAL '{s}'"))
}

impl Dialect for Trino {
    type Link = Client;

    fn name(&self) -> &'static str {
        "trino"
    }

    fn title(&self) -> &'static str {
        "Trino"
    }

    fn port(&self, encrypted: bool) -> u16 {
        if encrypted { 443 } else { 8080 }
    }

    fn connect(&self, to: Target) -> Result<Client> {
        if to.database.is_none() {
            return Err(Error::invalid_parameter(
                "option dbname is required: the catalog, as Trino calls it",
            ));
        }
        Client::connect(to)
    }

    fn transactions(&self) -> bool {
        false
    }

    fn table(&self, o: &Options) -> Result<(Option<String>, String)> {
        let of = match (o.get("schema_name"), o.get("table_name"), o.get("table")) {
            (Some(s), Some(t), _) => Some((s, t)),
            (None, None, Some(t)) => t.split_once('.'),
            _ => None,
        };
        let (s, t) = of.ok_or_else(|| {
            Error::invalid_parameter(
                "a Trino foreign table needs OPTIONS (schema_name '…', table_name '…')",
            )
        })?;
        Ok((Some(s.to_string()), t.to_string()))
    }

    fn ident(&self, name: &str) -> String {
        format!("\"{}\"", name.replace('"', "\"\""))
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
                | T::Time
                | T::Timestamp
                | T::TimestampTz
        )
    }

    fn literal(&self, v: &Value, t: DataType) -> Option<String> {
        Some(match (v, t) {
            (Value::Bool(b), DataType::Bool) => b.to_string(),
            (Value::Int(i), _) if t.is_integer() => i.to_string(),
            (Value::Numeric(_), DataType::Numeric) => decimal(&v.render())?,
            (Value::Real(f), DataType::Real) if f.is_finite() => format!("REAL '{f:e}'"),
            (Value::Float(f), DataType::Float) if f.is_finite() => format!("DOUBLE '{f:e}'"),
            (Value::Text(s), DataType::Text) => quoted(s),
            (Value::Date(_), DataType::Date) => format!("DATE '{}'", dated(v.render())?),
            (Value::Time(_), DataType::Time) => format!("TIME '{}'", v.render()),
            (Value::Timestamp(_), DataType::Timestamp) => {
                format!("TIMESTAMP '{}'", dated(v.render())?)
            }
            (Value::TimestampTz(us), DataType::TimestampTz) => {
                format!("TIMESTAMP '{} UTC'", dated(Value::Timestamp(*us).render())?)
            }
            _ => return None,
        })
    }

    fn exact(&self, column: &str, t: DataType) -> String {
        match t {
            DataType::Text => format!("CAST({column} AS varchar)"),
            DataType::Time => format!("CAST({column} AS time(6))"),
            DataType::Timestamp => format!("CAST({column} AS timestamp(6))"),
            // (A time stamp's own zone says nothing: the moment is it.)
            DataType::TimestampTz => {
                format!("CAST({column} AS timestamp(6) with time zone)")
            }
            _ => column.to_string(),
        }
    }

    fn read(&self, column: &str, t: DataType) -> String {
        match t {
            DataType::Text => column.to_string(),
            DataType::Bytea => format!("to_hex({column})"),
            DataType::TimestampTz => format!(
                "CAST({} AT TIME ZONE 'UTC' AS timestamp(6))",
                self.exact(column, t)
            ),
            _ => self.exact(column, t),
        }
    }

    fn answered(&self, expr: String, t: DataType) -> String {
        match t {
            DataType::TimestampTz => format!("CAST({expr} AT TIME ZONE 'UTC' AS timestamp(6))"),
            _ => expr,
        }
    }

    fn equals(&self, column: &str, literals: &[String], t: DataType) -> String {
        one_of(&self.exact(column, t), literals)
    }

    fn compare(&self, column: &str, op: Op, literal: &str, t: DataType) -> String {
        let exact = format!("{} {} {literal}", self.exact(column, t), op.sql());
        match (t, op) {
            // `NaN` is the greatest here.
            (DataType::Real | DataType::Float, Op::Gt | Op::Ge) => {
                format!("({exact} OR is_nan({column}))")
            }
            _ => exact,
        }
    }

    fn like(&self, column: &str, pattern: &str) -> Option<String> {
        // An escape before any other character is an error there.
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            if c == '\\' && !matches!(chars.next(), Some('%' | '_' | '\\')) {
                return None;
            }
        }
        Some(format!(
            "CAST({column} AS varchar) LIKE {} ESCAPE '\\'",
            quoted(pattern)
        ))
    }

    fn chance(&self, p: f64) -> Option<String> {
        Some(format!("rand() < {:e}", p.clamp(0.0, 1.0)))
    }

    fn aggregated(&self, f: AggFunc, expr: &str, t: DataType) -> String {
        match f {
            // (A sum of bigints is a bigint, an error past its end.)
            AggFunc::Sum if t.is_integer() => format!("sum(CAST({expr} AS decimal(38, 0)))"),
            _ => format!("{}({expr})", f.sql()),
        }
    }

    fn written(&self, v: &Value, t: DataType) -> Result<String> {
        Ok(match v {
            Value::Bool(b) => b.to_string(),
            Value::Int(i) => i.to_string(),
            Value::Bytea(b) => {
                use std::fmt::Write;
                let mut s = String::from("X'");
                for b in b.iter() {
                    let _ = write!(s, "{b:02X}");
                }
                s.push('\'');
                s
            }
            Value::Real(f) if f.is_nan() => "CAST(nan() AS real)".into(),
            Value::Float(f) if f.is_nan() => "nan()".into(),
            Value::Real(f) if f.is_finite() => format!("REAL '{f:e}'"),
            Value::Float(f) if f.is_finite() => format!("DOUBLE '{f:e}'"),
            Value::Real(f) => format!(
                "CAST({}infinity() AS real)",
                if *f < 0.0 { "-" } else { "" }
            ),
            Value::Float(f) => format!("{}infinity()", if *f < 0.0 { "-" } else { "" }),
            Value::Text(s) | Value::Char(s) => quoted(s),
            Value::Array(_) | Value::Record(_) => {
                return Err(Error::feature(format!(
                    "a value of type {t} is not written to Trino"
                )));
            }
            Value::Ext(..) if t == TypeRef::named("json").map_or(t, DataType::Ext) => {
                format!("JSON {}", quoted(&v.render()))
            }
            Value::Ext(..) if t == TypeRef::named("uuid").map_or(t, DataType::Ext) => {
                format!("UUID {}", quoted(&v.render()))
            }
            Value::Ext(..) => quoted(&v.render()),
            v => self.literal(v, t).ok_or_else(|| {
                Error::out_of_range(format!(
                    "Trino has no value for {} (of type {t})",
                    v.render()
                ))
            })?,
        })
    }

    fn insert_most(&self) -> (usize, usize) {
        // (A statement there has at most a million characters.)
        (10_000, 900_000)
    }

    fn prepared(
        &self,
        _: &mut Client,
        _: &Options,
        _: &[SourceColumn],
        change: &Change,
    ) -> Result<Option<Change>> {
        match change {
            Change::Insert { columns, .. } if columns.is_empty() => Err(Error::feature(
                "Trino has no INSERT of defaults alone: name a column and its value",
            )),
            _ => Ok(None),
        }
    }

    /// (A `smallint` plus an `integer` is no `smallint` there, a decimal's
    /// sum one of more digits: neither is stored without a cast that
    /// rounds.)
    fn computes(&self, t: DataType, _: Arith) -> bool {
        matches!(t, DataType::Integer | DataType::BigInt)
    }

    fn schema_query(&self, schema: &str) -> Option<String> {
        Some(format!(
            "SELECT schema_name FROM information_schema.schemata WHERE schema_name = {}",
            quoted(&schema.to_lowercase())
        ))
    }

    fn columns_query(&self, schema: Option<&str>, table: Option<&str>) -> String {
        let of = match table {
            Some(t) => format!(" AND table_name = {}", quoted(&t.to_lowercase())),
            None => String::new(),
        };
        format!(
            "SELECT table_name, column_name, data_type, is_nullable \
             FROM information_schema.columns WHERE table_schema = {}{of} \
             ORDER BY table_name, ordinal_position",
            quoted(&schema.unwrap_or_default().to_lowercase())
        )
    }

    fn data_type(&self, named: &str) -> DataType {
        use DataType as T;
        let ext = |n: &str| TypeRef::named(n).map_or(T::Text, T::Ext);
        let zoned = named.ends_with("with time zone");
        match named.split(['(', ' ']).next().unwrap_or_default() {
            "boolean" => T::Bool,
            "tinyint" | "smallint" => T::SmallInt,
            "integer" => T::Integer,
            "bigint" => T::BigInt,
            "decimal" => T::Numeric,
            "real" => T::Real,
            "double" => T::Float,
            "date" => T::Date,
            "time" if !zoned => T::Time,
            "timestamp" if zoned => T::TimestampTz,
            "timestamp" => T::Timestamp,
            "varbinary" => T::Bytea,
            "uuid" => ext("uuid"),
            // (They come as JSON, and are compared with no text there.)
            "json" | "array" | "map" | "row" => ext("json"),
            _ => T::Text,
        }
    }
}
