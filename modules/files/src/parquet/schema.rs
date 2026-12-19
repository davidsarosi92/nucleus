// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The schema: Parquet's flattened tree of `SchemaElement`s made a tree,
//! each node's definition and repetition levels, and each leaf's
//! conversion of its physical values into nucleus's [`Value`]s.
//!
//! Types follow `LogicalTypes.md`: the `LogicalType` annotation when
//! there is one (and it fits the physical type — otherwise it is ignored,
//! as the specification asks), else the legacy `ConvertedType`, else the
//! physical type.

use nucleus_sql::ext::Decimal;
use nucleus_sql::ext::{DataType, Value};

use super::meta::{Logical, SchemaElement, Unit};
use crate::{Result, corrupt};

/// Physical types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Physical {
    Boolean,
    Int32,
    Int64,
    Int96,
    Float,
    Double,
    ByteArray,
    FixedLenByteArray(usize),
}

/// Field repetition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Repetition {
    Required,
    Optional,
    Repeated,
}

/// A schema node.
#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub(crate) name: String,
    pub(crate) repetition: Repetition,
    /// The definition level at which this node is present.
    pub(crate) def: u16,
    /// The repetition level of this node's repeated ancestor-or-self.
    pub(crate) rep: u16,
    pub(crate) children: Vec<usize>,
    /// The leaf's index, for a primitive.
    pub(crate) leaf: Option<usize>,
    /// The first leaf under this node.
    pub(crate) first_leaf: usize,
    /// The leaves under this node: `first_leaf..end_leaf`.
    pub(crate) end_leaf: usize,
    pub(crate) list: bool,
    pub(crate) map: bool,
    /// The element's field id, if written.
    pub(crate) field_id: Option<i32>,
}

/// How a leaf's physical values become [`Value`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Conv {
    Bool,
    /// A signed integer of `bits` (8, 16, 32, 64) as an integer.
    Int(u8),
    /// An unsigned integer of `bits` (its physical value's bits taken
    /// unsigned).
    UInt(u8),
    Real,
    Float,
    /// FLOAT16 in a 2-byte FIXED_LEN_BYTE_ARRAY, as a `real`.
    Float16,
    /// UTF-8 text.
    Text,
    Bytes,
    /// A 16-byte UUID, as its text form.
    Uuid,
    /// A decimal with this scale (and precision: over 38 digits, text).
    Decimal {
        scale: u8,
        precision: u16,
    },
    /// Days since 1970-01-01.
    Date,
    Time(Unit),
    Timestamp {
        unit: Unit,
        utc: bool,
    },
    /// Legacy INT96 timestamps: nanoseconds of the day, then the Julian
    /// day.
    Int96,
    /// INTERVAL: months, days, milliseconds (each unsigned 32-bit).
    Interval,
    /// Only NULLs (`UNKNOWN`).
    Null,
}

impl Conv {
    /// The SQL type of the values.
    pub(crate) fn data_type(self) -> DataType {
        match self {
            Conv::Bool => DataType::Bool,
            Conv::Int(8 | 16) | Conv::UInt(8) => DataType::SmallInt,
            Conv::Int(32) | Conv::UInt(16) => DataType::Integer,
            Conv::Int(_) | Conv::UInt(32) => DataType::BigInt,
            Conv::UInt(_) => DataType::Numeric,
            Conv::Real | Conv::Float16 => DataType::Real,
            Conv::Float => DataType::Float,
            Conv::Text | Conv::Uuid | Conv::Null => DataType::Text,
            Conv::Bytes => DataType::Bytea,
            Conv::Decimal { precision, .. } if precision > 38 => DataType::Text,
            Conv::Decimal { .. } => DataType::Numeric,
            Conv::Date => DataType::Date,
            Conv::Time(_) => DataType::Time,
            Conv::Timestamp { utc: true, .. } => DataType::TimestampTz,
            Conv::Timestamp { utc: false, .. } | Conv::Int96 => DataType::Timestamp,
            Conv::Interval => DataType::Interval,
        }
    }
}

