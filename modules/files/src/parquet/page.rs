// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A column chunk's pages: dictionary pages, data pages v1 and v2, their
//! levels and values, decompressed and decoded into a leaf's levels and
//! its non-null [`Value`]s — or, for a leaf of a type the vectorized
//! executor has vectors for, straight into a typed column ([`Decoded`]),
//! no value made a cell.

use nucleus_sql::ext::Value;

use super::encoding::{
    bit_packed_msb, bit_width, byte_stream_split, delta_binary_packed, delta_byte_array,
    delta_length_byte_array, rle_hybrid,
};
use super::meta::{PageHeader, page_header};
use super::schema::{Conv, Leaf, Physical, Raw, Typed};
use crate::codec::{Codec, decompress};
use crate::{Result, corrupt, unsupported};

/// A page holding more level entries than this is refused (a corrupt or
/// hostile header: run-length encoding makes many entries of few bytes).
const MAX_PAGE_VALUES: usize = 1 << 27;
/// A page decompressing to more than this is refused.
const MAX_PAGE_BYTES: usize = 1 << 30;

/// A leaf's decoded levels and values.
#[derive(Debug, Default)]
pub(crate) struct LeafData {
    /// Definition levels (empty when the leaf's maximum is 0).
    pub(crate) defs: Vec<u16>,
    /// Repetition levels (empty when the leaf's maximum is 0).
    pub(crate) reps: Vec<u16>,
    /// The non-null values, in order.
    pub(crate) values: Vec<Value>,
    /// Instead, when read typed ([`ChunkReader::typed`]): the non-null
    /// values as a column.
    pub(crate) typed: Option<Decoded>,
    /// Level entries in all.
    pub(crate) len: usize,
}

/// Non-null values decoded into a column of their type ([`Typed`]).
#[derive(Debug)]
pub(crate) enum Decoded {
    Bool(Vec<bool>),
    /// Integers: [`Typed::Int`]'s, [`Typed::Time`]'s and [`Typed::Dec`]'s.
    Int(Vec<i64>),
    Float(Vec<f64>),
    /// Text: value `i` is `bytes[offsets[i]..offsets[i + 1]]`.
    Text(Vec<u32>, Vec<u8>),
}

