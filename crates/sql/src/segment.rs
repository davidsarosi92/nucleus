// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Column segments' encodings (PLAN.md §M14.20 V7): one column of a
//! segment's rows as one value, encoded by what its values are —
//!
//! - integers, dates, times and timestamps: frame of reference and bit
//!   packing (each value less the least, in as many bits as the largest
//!   difference needs), runs of equal values when there are few, or the
//!   differences between neighbours by frame of reference when those are
//!   smaller (a clock's readings: §M17 TS6) — whichever is least;
//! - doubles by ALP when they were decimals (an integer and a power of
//!   ten each, exceptions kept as they are), by ALP-RD's split when not
//!   (the high bits from a small dictionary), else as they are — whichever
//!   is least (§M17 TS6); booleans a bit each;
//! - text (and `char(n)`, as its own kinds): a dictionary and bit-packed
//!   codes when values repeat, else offsets and bytes (Arrow's layout);
//! - decimals of one scale whose unscaled values fit 64 bits: those
//!   integers, by frame of reference and bit packing;
//! - anything else: each value's row encoding, back to back.
//!
//! `NULL`s are a bitmap beside the values.  Decoding gives the vectorized
//! executor's vectors directly ([`Vector`]), typed as a scan of the row
//! storage gives them; [`value_at`] reads one row's value from the bytes
//! where the layout allows (a point read: no column decoded for it).

use crate::encoding::{Reader, decode_value, encode_value};
use crate::error::{Error, Result};
use crate::types::Value;
use crate::vector::{TimeKind, Vector};

const VALUES: u8 = 0;
const INTS: u8 = 1;
const RUNS: u8 = 2;
const FLOATS: u8 = 3;
const BOOLS: u8 = 4;
const DICT: u8 = 5;
const TEXT: u8 = 6;
const DECIMALS: u8 = 7;
/// `DICT` and `TEXT` of `char(n)` values.
const CHAR_DICT: u8 = 8;
const CHAR_TEXT: u8 = 9;
/// Doubles as decimals (ALP), and split (ALP-RD) (§M17 TS6).
const ALP: u8 = 10;
const ALP_RD: u8 = 11;
/// Integers as their first and the differences after it (§M17 TS6).
const DELTAS: u8 = 12;

fn bad() -> Error {
    Error::internal("a malformed column segment")
}

fn time_kind(kind: u8) -> Option<TimeKind> {
    Some(match kind {
        1 => TimeKind::Date,
        2 => TimeKind::Time,
        3 => TimeKind::Timestamp,
        4 => TimeKind::TimestampTz,
        _ => return None,
    })
}

fn bits_for(x: u64) -> u8 {
    (64 - x.leading_zeros()) as u8
}

/// `values` in `bits` bits each, little-endian.
fn pack(values: impl Iterator<Item = u64>, bits: u8, out: &mut Vec<u8>) {
    if bits == 0 {
        return;
    }
    let (mut acc, mut have) = (0u128, 0u32);
    for v in values {
        acc |= u128::from(v) << have;
        have += u32::from(bits);
        while have >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            have -= 8;
        }
    }
    if have > 0 {
        out.push(acc as u8);
    }
}

fn unpack(b: &[u8], n: usize, bits: u8) -> Result<Vec<u64>> {
    unpack_map(b, n, bits, |x| x)
}

/// [`unpack`], each value mapped as it is read (no array between).
fn unpack_map<T>(b: &[u8], n: usize, bits: u8, f: impl Fn(u64) -> T) -> Result<Vec<T>> {
    if bits > 64 || b.len() < (n * bits as usize).div_ceil(8) {
        return Err(bad());
    }
    if bits == 0 {
        return Ok((0..n).map(|_| f(0)).collect());
    }
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let mut out = Vec::with_capacity(n);
    let w = usize::from(bits);
    let mut i = 0;
    // A word read at each value's first byte, while eight bytes are there
    // (its bits and the shift into that byte fit a word up to 56 bits).
    if bits <= 56 {
        let fast = if b.len() >= 8 {
            ((b.len() - 8) * 8 / w + 1).min(n)
        } else {
            0
        };
        out.extend((0..fast).map(|i| {
            let start = i * w;
            let at = start / 8;
            let word = u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"));
            f((word >> (start % 8)) & mask)
        }));
        i = fast;
    }
    for i in i..n {
        out.push(f(packed_at(b, i, bits)?));
    }
    Ok(out)
}

fn bitmap(bits: impl Iterator<Item = bool>, out: &mut Vec<u8>) {
    pack(bits.map(u64::from), 1, out);
}

/// A column's statistics: its least and greatest values not `NULL` (`NULL`
/// for none), in SQL's order, and how many are `NULL`.
pub type Stats = (Value, Value, u64);

/// One column of a segment — its values taken — encoded, with its
/// statistics.  The values make a typed vector first ([`Vector::typed`],
/// the one builder of a column from values: PLAN.md §M14.20 W3b), which
/// is encoded and measured from its arrays — the integers' least and
/// greatest by the kernels; values of no one type are encoded each as it
/// is ([`stats`] measures them).
pub fn encode(values: Vec<Value>) -> (Vec<u8>, Stats) {
    let n = values.len();
    match Vector::typed(values) {
        Vector::Values(values) => (encode_values(&values), stats(&values)),
        v => encode_vector(v, n),
    }
}

/// The header of a column of `n` values of `kind`, and its `NULL`s'
/// bitmap when there are any.
fn header(out: &mut Vec<u8>, kind: u8, n: usize, nulls: Option<&[bool]>) {
    out.push(kind);
    out.extend_from_slice(&(n as u32).to_le_bytes());
    match nulls.filter(|n| n.contains(&true)) {
        Some(nulls) => {
            out.push(1);
            bitmap(nulls.iter().copied(), out);
        }
        None => out.push(0),
    }
}

/// Values of no one type: each as its row encoding (none but `NULL`s: any
/// typed kind will do).
fn encode_values(values: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    let nulls: Vec<bool> = values.iter().map(Value::is_null).collect();
    if !nulls.contains(&false) {
        header(&mut out, BOOLS, values.len(), Some(&nulls));
        bitmap(values.iter().map(|_| false), &mut out);
        return out;
    }
    header(&mut out, VALUES, values.len(), Some(&nulls));
    for v in values {
        encode_value(&mut out, v);
    }
    out
}

/// The rows of the least and greatest values not `NULL` by `cmp` (the
/// first of equals), if any.
fn extremes(
    n: usize,
    nulls: Option<&[bool]>,
    cmp: impl Fn(usize, usize) -> std::cmp::Ordering,
) -> Option<(usize, usize)> {
    let mut out: Option<(usize, usize)> = None;
    for i in (0..n).filter(|&i| !nulls.is_some_and(|n| n[i])) {
        out = Some(match out {
            None => (i, i),
            Some((lo, hi)) => (
                if cmp(i, lo).is_lt() { i } else { lo },
                if cmp(i, hi).is_gt() { i } else { hi },
            ),
        });
    }
    out
}

