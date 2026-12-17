// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Thrift's compact protocol, the reading half and only what Parquet's
//! metadata needs (Apache Thrift's `thrift-compact-protocol.md`): field
//! headers with id deltas, zigzag varints, binary, lists, and skipping of
//! any field a struct does not know — maps and sets included — so newer
//! writers' fields pass by.

use crate::{Result, corrupt};

/// The compact protocol's types.
pub(crate) const T_TRUE: u8 = 1;
pub(crate) const T_FALSE: u8 = 2;
pub(crate) const T_I8: u8 = 3;
pub(crate) const T_I16: u8 = 4;
pub(crate) const T_I32: u8 = 5;
pub(crate) const T_I64: u8 = 6;
pub(crate) const T_DOUBLE: u8 = 7;
pub(crate) const T_BINARY: u8 = 8;
pub(crate) const T_LIST: u8 = 9;
pub(crate) const T_SET: u8 = 10;
pub(crate) const T_MAP: u8 = 11;
pub(crate) const T_STRUCT: u8 = 12;
pub(crate) const T_UUID: u8 = 13;

/// Nesting deeper than this is refused (a corrupt or hostile footer).
const MAX_DEPTH: u32 = 64;

/// A reader of compact-protocol data.
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pub(crate) pos: usize,
    /// Field ids of the structs being read, innermost last.
    last: Vec<i16>,
}