impl Decoded {
    fn new(t: Typed) -> Option<Decoded> {
        Some(match t {
            Typed::Bool => Decoded::Bool(Vec::new()),
            Typed::Int | Typed::Time | Typed::Dec => Decoded::Int(Vec::new()),
            Typed::Float => Decoded::Float(Vec::new()),
            Typed::Text => Decoded::Text(vec![0], Vec::new()),
            Typed::Values => return None,
        })
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Decoded::Bool(v) => v.len(),
            Decoded::Int(v) => v.len(),
            Decoded::Float(v) => v.len(),
            Decoded::Text(o, _) => o.len() - 1,
        }
    }

    /// Text's bytes appended: UTF-8 as it is, other bytes with
    /// replacement characters (as a value is made).
    fn push_text(o: &mut Vec<u32>, b: &mut Vec<u8>, v: &[u8]) -> Result<()> {
        match std::str::from_utf8(v) {
            Ok(_) => b.extend_from_slice(v),
            Err(_) => b.extend_from_slice(String::from_utf8_lossy(v).as_bytes()),
        }
        o.push(u32::try_from(b.len()).map_err(|_| bad("a column chunk's text over 4 GiB"))?);
        Ok(())
    }

    /// A value appended (one decoded as a value: an encoding decoded so
    /// only).
    fn push_value(&mut self, v: Value) -> Result<()> {
        match (self, v) {
            (Decoded::Bool(d), Value::Bool(b)) => d.push(b),
            (
                Decoded::Int(d),
                Value::Int(i) | Value::Time(i) | Value::Timestamp(i) | Value::TimestampTz(i),
            ) => d.push(i),
            (Decoded::Int(d), Value::Date(x)) => d.push(i64::from(x)),
            (Decoded::Int(d), Value::Numeric(x)) => d.push(
                i64::try_from(x.mantissa()).map_err(|_| bad("a decimal wider than its type"))?,
            ),
            (Decoded::Float(d), Value::Float(f)) => d.push(f),
            (Decoded::Text(o, b), Value::Text(t)) => Self::push_text(o, b, t.as_bytes())?,
            (_, v) => {
                return Err(bad(format!(
                    "a value {v:?} of another type than its column"
                )));
            }
        }
        Ok(())
    }

    /// The dictionary's entries `indices` appended.
    fn gather(&mut self, dict: &Decoded, indices: &[u64]) -> Result<()> {
        let n = dict.len() as u64;
        if indices.iter().any(|&i| i >= n) {
            return Err(bad("dictionary index out of range"));
        }
        match (self, dict) {
            (Decoded::Bool(d), Decoded::Bool(x)) => {
                d.extend(indices.iter().map(|&i| x[i as usize]))
            }
            (Decoded::Int(d), Decoded::Int(x)) => d.extend(indices.iter().map(|&i| x[i as usize])),
            (Decoded::Float(d), Decoded::Float(x)) => {
                d.extend(indices.iter().map(|&i| x[i as usize]));
            }
            (Decoded::Text(o, b), Decoded::Text(xo, xb)) => {
                o.reserve(indices.len());
                for &i in indices {
                    let i = i as usize;
                    b.extend_from_slice(&xb[xo[i] as usize..xo[i + 1] as usize]);
                    o.push(
                        u32::try_from(b.len())
                            .map_err(|_| bad("a column chunk's text over 4 GiB"))?,
                    );
                }
            }
            _ => return Err(bad("a dictionary of another type than its column")),
        }
        Ok(())
    }
}

fn bad(m: impl Into<String>) -> crate::Error {
    corrupt(m.into())
}

/// The encodings' enum values.
const PLAIN: i32 = 0;
const PLAIN_DICTIONARY: i32 = 2;
const RLE: i32 = 3;
const BIT_PACKED: i32 = 4;
const DELTA_BINARY_PACKED: i32 = 5;
const DELTA_LENGTH_BYTE_ARRAY: i32 = 6;
const DELTA_BYTE_ARRAY: i32 = 7;
const RLE_DICTIONARY: i32 = 8;
const BYTE_STREAM_SPLIT: i32 = 9;

fn encoding_name(e: i32) -> String {
    match e {
        0 => "PLAIN".into(),
        2 => "PLAIN_DICTIONARY".into(),
        3 => "RLE".into(),
        4 => "BIT_PACKED".into(),
        5 => "DELTA_BINARY_PACKED".into(),
        6 => "DELTA_LENGTH_BYTE_ARRAY".into(),
        7 => "DELTA_BYTE_ARRAY".into(),
        8 => "RLE_DICTIONARY".into(),
        9 => "BYTE_STREAM_SPLIT".into(),
        10 => "ALP".into(),
        e => format!("encoding {e}"),
    }
}

/// The decoder of one column chunk's pages.
pub(crate) struct ChunkReader<'a> {
    leaf: &'a Leaf,
    codec: Codec,
    dict: Option<Vec<Value>>,
    /// The dictionary as a column, when read typed.
    dict_typed: Option<Decoded>,
    pub(crate) data: LeafData,
}

impl<'a> ChunkReader<'a> {
    pub(crate) fn new(leaf: &'a Leaf, codec: Codec) -> Self {
        ChunkReader {
            leaf,
            codec,
            dict: None,
            dict_typed: None,
            data: LeafData::default(),
        }
    }

    /// A reader of the leaf's values into a column ([`LeafData::typed`]),
    /// when its type has one (else as values).
    pub(crate) fn typed(leaf: &'a Leaf, codec: Codec) -> Self {
        let mut r = Self::new(leaf, codec);
        r.data.typed = Decoded::new(leaf.conv.typed(leaf.physical));
        r
    }