/// A typed column of `n` rows (never [`Vector::Values`]), encoded and
/// measured.
fn encode_vector(v: Vector, n: usize) -> (Vec<u8>, Stats) {
    let mut out = Vec::new();
    let nulls_of = |nulls: &Option<Vec<bool>>| {
        nulls
            .as_deref()
            .map_or(0, |n| n.iter().filter(|&&b| b).count() as u64)
    };
    // The statistics of the rows of the extremes `cmp` finds.
    let measured = |v: &Vector,
                    nulls: &Option<Vec<bool>>,
                    cmp: &dyn Fn(usize, usize) -> std::cmp::Ordering|
     -> Stats {
        match extremes(n, nulls.as_deref(), cmp) {
            Some((lo, hi)) => (v.value(lo), v.value(hi), nulls_of(nulls)),
            None => (Value::Null, Value::Null, nulls_of(nulls)),
        }
    };
    match &v {
        Vector::Int(d, nulls) | Vector::Time(_, d, nulls) => {
            let (k, value): (u8, &dyn Fn(i64) -> Value) = match &v {
                Vector::Time(kind, ..) => (
                    match kind {
                        TimeKind::Date => 1,
                        TimeKind::Time => 2,
                        TimeKind::Timestamp => 3,
                        TimeKind::TimestampTz => 4,
                    },
                    &|x| kind.value(x),
                ),
                _ => (0, &Value::Int),
            };
            encode_ints(&mut out, k, d, nulls.as_deref());
            let at = |max| {
                crate::kernels::minmax_i64(d, nulls.as_deref(), max).map_or(Value::Null, value)
            };
            let stats = (at(false), at(true), nulls_of(nulls));
            (out, stats)
        }
        Vector::Float(d, nulls) => {
            encode_floats(&mut out, d, nulls.as_deref());
            let stats = measured(&v, nulls, &|i, j| crate::types::total_cmp(d[i], d[j]));
            (out, stats)
        }
        Vector::Bool(d, nulls) => {
            header(&mut out, BOOLS, n, nulls.as_deref());
            bitmap(d.iter().copied(), &mut out);
            let stats = measured(&v, nulls, &|i, j| d[i].cmp(&d[j]));
            (out, stats)
        }
        Vector::Text(o, b, nulls) | Vector::Char(o, b, nulls) => {
            let char = matches!(v, Vector::Char(..));
            let at = |i: usize| &b[o[i] as usize..o[i + 1] as usize];
            encode_texts(&mut out, char, n, o, b, nulls.as_deref());
            // char(n) compares without its trailing blanks.
            let key = |i: usize| {
                let s = at(i);
                if char {
                    &s[..s.len() - s.iter().rev().take_while(|&&c| c == b' ').count()]
                } else {
                    s
                }
            };
            let stats = measured(&v, nulls, &|i, j| key(i).cmp(key(j)));
            (out, stats)
        }
        Vector::Dec(scale, ms, nulls) if (0..ms.len()).all(|i| i64::try_from(ms.at(i)).is_ok()) => {
            header(&mut out, DECIMALS, n, nulls.as_deref());
            let at = |i: usize| ms.at(i) as i64;
            let lo = (0..ms.len()).map(at).min().unwrap_or(0);
            let hi = (0..ms.len()).map(at).max().unwrap_or(0);
            let bits = bits_for((hi as i128 - lo as i128) as u64);
            out.push(*scale as u8);
            out.extend_from_slice(&lo.to_le_bytes());
            out.push(bits);
            pack(
                (0..ms.len()).map(|i| at(i).wrapping_sub(lo) as u64),
                bits,
                &mut out,
            );
            let stats = measured(&v, nulls, &|i, j| ms.at(i).cmp(&ms.at(j)));
            (out, stats)
        }
        _ => {
            // Decimals past 64 bits (or a kind of no encoding of its own):
            // each value as it is.
            let values: Vec<Value> = (0..n).map(|i| v.value(i)).collect();
            (encode_values(&values), stats(&values))
        }
    }
}

// ------------------------------------------------- doubles (§M17 TS6)

/// Powers of ten a double holds exactly, and their reciprocals.
const POW10: [f64; 19] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18,
];
const INV10: [f64; 19] = [
    1e0, 1e-1, 1e-2, 1e-3, 1e-4, 1e-5, 1e-6, 1e-7, 1e-8, 1e-9, 1e-10, 1e-11, 1e-12, 1e-13, 1e-14,
    1e-15, 1e-16, 1e-17, 1e-18,
];

/// More rows than a segment of the new layouts holds: a header saying so
/// is damage (the layouts' values may take no bytes, so the count is not
/// checked by their length).
const MAX_ROWS: usize = 1 << 24;

/// The rows a choice of encoding is tried on: at most this many, spread.
const SAMPLE: usize = 64;

fn sample<T: Copy>(xs: &[T]) -> Vec<T> {
    if xs.len() <= SAMPLE {
        return xs.to_vec();
    }
    (0..SAMPLE).map(|i| xs[i * xs.len() / SAMPLE]).collect()
}

/// ALP's integer of `v` for exponent `e` and factor `f` — if it gives
/// `v` back, bit for bit (else `v` is an exception).
fn alp_int(v: f64, e: usize, f: usize) -> Option<i64> {
    let x = v * POW10[e] * INV10[f];
    if !x.is_finite() || x.abs() >= (1u64 << 62) as f64 {
        return None;
    }
    let d = x.round() as i64;
    (alp_value(d, e, f).to_bits() == v.to_bits()).then_some(d)
}

fn alp_value(d: i64, e: usize, f: usize) -> f64 {
    d as f64 * POW10[f] * INV10[e]
}

/// Doubles by ALP (Afroozeh, Kuffó, Boncz, SIGMOD 2023): each `v` as an
/// integer `d` with `v = d · 10^f / 10^e`, the exponent and factor one
/// choice for the column (tried on a sample), the integers by frame of
/// reference; the doubles no such integer gives back — `NaN`, infinities,
/// `-0.0`, too many digits — kept as they are, with their rows.
struct Alp {
    n: usize,
    e: usize,
    f: usize,
    exceptions: Vec<(u32, f64)>,
    lo: i64,
    bits: u8,
    packed: Vec<u8>,
}

impl Alp {
    /// The exponent and factor least costly on `xs`'s sample.
    fn choose(xs: &[f64]) -> (usize, usize) {
        let s = sample(xs);
        let mut best = (usize::MAX, 0, 0);
        for e in 0..POW10.len() {
            for f in 0..=e {
                let (mut lo, mut hi, mut misses) = (i64::MAX, i64::MIN, 0usize);
                for &v in &s {
                    match alp_int(v, e, f) {
                        Some(d) => {
                            lo = lo.min(d);
                            hi = hi.max(d);
                        }
                        None => misses += 1,
                    }
                }
                let bits = if lo > hi {
                    0
                } else {
                    bits_for((hi as i128 - lo as i128) as u64) as usize
                };
                let cost = s.len() * bits + misses * 96;
                if cost < best.0 {
                    best = (cost, e, f);
                }
            }
        }
        (best.1, best.2)
    }

    fn encode(xs: &[f64]) -> Self {
        let (e, f) = Self::choose(xs);
        let mut ds = Vec::with_capacity(xs.len());
        let mut exceptions = Vec::new();
        for (i, &v) in xs.iter().enumerate() {
            match alp_int(v, e, f) {
                Some(d) => ds.push(Some(d)),
                None => {
                    exceptions.push((i as u32, v));
                    ds.push(None);
                }
            }
        }
        let lo = ds.iter().flatten().copied().min().unwrap_or(0);
        let hi = ds.iter().flatten().copied().max().unwrap_or(0);
        let bits = bits_for((hi as i128 - lo as i128) as u64);
        let mut packed = Vec::new();
        // An exception's slot: the least integer (0 bits of difference).
        pack(
            ds.iter().map(|d| d.unwrap_or(lo).wrapping_sub(lo) as u64),
            bits,
            &mut packed,
        );
        Alp {
            n: xs.len(),
            e,
            f,
            exceptions,
            lo,
            bits,
            packed,
        }
    }

    fn size(&self) -> usize {
        16 + self.exceptions.len() * 12 + self.packed.len()
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.push(self.e as u8);
        out.push(self.f as u8);
        out.extend_from_slice(&(self.exceptions.len() as u32).to_le_bytes());
        for (i, _) in &self.exceptions {
            out.extend_from_slice(&i.to_le_bytes());
        }
        for (_, v) in &self.exceptions {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.lo.to_le_bytes());
        out.push(self.bits);
        out.extend_from_slice(&self.packed);
    }

    fn read(r: &mut Reader<'_>, n: usize) -> Result<Self> {
        let e = usize::from(r.u8().map_err(|_| bad())?);
        let f = usize::from(r.u8().map_err(|_| bad())?);
        if e >= POW10.len() || f > e || n > MAX_ROWS {
            return Err(bad());
        }
        let m = r.u32().map_err(|_| bad())? as usize;
        if m > n {
            return Err(bad());
        }
        let mut rows = Vec::with_capacity(m);
        for _ in 0..m {
            rows.push(r.u32().map_err(|_| bad())?);
        }
        let mut exceptions = Vec::with_capacity(m);
        for &i in &rows {
            if i as usize >= n || exceptions.last().is_some_and(|&(p, _)| p >= i) {
                return Err(bad());
            }
            exceptions.push((i, f64::from_bits(r.u64().map_err(|_| bad())?)));
        }
        let lo = r.u64().map_err(|_| bad())? as i64;
        let bits = r.u8().map_err(|_| bad())?;
        let packed = r.take(r.remaining()).map_err(|_| bad())?.to_vec();
        if bits > 64 || packed.len() < (n * bits as usize).div_ceil(8) {
            return Err(bad());
        }
        Ok(Alp {
            n,
            e,
            f,
            exceptions,
            lo,
            bits,
            packed,
        })
    }

    fn at(&self, i: usize) -> Result<f64> {
        if let Ok(k) = self
            .exceptions
            .binary_search_by_key(&(i as u32), |&(p, _)| p)
        {
            return Ok(self.exceptions[k].1);
        }
        let d = self
            .lo
            .wrapping_add(packed_at(&self.packed, i, self.bits)? as i64);
        Ok(alp_value(d, self.e, self.f))
    }

