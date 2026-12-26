// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! PostgreSQL's text values read as nucleus's: a type OID gives the
//! [`DataType`], and the text — in the output format the pinned session
//! fixes ([`crate::client::PINNED`]: ISO dates, UTC, `postgres`
//! intervals, hex `bytea`) — is read by nucleus-sql's own input
//! functions ([`Value::from_text`], the same as a cast from text), so a
//! remote value means what the same text means in nucleus.
//!
//! Types nucleus has no counterpart of, and arrays of them, are read as
//! text.

use std::sync::Arc;

use nucleus_sql::ext::{DataType, Error, Result, TypeRef, Value};

use crate::client::{Column, Row};

/// The OIDs of PostgreSQL's built-in types read here (`pg_type.oid`; fixed
/// in every release).
#[allow(missing_docs)]
pub mod oid {
    pub const BOOL: u32 = 16;
    pub const BYTEA: u32 = 17;
    pub const CHAR: u32 = 18;
    pub const NAME: u32 = 19;
    pub const INT8: u32 = 20;
    pub const INT2: u32 = 21;
    pub const INT4: u32 = 23;
    pub const TEXT: u32 = 25;
    pub const OID: u32 = 26;
    pub const JSON: u32 = 114;
    pub const XML: u32 = 142;
    pub const CIDR: u32 = 650;
    pub const FLOAT4: u32 = 700;
    pub const FLOAT8: u32 = 701;
    pub const INET: u32 = 869;
    pub const BPCHAR: u32 = 1042;
    pub const VARCHAR: u32 = 1043;
    pub const DATE: u32 = 1082;
    pub const TIME: u32 = 1083;
    pub const TIMESTAMP: u32 = 1114;
    pub const TIMESTAMPTZ: u32 = 1184;
    pub const INTERVAL: u32 = 1186;
    pub const TIMETZ: u32 = 1266;
    pub const NUMERIC: u32 = 1700;
    pub const UUID: u32 = 2950;
    pub const JSONB: u32 = 3802;

    pub const JSON_ARRAY: u32 = 199;
    pub const CIDR_ARRAY: u32 = 651;
    pub const BOOL_ARRAY: u32 = 1000;
    pub const BYTEA_ARRAY: u32 = 1001;
    pub const CHAR_ARRAY: u32 = 1002;
    pub const NAME_ARRAY: u32 = 1003;
    pub const INT2_ARRAY: u32 = 1005;
    pub const INT4_ARRAY: u32 = 1007;
    pub const TEXT_ARRAY: u32 = 1009;
    pub const BPCHAR_ARRAY: u32 = 1014;
    pub const VARCHAR_ARRAY: u32 = 1015;
    pub const INT8_ARRAY: u32 = 1016;
    pub const FLOAT4_ARRAY: u32 = 1021;
    pub const FLOAT8_ARRAY: u32 = 1022;
    pub const OID_ARRAY: u32 = 1028;
    pub const INET_ARRAY: u32 = 1041;
    pub const TIMESTAMP_ARRAY: u32 = 1115;
    pub const DATE_ARRAY: u32 = 1182;
    pub const TIME_ARRAY: u32 = 1183;
    pub const TIMESTAMPTZ_ARRAY: u32 = 1185;
    pub const INTERVAL_ARRAY: u32 = 1187;
    pub const NUMERIC_ARRAY: u32 = 1231;
    pub const UUID_ARRAY: u32 = 2951;
    pub const JSONB_ARRAY: u32 = 3807;
}

/// A registered type of nucleus-sql's built-in module (`uuid`, `json`):
/// the module registers its types when a registry is first built.
fn builtin_type(name: &str) -> Option<TypeRef> {
    TypeRef::named(name).or_else(|| {
        let _ = nucleus_sql::ext::Registry::shared_builtin();
        TypeRef::named(name)
    })
}