    /// Decodes the pages in `buf` (whole pages, header and body, one
    /// after another).  Pages after `limit` level entries are not read.
    pub(crate) fn pages(&mut self, buf: &[u8], limit: Option<usize>) -> Result<()> {
        let mut pos = 0;
        while pos < buf.len() {
            if limit.is_some_and(|l| self.data.len >= l) {
                break;
            }
            let (h, hl) = page_header(&buf[pos..])?;
            let size = usize::try_from(h.compressed_size).map_err(|_| bad("negative page size"))?;
            let start = pos + hl;
            let body = buf
                .get(
                    start
                        ..start
                            .checked_add(size)
                            .ok_or_else(|| bad("page too large"))?,
                )
                .ok_or_else(|| bad("page runs past its column chunk"))?;
            self.page(&h, body)?;
            pos = start + size;
        }
        Ok(())
    }

    fn page(&mut self, h: &PageHeader, body: &[u8]) -> Result<()> {
        let usize_of =
            |v: i32, what: &str| usize::try_from(v).map_err(|_| bad(format!("negative {what}")));
        let uncompressed = usize_of(h.uncompressed_size, "page size")?;
        if uncompressed > MAX_PAGE_BYTES {
            return Err(unsupported(format!("a page of {uncompressed} bytes")));
        }
        match h.ty {
            // DICTIONARY_PAGE
            2 => {
                let (n, enc) = h
                    .dict
                    .ok_or_else(|| bad("dictionary page without its header"))?;
                if enc != PLAIN && enc != PLAIN_DICTIONARY {
                    return Err(unsupported(format!(
                        "dictionary page in {}",
                        encoding_name(enc)
                    )));
                }
                let n = usize_of(n, "dictionary size")?;
                let data = decompress(self.codec, body, uncompressed)?;
                if let Some(t) = &self.data.typed {
                    let mut dict = Decoded::new(self.leaf.conv.typed(self.leaf.physical))
                        .ok_or_else(|| bad("a typed column of values"))?;
                    debug_assert_eq!(std::mem::discriminant(&dict), std::mem::discriminant(t));
                    plain_typed(&data, self.leaf, n, &mut dict)?;
                    self.dict_typed = Some(dict);
                } else {
                    let mut dict = Vec::with_capacity(n.min(data.len() + 1));
                    plain(&data, self.leaf.physical, self.leaf.conv, n, &mut dict)?;
                    self.dict = Some(dict);
                }
            }
            // DATA_PAGE
            0 => {
                let p =
                    h.v1.as_ref()
                        .ok_or_else(|| bad("data page without its header"))?;
                let n = usize_of(p.num_values, "value count")?;
                if n > MAX_PAGE_VALUES {
                    return Err(unsupported(format!("a page of {n} values")));
                }
                let data = decompress(self.codec, body, uncompressed)?;
                let mut pos = 0;
                let leaf = self.leaf;
                if leaf.max_rep > 0 {
                    pos += levels_v1(
                        &data[pos..],
                        p.rep_encoding,
                        leaf.max_rep,
                        n,
                        &mut self.data.reps,
                    )?;
                }
                if leaf.max_def > 0 {
                    pos += levels_v1(
                        &data[pos..],
                        p.def_encoding,
                        leaf.max_def,
                        n,
                        &mut self.data.defs,
                    )?;
                }
                self.values(&data[pos..], p.encoding, n, true)?;
            }
            // DATA_PAGE_V2
            3 => {
                let p =
                    h.v2.as_ref()
                        .ok_or_else(|| bad("data page v2 without its header"))?;
                let n = usize_of(p.num_values, "value count")?;
                if n > MAX_PAGE_VALUES {
                    return Err(unsupported(format!("a page of {n} values")));
                }
                let rl = usize_of(p.rep_len, "level length")?;
                let dl = usize_of(p.def_len, "level length")?;
                let levels = body
                    .get(..rl + dl)
                    .ok_or_else(|| bad("levels longer than the page"))?;
                let leaf = self.leaf;
                if leaf.max_rep > 0 {
                    let v = rle_hybrid(&levels[..rl], bit_width(u64::from(leaf.max_rep)), n)?;
                    self.data.reps.extend(v.into_iter().map(|x| x as u16));
                }
                if leaf.max_def > 0 {
                    let v = rle_hybrid(&levels[rl..], bit_width(u64::from(leaf.max_def)), n)?;
                    self.data.defs.extend(v.into_iter().map(|x| x as u16));
                }
                let rest = &body[rl + dl..];
                let size = uncompressed
                    .checked_sub(rl + dl)
                    .ok_or_else(|| bad("levels longer than the page"))?;
                let data = if !p.is_compressed || size == 0 && rest.is_empty() {
                    rest.to_vec()
                } else {
                    decompress(self.codec, rest, size)?
                };
                self.values(&data, p.encoding, n, false)?;
            }
            // INDEX_PAGE and anything newer: not data.
            _ => {}
        }
        Ok(())
    }