    fn all(&self) -> Result<Vec<f64>> {
        let (lo, up, down) = (self.lo, POW10[self.f], INV10[self.e]);
        let mut out = unpack_map(&self.packed, self.n, self.bits, |d| {
            lo.wrapping_add(d as i64) as f64 * up * down
        })?;
        for &(i, v) in &self.exceptions {
            out[i as usize] = v;
        }
        Ok(out)
    }
}

/// Doubles by ALP-RD (the same paper): each split at a bit — the high
/// part from a dictionary of at most eight (its code a few bits; a high
/// part not in it an exception, kept with its row), the low part as it is.
/// For doubles that were no decimals, whose high bits (sign, exponent,
/// the leading mantissa) repeat.
struct AlpRd {
    n: usize,
    right: u8,
    dict: Vec<u16>,
    code_bits: u8,
    exceptions: Vec<(u32, u16)>,
    codes: Vec<u8>,
    rights: Vec<u8>,
}

impl AlpRd {
    /// The split least costly on `xs`'s sample, and its dictionary.
    fn choose(xs: &[f64]) -> (u8, Vec<u16>) {
        let s = sample(xs);
        let mut best = (usize::MAX, 64u8, Vec::new());
        for left in 1..=16u8 {
            let right = 64 - left;
            let mut counts: std::collections::HashMap<u16, usize> =
                std::collections::HashMap::new();
            for &v in &s {
                *counts.entry((v.to_bits() >> right) as u16).or_default() += 1;
            }
            let mut by: Vec<(u16, usize)> = counts.into_iter().collect();
            by.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            by.truncate(8);
            let kept: usize = by.iter().map(|&(_, c)| c).sum();
            let code_bits = bits_for(by.len().saturating_sub(1) as u64) as usize;
            let cost = s.len() * (code_bits + right as usize) + (s.len() - kept) * 48;
            if cost < best.0 {
                best = (cost, right, by.into_iter().map(|(l, _)| l).collect());
            }
        }
        (best.1, best.2)
    }

    fn encode(xs: &[f64]) -> Self {
        let (right, mut dict) = Self::choose(xs);
        dict.sort_unstable();
        let code_bits = bits_for(dict.len().saturating_sub(1) as u64);
        let mask = (1u64 << right) - 1;
        // The codes found first: with one entry they take no bits, and
        // `pack` reads nothing — the exceptions must not be found in it.
        let mut exceptions = Vec::new();
        let found: Vec<u64> = xs
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let left = (v.to_bits() >> right) as u16;
                match dict.binary_search(&left) {
                    Ok(c) => c as u64,
                    Err(_) => {
                        exceptions.push((i as u32, left));
                        0
                    }
                }
            })
            .collect();
        let mut codes = Vec::new();
        let mut rights = Vec::new();
        pack(found.into_iter(), code_bits, &mut codes);
        pack(xs.iter().map(|v| v.to_bits() & mask), right, &mut rights);
        AlpRd {
            n: xs.len(),
            right,
            dict,
            code_bits,
            exceptions,
            codes,
            rights,
        }
    }

    fn size(&self) -> usize {
        12 + 2 * self.dict.len() + 6 * self.exceptions.len() + self.codes.len() + self.rights.len()
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.push(self.right);
        out.push(self.dict.len() as u8);
        for l in &self.dict {
            out.extend_from_slice(&l.to_le_bytes());
        }
        out.push(self.code_bits);
        out.extend_from_slice(&(self.exceptions.len() as u32).to_le_bytes());
        for (i, _) in &self.exceptions {
            out.extend_from_slice(&i.to_le_bytes());
        }
        for (_, l) in &self.exceptions {
            out.extend_from_slice(&l.to_le_bytes());
        }
        out.extend_from_slice(&self.codes);
        out.extend_from_slice(&self.rights);
    }

    fn read(r: &mut Reader<'_>, n: usize) -> Result<Self> {
        let right = r.u8().map_err(|_| bad())?;
        if !(48..64).contains(&right) || n > MAX_ROWS {
            return Err(bad());
        }
        let m = usize::from(r.u8().map_err(|_| bad())?);
        if m > 8 {
            return Err(bad());
        }
        let mut dict = Vec::with_capacity(m);
        for _ in 0..m {
            let b = r.take(2).map_err(|_| bad())?;
            dict.push(u16::from_le_bytes([b[0], b[1]]));
        }
        let code_bits = r.u8().map_err(|_| bad())?;
        if code_bits > 3 {
            return Err(bad());
        }
        let x = r.u32().map_err(|_| bad())? as usize;
        if x > n {
            return Err(bad());
        }
        let mut rows = Vec::with_capacity(x);
        for _ in 0..x {
            rows.push(r.u32().map_err(|_| bad())?);
        }
        let mut exceptions = Vec::with_capacity(x);
        for &i in &rows {
            if i as usize >= n || exceptions.last().is_some_and(|&(p, _)| p >= i) {
                return Err(bad());
            }
            let b = r.take(2).map_err(|_| bad())?;
            exceptions.push((i, u16::from_le_bytes([b[0], b[1]])));
        }
        let codes = r
            .take((n * code_bits as usize).div_ceil(8))
            .map_err(|_| bad())?
            .to_vec();
        let rights = r
            .take((n * right as usize).div_ceil(8))
            .map_err(|_| bad())?
            .to_vec();
        Ok(AlpRd {
            n,
            right,
            dict,
            code_bits,
            exceptions,
            codes,
            rights,
        })
    }

    fn left(&self, i: usize, code: u64) -> Result<u16> {
        match self
            .exceptions
            .binary_search_by_key(&(i as u32), |&(p, _)| p)
        {
            Ok(k) => Ok(self.exceptions[k].1),
            Err(_) => self.dict.get(code as usize).copied().ok_or_else(bad),
        }
    }

    fn at(&self, i: usize) -> Result<f64> {
        let left = self.left(i, packed_at(&self.codes, i, self.code_bits)?)?;
        let low = packed_at(&self.rights, i, self.right)?;
        Ok(f64::from_bits((u64::from(left) << self.right) | low))
    }

    fn all(&self) -> Result<Vec<f64>> {
        let codes = unpack(&self.codes, self.n, self.code_bits)?;
        let lows = unpack(&self.rights, self.n, self.right)?;
        let mut out = Vec::with_capacity(self.n);
        for (&c, &low) in codes.iter().zip(&lows) {
            let left = *self.dict.get(c as usize).ok_or_else(bad)?;
            out.push(f64::from_bits((u64::from(left) << self.right) | low));
        }
        for &(i, left) in &self.exceptions {
            let k = i as usize;
            out[k] = f64::from_bits((u64::from(left) << self.right) | lows[k]);
        }
        Ok(out)
    }
}

/// Doubles (a `NULL` as 0.0) in the least of their layouts: ALP, ALP-RD
/// or as they are.
fn encode_floats(out: &mut Vec<u8>, xs: &[f64], nulls: Option<&[bool]>) {
    let n = xs.len();
    let raw = 8 * n;
    let alp = Alp::encode(xs);
    // Few exceptions: decimals, ALP's; else perhaps split.
    let rd = (alp.exceptions.len() * 8 > n).then(|| AlpRd::encode(xs));
    match rd {
        // Split only when it saves an eighth: its reads cost more.
        Some(rd) if rd.size() < alp.size().min(raw - raw / 8) => {
            header(out, ALP_RD, n, nulls);
            rd.write(out);
        }
        _ if alp.size() < raw => {
            header(out, ALP, n, nulls);
            alp.write(out);
        }
        _ => {
            header(out, FLOATS, n, nulls);
            for f in xs {
                out.extend_from_slice(&f.to_le_bytes());
            }
        }
    }
}

// -------------------------------------------- integers' differences

/// Integers as the first and the differences after it, those by frame of
/// reference: a clock's readings, a counter — the differences small and
/// alike where the values are not (§M17 TS6, Gorilla's and Parquet's
/// `DELTA_BINARY_PACKED` idea, without their per-block widths).  Every
/// [`ANCHOR`]th value is kept as it is too, so a row is read by adding at
/// most that many differences (an index's reads, a row at a time), and
/// differences all alike (a reading every 10 s) by one multiplication.
struct Deltas {
    first: i64,
    lo: i64,
    bits: u8,
    /// The values at rows `ANCHOR`, `2 · ANCHOR`, … (none when `bits` is
    /// 0).
    anchors: Vec<i64>,
    packed: Vec<u8>,
}

/// Rows between [`Deltas`]' values kept as they are.
const ANCHOR: usize = 256;