fn scalar(oid: u32) -> Option<DataType> {
    Some(match oid {
        oid::BOOL => DataType::Bool,
        oid::INT2 => DataType::SmallInt,
        oid::INT4 => DataType::Integer,
        // An OID is unsigned 32-bit: past `integer`'s range.
        oid::INT8 | oid::OID => DataType::BigInt,
        oid::FLOAT4 => DataType::Real,
        oid::FLOAT8 => DataType::Float,
        oid::NUMERIC => DataType::Numeric,
        oid::TEXT | oid::VARCHAR | oid::NAME | oid::CHAR | oid::XML => DataType::Text,
        oid::BPCHAR => DataType::Char,
        oid::BYTEA => DataType::Bytea,
        oid::DATE => DataType::Date,
        oid::TIME => DataType::Time,
        oid::TIMESTAMP => DataType::Timestamp,
        oid::TIMESTAMPTZ => DataType::TimestampTz,
        oid::INTERVAL => DataType::Interval,
        oid::INET => DataType::Inet,
        oid::CIDR => DataType::Cidr,
        oid::UUID => DataType::Ext(builtin_type("uuid")?),
        oid::JSON | oid::JSONB => DataType::Ext(builtin_type("json")?),
        _ => return None,
    })
}

/// The element type's OID of an array type's OID.
fn element(oid: u32) -> Option<u32> {
    Some(match oid {
        oid::BOOL_ARRAY => oid::BOOL,
        oid::BYTEA_ARRAY => oid::BYTEA,
        oid::CHAR_ARRAY => oid::CHAR,
        oid::NAME_ARRAY => oid::NAME,
        oid::INT2_ARRAY => oid::INT2,
        oid::INT4_ARRAY => oid::INT4,
        oid::TEXT_ARRAY => oid::TEXT,
        oid::BPCHAR_ARRAY => oid::BPCHAR,
        oid::VARCHAR_ARRAY => oid::VARCHAR,
        oid::INT8_ARRAY => oid::INT8,
        oid::FLOAT4_ARRAY => oid::FLOAT4,
        oid::FLOAT8_ARRAY => oid::FLOAT8,
        oid::OID_ARRAY => oid::OID,
        oid::INET_ARRAY => oid::INET,
        oid::CIDR_ARRAY => oid::CIDR,
        oid::TIMESTAMP_ARRAY => oid::TIMESTAMP,
        oid::DATE_ARRAY => oid::DATE,
        oid::TIME_ARRAY => oid::TIME,
        oid::TIMESTAMPTZ_ARRAY => oid::TIMESTAMPTZ,
        oid::INTERVAL_ARRAY => oid::INTERVAL,
        oid::NUMERIC_ARRAY => oid::NUMERIC,
        oid::UUID_ARRAY => oid::UUID,
        oid::JSON_ARRAY => oid::JSON,
        oid::JSONB_ARRAY => oid::JSONB,
        _ => return None,
    })
}

/// nucleus's type for PostgreSQL's type `oid`: the built-in types above,
/// one-dimensional arrays of those nucleus has arrays of; anything else
/// [`DataType::Text`].
pub fn data_type(oid: u32) -> DataType {
    if let Some(t) = scalar(oid) {
        return t;
    }
    element(oid)
        .and_then(scalar)
        .and_then(DataType::array_of)
        .unwrap_or(DataType::Text)
}

/// nucleus's types for a result's columns.
pub fn column_types(columns: &[Column]) -> Vec<DataType> {
    columns.iter().map(|c| data_type(c.type_oid)).collect()
}

/// PostgreSQL's text for a value of type `oid` (`None`: NULL) as
/// nucleus's value of [`data_type`]`(oid)`.
pub fn to_value(text: Option<&str>, oid: u32) -> Result<Value> {
    match text {
        None => Ok(Value::Null),
        Some(s) => text_to_value(s, data_type(oid)),
    }
}

/// The same, taking the text (a text column's string is moved, not
/// copied).
pub fn into_value(text: Option<String>, oid: u32) -> Result<Value> {
    match text {
        None => Ok(Value::Null),
        Some(s) => match data_type(oid) {
            DataType::Text => Ok(Value::Text(s)),
            DataType::Char => Ok(Value::Char(s)),
            ty => text_to_value(&s, ty),
        },
    }
}