/// A leaf column: a primitive at the end of a path.
#[derive(Clone, Debug)]
pub(crate) struct Leaf {
    pub(crate) physical: Physical,
    pub(crate) max_def: u16,
    pub(crate) max_rep: u16,
    pub(crate) conv: Conv,
    /// The values' sort order for statistics.
    pub(crate) order: SortOrder,
    pub(crate) path: Vec<String>,
}

/// The order `LogicalTypes.md` and `ColumnOrder` give a type's values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SortOrder {
    Signed,
    Unsigned,
    Undefined,
}

/// The schema as a tree.
#[derive(Clone, Debug)]
pub(crate) struct Schema {
    pub(crate) nodes: Vec<Node>,
    pub(crate) leaves: Vec<Leaf>,
    /// The root's children: the top-level columns.
    pub(crate) top: Vec<usize>,
}

fn physical(e: &SchemaElement) -> Result<Physical> {
    Ok(match e.ty {
        Some(0) => Physical::Boolean,
        Some(1) => Physical::Int32,
        Some(2) => Physical::Int64,
        Some(3) => Physical::Int96,
        Some(4) => Physical::Float,
        Some(5) => Physical::Double,
        Some(6) => Physical::ByteArray,
        Some(7) => {
            let n = e.type_length.unwrap_or(-1);
            if n < 0 {
                return Err(corrupt(format!("column {} has no fixed length", e.name)));
            }
            Physical::FixedLenByteArray(n as usize)
        }
        t => {
            return Err(corrupt(format!(
                "column {} has physical type {t:?}",
                e.name
            )));
        }
    })
}