impl Deltas {
    /// `ints`' differences — a `NULL` taking its neighbour's value, so as
    /// not to break the run — or `None` for fewer than two values.
    fn of(ints: &[i64], nulls: Option<&[bool]>) -> Option<Self> {
        if ints.len() < 2 {
            return None;
        }
        let null = |i: usize| nulls.is_some_and(|z| z[i]);
        let start = (0..ints.len()).find(|&i| !null(i)).unwrap_or(0);
        let mut prev = ints[start];
        let filled: Vec<i64> = (0..ints.len())
            .map(|i| {
                if !null(i) {
                    prev = ints[i];
                }
                prev
            })
            .collect();
        let ds: Vec<i64> = filled.windows(2).map(|w| w[1].wrapping_sub(w[0])).collect();
        let lo = ds.iter().copied().min().unwrap_or(0);
        let hi = ds.iter().copied().max().unwrap_or(0);
        let bits = bits_for((hi as i128 - lo as i128) as u64);
        let mut packed = Vec::new();
        pack(
            ds.iter().map(|&d| d.wrapping_sub(lo) as u64),
            bits,
            &mut packed,
        );
        Some(Deltas {
            first: filled[0],
            lo,
            bits,
            // (Differences all alike need none: a multiplication.)
            anchors: if bits == 0 {
                Vec::new()
            } else {
                filled.iter().step_by(ANCHOR).skip(1).copied().collect()
            },
            packed,
        })
    }

    fn size(&self) -> usize {
        17 + 8 * self.anchors.len() + self.packed.len()
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.first.to_le_bytes());
        out.extend_from_slice(&self.lo.to_le_bytes());
        out.push(self.bits);
        for a in &self.anchors {
            out.extend_from_slice(&a.to_le_bytes());
        }
        out.extend_from_slice(&self.packed);
    }

    /// The layout of `n` values, read.
    fn read(r: &mut Reader<'_>, n: usize) -> Result<Self> {
        if n > MAX_ROWS {
            return Err(bad());
        }
        let first = r.u64().map_err(|_| bad())? as i64;
        let lo = r.u64().map_err(|_| bad())? as i64;
        let bits = r.u8().map_err(|_| bad())?;
        if bits > 64 {
            return Err(bad());
        }
        let kept = if bits == 0 {
            0
        } else {
            n.saturating_sub(1) / ANCHOR
        };
        let mut anchors = Vec::with_capacity(kept);
        for _ in 0..kept {
            anchors.push(r.u64().map_err(|_| bad())? as i64);
        }
        let packed = r.take(r.remaining()).map_err(|_| bad())?.to_vec();
        if packed.len() < (n.saturating_sub(1) * bits as usize).div_ceil(8) {
            return Err(bad());
        }
        Ok(Deltas {
            first,
            lo,
            bits,
            anchors,
            packed,
        })
    }

    /// The `n` integers (a `NULL`'s its neighbour's).
    fn all(&self, n: usize) -> Result<Vec<i64>> {
        let mut out = Vec::with_capacity(n);
        if n == 0 {
            return Ok(out);
        }
        let mut x = self.first;
        out.push(x);
        let lo = self.lo;
        for d in unpack(&self.packed, n - 1, self.bits)? {
            x = x.wrapping_add(lo.wrapping_add(d as i64));
            out.push(x);
        }
        Ok(out)
    }

    /// Row `i`'s integer: from the anchor before it.
    fn at(&self, i: usize) -> Result<i64> {
        let k = i / ANCHOR;
        if self.bits == 0 {
            return Ok(self.first.wrapping_add(self.lo.wrapping_mul(i as i64)));
        }
        let mut x = match k {
            0 => self.first,
            _ => *self.anchors.get(k - 1).ok_or_else(bad)?,
        };
        let from = k * ANCHOR;
        for j in from..i {
            let d = packed_at(&self.packed, j, self.bits)? as i64;
            x = x.wrapping_add(self.lo.wrapping_add(d));
        }
        Ok(x)
    }
}

/// Integers of kind `k` (0, or a time kind's), a `NULL` as 0: runs of
/// equal values when there are few, else frame of reference and bit
/// packing.
fn encode_ints(out: &mut Vec<u8>, k: u8, ints: &[i64], nulls: Option<&[bool]>) {
    let n = ints.len();
    let runs = 1 + ints.windows(2).filter(|w| w[0] != w[1]).count();
    let lo = ints.iter().copied().min().unwrap_or(0);
    let hi = ints.iter().copied().max().unwrap_or(0);
    let bits = bits_for((hi as i128 - lo as i128) as u64);
    let packed = n * bits as usize / 8;
    if let Some(d) = Deltas::of(ints, nulls)
        && d.size() < packed.min(runs * 12)
    {
        header(out, DELTAS, n, nulls);
        out.push(k);
        d.write(out);
        return;
    }
    if runs * 12 < packed {
        header(out, RUNS, n, nulls);
        out.push(k);
        out.extend_from_slice(&(runs as u32).to_le_bytes());
        let mut i = 0;
        while i < n {
            let mut j = i;
            while j < n && ints[j] == ints[i] {
                j += 1;
            }
            out.extend_from_slice(&ints[i].to_le_bytes());
            out.extend_from_slice(&((j - i) as u32).to_le_bytes());
            i = j;
        }
    } else {
        header(out, INTS, n, nulls);
        out.push(k);
        out.extend_from_slice(&lo.to_le_bytes());
        out.push(bits);
        pack(ints.iter().map(|&x| x.wrapping_sub(lo) as u64), bits, out);
    }
}

/// Strings laid out as a text vector's (a `NULL` empty): a sorted
/// dictionary and bit-packed codes when at most a quarter of them are
/// distinct, else offsets and bytes as they are.  The distinct ones are
/// counted by hashing, stopping past the quarter — no sort of every
/// string, only of a dictionary's.
fn encode_texts(
    out: &mut Vec<u8>,
    char: bool,
    n: usize,
    offsets: &[u32],
    bytes: &[u8],
    nulls: Option<&[bool]>,
) {
    let (dict_kind, text_kind) = if char {
        (CHAR_DICT, CHAR_TEXT)
    } else {
        (DICT, TEXT)
    };
    let at = |i: usize| &bytes[offsets[i] as usize..offsets[i + 1] as usize];
    let live = || (0..n).filter(|&i| !nulls.is_some_and(|n| n[i]));
    let room = (n / 4).min((1 << 20) - 1);
    let mut distinct: std::collections::HashSet<&[u8], crate::fasthash::FastBuild> =
        std::collections::HashSet::default();
    let few = live().all(|i| {
        distinct.insert(at(i));
        distinct.len() <= room
    });
    if few {
        let mut dict: Vec<&[u8]> = distinct.into_iter().collect();
        dict.sort_unstable();
        header(out, dict_kind, n, nulls);
        out.extend_from_slice(&(dict.len() as u32).to_le_bytes());
        for d in &dict {
            out.extend_from_slice(&(d.len() as u32).to_le_bytes());
            out.extend_from_slice(d);
        }
        let bits = bits_for(dict.len().saturating_sub(1) as u64);
        out.push(bits);
        let code = |i: usize| {
            if nulls.is_some_and(|n| n[i]) {
                0
            } else {
                dict.binary_search(&at(i)).expect("in the dictionary") as u64
            }
        };
        pack((0..n).map(code), bits, out);
    } else {
        header(out, text_kind, n, nulls);
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        for o in offsets {
            out.extend_from_slice(&o.to_le_bytes());
        }
        out.extend_from_slice(bytes);
    }
}

/// The `bits`-bit value at place `i` of a packed run.
fn packed_at(b: &[u8], i: usize, bits: u8) -> Result<u64> {
    if bits == 0 {
        return Ok(0);
    }
    if bits > 64 {
        return Err(bad());
    }
    let start = i * bits as usize;
    let (byte, shift) = (start / 8, start % 8);
    let need = (shift + bits as usize).div_ceil(8);
    let src = b.get(byte..byte + need).ok_or_else(bad)?;
    let mut acc = 0u128;
    for (k, &x) in src.iter().enumerate() {
        acc |= u128::from(x) << (8 * k);
    }
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    Ok((acc >> shift) as u64 & mask)
}

/// Row `i`'s value of a column [`encode`]d, read where it lies — `None`
/// for a layout that must be decoded whole to reach it (row encodings
/// back to back).
pub fn value_at(b: &[u8], i: usize) -> Result<Option<Value>> {
    Ok(values_at(b, &[i])?.map(|mut v| v.pop().expect("one value")))
}

