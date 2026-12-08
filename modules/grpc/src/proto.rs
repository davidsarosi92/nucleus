// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Protocol Buffers' wire format, the little `nucleus.v1` needs: varints,
//! 64-bit fixed values, length-delimited fields — written and read by
//! hand, unknown fields skipped.

use nucleus_sql::ext::{OutColumn, Value};

/// A message being written.
#[derive(Debug, Default, Clone)]
pub struct Writer(pub Vec<u8>);

impl Writer {
    fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push(v as u8 | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }

    fn tag(&mut self, field: u32, wire: u8) {
        self.varint(((field as u64) << 3) | wire as u64);
    }

    /// A varint field (`int64`, `bool`), written even when 0.
    pub fn int(&mut self, field: u32, v: i64) {
        self.tag(field, 0);
        self.varint(v as u64);
    }

    /// A `float`.
    pub fn float(&mut self, field: u32, v: f32) {
        self.tag(field, 5);
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    /// A `double`.
    pub fn double(&mut self, field: u32, v: f64) {
        self.tag(field, 1);
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    /// Bytes, a string, or a message.
    pub fn bytes(&mut self, field: u32, v: &[u8]) {
        self.tag(field, 2);
        self.varint(v.len() as u64);
        self.0.extend_from_slice(v);
    }
}

/// A field read: its number and value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Field<'a> {
    /// A varint.
    Varint(u64),
    /// 64 bits.
    Fixed64(u64),
    /// Length-delimited.
    Bytes(&'a [u8]),
    /// 32 bits.
    Fixed32(u32),
}

/// A message's fields, in order.
pub fn fields(mut b: &[u8]) -> Result<Vec<(u32, Field<'_>)>, &'static str> {
    fn varint(b: &mut &[u8]) -> Result<u64, &'static str> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let (&x, rest) = b.split_first().ok_or("a varint cut short")?;
            *b = rest;
            v |= ((x & 0x7f) as u64) << shift;
            if x & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err("a varint too long")
    }
    let mut out = Vec::new();
    while !b.is_empty() {
        let key = varint(&mut b)?;
        let field = (key >> 3) as u32;
        if field == 0 {
            return Err("field number 0");
        }
        let value = match key & 7 {
            0 => Field::Varint(varint(&mut b)?),
            1 => {
                let (v, rest) = b.split_at_checked(8).ok_or("a fixed64 cut short")?;
                b = rest;
                Field::Fixed64(u64::from_le_bytes(v.try_into().expect("8 bytes")))
            }
            2 => {
                let n = varint(&mut b)? as usize;
                let (v, rest) = b.split_at_checked(n).ok_or("a field cut short")?;
                b = rest;
                Field::Bytes(v)
            }
            5 => {
                let (v, rest) = b.split_at_checked(4).ok_or("a fixed32 cut short")?;
                b = rest;
                Field::Fixed32(u32::from_le_bytes(v.try_into().expect("4 bytes")))
            }
            _ => return Err("a wire type not known"),
        };
        out.push((field, value));
    }
    Ok(out)
}

/// `QueryRequest`: the statement and its parameters.
pub fn query_request(b: &[u8]) -> Result<(String, Vec<Value>), &'static str> {
    let mut sql = String::new();
    let mut params = Vec::new();
    for (n, f) in fields(b)? {
        match (n, f) {
            (1, Field::Bytes(s)) => {
                sql = std::str::from_utf8(s)
                    .map_err(|_| "sql is not UTF-8")?
                    .into();
            }
            (2, Field::Bytes(v)) => params.push(value(v)?),
            (1 | 2, _) => return Err("a field of another type"),
            _ => {}
        }
    }
    Ok((sql, params))
}

/// A `Value` read (none set: NULL; the last set wins, as proto3 says).
fn value(b: &[u8]) -> Result<Value, &'static str> {
    let mut v = Value::Null;
    for (n, f) in fields(b)? {
        v = match (n, f) {
            (1, Field::Varint(_)) => Value::Null,
            (2, Field::Varint(x)) => Value::Bool(x != 0),
            (3, Field::Varint(x)) => Value::Int(x as i64),
            (4, Field::Fixed64(x)) => Value::Float(f64::from_bits(x)),
            (5, Field::Bytes(s)) => Value::Text(
                std::str::from_utf8(s)
                    .map_err(|_| "a text value not UTF-8")?
                    .into(),
            ),
            (6, Field::Bytes(s)) => Value::Bytea(s.into()),
            (1..=6, _) => return Err("a value of another wire type"),
            _ => continue,
        };
    }
    Ok(v)
}