/// The leaf's conversion and sort order.
fn conv(e: &SchemaElement, p: Physical) -> (Conv, SortOrder) {
    use Physical as P;
    use SortOrder::*;
    let decimal_fits = |precision: i32, scale: i32| -> Option<Conv> {
        let ok = precision > 0
            && (0..=precision).contains(&scale)
            && match p {
                P::Int32 => precision <= 9,
                P::Int64 => precision <= 18,
                P::FixedLenByteArray(n) => n > 0,
                P::ByteArray => true,
                _ => false,
            };
        ok.then_some(Conv::Decimal {
            scale: scale.min(255) as u8,
            precision: precision.min(u16::MAX as i32) as u16,
        })
    };
    let by_logical = |l: &Logical| -> Option<(Conv, SortOrder)> {
        Some(match (l, p) {
            (Logical::String | Logical::Enum | Logical::Json, P::ByteArray) => {
                (Conv::Text, Unsigned)
            }
            (Logical::Bson, P::ByteArray) => (Conv::Bytes, Unsigned),
            (Logical::Uuid, P::FixedLenByteArray(16)) => (Conv::Uuid, Unsigned),
            (Logical::Float16, P::FixedLenByteArray(2)) => (Conv::Float16, Signed),
            (Logical::Decimal { scale, precision }, _) => {
                (decimal_fits(*precision, *scale)?, Signed)
            }
            (Logical::Date, P::Int32) => (Conv::Date, Signed),
            (
                Logical::Time {
                    unit: Some(Unit::Millis),
                    ..
                },
                P::Int32,
            ) => (Conv::Time(Unit::Millis), Signed),
            (
                Logical::Time {
                    unit: Some(u @ (Unit::Micros | Unit::Nanos)),
                    ..
                },
                P::Int64,
            ) => (Conv::Time(*u), Signed),
            (Logical::Timestamp { utc, unit: Some(u) }, P::Int64 | P::FixedLenByteArray(12)) => (
                Conv::Timestamp {
                    unit: *u,
                    utc: *utc,
                },
                Signed,
            ),
            (
                Logical::Integer {
                    bits: b @ (8 | 16 | 32),
                    signed,
                },
                P::Int32,
            ) => {
                if *signed {
                    (Conv::Int(*b as u8), Signed)
                } else {
                    (Conv::UInt(*b as u8), Unsigned)
                }
            }
            (Logical::Integer { bits: 64, signed }, P::Int64) => {
                if *signed {
                    (Conv::Int(64), Signed)
                } else {
                    (Conv::UInt(64), Unsigned)
                }
            }
            (Logical::Unknown, _) => (Conv::Null, Undefined),
            _ => return None,
        })
    };
    let by_converted = |c: i32| -> Option<(Conv, SortOrder)> {
        Some(match (c, p) {
            (0 | 4 | 19, P::ByteArray) => (Conv::Text, Unsigned), // UTF8, ENUM, JSON
            (20, P::ByteArray) => (Conv::Bytes, Unsigned),        // BSON
            (5, _) => (
                decimal_fits(e.precision.unwrap_or(0), e.scale.unwrap_or(0))?,
                Signed,
            ),
            (6, P::Int32) => (Conv::Date, Signed),
            (7, P::Int32) => (Conv::Time(Unit::Millis), Signed),
            (8, P::Int64) => (Conv::Time(Unit::Micros), Signed),
            (9, P::Int64) => (
                Conv::Timestamp {
                    unit: Unit::Millis,
                    utc: true,
                },
                Signed,
            ),
            (10, P::Int64) => (
                Conv::Timestamp {
                    unit: Unit::Micros,
                    utc: true,
                },
                Signed,
            ),
            (11, P::Int32) => (Conv::UInt(8), Unsigned),
            (12, P::Int32) => (Conv::UInt(16), Unsigned),
            (13, P::Int32) => (Conv::UInt(32), Unsigned),
            (14, P::Int64) => (Conv::UInt(64), Unsigned),
            (15, P::Int32) => (Conv::Int(8), Signed),
            (16, P::Int32) => (Conv::Int(16), Signed),
            (17, P::Int32) => (Conv::Int(32), Signed),
            (18, P::Int64) => (Conv::Int(64), Signed),
            (21, P::FixedLenByteArray(12)) => (Conv::Interval, Undefined),
            _ => return None,
        })
    };
    let annotated = match &e.logical {
        // A logical type this reader knows, on a physical type it fits.
        Some(l) => by_logical(l),
        None => e.converted.and_then(by_converted),
    };
    annotated.unwrap_or(match p {
        P::Boolean => (Conv::Bool, Signed),
        P::Int32 => (Conv::Int(32), Signed),
        P::Int64 => (Conv::Int(64), Signed),
        P::Int96 => (Conv::Int96, Undefined),
        P::Float => (Conv::Real, Signed),
        P::Double => (Conv::Float, Signed),
        P::ByteArray | P::FixedLenByteArray(_) => (Conv::Bytes, Unsigned),
    })
}

impl Schema {
    pub(crate) fn new(elements: &[SchemaElement]) -> Result<Schema> {
        let root = elements.first().ok_or_else(|| corrupt("empty schema"))?;
        let mut s = Schema {
            nodes: Vec::new(),
            leaves: Vec::new(),
            top: Vec::new(),
        };
        s.nodes.push(Node {
            name: root.name.clone(),
            repetition: Repetition::Required,
            def: 0,
            rep: 0,
            children: Vec::new(),
            leaf: None,
            first_leaf: 0,
            end_leaf: 0,
            list: false,
            map: false,
            field_id: None,
        });
        let mut next = 1;
        let n = root.num_children.unwrap_or(0);
        for _ in 0..n {
            let c = s.add(elements, &mut next, 0, Vec::new(), 1)?;
            s.nodes[0].children.push(c);
        }
        if next != elements.len() {
            return Err(corrupt("schema elements left over"));
        }
        s.nodes[0].end_leaf = s.leaves.len();
        s.top = s.nodes[0].children.clone();
        Ok(s)
    }