/// [`value_at`] for each of `rows`, the column's header — a dictionary's
/// entries, a run list — read once for all.
pub fn values_at(b: &[u8], rows: &[usize]) -> Result<Option<Vec<Value>>> {
    let mut r = Reader::new(b);
    let kind = r.u8().map_err(|_| bad())?;
    let n = r.u32().map_err(|_| bad())? as usize;
    if rows.iter().any(|&i| i >= n) {
        return Err(bad());
    }
    let nulls = match r.u8().map_err(|_| bad())? {
        0 => None,
        _ => Some(r.take(n.div_ceil(8)).map_err(|_| bad())?),
    };
    let each = |f: &dyn Fn(usize) -> Result<Value>| -> Result<Option<Vec<Value>>> {
        let mut out = Vec::with_capacity(rows.len());
        for &i in rows {
            out.push(match nulls {
                Some(b) if packed_at(b, i, 1)? == 1 => Value::Null,
                _ => f(i)?,
            });
        }
        Ok(Some(out))
    };
    let int = |k: u8, x: i64| match time_kind(k) {
        None if k == 0 => Ok(Value::Int(x)),
        Some(t) => Ok(t.value(x)),
        None => Err(bad()),
    };
    match kind {
        INTS => {
            let k = r.u8().map_err(|_| bad())?;
            let lo = r.u64().map_err(|_| bad())? as i64;
            let bits = r.u8().map_err(|_| bad())?;
            let rest = r.take(r.remaining()).map_err(|_| bad())?;
            each(&|i| int(k, lo.wrapping_add(packed_at(rest, i, bits)? as i64)))
        }
        RUNS => {
            // Each run's value and the row past it.
            let k = r.u8().map_err(|_| bad())?;
            let runs = r.u32().map_err(|_| bad())? as usize;
            let mut ends = Vec::with_capacity(runs.min(n));
            let mut at = 0;
            for _ in 0..runs {
                let x = r.u64().map_err(|_| bad())? as i64;
                at += r.u32().map_err(|_| bad())? as usize;
                ends.push((at, x));
            }
            each(&|i| {
                let (_, x) = ends
                    .get(ends.partition_point(|&(end, _)| end <= i))
                    .ok_or_else(bad)?;
                int(k, *x)
            })
        }
        FLOATS => {
            let rest = r.take(r.remaining()).map_err(|_| bad())?;
            each(&|i| {
                let x = rest.get(8 * i..8 * i + 8).ok_or_else(bad)?;
                Ok(Value::Float(f64::from_bits(u64::from_le_bytes(
                    x.try_into().expect("8"),
                ))))
            })
        }
        ALP => {
            let a = Alp::read(&mut r, n)?;
            each(&|i| Ok(Value::Float(a.at(i)?)))
        }
        ALP_RD => {
            let a = AlpRd::read(&mut r, n)?;
            each(&|i| Ok(Value::Float(a.at(i)?)))
        }
        DELTAS => {
            // Each from the value kept before it.
            let k = r.u8().map_err(|_| bad())?;
            let d = Deltas::read(&mut r, n)?;
            each(&|i| int(k, d.at(i)?))
        }
        BOOLS => {
            let bytes = r.take(n.div_ceil(8)).map_err(|_| bad())?;
            each(&|i| Ok(Value::Bool(packed_at(bytes, i, 1)? == 1)))
        }
        TEXT | CHAR_TEXT => {
            let total = r.u32().map_err(|_| bad())? as usize;
            let offsets = r.take(4 * (n + 1)).map_err(|_| bad())?;
            let o = |k: usize| {
                u32::from_le_bytes(offsets[4 * k..4 * k + 4].try_into().expect("4")) as usize
            };
            let bytes = r.take(total).map_err(|_| bad())?;
            each(&|i| text_value(kind, bytes.get(o(i)..o(i + 1)).ok_or_else(bad)?))
        }
        DICT | CHAR_DICT => {
            // The dictionary's entries (lengths to skip by), then the rows'
            // codes.
            let m = r.u32().map_err(|_| bad())? as usize;
            let mut entries = Vec::with_capacity(m.min(n));
            for _ in 0..m {
                let len = r.u32().map_err(|_| bad())? as usize;
                entries.push(r.take(len).map_err(|_| bad())?);
            }
            let bits = r.u8().map_err(|_| bad())?;
            let rest = r.take(r.remaining()).map_err(|_| bad())?;
            each(&|i| {
                let s = entries
                    .get(packed_at(rest, i, bits)? as usize)
                    .ok_or_else(bad)?;
                text_value(kind, s)
            })
        }
        DECIMALS => {
            let scale = r.u8().map_err(|_| bad())?;
            let lo = r.u64().map_err(|_| bad())? as i64;
            let bits = r.u8().map_err(|_| bad())?;
            let rest = r.take(r.remaining()).map_err(|_| bad())?;
            each(&|i| {
                let m = lo.wrapping_add(packed_at(rest, i, bits)? as i64);
                Ok(Value::Numeric(crate::decimal::Decimal::new(
                    i128::from(m),
                    u32::from(scale),
                )?))
            })
        }
        _ => Ok(None),
    }
}

/// A text kind's value: `text`, or `char(n)` for the `CHAR_` kinds.
fn text_value(kind: u8, s: &[u8]) -> Result<Value> {
    let s = std::str::from_utf8(s).map_err(|_| bad())?.to_string();
    Ok(if matches!(kind, CHAR_DICT | CHAR_TEXT) {
        Value::Char(s)
    } else {
        Value::Text(s)
    })
}

/// `char(n)` values decoded as text: a char vector of the same bytes.
fn chars(v: Vector) -> Vector {
    match v {
        Vector::Text(offsets, bytes, nulls) => Vector::Char(offsets, bytes, nulls),
        v => v,
    }
}

/// A column [`encode`]d, as a vector.
pub fn decode(b: &[u8]) -> Result<Vector> {
    let kind = *b.first().ok_or_else(bad)?;
    let v = decode_kinds(b)?;
    Ok(if matches!(kind, CHAR_DICT | CHAR_TEXT) {
        chars(v)
    } else {
        v
    })
}

fn decode_kinds(b: &[u8]) -> Result<Vector> {
    let mut r = Reader::new(b);
    let kind = r.u8().map_err(|_| bad())?;
    let n = r.u32().map_err(|_| bad())? as usize;
    let nulls = match r.u8().map_err(|_| bad())? {
        0 => None,
        _ => {
            let bytes = r.take(n.div_ceil(8)).map_err(|_| bad())?;
            Some(
                unpack(bytes, n, 1)?
                    .into_iter()
                    .map(|x| x == 1)
                    .collect::<Vec<bool>>(),
            )
        }
    };
    let ints = |k: u8, data: Vec<i64>, nulls| match time_kind(k) {
        None if k == 0 => Ok(Vector::Int(data, nulls)),
        Some(t) => Ok(Vector::Time(t, data, nulls)),
        None => Err(bad()),
    };
    match kind {
        INTS => {
            let k = r.u8().map_err(|_| bad())?;
            let lo = r.u64().map_err(|_| bad())? as i64;
            let bits = r.u8().map_err(|_| bad())?;
            let rest = r.take(r.remaining()).map_err(|_| bad())?;
            let data = unpack(rest, n, bits)?
                .into_iter()
                .map(|d| lo.wrapping_add(d as i64))
                .collect();
            ints(k, data, nulls)
        }
        RUNS => {
            let k = r.u8().map_err(|_| bad())?;
            let runs = r.u32().map_err(|_| bad())? as usize;
            let mut data = Vec::with_capacity(n);
            for _ in 0..runs {
                let x = r.u64().map_err(|_| bad())? as i64;
                let c = r.u32().map_err(|_| bad())? as usize;
                if data.len() + c > n {
                    return Err(bad());
                }
                data.resize(data.len() + c, x);
            }
            if data.len() != n {
                return Err(bad());
            }
            ints(k, data, nulls)
        }
        FLOATS => {
            let bytes = r.take(8 * n).map_err(|_| bad())?;
            let data = bytes
                .as_chunks::<8>()
                .0
                .iter()
                .map(|&c| f64::from_le_bytes(c))
                .collect();
            Ok(Vector::Float(data, nulls))
        }
        ALP => Ok(Vector::Float(Alp::read(&mut r, n)?.all()?, nulls)),
        ALP_RD => Ok(Vector::Float(AlpRd::read(&mut r, n)?.all()?, nulls)),
        DELTAS => {
            let k = r.u8().map_err(|_| bad())?;
            let mut data = Deltas::read(&mut r, n)?.all(n)?;
            // A `NULL`'s 0, as the other layouts give it.
            if let Some(z) = &nulls {
                for (x, &null) in data.iter_mut().zip(z) {
                    if null {
                        *x = 0;
                    }
                }
            }
            ints(k, data, nulls)
        }
        BOOLS => {
            let bytes = r.take(n.div_ceil(8)).map_err(|_| bad())?;
            let data = unpack(bytes, n, 1)?.into_iter().map(|x| x == 1).collect();
            Ok(Vector::Bool(data, nulls))
        }
        DICT | CHAR_DICT => {
            let m = r.u32().map_err(|_| bad())? as usize;
            let mut dict = Vec::with_capacity(m.min(n));
            for _ in 0..m {
                let len = r.u32().map_err(|_| bad())? as usize;
                dict.push(r.take(len).map_err(|_| bad())?);
            }
            let bits = r.u8().map_err(|_| bad())?;
            let rest = r.take(r.remaining()).map_err(|_| bad())?;
            // As stored: the entries, and each row's code (a `NULL`'s 0).
            let mut codes = Vec::with_capacity(n);
            for (i, c) in unpack(rest, n, bits)?.into_iter().enumerate() {
                let null = nulls.as_ref().is_some_and(|z| z[i]);
                if !null && c as usize >= dict.len() {
                    return Err(bad());
                }
                codes.push(if null { 0 } else { c as u32 });
            }
            let mut offsets = Vec::with_capacity(dict.len() + 1);
            let mut bytes = Vec::new();
            offsets.push(0u32);
            for d in &dict {
                check_utf8(d)?;
                bytes.extend_from_slice(d);
                offsets.push(bytes.len() as u32);
            }
            let entries = if kind == CHAR_DICT {
                Vector::Char(offsets, bytes, None)
            } else {
                Vector::Text(offsets, bytes, None)
            };
            Ok(Vector::Dict(std::sync::Arc::new(entries), codes, nulls))
        }
        TEXT | CHAR_TEXT => {
            let total = r.u32().map_err(|_| bad())? as usize;
            let mut offsets = Vec::with_capacity(n + 1);
            for _ in 0..=n {
                let o = r.u32().map_err(|_| bad())?;
                if o as usize > total || offsets.last().is_some_and(|&p| o < p) {
                    return Err(bad());
                }
                offsets.push(o);
            }
            let bytes = r.take(total).map_err(|_| bad())?.to_vec();
            check_utf8(&bytes)?;
            Ok(Vector::Text(offsets, bytes, nulls))
        }
        VALUES => {
            let mut vals = Vec::with_capacity(n);
            for _ in 0..n {
                vals.push(decode_value(&mut r)?);
            }
            Ok(Vector::Values(vals))
        }
        DECIMALS => {
            let scale = u32::from(r.u8().map_err(|_| bad())?);
            let lo = r.u64().map_err(|_| bad())? as i64;
            let bits = r.u8().map_err(|_| bad())?;
            let rest = r.take(r.remaining()).map_err(|_| bad())?;
            if scale > crate::decimal::MAX_DIGITS {
                return Err(bad());
            }
            // As stored: one scale, each row's mantissa (a `NULL`'s 0; an
            // `i64`'s within the digits a decimal may have).
            let ms = unpack(rest, n, bits)?;
            let data = ms
                .into_iter()
                .enumerate()
                .map(|(i, d)| {
                    if nulls.as_ref().is_some_and(|z| z[i]) {
                        0
                    } else {
                        lo.wrapping_add(d as i64)
                    }
                })
                .collect();
            Ok(Vector::Dec(
                scale,
                crate::vector::Mantissas::Narrow(data),
                nulls,
            ))
        }
        _ => Err(bad()),
    }
}

