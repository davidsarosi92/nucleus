// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! MySQL's SQL, where it means what nucleus's does.
//!
//! Text is what differs most: MySQL compares it by the column's collation,
//! by default without regard to case, accents and trailing blanks.  So a
//! text column is compared, grouped and joined by its bytes in UTF-8, as
//! nucleus does; an equality is asked by the collation too, which every
//! equal text passes and an index answers.  Texts are not sorted there:
//! MySQL looks at the first `max_sort_length` bytes alone.

use nucleus_sql::ext::{DataType, Error, Result, TypeRef, Value};
use nucleus_sql_fdw::dialect::{Dialect, one_of, quoted};
use nucleus_sql_fdw::link::Target;

use crate::client::Client;

/// MySQL and MariaDB.
#[derive(Default)]
pub struct MySql {
    /// Texts are compared by their bytes alone.  A column of a character
    /// set that lacks a character of the text sought is not compared with
    /// it at all (error 1267): then it is asked so.
    by_bytes: bool,
}

/// A text's bytes in UTF-8.
fn bytes(expr: &str) -> String {
    format!("CAST(CONVERT({expr} USING utf8mb4) AS BINARY)")
}

fn hex(b: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(b.len() * 2 + 3);
    s.push_str("X'");
    for b in b {
        let _ = write!(s, "{b:02x}");
    }
    s.push('\'');
    s
}

/// A number written in digits (not `NaN`, not infinite), of at most
/// `most` of them.
fn digits(s: String, most: usize) -> Option<String> {
    (s.len() <= most
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'.')))
    .then_some(s)
}

/// A date's or time stamp's text whose year MySQL has (1000 to 9999).
fn dated(s: String) -> Option<String> {
    let year = s.split('-').next()?;
    (year.len() == 4 && year >= "1000" && !s.ends_with("BC")).then_some(s)
}

impl Dialect for MySql {
    type Link = Client;