    fn add(
        &mut self,
        el: &[SchemaElement],
        next: &mut usize,
        parent: usize,
        path: Vec<String>,
        depth: u32,
    ) -> Result<usize> {
        if depth > 100 {
            return Err(corrupt("schema nested too deep"));
        }
        let e = el.get(*next).ok_or_else(|| corrupt("schema ends early"))?;
        *next += 1;
        let repetition = match e.repetition {
            Some(0) | None => Repetition::Required,
            Some(1) => Repetition::Optional,
            Some(2) => Repetition::Repeated,
            Some(r) => return Err(corrupt(format!("repetition {r}"))),
        };
        let p = &self.nodes[parent];
        let def = p.def + u16::from(repetition != Repetition::Required);
        let rep = p.rep + u16::from(repetition == Repetition::Repeated);
        let idx = self.nodes.len();
        let (list, map) = match (&e.logical, e.converted) {
            (Some(Logical::List), _) | (None, Some(3)) => (true, false),
            (Some(Logical::Map), _) | (None, Some(1 | 2)) => (false, true),
            _ => (false, false),
        };
        self.nodes.push(Node {
            name: e.name.clone(),
            repetition,
            def,
            rep,
            children: Vec::new(),
            leaf: None,
            first_leaf: self.leaves.len(),
            end_leaf: 0,
            list,
            map,
            field_id: e.field_id,
        });
        let mut path = path;
        path.push(e.name.clone());
        match e.num_children {
            Some(n) if n > 0 || e.ty.is_none() => {
                for _ in 0..n {
                    let c = self.add(el, next, idx, path.clone(), depth + 1)?;
                    self.nodes[idx].children.push(c);
                }
                if n == 0 {
                    return Err(corrupt(format!("group {} has no fields", e.name)));
                }
            }
            _ => {
                let physical = physical(e)?;
                let (conv, order) = conv(e, physical);
                self.nodes[idx].leaf = Some(self.leaves.len());
                self.leaves.push(Leaf {
                    physical,
                    max_def: def,
                    max_rep: rep,
                    conv,
                    order,
                    path,
                });
            }
        }
        self.nodes[idx].end_leaf = self.leaves.len();
        Ok(idx)
    }
}

/// The element of a list: per `LogicalTypes.md`'s backward-compatibility
/// rules, the repeated node itself (`true`: its occurrences are the
/// elements) or its one child (`false`).
pub(crate) fn list_element(s: &Schema, list: usize) -> Option<(usize, bool)> {
    let n = &s.nodes[list];
    let [r] = n.children[..] else { return None };
    let rn = &s.nodes[r];
    if rn.repetition != Repetition::Repeated {
        return None;
    }
    // Rule 1: a repeated primitive.  Rule 2: a repeated group of several
    // fields.  Rule 3: a group of one repeated field.  Rule 4: a group
    // named `array` or `<list>_tuple`.
    if rn.leaf.is_some() || rn.children.len() != 1 {
        return Some((r, true));
    }
    let c = rn.children[0];
    if s.nodes[c].repetition == Repetition::Repeated
        || rn.name == "array"
        || rn.name == format!("{}_tuple", n.name)
    {
        return Some((r, true));
    }
    // Rule 5: the 3-level list.
    Some((c, false))
}

/// The epoch days between 1970-01-01 (Parquet's) and 2000-01-01
/// (nucleus's).
pub(crate) const UNIX_TO_2000_DAYS: i64 = 10_957;
/// The same in microseconds.
pub(crate) const UNIX_TO_2000_MICROS: i64 = UNIX_TO_2000_DAYS * 86_400_000_000;
/// The Julian day of 1970-01-01 (INT96's days are Julian days).
const JULIAN_UNIX: i64 = 2_440_588;

fn overflow(what: &str) -> crate::Error {
    corrupt(format!("{what} out of range"))
}