/// PostgreSQL's output text `s` as a value of `ty`, read by nucleus-sql's
/// input functions ([`Value::from_text`]: the integers, `numeric`, the
/// floats, dates, times, timestamps, intervals, `bytea`, `inet`, `uuid`,
/// `json`, array literals).
pub fn text_to_value(s: &str, ty: DataType) -> Result<Value> {
    match ty {
        // PostgreSQL's array output: a lower bound other than 1 comes
        // first (`[0:2]={…}`), and a multidimensional array nests braces.
        DataType::Array(_) if s.starts_with('[') => Err(Error::invalid_text(format!(
            "an array with explicit bounds is not supported: {s}"
        ))),
        DataType::Array(_) if s.trim_start().starts_with("{{") => Err(Error::invalid_text(
            format!("a multidimensional array is not supported: {s}"),
        )),
        ty => Value::from_text(s, ty),
    }
}

/// A row's texts as nucleus's values, by its columns' types.
pub fn row_values(columns: &[Column], row: Row) -> Result<Vec<Value>> {
    if columns.len() != row.len() {
        return Err(Error::internal(format!(
            "a row of {} values for {} columns",
            row.len(),
            columns.len()
        )));
    }
    row.into_iter()
        .zip(columns)
        .map(|(v, c)| into_value(v, c.type_oid))
        .collect()
}

/// A converter for one result's rows: the column types worked out once.
#[derive(Clone, Debug)]
pub struct RowConverter {
    types: Arc<[DataType]>,
}

impl RowConverter {
    /// For rows of `columns`.
    pub fn new(columns: &[Column]) -> Self {
        Self {
            types: column_types(columns).into(),
        }
    }

    /// The columns' nucleus types.
    pub fn types(&self) -> &[DataType] {
        &self.types
    }