    /// Decodes a data page's values: as many as its entries at the
    /// maximum definition level.
    fn values(&mut self, data: &[u8], enc: i32, entries: usize, _v1: bool) -> Result<()> {
        let leaf = self.leaf;
        let start = self.data.len;
        self.data.len += entries;
        if leaf.max_def > 0 && self.data.defs.len() != self.data.len {
            return Err(bad("definition levels do not match the value count"));
        }
        if leaf.max_rep > 0 && self.data.reps.len() != self.data.len {
            return Err(bad("repetition levels do not match the value count"));
        }
        let n = if leaf.max_def == 0 {
            entries
        } else {
            self.data.defs[start..]
                .iter()
                .filter(|&&d| d == leaf.max_def)
                .count()
        };
        if let Some(mut out) = self.data.typed.take() {
            let r = self.values_typed(data, enc, n, &mut out);
            self.data.typed = Some(out);
            return r;
        }
        let mut out = std::mem::take(&mut self.data.values);
        let before = out.len();
        let r = self.decode(data, enc, n, &mut out);
        self.data.values = out;
        r?;
        if self.data.values.len() - before != n {
            return Err(bad("page has fewer values than its levels say"));
        }
        Ok(())
    }

    /// `n` values of a data page in encoding `enc`, as values.
    fn decode(&self, data: &[u8], enc: i32, n: usize, out: &mut Vec<Value>) -> Result<()> {
        let leaf = self.leaf;
        match enc {
            PLAIN => plain(data, leaf.physical, leaf.conv, n, out)?,
            PLAIN_DICTIONARY | RLE_DICTIONARY => {
                let dict = self
                    .dict
                    .as_ref()
                    .ok_or_else(|| bad("dictionary-encoded page without a dictionary"))?;
                if n > 0 {
                    let w = u32::from(*data.first().ok_or_else(|| bad("missing bit width"))?);
                    if w > 32 {
                        return Err(bad("dictionary index width over 32"));
                    }
                    for i in rle_hybrid(&data[1..], w, n)? {
                        let v = usize::try_from(i).ok().and_then(|i| dict.get(i));
                        out.push(
                            v.ok_or_else(|| bad("dictionary index out of range"))?
                                .clone(),
                        );
                    }
                }
            }
            RLE if leaf.physical == Physical::Boolean => {
                let len = data.get(..4).ok_or_else(|| bad("truncated RLE booleans"))?;
                let len = u32::from_le_bytes([len[0], len[1], len[2], len[3]]) as usize;
                let runs = data
                    .get(4..4 + len)
                    .ok_or_else(|| bad("truncated RLE booleans"))?;
                for b in rle_hybrid(runs, 1, n)? {
                    out.push(leaf.conv.value(Raw::Bool(b != 0))?);
                }
            }
            DELTA_BINARY_PACKED if matches!(leaf.physical, Physical::Int32 | Physical::Int64) => {
                let (vals, _) = delta_binary_packed(data, n)?;
                if vals.len() != n {
                    return Err(bad(
                        "DELTA_BINARY_PACKED value count does not match the page",
                    ));
                }
                for v in vals {
                    out.push(leaf.conv.value(if leaf.physical == Physical::Int32 {
                        Raw::I32(v as i32)
                    } else {
                        Raw::I64(v)
                    })?);
                }
            }
            DELTA_LENGTH_BYTE_ARRAY if leaf.physical == Physical::ByteArray => {
                let (vals, _) = delta_length_byte_array(data, n)?;
                for v in vals {
                    out.push(leaf.conv.value(Raw::Bytes(v))?);
                }
            }
            DELTA_BYTE_ARRAY
                if matches!(
                    leaf.physical,
                    Physical::ByteArray | Physical::FixedLenByteArray(_)
                ) =>
            {
                for v in delta_byte_array(data, n)? {
                    out.push(leaf.conv.value(Raw::Bytes(&v))?);
                }
            }
            BYTE_STREAM_SPLIT => {
                let width = match leaf.physical {
                    Physical::Int32 | Physical::Float => 4,
                    Physical::Int64 | Physical::Double => 8,
                    Physical::FixedLenByteArray(w) => w,
                    p => return Err(bad(format!("BYTE_STREAM_SPLIT for {p:?}"))),
                };
                let joined = byte_stream_split(data, width, n)?;
                plain(&joined, leaf.physical, leaf.conv, n, out)?;
            }
            e => {
                return Err(unsupported(format!(
                    "{} for a {:?} column ({})",
                    encoding_name(e),
                    leaf.physical,
                    leaf.path.join(".")
                )));
            }
        }
        Ok(())
    }
}