fn le_i128_signed(b: &[u8]) -> Option<i128> {
    // Two's complement, little-endian, at most 16 bytes.
    if b.is_empty() || b.len() > 16 {
        return None;
    }
    let mut buf = if b[b.len() - 1] & 0x80 != 0 {
        [0xffu8; 16]
    } else {
        [0u8; 16]
    };
    buf[..b.len()].copy_from_slice(b);
    Some(i128::from_le_bytes(buf))
}

/// A big-endian two's-complement integer (a decimal's unscaled value), or
/// `None` when it does not fit 128 bits.
pub(crate) fn be_i128(b: &[u8]) -> Option<i128> {
    if b.is_empty() {
        return Some(0);
    }
    let neg = b[0] & 0x80 != 0;
    // Leading sign bytes beyond 16 must be pure sign extension.
    let (head, tail) = b.split_at(b.len().saturating_sub(16));
    let fill = if neg { 0xff } else { 0 };
    if head.iter().any(|&x| x != fill) {
        return None;
    }
    if !head.is_empty() && (tail[0] & 0x80 != 0) != neg {
        return None;
    }
    let mut buf = [fill; 16];
    buf[16 - tail.len()..].copy_from_slice(tail);
    Some(i128::from_be_bytes(buf))
}

/// Text of a big-endian two's-complement integer of any length, scaled
/// (a decimal of more than 38 digits).
fn big_decimal_text(b: &[u8], scale: u8) -> String {
    // Magnitude in base 10^9 limbs by repeated division.
    let neg = b.first().is_some_and(|&x| x & 0x80 != 0);
    let mut mag: Vec<u8> = if neg {
        // Two's complement negation.
        let mut v: Vec<u8> = b.iter().map(|&x| !x).collect();
        for x in v.iter_mut().rev() {
            let (s, c) = x.overflowing_add(1);
            *x = s;
            if !c {
                break;
            }
        }
        v
    } else {
        b.to_vec()
    };
    let mut digits = Vec::new();
    while mag.iter().any(|&x| x != 0) {
        let mut rem = 0u32;
        for x in mag.iter_mut() {
            let cur = (rem << 8) | u32::from(*x);
            *x = (cur / 10) as u8;
            rem = cur % 10;
        }
        digits.push(b'0' + rem as u8);
    }
    let scale = usize::from(scale);
    while digits.len() <= scale {
        digits.push(b'0');
    }
    digits.reverse();
    let mut s = String::from(if neg { "-" } else { "" });
    let point = digits.len() - scale;
    s.push_str(std::str::from_utf8(&digits[..point]).expect("digits"));
    if scale > 0 {
        s.push('.');
        s.push_str(std::str::from_utf8(&digits[point..]).expect("digits"));
    }
    s
}

fn decimal(m: i128, scale: u8, precision: u16) -> Result<Value> {
    if precision > 38 {
        let b = m.to_be_bytes();
        return Ok(Value::Text(big_decimal_text(&b, scale)));
    }
    Decimal::new(m, u32::from(scale))
        .map(Value::Numeric)
        .map_err(|_| overflow("decimal"))
}