fn check_utf8(b: &[u8]) -> Result<()> {
    std::str::from_utf8(b).map(|_| ()).map_err(|_| bad())
}

/// A column's least and greatest values not `NULL` (`NULL` for none), in
/// SQL's order, and how many are `NULL`.
pub fn stats(values: &[Value]) -> (Value, Value, u64) {
    let mut lo: Option<&Value> = None;
    let mut hi: Option<&Value> = None;
    let mut nulls = 0;
    for v in values {
        if v.is_null() {
            nulls += 1;
            continue;
        }
        if lo.is_none_or(|l| v.sort_cmp(l).is_lt()) {
            lo = Some(v);
        }
        if hi.is_none_or(|h| v.sort_cmp(h).is_gt()) {
            hi = Some(v);
        }
    }
    (
        lo.cloned().unwrap_or(Value::Null),
        hi.cloned().unwrap_or(Value::Null),
        nulls,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A decimal's unscaled value and scale, when the unscaled value fits 64
    /// bits.
    fn dec_of(v: &Value) -> Option<(i64, u32)> {
        match v {
            Value::Numeric(d) => Some((i64::try_from(d.mantissa()).ok()?, d.scale())),
            _ => None,
        }
    }

    /// An integer-like value: its kind (0 integer, else a [`TimeKind`]) and
    /// integer.
    fn int_of(v: &Value) -> Option<(u8, i64)> {
        Some(match v {
            Value::Int(i) => (0, *i),
            Value::Date(d) => (1, i64::from(*d)),
            Value::Time(t) => (2, *t),
            Value::Timestamp(t) => (3, *t),
            Value::TimestampTz(t) => (4, *t),
            _ => return None,
        })
    }

    /// The encoder as it was before typed vectors (PLAN.md §M14.20 W3b),
    /// value by value: what [`encode`] must write byte for byte.
    fn reference(values: &[Value]) -> Vec<u8> {
        let n = values.len();
        let mut out = Vec::new();
        let live = || values.iter().filter(|v| !v.is_null());
        let first = live().next();
        let kind = match first {
            None => BOOLS, // all NULL: any typed kind will do
            Some(f) if int_of(f).is_some() => {
                let k = int_of(f).expect("an integer").0;
                if live().all(|v| int_of(v).is_some_and(|(kv, _)| kv == k)) {
                    INTS
                } else {
                    VALUES
                }
            }
            Some(Value::Float(_)) if live().all(|v| matches!(v, Value::Float(_))) => FLOATS,
            Some(Value::Bool(_)) if live().all(|v| matches!(v, Value::Bool(_))) => BOOLS,
            Some(Value::Text(_)) if live().all(|v| matches!(v, Value::Text(_))) => TEXT,
            Some(Value::Char(_)) if live().all(|v| matches!(v, Value::Char(_))) => CHAR_TEXT,
            Some(f @ Value::Numeric(_))
                if dec_of(f).is_some_and(|(_, s)| {
                    live().all(|v| dec_of(v).is_some_and(|(_, vs)| vs == s))
                }) =>
            {
                DECIMALS
            }
            _ => VALUES,
        };
        let nulls: Vec<bool> = values.iter().map(Value::is_null).collect();
        let header = |out: &mut Vec<u8>, kind: u8| {
            out.push(kind);
            out.extend_from_slice(&(n as u32).to_le_bytes());
            if nulls.contains(&true) {
                out.push(1);
                bitmap(nulls.iter().copied(), out);
            } else {
                out.push(0);
            }
        };
        match kind {
            INTS => {
                let k = int_of(first.expect("a value")).expect("an integer").0;
                let ints: Vec<i64> = values
                    .iter()
                    .map(|v| int_of(v).map_or(0, |(_, x)| x))
                    .collect();
                // The layout chosen as the typed path chooses it (§M17 TS6).
                encode_ints(&mut out, k, &ints, Some(&nulls));
            }
            FLOATS => {
                let xs: Vec<f64> = values
                    .iter()
                    .map(|v| if let Value::Float(f) = v { *f } else { 0.0 })
                    .collect();
                encode_floats(&mut out, &xs, Some(&nulls));
            }
            BOOLS => {
                header(&mut out, BOOLS);
                bitmap(
                    values.iter().map(|v| matches!(v, Value::Bool(true))),
                    &mut out,
                );
            }
            TEXT | CHAR_TEXT => {
                fn text(v: &Value) -> &[u8] {
                    match v {
                        Value::Text(s) | Value::Char(s) => s.as_bytes(),
                        _ => &[],
                    }
                }
                let (dict_kind, text_kind) = if kind == CHAR_TEXT {
                    (CHAR_DICT, CHAR_TEXT)
                } else {
                    (DICT, TEXT)
                };
                let mut dict: Vec<&[u8]> =
                    values.iter().filter(|v| !v.is_null()).map(text).collect();
                dict.sort_unstable();
                dict.dedup();
                if dict.len() <= n / 4 && dict.len() < 1 << 20 {
                    header(&mut out, dict_kind);
                    out.extend_from_slice(&(dict.len() as u32).to_le_bytes());
                    for d in &dict {
                        out.extend_from_slice(&(d.len() as u32).to_le_bytes());
                        out.extend_from_slice(d);
                    }
                    let bits = bits_for(dict.len().saturating_sub(1) as u64);
                    out.push(bits);
                    let code = |v: &Value| {
                        if v.is_null() {
                            0
                        } else {
                            dict.binary_search(&text(v)).expect("in the dictionary") as u64
                        }
                    };
                    pack(values.iter().map(code), bits, &mut out);
                } else {
                    header(&mut out, text_kind);
                    let total: usize = values.iter().map(|v| text(v).len()).sum();
                    out.extend_from_slice(&(total as u32).to_le_bytes());
                    let mut at = 0u32;
                    out.extend_from_slice(&at.to_le_bytes());
                    for v in values {
                        at += text(v).len() as u32;
                        out.extend_from_slice(&at.to_le_bytes());
                    }
                    for v in values {
                        out.extend_from_slice(text(v));
                    }
                }
            }
            DECIMALS => {
                let scale = dec_of(first.expect("a value")).expect("a decimal").1;
                let ms: Vec<i64> = values
                    .iter()
                    .map(|v| dec_of(v).map_or(0, |(m, _)| m))
                    .collect();
                let lo = ms.iter().copied().min().unwrap_or(0);
                let hi = ms.iter().copied().max().unwrap_or(0);
                let bits = bits_for((hi as i128 - lo as i128) as u64);
                header(&mut out, DECIMALS);
                out.push(scale as u8);
                out.extend_from_slice(&lo.to_le_bytes());
                out.push(bits);
                pack(
                    ms.iter().map(|&x| x.wrapping_sub(lo) as u64),
                    bits,
                    &mut out,
                );
            }
            _ => {
                header(&mut out, VALUES);
                for v in values {
                    encode_value(&mut out, v);
                }
            }
        }
        out
    }

    /// [`encode`] of `values` against the reference encoder and [`stats`].
    fn same_as_reference(values: &[Value]) -> Vec<u8> {
        let (b, st) = encode(values.to_vec());
        assert_eq!(b, reference(values), "the bytes of {values:?}");
        assert_eq!(
            format!("{st:?}"),
            format!("{:?}", stats(values)),
            "the statistics of {values:?}"
        );
        b
    }

    fn roundtrip(values: Vec<Value>) -> usize {
        let b = same_as_reference(&values);
        let v = decode(&b).unwrap();
        let back: Vec<Value> = (0..values.len()).map(|i| v.value(i)).collect();
        assert_eq!(back, values);
        // A point read of each row: what decoding the column gives.
        for (i, want) in values.iter().enumerate() {
            if let Some(got) = value_at(&b, i).unwrap() {
                assert_eq!(&got, want, "row {i}");
            }
        }
        assert!(value_at(&b, values.len()).is_err());
        // Several at once, in any order, repeated.
        let first = (!values.is_empty()).then_some([0, 0]);
        let rows: Vec<usize> = (0..values.len())
            .rev()
            .step_by(3)
            .chain(first.into_iter().flatten())
            .collect();
        if let Some(got) = values_at(&b, &rows).unwrap() {
            let want: Vec<Value> = rows.iter().map(|&i| values[i].clone()).collect();
            assert_eq!(got, want);
        }
        b.len()
    }

    #[test]
    fn repeated_text_is_a_dictionary_read_a_row_at_a_time() {
        let modes = ["AIR", "MAIL", "RAIL", "SHIP", "TRUCK"];
        let values: Vec<Value> = (0..1000)
            .map(|i| {
                if i % 11 == 0 {
                    Value::Null
                } else {
                    Value::Text(modes[i % 5].into())
                }
            })
            .collect();
        roundtrip(values.clone());
        let b = encode(values.clone()).0;
        assert_eq!(b[0], DICT);
        assert_eq!(value_at(&b, 3).unwrap(), Some(Value::Text("SHIP".into())));
        assert_eq!(value_at(&b, 0).unwrap(), Some(Value::Null));
    }

    #[test]
    fn char_values_are_text_kinds_of_their_own() {
        let pad = |s: &str| Value::Char(format!("{s:<10}"));
        let modes: Vec<Value> = (0..1000)
            .map(|i| {
                if i % 13 == 0 {
                    Value::Null
                } else {
                    pad(["AIR", "MAIL", "SHIP"][i % 3])
                }
            })
            .collect();
        roundtrip(modes.clone());
        assert_eq!(encode(modes.clone()).0[0], CHAR_DICT);
        assert_eq!(
            value_at(&encode(modes.clone()).0, 2).unwrap(),
            Some(pad("SHIP"))
        );
        let unique: Vec<Value> = (0..100).map(|i| pad(&format!("c{i}"))).collect();
        roundtrip(unique.clone());
        assert_eq!(encode(unique.clone()).0[0], CHAR_TEXT);
        assert_eq!(
            value_at(&encode(unique.clone()).0, 7).unwrap(),
            Some(pad("c7"))
        );
    }

    #[test]
    fn decimals_of_one_scale_pack_their_unscaled_values() {
        let d = |m: i128, s: u32| Value::Numeric(crate::decimal::Decimal::new(m, s).unwrap());
        let prices: Vec<Value> = (0..1000)
            .map(|i| {
                if i % 9 == 0 {
                    Value::Null
                } else {
                    d(90_000 + i * 37, 2)
                }
            })
            .collect();
        assert!(roundtrip(prices.clone()) < 1000 * 4, "packed");
        assert_eq!(encode(prices.clone()).0[0], DECIMALS);
        assert!(value_at(&encode(prices.clone()).0, 5).unwrap().is_some());
        // Of two scales, or past 64 bits: each value as it is.
        let mixed = vec![d(15, 1), d(150, 2), Value::Null];
        roundtrip(mixed.clone());
        assert_eq!(encode(mixed.clone()).0[0], VALUES);
        let wide = vec![d(i128::from(i64::MAX) * 10, 0), d(1, 0)];
        roundtrip(wide.clone());
        assert_eq!(encode(wide.clone()).0[0], VALUES);
        roundtrip(vec![
            d(-5, 3),
            d(i128::from(i64::MIN), 3),
            d(i128::from(i64::MAX), 3),
        ]);
    }

    #[test]
    fn columns_round_trip_in_their_encodings() {
        roundtrip(vec![]);
        roundtrip(vec![Value::Null; 5]);
        let ints: Vec<Value> = (0..1000).map(|i| Value::Int(1_000_000 + i * 3)).collect();
        assert!(roundtrip(ints) < 1000 * 2);
        let runs: Vec<Value> = (0..1000).map(|i| Value::Int(i / 100)).collect();
        assert!(roundtrip(runs) < 200);
        roundtrip(vec![
            Value::Int(i64::MIN),
            Value::Int(i64::MAX),
            Value::Null,
            Value::Int(0),
        ]);
        roundtrip((0..50).map(|i| Value::Date(i * 7 - 100)).collect());
        roundtrip((0..50).map(|i| Value::TimestampTz(i * 1_000_000)).collect());
        roundtrip(vec![Value::Int(1), Value::Date(2)]); // mixed: values
        roundtrip(vec![Value::Float(1.5), Value::Null, Value::Float(-0.25)]);
        roundtrip((0..100).map(|i| Value::Bool(i % 3 == 0)).collect());
        let names: Vec<Value> = (0..1000)
            .map(|i| Value::Text(format!("city {}", i % 7)))
            .collect();
        assert!(roundtrip(names) < 1000);
        roundtrip(
            (0..100)
                .map(|i| Value::Text(format!("unique é {i}")))
                .collect(),
        );
        roundtrip(vec![
            Value::Text(String::new()),
            Value::Null,
            Value::Text("x".into()),
        ]);
        roundtrip(vec![
            Value::Numeric(crate::decimal::Decimal::from_i64(5)),
            Value::Array(vec![Value::Int(1)]),
            Value::Null,
        ]);
        for bits in [1u8, 7, 13, 33, 64] {
            let xs: Vec<u64> = (0..77)
                .map(|i| (i * 2654435761u64) & ((1u128 << bits) - 1) as u64)
                .collect();
            let mut b = Vec::new();
            pack(xs.iter().copied(), bits, &mut b);
            assert_eq!(unpack(&b, xs.len(), bits).unwrap(), xs);
        }
    }

    /// Typed vectors encode as the values did, byte for byte, with the same
    /// statistics: random columns of every kind, `NULL`s, ties, `NaN` and
    /// `-0.0`, padded and unpadded `char(n)`, decimals past 64 bits.
    #[test]
    fn typed_encoding_is_the_value_encoding() {
        let mut state = 0x5eed_u64;
        let mut next = move || {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            crate::kernels::mix(state)
        };
        let d = |m: i128, s: u32| Value::Numeric(crate::decimal::Decimal::new(m, s).unwrap());
        for round in 0..400 {
            let n = (next() % 300) as usize;
            let kind = round % 11;
            let nulls = next() % 3;
            let spread = 1 + next() % 1000;
            let col: Vec<Value> = (0..n)
                .map(|_| {
                    let r = next();
                    if nulls > 0 && r % (2 + nulls * 3) == 0 {
                        return Value::Null;
                    }
                    let x = (r >> 8) % spread;
                    match kind {
                        0 => Value::Int(x as i64 - 500),
                        1 => Value::Int(if r % 2 == 0 {
                            i64::MIN
                        } else {
                            i64::MAX - x as i64
                        }),
                        2 => Value::Date(x as i32 - 300),
                        3 => Value::Timestamp((x as i64) * 1_000_000),
                        4 => Value::Float(match r % 7 {
                            0 => f64::NAN,
                            1 => -0.0,
                            2 => 0.0,
                            _ => x as f64 / 8.0 - 3.0,
                        }),
                        5 => Value::Bool(x % 2 == 0),
                        6 => Value::Text(format!("t{}", x % (1 + spread / 50))),
                        7 => Value::Char(format!(
                            "{:<w$}",
                            format!("c{x}"),
                            w = 4 + (r % 3) as usize
                        )),
                        8 => d(x as i128 * 37 - 900, 2),
                        9 => d(
                            if r % 5 == 0 {
                                i128::from(i64::MAX) * 3
                            } else {
                                x as i128
                            },
                            1,
                        ),
                        _ => match r % 3 {
                            0 => Value::Int(x as i64),
                            1 => Value::Text(x.to_string()),
                            _ => Value::Time(x as i64),
                        },
                    }
                })
                .collect();
            same_as_reference(&col);
        }
        // A dictionary at a quarter distinct, not past it.
        for distinct in [25, 26] {
            let col: Vec<Value> = (0..100)
                .map(|i| Value::Text(format!("v{}", i % distinct)))
                .collect();
            let b = same_as_reference(&col);
            assert_eq!(b[0], if distinct == 25 { DICT } else { TEXT });
        }
    }

    /// Doubles that were decimals by ALP, others split by ALP-RD, the rest
    /// as they are — each read back bit for bit, a row at a time and
    /// whole; timestamps a clock reads by their differences (§M17 TS6).
    #[test]
    fn metrics_take_their_own_encodings() {
        let floats = |xs: &[f64]| -> Vec<Value> { xs.iter().map(|&x| Value::Float(x)).collect() };
        // Prices with two decimals: ALP, a quarter of the bytes or less.
        let prices: Vec<f64> = (0..4096)
            .map(|i| ((i * 7919) % 100_000) as f64 / 100.0)
            .collect();
        let (b, _) = encode(floats(&prices));
        assert_eq!(b[0], ALP);
        assert!(b.len() < 8 * 4096 * 3 / 10, "{}", b.len()); // 17 bits a price
        roundtrip(floats(&prices));
        // Sensor readings, one decimal, with NaN, infinities, -0.0 and NULLs.
        let mut col = floats(
            &(0..1000)
                .map(|i| 20.0 + (i % 50) as f64 / 10.0)
                .collect::<Vec<_>>(),
        );
        col[3] = Value::Float(f64::NAN);
        col[10] = Value::Float(f64::INFINITY);
        col[11] = Value::Float(f64::NEG_INFINITY);
        col[12] = Value::Float(-0.0);
        col[13] = Value::Float(1e300);
        col[14] = Value::Null;
        col[999] = Value::Float(0.1 + 0.2);
        let (b, _) = encode(col.clone());
        assert_eq!(b[0], ALP);
        // Bit for bit (`-0.0` is `0.0` and `NaN` itself to `=`).
        let back = decode(&b).unwrap();
        for (i, v) in col.iter().enumerate() {
            let at = value_at(&b, i).unwrap().unwrap();
            match (v, back.value(i), at) {
                (Value::Float(x), Value::Float(y), Value::Float(z)) => {
                    assert_eq!(
                        (x.to_bits(), x.to_bits()),
                        (y.to_bits(), z.to_bits()),
                        "row {i}"
                    );
                }
                (Value::Null, Value::Null, Value::Null) => {}
                o => panic!("{o:?}"),
            }
        }
        roundtrip(col);
        // Doubles of no decimal: their high bits repeat — ALP-RD.
        let mut x = 0x1234_5678_u64;
        let noise: Vec<f64> = (0..2048)
            .map(|_| {
                x = crate::kernels::mix(x.wrapping_add(0x9e37_79b9_7f4a_7c15));
                1.0 + (x >> 11) as f64 / (1u64 << 53) as f64
            })
            .collect();
        let (b, _) = encode(floats(&noise));
        assert_eq!(b[0], ALP_RD);
        assert!(b.len() < 8 * 2048, "{}", b.len());
        roundtrip(floats(&noise));
        // The same with a few values of other high bits (readings clamped
        // to 0 and 100): one dictionary entry, its codes no bits, and the
        // exceptions kept all the same (they were lost, 2026-12-11).
        let mut clamped = noise.clone();
        // (Off the rows the layout is chosen on, every 32nd: not in the
        // dictionary.)
        for (i, v) in clamped.iter_mut().enumerate() {
            match i % 97 {
                5 if i % 32 != 0 => *v = 0.0,
                6 if i % 32 != 0 => *v = 100.0,
                _ => {}
            }
        }
        let (b, _) = encode(floats(&clamped));
        assert_eq!(b[0], ALP_RD);
        let back = decode(&b).unwrap();
        for (i, v) in clamped.iter().enumerate() {
            match back.value(i) {
                Value::Float(f) => assert_eq!(f.to_bits(), v.to_bits(), "row {i}"),
                o => panic!("{o:?}"),
            }
        }
        // Bits of every kind: as they are.
        let bits: Vec<f64> = (0..512)
            .map(|i| f64::from_bits(crate::kernels::mix(i as u64 * 7 + 1)))
            .collect();
        let (b, _) = encode(floats(&bits));
        assert_eq!(b[0], FLOATS);
        let back = decode(&b).unwrap();
        for (i, v) in bits.iter().enumerate() {
            match back.value(i) {
                Value::Float(f) => assert_eq!(f.to_bits(), v.to_bits()),
                o => panic!("{o:?}"),
            }
        }
        // A reading every 10 s: two bytes and a little, not 8 a row.
        let ts: Vec<Value> = (0..10_000)
            .map(|i| Value::Timestamp(850_000_000_000_000 + i * 10_000_000))
            .collect();
        let (b, _) = encode(ts.clone());
        assert_eq!(b[0], DELTAS);
        assert!(b.len() < 64, "{}", b.len());
        roundtrip(ts);
        // With jitter and NULLs: still differences, read back.
        let mut y = 7u64;
        let jitter: Vec<Value> = (0..5000)
            .map(|i| {
                y = crate::kernels::mix(y);
                if y.is_multiple_of(17) {
                    Value::Null
                } else {
                    Value::Timestamp(850_000_000_000_000 + i * 1_000_000 + (y % 1000) as i64)
                }
            })
            .collect();
        let (b, _) = encode(jitter.clone());
        assert_eq!(b[0], DELTAS);
        roundtrip(jitter.clone());
        // A point read of each layout, without decoding the column (the
        // differences' from the value kept before it).
        for col in [floats(&prices), floats(&noise), jitter] {
            let (b, _) = encode(col.clone());
            for i in [0, 1, 255, 256, 257, 777, col.len() - 1] {
                assert_eq!(value_at(&b, i).unwrap(), Some(col[i].clone()));
            }
        }
    }

    #[test]
    fn damaged_segments_are_errors() {
        let b = encode(
            (0..100)
                .map(|i| Value::Text(format!("t{}", i % 3)))
                .collect::<Vec<_>>(),
        )
        .0;
        for cut in 0..b.len() {
            let _ = decode(&b[..cut]); // no panic
        }
        let mut bad = b.clone();
        bad[0] = 99;
        assert!(decode(&bad).is_err()); // The metrics' layouts (§M17 TS6): cut anywhere, or a byte
        // changed anywhere, an error or values — never a panic.
        let mut x = 3u64;
        let cols: Vec<Vec<Value>> = vec![
            (0..300).map(|i| Value::Float(i as f64 / 4.0)).collect(),
            (0..300)
                .map(|_| {
                    x = crate::kernels::mix(x);
                    Value::Float(1.0 + (x >> 12) as f64 / (1u64 << 52) as f64)
                })
                .collect(),
            (0..300).map(|i| Value::Timestamp(i * 1_000)).collect(),
        ];
        for col in cols {
            let b = encode(col).0;
            assert!(matches!(b[0], ALP | ALP_RD | DELTAS), "{}", b[0]);
            for cut in 0..b.len() {
                let _ = decode(&b[..cut]);
                let _ = values_at(&b[..cut], &[0, 299]);
            }
            for at in 0..b.len() {
                for flip in [1u8, 0x80, 0xff] {
                    let mut d = b.clone();
                    d[at] ^= flip;
                    let _ = decode(&d);
                    let _ = values_at(&d, &[0, 150, 299]);
                }
            }
        }
    }
}