impl ChunkReader<'_> {
    /// [`values`](Self::values) into a column: `n` values.
    fn values_typed(&mut self, data: &[u8], enc: i32, n: usize, out: &mut Decoded) -> Result<()> {
        let leaf = self.leaf;
        let before = out.len();
        match enc {
            PLAIN => plain_typed(data, leaf, n, out)?,
            PLAIN_DICTIONARY | RLE_DICTIONARY => {
                let dict = self
                    .dict_typed
                    .as_ref()
                    .ok_or_else(|| bad("dictionary-encoded page without a dictionary"))?;
                if n > 0 {
                    let w = u32::from(*data.first().ok_or_else(|| bad("missing bit width"))?);
                    if w > 32 {
                        return Err(bad("dictionary index width over 32"));
                    }
                    out.gather(dict, &rle_hybrid(&data[1..], w, n)?)?;
                }
            }
            DELTA_BINARY_PACKED if matches!(leaf.physical, Physical::Int32 | Physical::Int64) => {
                let (vals, _) = delta_binary_packed(data, n)?;
                if vals.len() != n {
                    return Err(bad(
                        "DELTA_BINARY_PACKED value count does not match the page",
                    ));
                }
                let Decoded::Int(d) = out else {
                    return Err(bad("integers for a column of another type"));
                };
                let i32s = leaf.physical == Physical::Int32;
                for v in vals {
                    d.push(leaf.conv.int(if i32s { i64::from(v as i32) } else { v })?);
                }
            }
            BYTE_STREAM_SPLIT if leaf.physical != Physical::Boolean => {
                let width = match leaf.physical {
                    Physical::Int32 | Physical::Float => 4,
                    Physical::Int64 | Physical::Double => 8,
                    Physical::FixedLenByteArray(w) => w,
                    p => return Err(bad(format!("BYTE_STREAM_SPLIT for {p:?}"))),
                };
                let joined = byte_stream_split(data, width, n)?;
                plain_typed(&joined, leaf, n, out)?;
            }
            _ => {
                // Any other encoding: decoded as values, then put in the
                // column.
                let mut vals = Vec::with_capacity(n);
                self.decode(data, enc, n, &mut vals)?;
                for v in vals {
                    out.push_value(v)?;
                }
            }
        }
        if out.len() - before != n {
            return Err(bad("page has fewer values than its levels say"));
        }
        Ok(())
    }
}