fn uuid_text(b: &[u8]) -> String {
    let mut s = String::with_capacity(36);
    for (i, x) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// IEEE 754 half precision to single.
pub(crate) fn f16_to_f32(h: u16) -> f32 {
    let sign = u32::from(h >> 15) << 31;
    let exp = i32::from((h >> 10) & 0x1f);
    let frac = u32::from(h & 0x3ff);
    let bits = match exp {
        0 if frac == 0 => sign,
        0 => {
            // Subnormal: normalise.
            let mut e = -14i32;
            let mut f = frac;
            while f & 0x400 == 0 {
                f <<= 1;
                e -= 1;
            }
            sign | (((e + 127) as u32) << 23) | ((f & 0x3ff) << 13)
        }
        31 => sign | 0x7f80_0000 | (frac << 13),
        _ => sign | (((exp - 15 + 127) as u32) << 23) | (frac << 13),
    };
    f32::from_bits(bits)
}

/// A physical value, borrowed.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Raw<'a> {
    Bool(bool),
    I32(i32),
    I64(i64),
    I96(&'a [u8]),
    F32(f32),
    F64(f64),
    Bytes(&'a [u8]),
}

fn scale_time(v: i64, unit: Unit) -> i64 {
    match unit {
        Unit::Millis => v.saturating_mul(1000),
        Unit::Micros => v,
        Unit::Nanos => v.div_euclid(1000),
    }
}

impl Conv {
    /// The value of a physical value.
    pub(crate) fn value(self, raw: Raw<'_>) -> Result<Value> {
        use Raw as R;
        Ok(match (self, raw) {
            (Conv::Bool, R::Bool(b)) => Value::Bool(b),
            (Conv::Int(_), R::I32(v)) => Value::Int(i64::from(v)),
            (Conv::Int(_), R::I64(v)) => Value::Int(v),
            (Conv::UInt(_), R::I32(v)) => Value::Int(i64::from(v as u32)),
            (Conv::UInt(_), R::I64(v)) => Value::Numeric(
                Decimal::new(i128::from(v as u64), 0).map_err(|_| overflow("integer"))?,
            ),
            (Conv::Real, R::F32(v)) => Value::Real(v),
            (Conv::Float, R::F64(v)) => Value::Float(v),
            (Conv::Float16, R::Bytes(b)) if b.len() == 2 => {
                Value::Real(f16_to_f32(u16::from_le_bytes([b[0], b[1]])))
            }
            (Conv::Text, R::Bytes(b)) => Value::Text(match std::str::from_utf8(b) {
                Ok(s) => s.to_owned(),
                Err(_) => String::from_utf8_lossy(b).into_owned(),
            }),
            (Conv::Bytes, R::Bytes(b)) => Value::Bytea(b.into()),
            (Conv::Bytes, R::I96(b)) => Value::Bytea(b.into()),
            (Conv::Uuid, R::Bytes(b)) if b.len() == 16 => Value::Text(uuid_text(b)),
            (Conv::Decimal { scale, precision }, R::I32(v)) => {
                decimal(i128::from(v), scale, precision)?
            }
            (Conv::Decimal { scale, precision }, R::I64(v)) => {
                decimal(i128::from(v), scale, precision)?
            }
            (Conv::Decimal { scale, precision }, R::Bytes(b)) => match be_i128(b) {
                Some(m) => decimal(m, scale, precision)?,
                None if precision > 38 => Value::Text(big_decimal_text(b, scale)),
                None => return Err(overflow("decimal")),
            },
            (Conv::Date, R::I32(v)) => Value::Date(
                i32::try_from(i64::from(v) - UNIX_TO_2000_DAYS).map_err(|_| overflow("date"))?,
            ),
            (Conv::Time(u), R::I32(v)) => Value::Time(scale_time(i64::from(v), u)),
            (Conv::Time(u), R::I64(v)) => Value::Time(scale_time(v, u)),
            (Conv::Timestamp { unit, utc }, r) => {
                let units: i128 = match r {
                    R::I64(v) => i128::from(v),
                    R::Bytes(b) if b.len() == 12 => {
                        le_i128_signed(b).ok_or_else(|| overflow("timestamp"))?
                    }
                    _ => return Err(mismatch(self, raw)),
                };
                let micros = match unit {
                    Unit::Millis => units
                        .checked_mul(1000)
                        .ok_or_else(|| overflow("timestamp"))?,
                    Unit::Micros => units,
                    Unit::Nanos => units.div_euclid(1000),
                };
                let t = i64::try_from(micros - i128::from(UNIX_TO_2000_MICROS))
                    .map_err(|_| overflow("timestamp"))?;
                if utc {
                    Value::TimestampTz(t)
                } else {
                    Value::Timestamp(t)
                }
            }
            (Conv::Int96, R::I96(b)) => {
                // Days and nanoseconds combined with wrapping arithmetic,
                // as Spark wrote them: a timestamp whose Julian
                // microseconds overflowed 64 bits on writing comes back
                // whole.
                let nanos = i64::from_le_bytes(b[..8].try_into().expect("8 bytes"));
                let day = i64::from(i32::from_le_bytes(b[8..12].try_into().expect("4 bytes")));
                let unix = day
                    .wrapping_mul(86_400_000_000)
                    .wrapping_add(nanos.div_euclid(1000))
                    .wrapping_sub(JULIAN_UNIX * 86_400_000_000);
                Value::Timestamp(
                    unix.checked_sub(UNIX_TO_2000_MICROS)
                        .ok_or_else(|| overflow("timestamp"))?,
                )
            }
            (Conv::Interval, R::Bytes(b)) if b.len() == 12 => {
                let u = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().expect("4 bytes"));
                Value::Interval(nucleus_sql::ext::Interval {
                    months: i32::try_from(u(0)).map_err(|_| overflow("interval"))?,
                    days: i32::try_from(u(4)).map_err(|_| overflow("interval"))?,
                    micros: i64::from(u(8)) * 1000,
                })
            }
            (Conv::Null, _) => Value::Null,
            _ => return Err(mismatch(self, raw)),
        })
    }
}

/// How a leaf's values are decoded straight into a column
/// ([`Conv::typed`]): the vectorized executor's vector for their type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Typed {
    /// `boolean`s.
    Bool,
    /// Integers (as `bigint`s).
    Int,
    /// `double precision`.
    Float,
    /// UTF-8 text.
    Text,
    /// A date's days or a time's or timestamp's microseconds (since
    /// 2000-01-01), the integer [`Conv::int`] gives.
    Time,
    /// A decimal's mantissas at the leaf's scale (precision 18 at most).
    Dec,
    /// Values ([`Conv::value`]).
    Values,
}