    /// A row's values.
    pub fn convert(&self, row: Row) -> Result<Vec<Value>> {
        if self.types.len() != row.len() {
            return Err(Error::internal(format!(
                "a row of {} values for {} columns",
                row.len(),
                self.types.len()
            )));
        }
        row.into_iter()
            .zip(self.types.iter())
            .map(|(v, &ty)| match (v, ty) {
                (None, _) => Ok(Value::Null),
                (Some(s), DataType::Text) => Ok(Value::Text(s)),
                (Some(s), DataType::Char) => Ok(Value::Char(s)),
                (Some(s), ty) => text_to_value(&s, ty),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str, oid: u32) -> Value {
        to_value(Some(s), oid).unwrap_or_else(|e| panic!("{s:?} as {oid}: {e}"))
    }

    #[test]
    fn types_of_oids() {
        assert_eq!(data_type(oid::INT4), DataType::Integer);
        assert_eq!(data_type(oid::OID), DataType::BigInt);
        assert_eq!(data_type(oid::VARCHAR), DataType::Text);
        assert_eq!(data_type(oid::BPCHAR), DataType::Char);
        assert_eq!(
            data_type(oid::INT8_ARRAY),
            DataType::Array(&DataType::BigInt)
        );
        assert_eq!(data_type(oid::TIMETZ), DataType::Text);
        assert_eq!(data_type(oid::UUID_ARRAY).name(), "uuid[]");
        assert_eq!(data_type(oid::JSONB_ARRAY).name(), "json[]");
        assert_eq!(data_type(99_999), DataType::Text);
        assert_eq!(data_type(oid::UUID).name(), "uuid");
        assert!(matches!(data_type(oid::JSONB), DataType::Ext(t) if t.name() == "json"));
    }

    #[test]
    fn scalars() {
        assert_eq!(v("t", oid::BOOL), Value::Bool(true));
        assert_eq!(v("f", oid::BOOL), Value::Bool(false));
        assert_eq!(v("-32768", oid::INT2), Value::Int(-32768));
        assert_eq!(v("4294967295", oid::OID), Value::Int(4_294_967_295));
        assert_eq!(v("9223372036854775807", oid::INT8), Value::Int(i64::MAX));
        assert!(to_value(Some("40000"), oid::INT2).is_err());
        assert_eq!(v("0.1", oid::FLOAT8), Value::Float(0.1));
        assert_eq!(v("0.1", oid::FLOAT4), Value::Real(0.1));
        assert!(matches!(v("NaN", oid::FLOAT8), Value::Float(f) if f.is_nan()));
        assert_eq!(v("-Infinity", oid::FLOAT8), Value::Float(f64::NEG_INFINITY));
        assert_eq!(v("12.340", oid::NUMERIC).render(), "12.340");
        assert_eq!(v("héllo", oid::TEXT), Value::Text("héllo".into()));
        assert_eq!(v("ab  ", oid::BPCHAR), Value::Char("ab  ".into()));
        assert_eq!(
            v("\\x00ff10", oid::BYTEA),
            Value::Bytea(vec![0, 255, 16].into())
        );
        assert_eq!(to_value(None, oid::INT4).unwrap(), Value::Null);
    }

    #[test]
    fn dates_and_times() {
        assert_eq!(v("2024-02-29", oid::DATE).render(), "2024-02-29");
        assert_eq!(v("13:14:15.123456", oid::TIME).render(), "13:14:15.123456");
        assert_eq!(
            v("2024-02-29 13:14:15.5", oid::TIMESTAMP).render(),
            "2024-02-29 13:14:15.5"
        );
        let tz = v("2024-02-29 13:14:15.5+00", oid::TIMESTAMPTZ);
        assert!(matches!(tz, Value::TimestampTz(_)));
        assert_eq!(
            tz,
            Value::Text("2024-02-29 13:14:15.5Z".into())
                .cast(DataType::TimestampTz)
                .unwrap()
        );
        assert!(matches!(
            v("1 year 2 mons 3 days 04:05:06.7", oid::INTERVAL),
            Value::Interval(_)
        ));
        assert_eq!(
            v("-1 days +02:03:00", oid::INTERVAL),
            Value::Text("-1 days +02:03:00".into())
                .cast(DataType::Interval)
                .unwrap()
        );
    }

    #[test]
    fn registered_types() {
        let u = v("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11", oid::UUID);
        assert_eq!(u.render(), "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11");
        let j = v("{\"a\": [1, 2]}", oid::JSONB);
        assert!(matches!(j.data_type(), Some(DataType::Ext(t)) if t.name() == "json"));
        assert_eq!(v("10.0.0.0/8", oid::CIDR).render(), "10.0.0.0/8");
    }

    #[test]
    fn arrays() {
        assert_eq!(
            v("{1,NULL,3}", oid::INT4_ARRAY),
            Value::Array(vec![Value::Int(1), Value::Null, Value::Int(3)])
        );
        assert_eq!(
            v("{\"a b\",\"c\\\"d\",NULL,\"NULL\"}", oid::TEXT_ARRAY),
            Value::Array(vec![
                Value::Text("a b".into()),
                Value::Text("c\"d".into()),
                Value::Null,
                Value::Text("NULL".into())
            ])
        );
        assert_eq!(
            v("{\"\\\\x0102\"}", oid::BYTEA_ARRAY),
            Value::Array(vec![Value::Bytea(vec![1, 2].into())])
        );
        assert_eq!(v("{}", oid::DATE_ARRAY), Value::Array(vec![]));
        assert!(to_value(Some("{{1,2},{3,4}}"), oid::INT4_ARRAY).is_err());
        assert!(to_value(Some("[0:1]={1,2}"), oid::INT4_ARRAY).is_err());
        let id = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
        assert_eq!(
            v(&format!("{{{id},NULL}}"), oid::UUID_ARRAY),
            Value::Array(vec![v(id, oid::UUID), Value::Null])
        );
        assert_eq!(
            v("{\"{\\\"a\\\": 1}\",2}", oid::JSONB_ARRAY),
            Value::Array(vec![v("{\"a\": 1}", oid::JSONB), v("2", oid::JSONB)])
        );
    }

    #[test]
    fn rows() {
        let col = |name: &str, type_oid| Column {
            name: name.into(),
            table_oid: 0,
            column_number: 0,
            type_oid,
            type_size: -1,
            type_modifier: -1,
            format: 0,
        };
        let cols = [col("a", oid::INT4), col("b", oid::TEXT)];
        let row = vec![Some("7".to_string()), None];
        assert_eq!(
            row_values(&cols, row.clone()).unwrap(),
            vec![Value::Int(7), Value::Null]
        );
        let c = RowConverter::new(&cols);
        assert_eq!(c.convert(row).unwrap(), vec![Value::Int(7), Value::Null]);
        assert!(c.convert(vec![None]).is_err());
    }
}
