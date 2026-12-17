// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Values across the nucleus protocol: nucleus-sql's [`Value`] and the
//! driver's ([`nucleus_client::Value`]) both ways, a result column's type
//! as a [`DataType`], and a type as `nc_catalog.columns` writes it.
//!
//! Both ends are nucleus, so every value crosses as itself: the protocol
//! carries each type in its binary form (registered types as their
//! canonical bytes, checked here as the server checks a parameter's).
//! What cannot cross is an error (`0A000`): a `record` sent as a
//! parameter, a registered type this process does not have.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use nucleus_client::{Type, Value as Remote};
use nucleus_sql::ext::{DataType, Decimal, Error, Interval, Net, Registry, Result, TypeRef, Value};

/// A value as a parameter of the remote statement.
pub fn to_remote(v: &Value) -> Result<Remote> {
    Ok(match v {
        Value::Null => Remote::Null,
        Value::Bool(b) => Remote::Bool(*b),
        Value::Int(i) => Remote::Int(*i),
        Value::Real(f) => Remote::Real(*f),
        Value::Float(f) => Remote::Float(*f),
        Value::Text(s) => Remote::Text(s.clone()),
        // char(n) compares without its trailing blanks — with text too,
        // when the text has none.
        Value::Char(s) => Remote::Text(s.trim_end_matches(' ').to_string()),
        Value::Bytea(b) => Remote::Bytes(b.to_vec()),
        Value::Numeric(d) => Remote::Numeric {
            mantissa: d.mantissa(),
            scale: u8::try_from(d.scale())
                .map_err(|_| cannot_cross(format!("a numeric of scale {}", d.scale())))?,
        },
        Value::Date(d) => Remote::Date(*d),
        Value::Time(t) => Remote::Time(*t),
        Value::Timestamp(t) => Remote::Timestamp(*t),
        Value::TimestampTz(t) => Remote::TimestampTz(*t),
        Value::Interval(i) => Remote::Interval {
            months: i.months,
            days: i.days,
            micros: i.micros,
        },
        Value::Inet(n) | Value::Cidr(n) => {
            let (addr, bits) = address(&n.to_bytes())
                .ok_or_else(|| Error::internal("an address of no known family"))?;
            if matches!(v, Value::Cidr(_)) {
                Remote::Cidr { addr, bits }
            } else {
                Remote::Inet { addr, bits }
            }
        }
        Value::Array(items) => Remote::Array(items.iter().map(to_remote).collect::<Result<_>>()?),
        Value::Ext(t, bytes) => Remote::Other {
            type_name: t.name().to_string(),
            bytes: t.imp().wire_output(v).unwrap_or_else(|| bytes.to_vec()),
        },
        // An enum's value is its label: the remote column's type decides
        // what the label means there.
        Value::Enum(e) => Remote::Text(e.label.to_string()),
        Value::Record(_) => return Err(cannot_cross("a record")),
    })
}

/// A value the remote server sent, of a result column of type `ty`.
pub fn from_remote(v: Remote, ty: &Type) -> Result<Value> {
    Ok(match v {
        Remote::Null => Value::Null,
        Remote::Bool(b) => Value::Bool(b),
        Remote::SmallInt(i) => Value::Int(i64::from(i)),
        Remote::Integer(i) => Value::Int(i64::from(i)),
        Remote::Int(i) => Value::Int(i),
        Remote::Real(f) => Value::Real(f),
        Remote::Float(f) => Value::Float(f),
        // char(n) and enums come as text: their column type says which.
        Remote::Text(s) if *ty == Type::Char => Value::Char(s),
        Remote::Text(s) => Value::Text(s),
        Remote::Bytes(b) => Value::Bytea(b.into()),
        Remote::Time(t) => {
            if !(0..=86_400_000_000).contains(&t) {
                return Err(malformed("a time of day out of range"));
            }
            Value::Time(t)
        }
        Remote::Inet { addr, bits } => Value::Inet(net(addr, bits)?),
        Remote::Cidr { addr, bits } => {
            let n = net(addr, bits)?;
            if n.network() != n {
                return Err(malformed("a cidr with bits set to the right of its mask"));
            }
            Value::Cidr(n)
        }
        Remote::Numeric { mantissa, scale } => Value::Numeric(
            Decimal::new(mantissa, u32::from(scale)).map_err(|e| malformed(&e.message))?,
        ),
        Remote::Date(d) => Value::Date(d),
        Remote::Timestamp(t) => Value::Timestamp(t),
        Remote::TimestampTz(t) => Value::TimestampTz(t),
        Remote::Interval {
            months,
            days,
            micros,
        } => Value::Interval(Interval {
            months,
            days,
            micros,
        }),
        Remote::Array(items) => {
            let elem = match ty {
                Type::Array(e) => e.as_ref(),
                _ => &Type::Unknown,
            };
            Value::Array(
                items
                    .into_iter()
                    .map(|v| from_remote(v, elem))
                    .collect::<Result<_>>()?,
            )
        }
        Remote::Uuid(b) => registered("uuid", b.to_vec())?,
        Remote::Vector(v) => {
            registered("vector", v.iter().flat_map(|c| c.to_le_bytes()).collect())?
        }
        Remote::SparseVector {
            dims,
            indices,
            values,
        } => {
            // Its binary form: dimensions, count, positions, values.
            let mut b = Vec::with_capacity(8 + 8 * indices.len());
            b.extend_from_slice(&dims.to_le_bytes());
            b.extend_from_slice(&(indices.len() as u32).to_le_bytes());
            indices
                .iter()
                .for_each(|i| b.extend_from_slice(&i.to_le_bytes()));
            values
                .iter()
                .for_each(|v| b.extend_from_slice(&v.to_le_bytes()));
            registered("sparsevec", b)?
        }
        Remote::Json(text) => registered("json", text.into_bytes())?,
        Remote::Other { type_name, bytes } => registered(&type_name, bytes)?,
    })
}