impl Conv {
    /// How values of `physical` with this conversion are decoded into a
    /// column.
    pub(crate) fn typed(self, physical: Physical) -> Typed {
        match (self, physical) {
            (Conv::Bool, Physical::Boolean) => Typed::Bool,
            (Conv::Int(_), Physical::Int32 | Physical::Int64) => Typed::Int,
            (Conv::UInt(8 | 16 | 32), Physical::Int32) => Typed::Int,
            (Conv::Float, Physical::Double) => Typed::Float,
            (Conv::Text, Physical::ByteArray) => Typed::Text,
            (Conv::Date, Physical::Int32) => Typed::Time,
            (Conv::Time(_), Physical::Int32 | Physical::Int64) => Typed::Time,
            (Conv::Timestamp { .. }, Physical::Int64) => Typed::Time,
            (Conv::Decimal { precision, .. }, Physical::Int32 | Physical::Int64)
                if precision <= 18 =>
            {
                Typed::Dec
            }
            _ => Typed::Values,
        }
    }

    /// The integer of a physical integer for [`Typed::Int`],
    /// [`Typed::Time`] and [`Typed::Dec`]: what [`Conv::value`] makes a
    /// value of.
    #[inline]
    pub(crate) fn int(self, v: i64) -> Result<i64> {
        Ok(match self {
            Conv::Int(_) | Conv::Decimal { .. } => v,
            Conv::UInt(_) => i64::from(v as u32),
            Conv::Date => {
                let d = v - UNIX_TO_2000_DAYS;
                if i32::try_from(d).is_err() {
                    return Err(overflow("date"));
                }
                d
            }
            Conv::Time(u) => scale_time(v, u),
            Conv::Timestamp { unit, .. } => {
                let micros = match unit {
                    Unit::Millis => v.checked_mul(1000).ok_or_else(|| overflow("timestamp"))?,
                    Unit::Micros => v,
                    Unit::Nanos => v.div_euclid(1000),
                };
                micros
                    .checked_sub(UNIX_TO_2000_MICROS)
                    .ok_or_else(|| overflow("timestamp"))?
            }
            c => return Err(corrupt(format!("an integer for a {c:?} column"))),
        })
    }

