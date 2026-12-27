// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Transact-SQL, where it means what nucleus's SQL does.
//!
//! Text is what differs most: a collation decides what is equal, and even
//! a binary one takes `'a'` and `'a '` for equal.  So a text is compared,
//! grouped, sorted and read by its bytes in UTF-8 — which needs SQL Server
//! 2019 or later — and an equality is asked by the collation too, for an
//! index to answer.  Bytes too are compared as if zeros followed the
//! shorter (`0x61 = 0x6100`): in a comparison the character 0 is written
//! as 1, 1, and 1 as 1, 2, which keeps the order.  There is no `true` to select, no `NULLS FIRST`, no
//! `NaN`.

use nucleus_sql::ext::foreign::{AggFunc, Arith, Change, Options, SourceColumn};
use nucleus_sql::ext::{DataType, Error, Result, TypeRef, Value};
use nucleus_sql_fdw::dialect::{Dialect, one_of};
use nucleus_sql_fdw::link::{Link, Target};

use crate::client::Client;

/// SQL Server.
#[derive(Default)]
pub struct SqlServer {
    /// Texts are compared by their bytes alone.  A column of another type
    /// (a `uniqueidentifier`, an `xml`) read as text may refuse a constant
    /// that is none of its values: then it is asked so.
    by_bytes: bool,
}

/// A text's literal.
fn text(s: &str) -> String {
    format!("N'{}'", s.replace('\'', "''"))
}

fn hex(b: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(b.len() * 2 + 2);
    s.push_str("0x");
    for b in b {
        let _ = write!(s, "{b:02X}");
    }
    s
}

/// A text as it is compared: no zero in it.
fn escaped(s: &str) -> String {
    s.replace('\u{1}', "\u{1}\u{2}").replace('\0', "\u{1}\u{1}")
}

/// The text whose bytes, [`escaped`], `hex` gives.
pub(crate) fn unescaped(hex: &[u8]) -> Option<String> {
    let (b, []) = hex.as_chunks::<2>() else {
        return None;
    };
    let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let b = (b.iter())
        .map(|c| Some(digit(c[0])? << 4 | digit(c[1])?))
        .collect::<Option<Vec<u8>>>()?;
    let s = String::from_utf8(b).ok()?;
    let mut out = String::with_capacity(s.len());
    let mut from = s.chars();
    while let Some(c) = from.next() {
        out.push(match c {
            '\u{1}' => match from.next()? {
                '\u{1}' => '\0',
                '\u{2}' => c,
                _ => return None,
            },
            c => c,
        });
    }
    Some(out)
}

/// A collation by characters' numbers alone, whose `varchar` is UTF-8.
const BINARY: &str = "COLLATE Latin1_General_100_BIN2_UTF8";

/// A text's bytes in UTF-8.
fn bytes(expr: &str) -> String {
    format!("CAST(CAST(CAST({expr} AS nvarchar(max)) {BINARY} AS varchar(max)) AS varbinary(max))")
}

/// Its bytes [`escaped`].  (One collation throughout: of one within
/// another SQL Server takes the inner's code page.)
fn compared(expr: &str) -> String {
    format!(
        "CAST(CAST(REPLACE(REPLACE(CAST({expr} AS nvarchar(max)) {BINARY}, NCHAR(1), \
         NCHAR(1) + NCHAR(2)), NCHAR(0), NCHAR(1) + NCHAR(1)) AS varchar(max)) AS varbinary(max))"
    )
}

/// A date's or time stamp's text whose year has another on either side of
/// it there (it has 1 to 9999).
fn dated(s: String) -> Option<String> {
    let year = s.split('-').next()?;
    (year.len() == 4 && ("0002"..="9998").contains(&year) && !s.ends_with("BC")).then_some(s)
}

/// A time stamp's literal, in the one form no language setting turns.
fn stamp(us: i64) -> Option<String> {
    let s = dated(Value::Timestamp(us).render())?;
    Some(format!("CAST('{}' AS datetime2(6))", s.replace(' ', "T")))
}

impl Dialect for SqlServer {
    type Link = Client;