/// A v1 page's levels: RLE with a 4-byte length, or the deprecated
/// BIT_PACKED; the bytes they took.
fn levels_v1(data: &[u8], enc: i32, max: u16, n: usize, out: &mut Vec<u16>) -> Result<usize> {
    let w = bit_width(u64::from(max));
    match enc {
        RLE => {
            let len = data.get(..4).ok_or_else(|| bad("truncated levels"))?;
            let len = u32::from_le_bytes([len[0], len[1], len[2], len[3]]) as usize;
            let runs = data
                .get(4..4 + len)
                .ok_or_else(|| bad("truncated levels"))?;
            out.extend(rle_hybrid(runs, w, n)?.into_iter().map(|x| x as u16));
            Ok(4 + len)
        }
        BIT_PACKED => {
            let (v, len) = bit_packed_msb(data, w, n)?;
            out.extend(v.into_iter().map(|x| x as u16));
            Ok(len)
        }
        e => Err(unsupported(format!("levels in {}", encoding_name(e)))),
    }
}

/// `n` PLAIN values of `physical`, converted.
pub(crate) fn plain(
    data: &[u8],
    physical: Physical,
    conv: Conv,
    n: usize,
    out: &mut Vec<Value>,
) -> Result<()> {
    let fixed = |w: usize| -> Result<&[u8]> {
        data.get(..w.checked_mul(n).ok_or_else(|| bad("too many values"))?)
            .ok_or_else(|| bad("page has fewer values than its levels say"))
    };
    match physical {
        Physical::Boolean => {
            let b = data
                .get(..n.div_ceil(8))
                .ok_or_else(|| bad("page has fewer values than its levels say"))?;
            for i in 0..n {
                out.push(conv.value(Raw::Bool(b[i / 8] >> (i % 8) & 1 == 1))?);
            }
        }
        Physical::Int32 => {
            for c in fixed(4)?.as_chunks::<4>().0 {
                out.push(conv.value(Raw::I32(i32::from_le_bytes(*c)))?);
            }
        }
        Physical::Int64 => {
            for c in fixed(8)?.as_chunks::<8>().0 {
                out.push(conv.value(Raw::I64(i64::from_le_bytes(*c)))?);
            }
        }
        Physical::Int96 => {
            for c in fixed(12)?.as_chunks::<12>().0 {
                out.push(conv.value(Raw::I96(&c[..]))?);
            }
        }
        Physical::Float => {
            for c in fixed(4)?.as_chunks::<4>().0 {
                out.push(conv.value(Raw::F32(f32::from_le_bytes(*c)))?);
            }
        }
        Physical::Double => {
            for c in fixed(8)?.as_chunks::<8>().0 {
                out.push(conv.value(Raw::F64(f64::from_le_bytes(*c)))?);
            }
        }
        Physical::FixedLenByteArray(w) => {
            if w == 0 {
                for _ in 0..n {
                    out.push(conv.value(Raw::Bytes(&[]))?);
                }
            } else {
                for c in fixed(w)?.chunks_exact(w) {
                    out.push(conv.value(Raw::Bytes(c))?);
                }
            }
        }
        Physical::ByteArray => {
            let mut pos = 0;
            for _ in 0..n {
                let l = data
                    .get(pos..pos + 4)
                    .ok_or_else(|| bad("page has fewer values than its levels say"))?;
                let l = u32::from_le_bytes([l[0], l[1], l[2], l[3]]) as usize;
                pos += 4;
                let v = data
                    .get(pos..pos.saturating_add(l))
                    .ok_or_else(|| bad("truncated byte array"))?;
                pos += l;
                out.push(conv.value(Raw::Bytes(v))?);
            }
        }
    }
    Ok(())
}