    /// The decimal scale of [`Typed::Dec`]'s mantissas.
    pub(crate) fn scale(self) -> u32 {
        match self {
            Conv::Decimal { scale, .. } => u32::from(scale),
            _ => 0,
        }
    }
}

fn mismatch(c: Conv, r: Raw<'_>) -> crate::Error {
    corrupt(format!("value {r:?} does not fit the column's type {c:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn big_endian_decimals() {
        assert_eq!(be_i128(&[0x00, 0x64]), Some(100));
        assert_eq!(be_i128(&[0xff, 0x9c]), Some(-100));
        assert_eq!(be_i128(&[0xff; 20]), Some(-1));
        let mut b = vec![0u8; 4];
        b.extend_from_slice(&[0x7f; 16]);
        assert_eq!(be_i128(&b), Some(i128::from_be_bytes([0x7f; 16])));
        b[3] = 1;
        assert_eq!(be_i128(&b), None);
        assert_eq!(be_i128(&[]), Some(0));
        assert_eq!(big_decimal_text(&[0x00, 0x64], 1), "10.0");
        assert_eq!(big_decimal_text(&[0xff, 0x9c], 3), "-0.100");
        assert_eq!(
            big_decimal_text(&[0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0),
            "340282366920938463463374607431768211456"
        );
    }

    #[test]
    fn half_floats() {
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0xc000), -2.0);
        assert_eq!(f16_to_f32(0x7bff), 65504.0);
        assert_eq!(f16_to_f32(0x0001), 2f32.powi(-24));
        assert!(f16_to_f32(0x7e00).is_nan());
        assert_eq!(f16_to_f32(0xfc00), f32::NEG_INFINITY);
        assert_eq!(f16_to_f32(0x8000).to_bits(), (-0.0f32).to_bits());
    }

    #[test]
    fn temporal_conversions() {
        assert_eq!(Conv::Date.value(Raw::I32(10_957)).unwrap(), Value::Date(0));
        assert_eq!(Conv::Date.value(Raw::I32(0)).unwrap(), Value::Date(-10_957));
        let ts = |unit, v| {
            Conv::Timestamp { unit, utc: false }
                .value(Raw::I64(v))
                .unwrap()
        };
        assert_eq!(ts(Unit::Micros, 946_684_800_000_000), Value::Timestamp(0));
        assert_eq!(ts(Unit::Millis, 946_684_800_001), Value::Timestamp(1000));
        assert_eq!(
            ts(Unit::Nanos, 946_684_800_000_001_999),
            Value::Timestamp(1)
        );
        assert_eq!(
            ts(Unit::Nanos, -1),
            Value::Timestamp(-1 - UNIX_TO_2000_MICROS)
        );
        // INT96: 2000-01-01 plus one second and 1500 ns.
        let mut b = 1_000_001_500i64.to_le_bytes().to_vec();
        b.extend_from_slice(&((JULIAN_UNIX + UNIX_TO_2000_DAYS) as i32).to_le_bytes());
        assert_eq!(
            Conv::Int96.value(Raw::I96(&b)).unwrap(),
            Value::Timestamp(1_000_001)
        );
        assert_eq!(
            Conv::Time(Unit::Millis).value(Raw::I32(1500)).unwrap(),
            Value::Time(1_500_000)
        );
    }

    #[test]
    fn uuids_and_unsigned() {
        let b: Vec<u8> = (0u8..16).collect();
        assert_eq!(
            Conv::Uuid.value(Raw::Bytes(&b)).unwrap(),
            Value::Text("00010203-0405-0607-0809-0a0b0c0d0e0f".into())
        );
        assert_eq!(
            Conv::UInt(32).value(Raw::I32(-1)).unwrap(),
            Value::Int(4_294_967_295)
        );
        assert_eq!(
            Conv::UInt(64).value(Raw::I64(-1)).unwrap().render(),
            "18446744073709551615"
        );
    }
}