/// A `Value` written: the SQL types protobuf has as themselves, the
/// others as their text.
pub fn put_value(w: &mut Writer, field: u32, v: &Value) {
    let mut m = Writer::default();
    match v {
        Value::Null => m.int(1, 1),
        Value::Bool(b) => m.int(2, *b as i64),
        Value::Int(i) => m.int(3, *i),
        Value::Float(x) => m.double(4, *x),
        Value::Real(x) => m.double(4, *x as f64),
        Value::Text(s) | Value::Char(s) => m.bytes(5, s.as_bytes()),
        Value::Bytea(b) => m.bytes(6, b),
        other => m.bytes(5, other.render().as_bytes()),
    }
    w.bytes(field, &m.0);
}

/// A `Row` written as field `field`.
pub fn put_row(w: &mut Writer, field: u32, row: &[Value]) {
    let mut r = Writer::default();
    for v in row {
        put_value(&mut r, 1, v);
    }
    w.bytes(field, &r.0);
}

/// `Column`s written as field `field`.
pub fn put_columns(w: &mut Writer, field: u32, columns: &[OutColumn]) {
    for c in columns {
        let mut m = Writer::default();
        m.bytes(1, c.name.as_bytes());
        m.bytes(2, c.ty.to_string().as_bytes());
        w.bytes(field, &m.0);
    }
}

/// A message framed as gRPC sends it: uncompressed, its length first.
pub fn framed(message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + message.len());
    out.push(0);
    out.extend_from_slice(&(message.len() as u32).to_be_bytes());
    out.extend_from_slice(message);
    out
}

/// The next whole message of a stream of them (`buf`: the bytes come so
/// far; the message taken from it), if it has come; one past `most`
/// bytes, or compressed, refused.
pub fn take_message(buf: &mut Vec<u8>, most: usize) -> Result<Option<Vec<u8>>, &'static str> {
    if buf.len() < 5 {
        return Ok(None);
    }
    if buf[0] != 0 {
        return Err("a compressed message (no compression is taken)");
    }
    let n = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if n > most {
        return Err("a message past the limit");
    }
    if buf.len() < 5 + n {
        return Ok(None);
    }
    let message = buf[5..5 + n].to_vec();
    buf.drain(..5 + n);
    Ok(Some(message))
}

/// The one message of a request's body.
pub fn unframe(body: &[u8]) -> Result<&[u8], &'static str> {
    let (head, rest) = body
        .split_at_checked(5)
        .ok_or("a message's prefix cut short")?;
    if head[0] != 0 {
        return Err("a compressed message (no compression is taken)");
    }
    let n = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if rest.len() != n {
        return Err("one message expected, its length as said");
    }
    Ok(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_both_ways() {
        let mut w = Writer::default();
        w.bytes(1, b"SELECT $1, $2");
        for v in [
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Int(-3),
            Value::Int(0),
            Value::Float(2.5),
            Value::Text("é".into()),
            Value::Bytea(vec![0u8, 255].into()),
        ] {
            put_value(&mut w, 2, &v);
        }
        // A field not known, skipped.
        w.int(9, 7);
        let (sql, params) = query_request(&w.0).unwrap();
        assert_eq!(sql, "SELECT $1, $2");
        assert_eq!(
            params,
            [
                Value::Null,
                Value::Bool(true),
                Value::Bool(false),
                Value::Int(-3),
                Value::Int(0),
                Value::Float(2.5),
                Value::Text("é".into()),
                Value::Bytea(vec![0u8, 255].into()),
            ]
        );
        // An empty Value is NULL; a real becomes a double.
        assert_eq!(query_request(&[0x12, 0x00]).unwrap().1, [Value::Null]);
        let mut w = Writer::default();
        put_value(&mut w, 2, &Value::Real(0.5));
        assert_eq!(query_request(&w.0).unwrap().1, [Value::Float(0.5)]);
        // Malformed: cut short, a wrong wire type, field 0, not UTF-8.
        for bad in [
            &[0x0a, 0x05, b'a'][..],
            &[0x08, 0x01],
            &[0x00, 0x01],
            &[0x0a, 0x01, 0xff],
            &[0x12, 0x02, 0x18, 0x80],
            &[0x0f],
        ] {
            assert!(query_request(bad).is_err(), "{bad:?}");
        }
        assert_eq!(unframe(&framed(b"abc")).unwrap(), b"abc");
        assert!(unframe(&[1, 0, 0, 0, 0]).is_err());
        assert!(unframe(&[0, 0, 0, 0, 2, 1]).is_err());
        assert!(unframe(&[0, 0]).is_err());
    }
}