/// A result column's type as nucleus-sql's (an enum's values come as
/// text; an unknown type's too).
pub fn data_type(ty: &Type) -> Result<DataType> {
    Ok(match ty {
        Type::Bool => DataType::Bool,
        Type::SmallInt => DataType::SmallInt,
        Type::Integer => DataType::Integer,
        Type::Int => DataType::BigInt,
        Type::Real => DataType::Real,
        Type::Float => DataType::Float,
        Type::Text | Type::Unknown | Type::Enum(_) => DataType::Text,
        Type::Char => DataType::Char,
        Type::Bytea => DataType::Bytea,
        Type::Time => DataType::Time,
        Type::Inet => DataType::Inet,
        Type::Cidr => DataType::Cidr,
        Type::Numeric => DataType::Numeric,
        Type::Date => DataType::Date,
        Type::Timestamp => DataType::Timestamp,
        Type::TimestampTz => DataType::TimestampTz,
        Type::Interval => DataType::Interval,
        Type::Array(e) => data_type(e)?
            .array_of()
            .ok_or_else(|| cannot_cross(format!("an array of {e:?}")))?,
        Type::Uuid => ext_type("uuid")?,
        Type::Vector => ext_type("vector")?,
        Type::SparseVector => ext_type("sparsevec")?,
        Type::Json => ext_type("json")?,
        Type::Other(name) => ext_type(name)?,
    })
}

/// A type as `nc_catalog.columns` writes it (`bigint`, `varchar(20)`,
/// `numeric(10,2)`, `vector(3)`, `text[]`): built-in names, then the
/// registered types `registry` knows; anything else — an enum of the
/// remote database — is read as text.
pub fn type_named(text: &str, registry: &Registry) -> DataType {
    let t = text.trim();
    if let Some(elem) = t.strip_suffix("[]") {
        return type_named(elem, registry)
            .array_of()
            .unwrap_or(DataType::Text);
    }
    let base = t.split('(').next().unwrap_or(t).trim();
    match base.to_ascii_lowercase().as_str() {
        "boolean" | "bool" => DataType::Bool,
        "smallint" | "int2" => DataType::SmallInt,
        "integer" | "int" | "int4" => DataType::Integer,
        "bigint" | "int8" => DataType::BigInt,
        "real" | "float4" => DataType::Real,
        "double precision" | "float8" | "float" => DataType::Float,
        "text" | "varchar" | "character varying" => DataType::Text,
        "char" | "character" | "bpchar" => DataType::Char,
        "bytea" => DataType::Bytea,
        "numeric" | "decimal" => DataType::Numeric,
        "date" => DataType::Date,
        "time" | "time without time zone" => DataType::Time,
        "timestamp" | "timestamp without time zone" => DataType::Timestamp,
        "timestamptz" | "timestamp with time zone" => DataType::TimestampTz,
        "interval" => DataType::Interval,
        "inet" => DataType::Inet,
        "cidr" => DataType::Cidr,
        "record" => DataType::Record,
        _ => registry.type_named(base).unwrap_or(DataType::Text),
    }
}

/// The SQL a column is cast to: `CAST(x AS <this>)`.
pub fn type_sql(t: DataType) -> String {
    match t {
        // `character` alone is `char(1)`: text keeps the value whole.
        DataType::Char => "text".into(),
        DataType::Array(e) => format!("{}[]", type_sql(*e)),
        DataType::Ext(r) => r.name().to_string(),
        t => t.name().into(),
    }
}

/// An identifier quoted (`"Mixed ""Case"""`).
pub fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// A registered type's value from its binary form, checked as the server
/// checks a parameter's: by the type's binary input, else through its
/// text form (so the bytes kept are canonical).
fn registered(name: &str, bytes: Vec<u8>) -> Result<Value> {
    let t = TypeRef::named(name).ok_or_else(|| missing_type(name))?;
    match t.imp().wire_input(&bytes) {
        Some(v) => v,
        None => {
            let v = Value::ext(t, bytes);
            t.imp().input(&t.imp().output(&v))
        }
    }
    .map_err(|e| malformed(&format!("a {name}: {}", e.message)))
}

