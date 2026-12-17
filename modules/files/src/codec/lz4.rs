// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! LZ4's block format, written from its description
//! (<https://github.com/lz4/lz4/blob/dev/doc/lz4_Block_format.md>):
//! sequences of a token (literal length, match length), literals, a
//! 2-byte offset and the match; the last sequence only literals.
//!
//! Parquet's deprecated `LZ4` codec is Hadoop's framing of such blocks:
//! big-endian 32-bit lengths — the block's decompressed size, then each
//! compressed chunk's size before it.  Some writers put a bare block
//! under that codec; it is tried when the framing does not fit.

use super::snappy::copy_back;
use crate::{Result, corrupt};

fn bad(m: &str) -> crate::Error {
    corrupt(format!("LZ4: {m}"))
}

/// Appends a decompressed block to `out`, which may grow to `limit`.
fn block_into(
    input: &[u8],
    out: &mut Vec<u8>,
    limit: usize,
) -> std::result::Result<(), &'static str> {
    let base = out.len();
    let mut i = 0;
    let more = |i: &mut usize, mut n: usize| -> std::result::Result<usize, &'static str> {
        loop {
            let b = *input.get(*i).ok_or("truncated length")?;
            *i += 1;
            n = n.checked_add(usize::from(b)).ok_or("length overflows")?;
            if b != 255 {
                return Ok(n);
            }
        }
    };
    loop {
        let token = *input.get(i).ok_or("empty block")?;
        i += 1;
        let mut lit = usize::from(token >> 4);
        if lit == 15 {
            lit = more(&mut i, lit)?;
        }
        let end = i.checked_add(lit).ok_or("literal too long")?;
        let bytes = input.get(i..end).ok_or("truncated literal")?;
        if out.len() + lit > limit {
            return Err("output longer than declared");
        }
        out.extend_from_slice(bytes);
        i = end;
        if i == input.len() {
            return Ok(()); // the last sequence: literals only
        }
        let off = input.get(i..i + 2).ok_or("truncated offset")?;
        i += 2;
        let offset = usize::from(u16::from_le_bytes([off[0], off[1]]));
        let mut n = usize::from(token & 15);
        if n == 15 {
            n = more(&mut i, n)?;
        }
        let n = n + 4;
        if offset > out.len() - base {
            return Err("copy from before the start");
        }
        copy_back(out, offset, n, limit)?;
    }
}

/// An LZ4 block decompressed: exactly `len` bytes.
pub fn decompress_block(input: &[u8], len: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    if !(input.is_empty() && len == 0) {
        block_into(input, &mut out, len).map_err(bad)?;
    }
    Ok(out)
}

/// Hadoop's framing of LZ4 blocks; a bare block when the framing does not
/// fit.
pub fn decompress_hadoop(input: &[u8], len: usize) -> Result<Vec<u8>> {
    match hadoop(input, len) {
        Some(out) => Ok(out),
        None => decompress_block(input, len),
    }
}

fn hadoop(input: &[u8], len: usize) -> Option<Vec<u8>> {
    let be = |i: usize| -> Option<usize> {
        let b = input.get(i..i + 4)?;
        usize::try_from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])).ok()
    };
    let mut out = Vec::with_capacity(len);
    let mut i = 0;
    while i < input.len() {
        // A frame: its decompressed size, then chunks until it is filled.
        let size = be(i)?;
        i += 4;
        let target = out.len().checked_add(size)?;
        if target > len {
            return None;
        }
        while out.len() < target {
            let n = be(i)?;
            i += 4;
            let chunk = input.get(i..i.checked_add(n)?)?;
            i += n;
            block_into(chunk, &mut out, target).ok()?;
        }
    }
    (out.len() == len).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_then_match() {
        // "abcabcabcabc": literals "abc", match offset 3 length 9, then
        // the last literals "x".
        let block = [0x35, b'a', b'b', b'c', 3, 0, 0x10, b'x'];
        assert_eq!(decompress_block(&block, 13).unwrap(), b"abcabcabcabcx");
    }

    #[test]
    fn long_lengths() {
        // 20 literals (15 + 5), match of 4 + 15 + 255 + 1 = 275, offset 1.
        let mut block = vec![0xFF, 5];
        block.extend(std::iter::repeat_n(b'z', 20));
        block.extend_from_slice(&[1, 0, 255, 1]);
        block.extend_from_slice(&[0x00]); // last sequence: no literals
        let out = decompress_block(&block, 20 + 275).unwrap();
        assert!(out.iter().all(|&b| b == b'z'));
        assert_eq!(out.len(), 295);
    }

    #[test]
    fn rejects_bad_blocks() {
        assert!(decompress_block(&[0x10, b'a', 2, 0, 0x00], 6).is_err()); // offset past the start
        assert!(decompress_block(&[0x30, b'a'], 3).is_err()); // truncated literal
        assert!(decompress_block(&[0x10, b'a'], 0).is_err()); // longer than declared
        assert_eq!(decompress_block(&[], 0).unwrap(), b"");
    }

    #[test]
    fn hadoop_framing_and_the_bare_fallback() {
        let block = [0x35, b'a', b'b', b'c', 3, 0, 0x10, b'x'];
        let mut framed = 13u32.to_be_bytes().to_vec();
        framed.extend_from_slice(&(block.len() as u32).to_be_bytes());
        framed.extend_from_slice(&block);
        assert_eq!(decompress_hadoop(&framed, 13).unwrap(), b"abcabcabcabcx");
        // Two frames.
        let mut two = framed.clone();
        two.extend_from_slice(&framed);
        assert_eq!(decompress_hadoop(&two, 26).unwrap().len(), 26);
        // A bare block under the Hadoop codec.
        assert_eq!(decompress_hadoop(&block, 13).unwrap(), b"abcabcabcabcx");
    }
}