fn bad(m: &str) -> crate::Error {
    corrupt(format!("Thrift metadata: {m}"))
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Reader {
            buf,
            pos: 0,
            last: Vec::new(),
        }
    }

    fn byte(&mut self) -> Result<u8> {
        let b = *self.buf.get(self.pos).ok_or_else(|| bad("truncated"))?;
        self.pos += 1;
        Ok(b)
    }

    pub(crate) fn varint(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..70).step_by(7) {
            let b = self.byte()?;
            if shift == 63 && b > 1 {
                return Err(bad("varint overflows"));
            }
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(bad("varint too long"))
    }

    fn zigzag(&mut self) -> Result<i64> {
        let v = self.varint()?;
        Ok((v >> 1) as i64 ^ -((v & 1) as i64))
    }

    /// Enters a struct.
    pub(crate) fn begin(&mut self) -> Result<()> {
        if self.last.len() as u32 >= MAX_DEPTH {
            return Err(bad("nested too deep"));
        }
        self.last.push(0);
        Ok(())
    }

    /// The next field's id and type, or `None` at the struct's end (which
    /// is left).
    pub(crate) fn field(&mut self) -> Result<Option<(i16, u8)>> {
        let b = self.byte()?;
        if b == 0 {
            self.last.pop();
            return Ok(None);
        }
        let ty = b & 0x0f;
        let delta = b >> 4;
        let last = self
            .last
            .last_mut()
            .ok_or_else(|| bad("field outside a struct"))?;
        let id = if delta == 0 {
            i16::try_from(self.zigzag()?).map_err(|_| bad("field id out of range"))?
        } else {
            last.checked_add(i16::from(delta))
                .ok_or_else(|| bad("field id out of range"))?
        };
        *self.last.last_mut().expect("in a struct") = id;
        Ok(Some((id, ty)))
    }

    pub(crate) fn bool(&mut self, ty: u8) -> Result<bool> {
        match ty {
            T_TRUE => Ok(true),
            T_FALSE => Ok(false),
            _ => Err(bad("expected a bool")),
        }
    }

    pub(crate) fn i32(&mut self, ty: u8) -> Result<i32> {
        match ty {
            T_I8 => Ok(i32::from(self.byte()? as i8)),
            T_I16 | T_I32 => i32::try_from(self.zigzag()?).map_err(|_| bad("i32 out of range")),
            _ => Err(bad("expected an integer")),
        }
    }

    pub(crate) fn i64(&mut self, ty: u8) -> Result<i64> {
        match ty {
            T_I8 => Ok(i64::from(self.byte()? as i8)),
            T_I16 | T_I32 | T_I64 => self.zigzag(),
            _ => Err(bad("expected an integer")),
        }
    }

    /// An i32 element of a list (`elem` the list's element type).
    #[cfg(test)]
    pub(crate) fn elem_i32(&mut self, elem: u8) -> Result<i32> {
        self.i32(elem)
    }

    /// A bool element of a list: one byte, 1 true (2, or 0 from some
    /// writers, false).
    pub(crate) fn elem_bool(&mut self) -> Result<bool> {
        Ok(self.byte()? == 1)
    }

    pub(crate) fn binary(&mut self, ty: u8) -> Result<&'a [u8]> {
        if ty != T_BINARY {
            return Err(bad("expected binary"));
        }
        let n = usize::try_from(self.varint()?).map_err(|_| bad("binary too long"))?;
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| bad("binary too long"))?;
        let s = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| bad("truncated binary"))?;
        self.pos = end;
        Ok(s)
    }

    pub(crate) fn string(&mut self, ty: u8) -> Result<String> {
        Ok(String::from_utf8_lossy(self.binary(ty)?).into_owned())
    }

    /// A list's header: its length and element type.  The length is
    /// checked against the bytes left (every element takes at least one,
    /// bools in lists included), so a corrupt length cannot ask for a
    /// huge allocation.
    pub(crate) fn list(&mut self, ty: u8) -> Result<(usize, u8)> {
        if ty != T_LIST && ty != T_SET {
            return Err(bad("expected a list"));
        }
        let h = self.byte()?;
        let elem = h & 0x0f;
        let n = if h >> 4 == 15 {
            usize::try_from(self.varint()?).map_err(|_| bad("list too long"))?
        } else {
            usize::from(h >> 4)
        };
        if n > self.buf.len() - self.pos {
            return Err(bad("list longer than the data"));
        }
        Ok((n, elem))
    }

    /// Skips a value of type `ty`.
    pub(crate) fn skip(&mut self, ty: u8) -> Result<()> {
        self.skip_depth(ty, 0)
    }

    fn skip_depth(&mut self, ty: u8, depth: u32) -> Result<()> {
        if depth > MAX_DEPTH {
            return Err(bad("nested too deep"));
        }
        match ty {
            T_TRUE | T_FALSE => {}
            T_I8 => {
                self.byte()?;
            }
            T_I16 | T_I32 | T_I64 => {
                self.varint()?;
            }
            T_DOUBLE => self.advance(8)?,
            T_UUID => self.advance(16)?,
            T_BINARY => {
                self.binary(ty)?;
            }
            T_LIST | T_SET => {
                let (n, elem) = self.list(ty)?;
                for _ in 0..n {
                    if elem == T_TRUE || elem == T_FALSE {
                        self.byte()?;
                    } else {
                        self.skip_depth(elem, depth + 1)?;
                    }
                }
            }
            T_MAP => {
                let n = usize::try_from(self.varint()?).map_err(|_| bad("map too long"))?;
                if n > 0 {
                    if n > self.buf.len() - self.pos {
                        return Err(bad("map longer than the data"));
                    }
                    let kv = self.byte()?;
                    for _ in 0..n {
                        for t in [kv >> 4, kv & 0x0f] {
                            if t == T_TRUE || t == T_FALSE {
                                self.byte()?;
                            } else {
                                self.skip_depth(t, depth + 1)?;
                            }
                        }
                    }
                }
            }
            T_STRUCT => {
                self.begin()?;
                while let Some((_, t)) = self.field()? {
                    self.skip_depth(t, depth + 1)?;
                }
            }
            _ => return Err(bad("unknown type")),
        }
        Ok(())
    }

    fn advance(&mut self, n: usize) -> Result<()> {
        if self.buf.len() - self.pos < n {
            return Err(bad("truncated"));
        }
        self.pos += n;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_ids_and_skipping() {
        // struct { 1: i32 = -3, 2: true, 5: binary "ab", (long form) 300: i64 = 7,
        //          301: list<i32> [1, 2], 302: map<i32,bool> {1: true}, 303: struct { 1: double } }
        let mut b = vec![0x15, 5, 0x11, 0x38, 2, b'a', b'b'];
        b.extend_from_slice(&[0x06, 0xD8, 0x04, 14]); // id 300 zigzag = 600 = 0xD8 0x04; i64 7 → 14
        b.extend_from_slice(&[0x19, 0x25, 2, 4]); // delta 1 → 301, list of 2 i32
        b.extend_from_slice(&[0x1B, 1, 0x51, 2, 1]); // delta 1 → 302, map size 1, i32→bool
        b.extend_from_slice(&[0x1C, 0x17, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // 303: struct {1: double}
        b.push(0);
        let mut r = Reader::new(&b);
        r.begin().unwrap();
        let (id, ty) = r.field().unwrap().unwrap();
        assert_eq!((id, r.i32(ty).unwrap()), (1, -3));
        let (id, ty) = r.field().unwrap().unwrap();
        assert_eq!((id, r.bool(ty).unwrap()), (2, true));
        let (id, ty) = r.field().unwrap().unwrap();
        assert_eq!((id, r.binary(ty).unwrap()), (5, &b"ab"[..]));
        let (id, ty) = r.field().unwrap().unwrap();
        assert_eq!((id, r.i64(ty).unwrap()), (300, 7));
        let (id, ty) = r.field().unwrap().unwrap();
        assert_eq!(id, 301);
        let (n, elem) = r.list(ty).unwrap();
        let v: Vec<i32> = (0..n).map(|_| r.elem_i32(elem).unwrap()).collect();
        assert_eq!(v, [1, 2]);
        for want in [302, 303] {
            let (id, ty) = r.field().unwrap().unwrap();
            assert_eq!(id, want);
            r.skip(ty).unwrap();
        }
        assert!(r.field().unwrap().is_none());
        assert_eq!(r.pos, b.len());
    }

    #[test]
    fn corrupt_input_is_an_error_not_a_panic() {
        // A list claiming more elements than bytes.
        let mut r = Reader::new(&[0xF5, 0xFF, 0xFF, 0xFF, 0x0F]);
        assert!(r.list(T_LIST).is_err());
        // Truncated varint.
        let mut r = Reader::new(&[0x80]);
        assert!(r.varint().is_err());
        // Deep nesting.
        let deep = vec![0x1C; 200];
        let mut r = Reader::new(&deep);
        r.begin().unwrap();
        let (_, ty) = r.field().unwrap().unwrap();
        assert!(r.skip(ty).is_err());
    }
}