fn ext_type(name: &str) -> Result<DataType> {
    TypeRef::named(name)
        .map(DataType::Ext)
        .ok_or_else(|| missing_type(name))
}

fn missing_type(name: &str) -> Error {
    cannot_cross(format!(
        "a value of type \"{name}\", which this server does not have (its module is not linked in)"
    ))
}

/// An address and its mask length from [`Net::to_bytes`]'s form.
fn address(b: &[u8]) -> Option<(IpAddr, u8)> {
    let bits = *b.get(1)?;
    let addr = match b.first()? {
        4 => IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(b.get(2..6)?).ok()?)),
        6 => IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(b.get(2..18)?).ok()?)),
        _ => return None,
    };
    Some((addr, bits))
}

fn net(addr: IpAddr, bits: u8) -> Result<Net> {
    let mut b = vec![if addr.is_ipv4() { 4 } else { 6 }, bits];
    match addr {
        IpAddr::V4(a) => b.extend_from_slice(&a.octets()),
        IpAddr::V6(a) => b.extend_from_slice(&a.octets()),
    }
    Net::from_bytes(&b).ok_or_else(|| malformed("an address of a mask longer than its family's"))
}

fn cannot_cross(what: impl std::fmt::Display) -> Error {
    Error::feature(format!(
        "{what} cannot be sent to or read from another nucleus"
    ))
}

fn malformed(what: &str) -> Error {
    Error::invalid_text(format!("the remote server sent {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_cross_both_ways() {
        let values = [
            (Value::Null, Type::Text),
            (Value::Bool(true), Type::Bool),
            (Value::Int(-7), Type::Int),
            (Value::Real(1.5), Type::Real),
            (Value::Float(-0.25), Type::Float),
            (Value::Text("héllo".into()), Type::Text),
            (Value::Bytea(vec![0u8, 255, 7].into()), Type::Bytea),
            (
                Value::Numeric(Decimal::new(-12345, 2).unwrap()),
                Type::Numeric,
            ),
            (Value::Date(-3), Type::Date),
            (Value::Time(86_400_000_000), Type::Time),
            (Value::Timestamp(1), Type::Timestamp),
            (Value::TimestampTz(-1), Type::TimestampTz),
            (
                Value::Interval(Interval {
                    months: 1,
                    days: -2,
                    micros: 3,
                }),
                Type::Interval,
            ),
            (
                Value::Array(vec![Value::Int(1), Value::Null]),
                Type::Array(Box::new(Type::Int)),
            ),
        ];
        for (v, ty) in values {
            let back = from_remote(to_remote(&v).unwrap(), &ty).unwrap();
            assert_eq!(back, v);
        }
        // Addresses, both families.
        for text in ["10.1.2.3/8", "::1/128"] {
            let n = Net::from_bytes(&{
                let (a, bits) = text.split_once('/').unwrap();
                let a: IpAddr = a.parse().unwrap();
                let mut b = vec![if a.is_ipv4() { 4 } else { 6 }, bits.parse().unwrap()];
                match a {
                    IpAddr::V4(x) => b.extend_from_slice(&x.octets()),
                    IpAddr::V6(x) => b.extend_from_slice(&x.octets()),
                }
                b
            })
            .unwrap();
            let v = Value::Inet(n);
            assert_eq!(from_remote(to_remote(&v).unwrap(), &Type::Inet).unwrap(), v);
        }
        // char(n): text on the wire, char again by its column's type; its
        // blanks not sent as a parameter.
        assert_eq!(
            from_remote(Remote::Text("ab  ".into()), &Type::Char).unwrap(),
            Value::Char("ab  ".into())
        );
        assert_eq!(
            to_remote(&Value::Char("ab  ".into())).unwrap(),
            Remote::Text("ab".into())
        );
        // A record cannot be a parameter; a time past midnight is refused.
        assert_eq!(
            to_remote(&Value::Record(vec![Value::Int(1)].into()))
                .unwrap_err()
                .code,
            "0A000"
        );
        assert_eq!(
            from_remote(Remote::Time(-1), &Type::Time).unwrap_err().code,
            "22P02"
        );
    }

    #[test]
    fn catalog_type_names() {
        let r = Registry::builtin();
        assert_eq!(type_named("bigint", &r), DataType::BigInt);
        assert_eq!(type_named("varchar(20)", &r), DataType::Text);
        assert_eq!(type_named("char(3)", &r), DataType::Char);
        assert_eq!(type_named("numeric(10,2)", &r), DataType::Numeric);
        assert_eq!(type_named("time without time zone", &r), DataType::Time);
        assert_eq!(type_named("text[]", &r), DataType::Array(&DataType::Text));
        assert_eq!(type_named("mood", &r), DataType::Text);
        assert_eq!(type_sql(DataType::Char), "text");
        assert_eq!(type_sql(DataType::Float), "double precision");
    }
}