    fn name(&self) -> &'static str {
        "sqlserver"
    }

    fn title(&self) -> &'static str {
        "SQL Server"
    }

    fn port(&self, _: bool) -> u16 {
        1433
    }

    fn instead(&self, e: &Error) -> Option<SqlServer> {
        (matches!(e.code, "22P02" | "42P22") && !self.by_bytes)
            .then_some(SqlServer { by_bytes: true })
    }

    fn connect(&self, to: Target) -> Result<Client> {
        Client::connect(&to)
    }

    fn ident(&self, name: &str) -> String {
        format!("[{}]", name.replace(']', "]]"))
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
            (Value::Numeric(_), DataType::Numeric) => {
                let s = v.render();
                let n = s.bytes().filter(u8::is_ascii_digit).count();
                let plain = s
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'.'));
                (plain && n <= 38).then_some(s)?
            }
            (Value::Real(f), DataType::Real) if f.is_finite() => {
                format!("CAST({:e} AS real)", f64::from(*f))
            }
            (Value::Float(f), DataType::Float) if f.is_finite() => format!("{f:e}"),
            (Value::Text(s), DataType::Text) => hex(escaped(s).as_bytes()),
            (Value::Date(_), DataType::Date) => format!("CAST('{}' AS date)", dated(v.render())?),
            (Value::Time(_), DataType::Time) => format!("CAST('{}' AS time(6))", v.render()),
            (Value::Timestamp(us), DataType::Timestamp)
            | (Value::TimestampTz(us), DataType::TimestampTz) => stamp(*us)?,
            _ => return None,
        })
    }

    fn exact(&self, column: &str, t: DataType) -> String {
        match t {
            DataType::Text => compared(column),
            // (No truth value can be selected or grouped by.)
            DataType::Bool => {
                format!("CASE WHEN {column} <> 0 THEN 1 WHEN {column} = 0 THEN 0 END")
            }
            DataType::Time => format!("CAST({column} AS time(6))"),
            DataType::Timestamp => format!("CAST({column} AS datetime2(6))"),
            DataType::TimestampTz => {
                format!("CAST(SWITCHOFFSET({column}, 0) AS datetime2(6))")
            }
            _ => column.to_string(),
        }
    }

    fn read(&self, column: &str, t: DataType) -> String {
        match t {
            DataType::Bytea => format!("CAST({column} AS varbinary(max))"),
            DataType::Text => bytes(column),
            _ if self.shares(t) => self.answered(self.exact(column, t), t),
            _ => bytes(column),
        }
    }

    fn answered(&self, expr: String, t: DataType) -> String {
        match t {
            // (As it is compared, in hexadecimal: the client takes it back.)
            DataType::Text => format!("CONVERT(varchar(max), {expr}, 2)"),
            DataType::Date | DataType::Time | DataType::Timestamp | DataType::TimestampTz => {
                format!("CONVERT(nvarchar(40), {expr}, 121)")
            }
            _ => expr,
        }
    }

    fn equals(&self, column: &str, literals: &[String], t: DataType) -> String {
        let exact = one_of(&self.exact(column, t), literals);
        let texts: Vec<String> = (literals.iter())
            .filter_map(|l| unescaped(l.as_bytes().get(2..)?))
            .collect();
        if t != DataType::Text
            || self.by_bytes
            || texts.len() < literals.len()
            || texts.iter().any(|t| t.contains('\0'))
        {
            return exact;
        }
        let texts: Vec<String> = texts.iter().map(|t| text(t)).collect();
        // (What is always true says before anything is run whether the
        // column is a text: a constant that does not convert would end the
        // whole transaction.)
        format!(
            "({} AND (1 = 1 OR {column} {BINARY} = N'') AND {exact})",
            one_of(column, &texts)
        )
    }

    fn sorts(&self, _: DataType) -> bool {
        true
    }

    fn order(&self, by: &str, desc: bool, nulls_first: bool) -> String {
        // A NULL is the least there.
        let way = if desc { "DESC" } else { "ASC" };
        if nulls_first != desc {
            return format!("{by} {way}");
        }
        let (null, other) = if nulls_first { (0, 1) } else { (1, 0) };
        format!("CASE WHEN {by} IS NULL THEN {null} ELSE {other} END, {by} {way}")
    }

    fn limited(&self, sql: &str, n: u64, _: bool) -> String {
        sql.replacen("SELECT ", &format!("SELECT TOP ({n}) "), 1)
    }

    fn chance(&self, p: f64) -> Option<String> {
        Some(format!(
            "ABS(CAST(CHECKSUM(NEWID()) AS bigint)) < {:e}",
            p.clamp(0.0, 1.0) * f64::from(i32::MAX)
        ))
    }

    fn count_query(&self, schema: Option<&str>, table: &str) -> Option<String> {
        let name = match schema {
            Some(s) => format!("{}.{}", self.ident(s), self.ident(table)),
            None => self.ident(table),
        };
        Some(format!(
            "SELECT CAST(COALESCE(SUM(rows), 0) AS float) FROM sys.partitions \
             WHERE object_id = OBJECT_ID({}) AND index_id IN (0, 1)",
            text(&name)
        ))
    }

    fn count_all(&self) -> &'static str {
        "COUNT_BIG(*)"
    }

    fn aggregated(&self, f: AggFunc, expr: &str, t: DataType) -> String {
        match f {
            AggFunc::Count => format!("COUNT_BIG({expr})"),
            // (A sum of ints is an int, an error past its end.)
            AggFunc::Sum if t.is_integer() => format!("SUM(CAST({expr} AS decimal(38, 0)))"),
            _ => format!("{}({expr})", f.sql()),
        }
    }

    fn written(&self, v: &Value, t: DataType) -> Result<String> {
        let none = || {
            Error::out_of_range(format!(
                "SQL Server has no value for {} (of type {t})",
                v.render()
            ))
        };
        Ok(match v {
            Value::Bool(b) => u8::from(*b).to_string(),
            Value::Int(i) => i.to_string(),
            Value::Bytea(b) => hex(b),
            Value::Real(f) if f.is_finite() => format!("CAST({:e} AS real)", f64::from(*f)),
            Value::Float(f) if f.is_finite() => format!("{f:e}"),
            Value::Text(s) | Value::Char(s) => text(s),
            // (Offset 0 for a column that keeps one.)
            Value::TimestampTz(us) => {
                format!("TODATETIMEOFFSET({}, 0)", stamp(*us).ok_or_else(none)?)
            }
            Value::Date(_) | Value::Time(_) | Value::Timestamp(_) | Value::Numeric(_) => {
                self.literal(v, t).ok_or_else(none)?
            }
            Value::Real(_) | Value::Float(_) | Value::Array(_) | Value::Record(_) => {
                return Err(none());
            }
            v => text(&v.render()),
        })
    }

    fn prepared(
        &self,
        link: &mut Client,
        o: &Options,
        cols: &[SourceColumn],
        change: &Change,
    ) -> Result<Option<Change>> {
        // A `varchar` stores a character its code page lacks as `?`,
        // without a word: what is written is asked back first.
        let mut texts: Vec<(usize, &str)> = Vec::new();
        fn beyond(v: &Value) -> Option<&str> {
            match v {
                Value::Text(s) | Value::Char(s) if !s.is_ascii() => Some(s),
                _ => None,
            }
        }
        match change {
            Change::Insert { columns, rows } => {
                for r in rows {
                    let row = columns.iter().zip(r);
                    texts.extend(row.filter_map(|(&c, v)| Some((c, beyond(v)?))));
                }
            }
            Change::Update { set, .. } => {
                texts.extend(set.iter().filter_map(|(c, v)| Some((*c, beyond(v)?))));
            }
            Change::Delete { .. } => {}
        }
        texts.sort_unstable();
        texts.dedup();
        if texts.is_empty() {
            return Ok(None);
        }
        let (schema, table) = self.table(o)?;
        link.query(&format!(
            "SELECT {}, {} FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_SCHEMA = {} \
             AND TABLE_NAME = {} AND DATA_TYPE IN ('char', 'varchar', 'text')",
            bytes("COLUMN_NAME"),
            bytes("COLLATION_NAME"),
            schema.map_or("SCHEMA_NAME()".into(), |s| text(&s)),
            text(&table)
        ))?;
        let mut pages = std::collections::HashMap::new();
        while let Some(r) = link.row(&[DataType::Text; 2])? {
            if let [Value::Text(n), Value::Text(c)] = &r[..] {
                pages.insert(n.clone(), c.clone());
            }
        }
        for part in texts.chunk_by(|a, b| a.0 == b.0) {
            let name = &cols[part[0].0].name;
            let Some(collation) = pages.get(name) else {
                continue;
            };
            if !collation
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(Error::internal("a collation's name that is none"));
            }
            for some in part.chunks(500) {
                let values: Vec<String> =
                    some.iter().map(|(_, s)| format!("({})", text(s))).collect();
                link.query(&format!(
                    "SELECT TOP (1) {} FROM (VALUES {}) v(x) WHERE \
                     CAST(CAST(x COLLATE {collation} AS varchar(max)) AS nvarchar(max)) \
                     COLLATE Latin1_General_100_BIN2 <> x COLLATE Latin1_General_100_BIN2",
                    bytes("x"),
                    values.join(", ")
                ))?;
                let mut lost = None;
                while let Some(r) = link.row(&[DataType::Text])? {
                    lost = r.first().map(Value::render);
                }
                if let Some(s) = lost {
                    let s: String = s.chars().take(80).collect();
                    return Err(Error::untranslatable(format!(
                        "SQL Server's column \"{name}\" is a varchar whose code page lacks a \
                         character of \"{s}\""
                    ))
                    .with_hint("An nvarchar, or a varchar of a UTF-8 collation, has them all."));
                }
            }
        }
        Ok(None)
    }

    /// (A product of decimals is rounded there when its digits, by the
    /// columns' declared precision, may be more than 38.)
    fn computes(&self, t: DataType, op: Arith) -> bool {
        t.is_integer() || (t == DataType::Numeric && op != Arith::Mul)
    }

    fn schema_query(&self, schema: &str) -> Option<String> {
        Some(format!(
            "SELECT {} FROM INFORMATION_SCHEMA.SCHEMATA WHERE SCHEMA_NAME = {}",
            bytes("SCHEMA_NAME"),
            text(schema)
        ))
    }

    fn columns_query(&self, schema: Option<&str>, table: Option<&str>) -> String {
        let of = match table {
            Some(t) => format!(" AND TABLE_NAME = {}", text(t)),
            None => String::new(),
        };
        format!(
            "SELECT {}, {}, {}, {} FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_SCHEMA = {}{of} \
             ORDER BY TABLE_NAME, ORDINAL_POSITION",
            bytes("TABLE_NAME"),
            bytes("COLUMN_NAME"),
            bytes("DATA_TYPE"),
            bytes("IS_NULLABLE"),
            schema.map_or("SCHEMA_NAME()".into(), text)
        )
    }

    fn data_type(&self, named: &str) -> DataType {
        use DataType as T;
        match named {
            "bit" => T::Bool,
            "tinyint" | "smallint" => T::SmallInt,
            "int" => T::Integer,
            "bigint" => T::BigInt,
            "decimal" | "numeric" | "money" | "smallmoney" => T::Numeric,
            "real" => T::Real,
            "float" => T::Float,
            "date" => T::Date,
            "time" => T::Time,
            "datetime" | "datetime2" | "smalldatetime" => T::Timestamp,
            "datetimeoffset" => T::TimestampTz,
            "binary" | "varbinary" | "image" | "timestamp" | "rowversion" => T::Bytea,
            "uniqueidentifier" => TypeRef::named("uuid").map_or(T::Text, T::Ext),
            _ => T::Text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_as_they_are_compared() {
        let all = [
            "",
            "a",
            "a\0",
            "a\0b",
            "a\u{1}",
            "a\u{1}\u{1}",
            "a\u{2}",
            "é🦀",
            "\0\u{1}\u{2}",
        ];
        for a in all {
            assert!(!escaped(a).contains('\0'));
            let h = hex(escaped(a).as_bytes());
            assert_eq!(unescaped(&h.as_bytes()[2..]).as_deref(), Some(a));
            for b in all {
                assert_eq!(a.cmp(b), escaped(a).cmp(&escaped(b)), "{a:?} {b:?}");
            }
        }
        for none in ["0", "0G", "FF", "01", "0103"] {
            assert_eq!(unescaped(none.as_bytes()), None);
        }
    }
}
