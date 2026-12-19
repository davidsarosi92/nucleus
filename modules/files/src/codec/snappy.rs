// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Snappy, the raw (unframed) format, written from its description
//! (<https://github.com/google/snappy/blob/main/format_description.txt>):
//! the uncompressed length as a varint, then literals and copies, each
//! starting with a tag byte whose two low bits say which.

use crate::{Result, corrupt};

fn bad(m: &str) -> crate::Error {
    corrupt(format!("SNAPPY: {m}"))
}

/// The uncompressed length a Snappy block declares, and where its
/// elements start.
fn preamble(input: &[u8]) -> Result<(u64, usize)> {
    let mut v = 0u64;
    for (i, &b) in input.iter().enumerate().take(5) {
        v |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Ok((v, i + 1));
        }
    }
    Err(bad("bad length preamble"))
}

/// `input` decompressed; it must declare `len` bytes and give them.
///
/// The output is written in place: a short literal or a short copy from
/// 16 bytes back or more as 16 bytes at once (what follows overwrites
/// the bytes past it), a longer one copied whole, an overlapping one (a
/// run) a byte at a time.
pub fn decompress(input: &[u8], len: usize) -> Result<Vec<u8>> {
    let (declared, mut i) = preamble(input)?;
    if declared != len as u64 {
        return Err(bad(&format!("declares {declared} bytes, not {len}")));
    }
    let mut out: Vec<u8> = vec![0; len];
    let mut o = 0usize;
    while i < input.len() {
        let tag = input[i];
        i += 1;
        match tag & 3 {
            0 => {
                let mut n = usize::from(tag >> 2);
                if n >= 60 {
                    let bytes = n - 59;
                    let b = input
                        .get(i..i + bytes)
                        .ok_or_else(|| bad("truncated literal length"))?;
                    n = b
                        .iter()
                        .rev()
                        .fold(0usize, |a, &x| (a << 8) | usize::from(x));
                    i += bytes;
                }
                let n = n + 1;
                let end = i.checked_add(n).ok_or_else(|| bad("literal too long"))?;
                if end > input.len() {
                    return Err(bad("truncated literal"));
                }
                if o + n > len {
                    return Err(bad("output longer than declared"));
                }
                if n <= 16 && i + 16 <= input.len() && o + 16 <= len {
                    out[o..o + 16].copy_from_slice(&input[i..i + 16]);
                } else {
                    out[o..o + n].copy_from_slice(&input[i..end]);
                }
                o += n;
                i = end;
            }
            kind => {
                let (n, offset) = match kind {
                    1 => {
                        let b = *input.get(i).ok_or_else(|| bad("truncated copy"))?;
                        i += 1;
                        (
                            usize::from((tag >> 2) & 7) + 4,
                            (usize::from(tag >> 5) << 8) | usize::from(b),
                        )
                    }
                    2 => {
                        let b = input.get(i..i + 2).ok_or_else(|| bad("truncated copy"))?;
                        i += 2;
                        (
                            usize::from(tag >> 2) + 1,
                            usize::from(u16::from_le_bytes([b[0], b[1]])),
                        )
                    }
                    _ => {
                        let b = input.get(i..i + 4).ok_or_else(|| bad("truncated copy"))?;
                        i += 4;
                        let off = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                        (
                            usize::from(tag >> 2) + 1,
                            usize::try_from(off).unwrap_or(usize::MAX),
                        )
                    }
                };
                if offset == 0 || offset > o {
                    return Err(bad("copy from before the start"));
                }
                if o + n > len {
                    return Err(bad("output longer than declared"));
                }
                let start = o - offset;
                if offset >= 16 && n <= 16 && o + 16 <= len {
                    let (done, rest) = out.split_at_mut(o);
                    rest[..16].copy_from_slice(&done[start..start + 16]);
                } else if offset >= n {
                    out.copy_within(start..start + n, o);
                } else {
                    for k in 0..n {
                        out[o + k] = out[start + k];
                    }
                }
                o += n;
            }
        }
    }
    out.truncate(o);
    Ok(out)
}

/// Appends `n` bytes copied from `offset` back (the regions may overlap:
/// a run).  Shared with LZ4.
pub(crate) fn copy_back(
    out: &mut Vec<u8>,
    offset: usize,
    n: usize,
    limit: usize,
) -> std::result::Result<(), &'static str> {
    if offset == 0 || offset > out.len() {
        return Err("copy from before the start");
    }
    if out.len() + n > limit {
        return Err("output longer than declared");
    }
    let start = out.len() - offset;
    if offset >= n {
        out.extend_from_within(start..start + n);
    } else {
        for k in 0..n {
            let b = out[start + k];
            out.push(b);
        }
    }
    Ok(())
}

/// The length a block declares it decompresses to.
pub fn uncompressed_len(input: &[u8]) -> Result<usize> {
    let (declared, _) = preamble(input)?;
    usize::try_from(declared).map_err(|_| bad("declares more bytes than there can be"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_copies() {
        // "xababab": literal "xab", copy offset 2 length 4 (1-byte offset form).
        let input = [7u8, 2 << 2, b'x', b'a', b'b', 0b0000_0001, 2];
        assert_eq!(decompress(&input, 7).unwrap(), b"xababab");
        // A 2-byte-offset copy and a 4-byte-offset copy.
        let input = [8u8, 3 << 2, b'a', b'b', b'c', b'd', (3 << 2) | 2, 4, 0];
        assert_eq!(decompress(&input, 8).unwrap(), b"abcdabcd");
        let input = [6u8, 2 << 2, b'a', b'b', b'c', (2 << 2) | 3, 3, 0, 0, 0];
        assert_eq!(decompress(&input, 6).unwrap(), b"abcabc");
    }

    #[test]
    fn long_literal_lengths() {
        let data: Vec<u8> = (0..300u32).map(|i| i as u8).collect();
        // Length 300 = 0b10_0101100 → varint [0xAC, 0x02]; literal with a
        // 2-byte length (tag 61): len-1 = 299.
        let mut input = vec![0xAC, 0x02, 61 << 2, (299 & 0xff) as u8, (299 >> 8) as u8];
        input.extend_from_slice(&data);
        assert_eq!(decompress(&input, 300).unwrap(), data);
    }

    #[test]
    fn rejects_bad_input() {
        // Declared length differs.
        assert!(decompress(&[3, 2 << 2, b'a', b'b', b'c'], 4).is_err());
        // Copy before the start.
        assert!(decompress(&[4, 0b0000_0001, 1], 4).is_err());
        // Copy with offset 0.
        assert!(decompress(&[5, 0, b'a', 0b0000_0001, 0], 5).is_err());
        // Truncated literal.
        assert!(decompress(&[3, 2 << 2, b'a'], 3).is_err());
        // More output than declared.
        assert!(decompress(&[1, 1 << 2, b'a', b'b'], 1).is_err());
        // Too short: the length is checked by the caller.
        assert_eq!(decompress(&[3, 0, b'a'], 3).unwrap(), b"a");
    }
}
