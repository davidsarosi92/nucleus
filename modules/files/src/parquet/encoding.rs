// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Parquet's encodings (`Encodings.md`): the RLE / bit-packing hybrid
//! (levels, dictionary indices, booleans), the deprecated BIT_PACKED
//! levels, DELTA_BINARY_PACKED (Lemire and Boytsov's binary packing of
//! deltas in miniblocks), DELTA_LENGTH_BYTE_ARRAY, DELTA_BYTE_ARRAY
//! (front coding), BYTE_STREAM_SPLIT and PLAIN.

use crate::{Result, corrupt};

fn bad(m: &str) -> crate::Error {
    corrupt(format!("page data: {m}"))
}

/// An unsigned LEB128 varint at `*pos`.
pub(crate) fn uleb(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    for shift in (0..70).step_by(7) {
        let b = *buf.get(*pos).ok_or_else(|| bad("truncated varint"))?;
        *pos += 1;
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

fn zigzag(v: u64) -> i64 {
    (v >> 1) as i64 ^ -((v & 1) as i64)
}

/// The bits needed for values up to `max`.
pub(crate) fn bit_width(max: u64) -> u32 {
    64 - max.leading_zeros()
}

/// Unpacks `n` values of `width` bits (≤ 64), least significant bit
/// first, from `buf`; bytes missing at the end read as zeros.
pub(crate) fn unpack(buf: &[u8], width: u32, n: usize, out: &mut Vec<u64>) {
    if width == 0 {
        out.extend(std::iter::repeat_n(0, n));
        return;
    }
    let mask = if width == 64 {
        u64::MAX
    } else {
        (1u64 << width) - 1
    };
    if width <= 56 {
        // A value's bits within the 8 bytes from its first: one load each
        // (the last bytes padded with zeros).
        out.reserve(n);
        let w = width as usize;
        for k in 0..n {
            let bit = k * w;
            let at = bit / 8;
            let word = match buf.get(at..at + 8) {
                Some(b) => u64::from_le_bytes(b.try_into().expect("8 bytes")),
                None => {
                    let mut b = [0u8; 8];
                    let rest = buf.get(at..).unwrap_or(&[]);
                    b[..rest.len()].copy_from_slice(rest);
                    u64::from_le_bytes(b)
                }
            };
            out.push((word >> (bit % 8)) & mask);
        }
        return;
    }
    let mut bit = 0usize;
    for _ in 0..n {
        let mut v = 0u64;
        let mut got = 0u32;
        while got < width {
            let byte = buf.get(bit / 8).copied().unwrap_or(0);
            let off = (bit % 8) as u32;
            let take = (8 - off).min(width - got);
            let part = (u64::from(byte) >> off) & ((1u64 << take) - 1);
            v |= part << got;
            got += take;
            bit += take as usize;
        }
        out.push(v & mask);
    }
}

/// The RLE / bit-packing hybrid of `width`-bit values (no length prefix):
/// `n` values.
pub(crate) fn rle_hybrid(buf: &[u8], width: u32, n: usize) -> Result<Vec<u64>> {
    if width > 64 {
        return Err(bad("bit width over 64"));
    }
    let mut out = Vec::with_capacity(n);
    let mut pos = 0;
    let bytes = width.div_ceil(8) as usize;
    while out.len() < n {
        if pos >= buf.len() {
            return Err(bad("RLE data ends early"));
        }
        let h = uleb(buf, &mut pos)?;
        let need = n - out.len();
        if h & 1 == 1 {
            // Bit-packed: groups of 8 values.
            let groups = usize::try_from(h >> 1).map_err(|_| bad("run too long"))?;
            let count = groups.checked_mul(8).ok_or_else(|| bad("run too long"))?;
            let len = groups
                .checked_mul(width as usize)
                .ok_or_else(|| bad("run too long"))?;
            let end = pos.saturating_add(len).min(buf.len());
            unpack(&buf[pos..end], width, count.min(need), &mut out);
            pos = pos.saturating_add(len);
        } else {
            let count = usize::try_from(h >> 1).map_err(|_| bad("run too long"))?;
            let b = buf
                .get(pos..pos + bytes)
                .ok_or_else(|| bad("truncated RLE run"))?;
            let mut v = 0u64;
            for (i, &x) in b.iter().enumerate() {
                v |= u64::from(x) << (8 * i);
            }
            pos += bytes;
            if count == 0 {
                continue;
            }
            out.extend(std::iter::repeat_n(v, count.min(need)));
        }
    }
    Ok(out)
}

/// The deprecated BIT_PACKED encoding of levels: most significant bit
/// first.  Its length in bytes is fixed by `n` and `width`.
pub(crate) fn bit_packed_msb(buf: &[u8], width: u32, n: usize) -> Result<(Vec<u64>, usize)> {
    let len = (n * width as usize).div_ceil(8);
    let b = buf
        .get(..len)
        .ok_or_else(|| bad("truncated BIT_PACKED levels"))?;
    let mut out = Vec::with_capacity(n);
    let mut bit = 0usize;
    for _ in 0..n {
        let mut v = 0u64;
        for _ in 0..width {
            let x = (b[bit / 8] >> (7 - bit % 8)) & 1;
            v = (v << 1) | u64::from(x);
            bit += 1;
        }
        out.push(v);
    }
    Ok((out, len))
}

/// DELTA_BINARY_PACKED: the values (64-bit, wrapping; INT32 columns take
/// the low 32 bits) and the bytes the encoding took.  More than `limit`
/// values is an error (a page's value count bounds them: a miniblock of
/// bit width 0 gives values without taking bytes).
pub(crate) fn delta_binary_packed(buf: &[u8], limit: usize) -> Result<(Vec<i64>, usize)> {
    let mut pos = 0;
    let block = uleb(buf, &mut pos)?;
    let minis = uleb(buf, &mut pos)?;
    let total = uleb(buf, &mut pos)?;
    let first = zigzag(uleb(buf, &mut pos)?);
    if block == 0
        || block % 128 != 0
        || minis == 0
        || block % minis != 0
        || (block / minis) % 32 != 0
    {
        return Err(bad("bad DELTA_BINARY_PACKED header"));
    }
    let total = usize::try_from(total).map_err(|_| bad("too many values"))?;
    if total > limit {
        return Err(bad("more values than the page has"));
    }
    let per_mini = usize::try_from(block / minis).map_err(|_| bad("block too large"))?;
    let minis = usize::try_from(minis).map_err(|_| bad("block too large"))?;
    if minis > buf.len() {
        return Err(bad("more miniblocks than bytes"));
    }
    let mut out = Vec::with_capacity(total);
    if total == 0 {
        return Ok((out, pos));
    }
    out.push(first);
    let mut last = first;
    let mut tmp = Vec::with_capacity(per_mini.min(total));
    while out.len() < total {
        let min_delta = zigzag(uleb(buf, &mut pos)?);
        let widths = buf
            .get(pos..pos + minis)
            .ok_or_else(|| bad("truncated miniblock widths"))?
            .to_vec();
        pos += minis;
        for &w in &widths {
            if out.len() >= total {
                break;
            }
            if w > 64 {
                return Err(bad("miniblock bit width over 64"));
            }
            let len = per_mini
                .checked_mul(usize::from(w))
                .ok_or_else(|| bad("miniblock too large"))?
                / 8;
            let end = pos.saturating_add(len);
            if end > buf.len() {
                // The last miniblock may be cut short by some writers:
                // take what is there.
                if out.len() + per_mini < total {
                    return Err(bad("truncated miniblock"));
                }
            }
            tmp.clear();
            let take = per_mini.min(total - out.len());
            unpack(
                &buf[pos.min(buf.len())..end.min(buf.len())],
                u32::from(w),
                take,
                &mut tmp,
            );
            for &d in &tmp {
                last = last.wrapping_add(min_delta).wrapping_add(d as i64);
                out.push(last);
            }
            pos = end.min(buf.len());
        }
    }
    Ok((out, pos))
}

/// DELTA_LENGTH_BYTE_ARRAY: `n` values (borrowed) and the bytes taken.
pub(crate) fn delta_length_byte_array(buf: &[u8], n: usize) -> Result<(Vec<&[u8]>, usize)> {
    let (lens, mut pos) = delta_binary_packed(buf, n)?;
    if lens.len() < n {
        return Err(bad("fewer lengths than values"));
    }
    let mut out = Vec::with_capacity(n);
    for &l in &lens[..n] {
        let l = usize::try_from(l).map_err(|_| bad("negative length"))?;
        let end = pos.checked_add(l).ok_or_else(|| bad("length overflows"))?;
        out.push(
            buf.get(pos..end)
                .ok_or_else(|| bad("truncated byte array"))?,
        );
        pos = end;
    }
    Ok((out, pos))
}

/// DELTA_BYTE_ARRAY: `n` values.
pub(crate) fn delta_byte_array(buf: &[u8], n: usize) -> Result<Vec<Vec<u8>>> {
    let (prefixes, pos) = delta_binary_packed(buf, n)?;
    let (suffixes, _) = delta_length_byte_array(&buf[pos..], n)?;
    if prefixes.len() < n {
        return Err(bad("fewer prefix lengths than values"));
    }
    let mut out: Vec<Vec<u8>> = Vec::with_capacity(n);
    for (i, s) in suffixes.into_iter().enumerate() {
        let p = usize::try_from(prefixes[i]).map_err(|_| bad("negative prefix length"))?;
        let mut v = Vec::with_capacity(p + s.len());
        if p > 0 {
            let prev = out
                .last()
                .ok_or_else(|| bad("prefix with no previous value"))?;
            v.extend_from_slice(
                prev.get(..p)
                    .ok_or_else(|| bad("prefix longer than the previous value"))?,
            );
        }
        v.extend_from_slice(s);
        out.push(v);
    }
    Ok(out)
}

/// BYTE_STREAM_SPLIT of `n` values of `width` bytes: the values' bytes,
/// joined again.
pub(crate) fn byte_stream_split(buf: &[u8], width: usize, n: usize) -> Result<Vec<u8>> {
    if width == 0 {
        return Ok(Vec::new());
    }
    let streams = buf.len() / width;
    if streams < n || !buf.len().is_multiple_of(width) {
        return Err(bad("BYTE_STREAM_SPLIT data does not fit its values"));
    }
    let mut out = vec![0u8; n * width];
    for (k, stream) in buf.chunks_exact(streams).enumerate() {
        for (i, &b) in stream[..n].iter().enumerate() {
            out[i * width + k] = b;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rle_hybrid_runs() {
        // The specification's example: 0..7 bit-packed at width 3.
        let buf = [0x03, 0b1000_1000, 0b1100_0110, 0b1111_1010];
        assert_eq!(rle_hybrid(&buf, 3, 8).unwrap(), [0, 1, 2, 3, 4, 5, 6, 7]);
        // An RLE run of 5 × 3, then 3 bit-packed values (a group of 8, cut).
        let buf = [5 << 1, 3, 0x03, 0b1000_1000, 0b1100_0110, 0b1111_1010];
        assert_eq!(rle_hybrid(&buf, 3, 8).unwrap(), [3, 3, 3, 3, 3, 0, 1, 2]);
        // A two-byte RLE value.
        assert_eq!(
            rle_hybrid(&[2 << 1, 0x34, 0x12], 13, 2).unwrap(),
            [0x1234, 0x1234]
        );
        // Too little data.
        assert!(rle_hybrid(&[2 << 1, 1], 1, 3).is_err());
        // Width 0: every value 0.
        assert_eq!(rle_hybrid(&[4 << 1], 0, 4).unwrap(), [0, 0, 0, 0]);
    }

    #[test]
    fn bit_packed_msb_first() {
        // The specification's example: 0..7 at width 3.
        let (v, len) = bit_packed_msb(&[0b0000_0101, 0b0011_1001, 0b0111_0111], 3, 8).unwrap();
        assert_eq!(v, [0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(len, 3);
    }

    /// Writes a DELTA_BINARY_PACKED stream (block 128, 4 miniblocks of
    /// 32) of `values`: the reader's check.
    fn encode_delta(values: &[i64]) -> Vec<u8> {
        fn uleb(mut v: u64, out: &mut Vec<u8>) {
            loop {
                let b = (v & 0x7f) as u8;
                v >>= 7;
                if v == 0 {
                    out.push(b);
                    return;
                }
                out.push(b | 0x80);
            }
        }
        let zz = |v: i64| ((v << 1) ^ (v >> 63)) as u64;
        let mut out = Vec::new();
        uleb(128, &mut out);
        uleb(4, &mut out);
        uleb(values.len() as u64, &mut out);
        uleb(zz(*values.first().unwrap_or(&0)), &mut out);
        let deltas: Vec<i64> = values.windows(2).map(|w| w[1].wrapping_sub(w[0])).collect();
        for block in deltas.chunks(128) {
            let min = *block.iter().min().unwrap();
            uleb(zz(min), &mut out);
            let rel: Vec<u64> = block.iter().map(|d| d.wrapping_sub(min) as u64).collect();
            let minis: Vec<&[u64]> = rel.chunks(32).collect();
            let widths: Vec<u32> = (0..4)
                .map(|i| {
                    minis
                        .get(i)
                        .map_or(0, |m| bit_width(*m.iter().max().unwrap()))
                })
                .collect();
            out.extend(widths.iter().map(|&w| w as u8));
            for (m, &w) in minis.iter().zip(&widths) {
                let mut bits = vec![0u8; 32 * w as usize / 8];
                for (i, &v) in m.iter().enumerate() {
                    for b in 0..w as usize {
                        if v >> b & 1 == 1 {
                            let bit = i * w as usize + b;
                            bits[bit / 8] |= 1 << (bit % 8);
                        }
                    }
                }
                out.extend(bits);
            }
        }
        out
    }

    #[test]
    fn delta_binary_packed_examples() {
        // The specification's first example: 1..=5, block size 8 (invalid
        // for writers, so built at 128 here).
        for values in [
            vec![1i64, 2, 3, 4, 5],
            vec![7, 5, 3, 1, 2, 3, 4, 5],
            vec![],
            vec![42],
            (0..1000).map(|i| (i * 7919) % 1013 - 500).collect(),
            vec![i64::MIN, i64::MAX, 0, i64::MIN, -1, 1],
        ] {
            let enc = encode_delta(&values);
            let (got, used) = delta_binary_packed(&enc, values.len()).unwrap();
            assert_eq!(got, values);
            assert_eq!(used, enc.len(), "{values:?}");
        }
        // INT32 wrapping: the low 32 bits.
        let v32 = [i32::MAX as i64, i32::MIN as i64];
        let enc = encode_delta(&v32);
        let (got, _) = delta_binary_packed(&enc, 2).unwrap();
        assert!(delta_binary_packed(&enc, 1).is_err());
        assert_eq!(
            got.iter().map(|&v| v as i32).collect::<Vec<_>>(),
            [i32::MAX, i32::MIN]
        );
        assert!(delta_binary_packed(&[100, 4, 1, 0], 10).is_err()); // block not a multiple of 128
    }

    #[test]
    fn delta_byte_arrays() {
        // The specification's examples.
        let mut buf = encode_delta(&[5, 5, 6, 6]);
        buf.extend_from_slice(b"HelloWorldFoobarABCDEF");
        let (v, used) = delta_length_byte_array(&buf, 4).unwrap();
        assert_eq!(v, [&b"Hello"[..], b"World", b"Foobar", b"ABCDEF"]);
        assert_eq!(used, buf.len());
        let mut buf = encode_delta(&[0, 2, 0, 3]);
        buf.extend(encode_delta(&[4, 2, 6, 5]));
        buf.extend_from_slice(b"axislebabbleyhood");
        let v = delta_byte_array(&buf, 4).unwrap();
        assert_eq!(
            v,
            [
                b"axis".to_vec(),
                b"axle".to_vec(),
                b"babble".to_vec(),
                b"babyhood".to_vec()
            ]
        );
        // A prefix longer than the previous value.
        let mut buf = encode_delta(&[0, 9]);
        buf.extend(encode_delta(&[1, 1]));
        buf.extend_from_slice(b"ab");
        assert!(delta_byte_array(&buf, 2).is_err());
    }

    #[test]
    fn byte_stream_split_example() {
        // The specification's example: three 4-byte values.
        let enc = [
            0xAA, 0x00, 0xA3, 0xBB, 0x11, 0xB4, 0xCC, 0x22, 0xC5, 0xDD, 0x33, 0xD6,
        ];
        assert_eq!(
            byte_stream_split(&enc, 4, 3).unwrap(),
            [
                0xAA, 0xBB, 0xCC, 0xDD, 0x00, 0x11, 0x22, 0x33, 0xA3, 0xB4, 0xC5, 0xD6
            ]
        );
        assert!(byte_stream_split(&enc[..11], 4, 3).is_err());
    }
}