/// `n` PLAIN values of the leaf into a column of their type.
pub(crate) fn plain_typed(data: &[u8], leaf: &Leaf, n: usize, out: &mut Decoded) -> Result<()> {
    let fixed = |w: usize| -> Result<&[u8]> {
        data.get(..w.checked_mul(n).ok_or_else(|| bad("too many values"))?)
            .ok_or_else(|| bad("page has fewer values than its levels say"))
    };
    let conv = leaf.conv;
    // An integer as itself (no conversion: `Conv::int`'s identity).
    let plain_int = matches!(conv, Conv::Int(_) | Conv::Decimal { .. });
    match (out, leaf.physical) {
        (Decoded::Bool(d), Physical::Boolean) => {
            let b = data
                .get(..n.div_ceil(8))
                .ok_or_else(|| bad("page has fewer values than its levels say"))?;
            d.extend((0..n).map(|i| b[i / 8] >> (i % 8) & 1 == 1));
        }
        (Decoded::Int(d), Physical::Int32) => {
            let c = fixed(4)?.as_chunks::<4>().0;
            if plain_int {
                d.extend(c.iter().map(|c| i64::from(i32::from_le_bytes(*c))));
            } else {
                d.reserve(n);
                for c in c {
                    d.push(conv.int(i64::from(i32::from_le_bytes(*c)))?);
                }
            }
        }
        (Decoded::Int(d), Physical::Int64) => {
            let c = fixed(8)?.as_chunks::<8>().0;
            if plain_int {
                d.extend(c.iter().map(|c| i64::from_le_bytes(*c)));
            } else {
                d.reserve(n);
                for c in c {
                    d.push(conv.int(i64::from_le_bytes(*c))?);
                }
            }
        }
        (Decoded::Float(d), Physical::Double) => {
            d.extend(
                fixed(8)?
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|c| f64::from_le_bytes(*c)),
            );
        }
        (Decoded::Text(o, b), Physical::ByteArray) => {
            o.reserve(n);
            let mut pos = 0;
            for _ in 0..n {
                let l = data
                    .get(pos..pos + 4)
                    .ok_or_else(|| bad("page has fewer values than its levels say"))?;
                let l = u32::from_le_bytes([l[0], l[1], l[2], l[3]]) as usize;
                pos += 4;
                let v = data
                    .get(pos..pos.saturating_add(l))
                    .ok_or_else(|| bad("truncated byte array"))?;
                pos += l;
                Decoded::push_text(o, b, v)?;
            }
        }
        (_, p) => {
            return Err(bad(format!(
                "{p:?} values for a column of {:?}",
                conv.typed(p)
            )));
        }
    }
    Ok(())
}