    fn name(&self) -> &'static str {
        "mysql"
    }

    fn title(&self) -> &'static str {
        "MySQL"
    }

    fn port(&self, _: bool) -> u16 {
        3306
    }

    fn instead(&self, e: &Error) -> Option<MySql> {
        (e.code == "42P22" && !self.by_bytes).then_some(MySql { by_bytes: true })
    }

    fn connect(&self, to: Target) -> Result<Client> {
        Client::connect(&to)
    }

    fn ident(&self, name: &str) -> String {
        format!("`{}`", name.replace('`', "``"))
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
            (Value::Bool(b), DataType::Bool) => u8::from(*b).to_string(),
            (Value::Int(i), _) if t.is_integer() => i.to_string(),
            (Value::Numeric(_), DataType::Numeric) => digits(v.render(), 60)?,
            // (A double's literal needs its exponent, else it is a decimal.)
            (Value::Real(f), DataType::Real) if f.is_finite() => format!("{:e}", f64::from(*f)),
            (Value::Float(f), DataType::Float) if f.is_finite() => format!("{f:e}"),
            (Value::Text(s), DataType::Text) => hex(s.as_bytes()),
            (Value::Date(_), DataType::Date) => format!("DATE'{}'", dated(v.render())?),
            (Value::Time(_), DataType::Time) => format!("TIME'{}'", v.render()),
            (Value::Timestamp(_), DataType::Timestamp) => {
                format!("TIMESTAMP'{}'", dated(v.render())?)
            }
            // The session's time zone is UTC.
            (Value::TimestampTz(us), DataType::TimestampTz) => {
                format!("TIMESTAMP'{}'", dated(Value::Timestamp(*us).render())?)
            }
            _ => return None,
        })
    }

    fn exact(&self, column: &str, t: DataType) -> String {
        match t {
            DataType::Text => bytes(column),
            // `BOOL` is a `TINYINT` there, and any number but 0 is true.
            DataType::Bool => format!("({column} <> 0)"),
            _ => column.to_string(),
        }
    }

    fn read(&self, column: &str, t: DataType) -> String {
        match t {
            DataType::Bool => format!("({column} <> 0)"),
            // (A FLOAT is printed with six digits, as a double with all.)
            DataType::Real | DataType::Float => format!("({column} + 0e0)"),
            _ => column.to_string(),
        }
    }

    fn equals(&self, column: &str, literals: &[String], t: DataType) -> String {
        let exact = one_of(&self.exact(column, t), literals);
        if t != DataType::Text || self.by_bytes {
            return exact;
        }
        let utf8: Vec<String> = literals.iter().map(|l| format!("_utf8mb4 {l}")).collect();
        format!("({} AND {exact})", one_of(column, &utf8))
    }

    fn like(&self, column: &str, pattern: &str) -> Option<String> {
        // A backslash at the end escapes nothing: an error here.
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                chars.next()?;
            }
        }
        Some(format!(
            "CONVERT({column} USING utf8mb4) COLLATE utf8mb4_bin LIKE {} ESCAPE '\\'",
            quoted(pattern)
        ))
    }

    fn sorts(&self, t: DataType) -> bool {
        t != DataType::Text
    }

    fn order(&self, by: &str, desc: bool, nulls_first: bool) -> String {
        // A NULL is the least there.
        let way = if desc { "DESC" } else { "ASC" };
        if nulls_first != desc {
            return format!("{by} {way}");
        }
        let nulls = if nulls_first { "DESC" } else { "ASC" };
        format!("{by} IS NULL {nulls}, {by} {way}")
    }

    fn chance(&self, p: f64) -> Option<String> {
        Some(format!("RAND() < {:e}", p.clamp(0.0, 1.0)))
    }

    fn count_query(&self, schema: Option<&str>, table: &str) -> Option<String> {
        Some(format!(
            "SELECT TABLE_ROWS + 0e0 FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {}",
            schema.map_or("DATABASE()".into(), quoted),
            quoted(table)
        ))
    }

    fn written(&self, v: &Value, t: DataType) -> Result<String> {
        Ok(match v {
            Value::Bool(b) => u8::from(*b).to_string(),
            Value::Int(i) => i.to_string(),
            Value::Bytea(b) => hex(b),
            Value::Real(f) if f.is_finite() => format!("{:e}", f64::from(*f)),
            Value::Float(f) if f.is_finite() => format!("{f:e}"),
            Value::TimestampTz(us) => quoted(&Value::Timestamp(*us).render()),
            Value::Text(s) | Value::Char(s) => quoted(s),
            Value::Real(_) | Value::Float(_) | Value::Array(_) | Value::Record(_) => {
                return Err(Error::out_of_range(format!(
                    "MySQL has no value for {} (of type {t})",
                    v.render()
                )));
            }
            v => quoted(&v.render()),
        })
    }

    fn insert_defaults(&self, table: &str) -> String {
        format!("INSERT INTO {table} () VALUES ()")
    }

    fn sets_in_turn(&self) -> bool {
        true
    }

    fn schema_query(&self, schema: &str) -> Option<String> {
        Some(format!(
            "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = {}",
            quoted(schema)
        ))
    }

    fn columns_query(&self, schema: Option<&str>, table: Option<&str>) -> String {
        let of = match table {
            Some(t) => format!(" AND c.TABLE_NAME = {}", quoted(t)),
            None => String::new(),
        };
        format!(
            "SELECT c.TABLE_NAME, c.COLUMN_NAME, c.COLUMN_TYPE, c.IS_NULLABLE \
             FROM information_schema.COLUMNS c \
             WHERE c.TABLE_SCHEMA = {}{of} \
             ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION",
            schema.map_or("DATABASE()".into(), quoted)
        )
    }

    fn data_type(&self, named: &str) -> DataType {
        use DataType as T;
        let named = named.to_ascii_lowercase();
        let word = named
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or_default();
        let unsigned = named.contains("unsigned");
        let ext = |n: &str| TypeRef::named(n).map(T::Ext);
        match word {
            "tinyint" | "year" => T::SmallInt,
            "smallint" if !unsigned => T::SmallInt,
            "smallint" | "mediumint" => T::Integer,
            "int" | "integer" if !unsigned => T::Integer,
            "int" | "integer" => T::BigInt,
            "bigint" if !unsigned => T::BigInt,
            "bigint" | "decimal" | "numeric" => T::Numeric,
            "float" => T::Real,
            "double" | "real" => T::Float,
            "bit" if named == "bit(1)" => T::Bool,
            "bit" if named == "bit(64)" => T::Numeric,
            "bit" => T::BigInt,
            "date" => T::Date,
            "time" => T::Time,
            "datetime" => T::Timestamp,
            "timestamp" => T::TimestampTz,
            "json" => ext("json").unwrap_or(T::Text),
            "uuid" => ext("uuid").unwrap_or(T::Text),
            "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob"
            | "geometry" | "point" | "linestring" | "polygon" | "multipoint"
            | "multilinestring" | "multipolygon" | "geomcollection" | "geometrycollection"
            | "vector" => T::Bytea,
            _ => T::Text,
        }
    }
}