/// The PLAIN encoding of a statistic or index bound ("PLAIN, except that
/// variable-length byte arrays have no length"), converted.
pub(crate) fn stat_value(bytes: &[u8], leaf: &Leaf) -> Option<Value> {
    let raw = match leaf.physical {
        Physical::Boolean => Raw::Bool(*bytes.first()? & 1 == 1),
        Physical::Int32 => Raw::I32(i32::from_le_bytes(bytes.try_into().ok()?)),
        Physical::Int64 => Raw::I64(i64::from_le_bytes(bytes.try_into().ok()?)),
        Physical::Int96 => {
            if bytes.len() != 12 {
                return None;
            }
            Raw::I96(bytes)
        }
        Physical::Float => Raw::F32(f32::from_le_bytes(bytes.try_into().ok()?)),
        Physical::Double => Raw::F64(f64::from_le_bytes(bytes.try_into().ok()?)),
        Physical::FixedLenByteArray(w) => {
            if bytes.len() != w {
                return None;
            }
            Raw::Bytes(bytes)
        }
        Physical::ByteArray => Raw::Bytes(bytes),
    };
    match leaf.conv.value(raw).ok()? {
        Value::Null => None,
        v => Some(v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parquet::meta::Unit;
    use crate::parquet::schema::SortOrder;

    fn leaf(physical: Physical, conv: Conv, max_def: u16) -> Leaf {
        Leaf {
            physical,
            max_def,
            max_rep: 0,
            conv,
            order: SortOrder::Signed,
            path: vec!["x".into()],
        }
    }

    #[test]
    fn plain_values() {
        let mut out = Vec::new();
        plain(&[0b0000_0101], Physical::Boolean, Conv::Bool, 3, &mut out).unwrap();
        assert_eq!(
            out,
            [Value::Bool(true), Value::Bool(false), Value::Bool(true)]
        );
        out.clear();
        let mut b = 2u32.to_le_bytes().to_vec();
        b.extend_from_slice(b"hi");
        b.extend_from_slice(&0u32.to_le_bytes());
        plain(&b, Physical::ByteArray, Conv::Text, 2, &mut out).unwrap();
        assert_eq!(out, [Value::Text("hi".into()), Value::Text(String::new())]);
        out.clear();
        assert!(plain(&b, Physical::ByteArray, Conv::Text, 3, &mut out).is_err());
        out.clear();
        plain(
            &(-5i64).to_le_bytes(),
            Physical::Int64,
            Conv::Time(Unit::Micros),
            1,
            &mut out,
        )
        .unwrap();
        assert_eq!(out, [Value::Time(-5)]);
    }

    #[test]
    fn v1_page_with_dictionary_and_nulls() {
        let l = leaf(Physical::Int32, Conv::Int(32), 1);
        let mut r = ChunkReader::new(&l, Codec::Uncompressed);
        // Dictionary page: [10, 20].
        let dict_body: Vec<u8> = [10i32, 20].iter().flat_map(|v| v.to_le_bytes()).collect();
        let h = PageHeader {
            ty: 2,
            uncompressed_size: 8,
            compressed_size: 8,
            dict: Some((2, PLAIN)),
            ..Default::default()
        };
        r.page(&h, &dict_body).unwrap();
        // Data page v1: 4 entries, defs 1,0,1,1 (RLE length-prefixed,
        // bit-packed run), indices 1,0,1 at width 1.
        let mut body = vec![2, 0, 0, 0, 0x03, 0b0000_1101];
        body.extend_from_slice(&[1, 0x03, 0b0000_0101]);
        let h = PageHeader {
            ty: 0,
            uncompressed_size: body.len() as i32,
            compressed_size: body.len() as i32,
            v1: Some(super::super::meta::DataPageV1 {
                num_values: 4,
                encoding: RLE_DICTIONARY,
                def_encoding: RLE,
                rep_encoding: RLE,
            }),
            ..Default::default()
        };
        r.page(&h, &body).unwrap();
        assert_eq!(r.data.defs, [1, 0, 1, 1]);
        assert_eq!(
            r.data.values,
            [Value::Int(20), Value::Int(10), Value::Int(20)]
        );
        assert_eq!(r.data.len, 4);
    }

    #[test]
    fn statistics_bytes() {
        let l = leaf(Physical::Int32, Conv::Date, 0);
        assert_eq!(
            stat_value(&10_958i32.to_le_bytes(), &l),
            Some(Value::Date(1))
        );
        assert_eq!(stat_value(&[1, 2], &l), None);
        let l = leaf(Physical::ByteArray, Conv::Text, 0);
        assert_eq!(stat_value(b"abc", &l), Some(Value::Text("abc".into())));
    }
}
