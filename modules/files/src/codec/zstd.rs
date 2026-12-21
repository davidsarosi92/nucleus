// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Zstandard, decompression, written from its specification (RFC 8878):
//! frames of blocks, each block literals — raw, a run, or Huffman coded in
//! one or four streams — and sequences (a literal length, a match length
//! and an offset each) coded by finite state entropy (FSE, tANS) tables,
//! the offsets with three repeated ones.  No dictionaries.
//!
//! Each Huffman stream and the sequences are read backwards, from the
//! stream's last byte, 64 bits at a time ([`Back`]); a match is copied
//! from the output itself, a run (an offset shorter than the match)
//! doubling what it copies each time.

use crate::hash::xxh64;
use crate::{Result, corrupt, unsupported};

fn bad(m: impl std::fmt::Display) -> crate::Error {
    corrupt(format!("ZSTD: {m}"))
}

const MAGIC: u32 = 0xFD2F_B528;
/// A block's most (`Block_Maximum_Size`'s bound).
const BLOCK_MAX: usize = 128 << 10;

/// What is written past the output's end at most: literals and matches
/// are copied in whole chunks of 16 bytes, what follows overwriting the
/// bytes past them.
const SLACK: usize = 32;

/// `input` decompressed: one or more frames giving exactly `len` bytes.
pub fn decompress(input: &[u8], len: usize) -> Result<Vec<u8>> {
    let out = decode(input, len, vec![0; len + SLACK])?;
    if out.len() != len {
        return Err(bad(format!(
            "decompressed to {} bytes, not {len}",
            out.len()
        )));
    }
    Ok(out)
}

/// `input` decompressed, of a size not known before: at most `limit` bytes.
pub fn decompress_up_to(input: &[u8], limit: usize) -> Result<Vec<u8>> {
    decode(input, limit, Vec::new())
}

/// The output: `buf` holds it up to `pos`, and room past it — for the
/// block being decoded, and [`SLACK`].
struct Out {
    buf: Vec<u8>,
    pos: usize,
    limit: usize,
}

impl Out {
    /// Room for `n` more bytes: fails past the limit.
    fn room(&mut self, n: usize) -> Result<()> {
        if self.pos + n > self.limit {
            return Err(bad(format!("more than {} bytes", self.limit)));
        }
        let need = self.pos + n + SLACK;
        if self.buf.len() < need {
            let grow = need.max(self.buf.len() * 2).min(self.limit + SLACK);
            self.buf.resize(grow, 0);
        }
        Ok(())
    }

    fn push(&mut self, b: &[u8]) -> Result<()> {
        self.room(b.len())?;
        self.buf[self.pos..self.pos + b.len()].copy_from_slice(b);
        self.pos += b.len();
        Ok(())
    }
}

fn decode(input: &[u8], limit: usize, buf: Vec<u8>) -> Result<Vec<u8>> {
    let mut out = Out { buf, pos: 0, limit };
    let mut d = Decoder::default();
    let mut i = 0;
    let mut frames = 0;
    while i < input.len() {
        let magic = le(input, i, 4)? as u32;
        if magic & 0xFFFF_FFF0 == 0x184D_2A50 {
            // A skippable frame.
            let size = le(input, i + 4, 4)? as usize;
            i = (i + 8)
                .checked_add(size)
                .filter(|&e| e <= input.len())
                .ok_or_else(|| bad("a skippable frame past the end"))?;
            continue;
        }
        if magic != MAGIC {
            return Err(bad("not a Zstandard frame"));
        }
        i = d.frame(input, i + 4, &mut out)?;
        frames += 1;
    }
    if frames == 0 {
        return Err(bad("no frame"));
    }
    out.buf.truncate(out.pos);
    Ok(out.buf)
}

/// `n` bytes at `i`, little-endian.
fn le(src: &[u8], i: usize, n: usize) -> Result<u64> {
    let b = src.get(i..i + n).ok_or_else(|| bad("truncated"))?;
    Ok(b.iter().rev().fold(0u64, |a, &x| (a << 8) | u64::from(x)))
}

#[derive(Default)]
struct Decoder {
    /// The repeated offsets.
    rep: [usize; 3],
    huf: Option<Huffman>,
    ll: Option<Box<Fse>>,
    of: Option<Box<Fse>>,
    ml: Option<Box<Fse>>,
    /// The block's literals, `nlits` of them, and [`SLACK`] bytes past.
    lits: Vec<u8>,
    nlits: usize,
}

impl Decoder {
    /// The frame whose header starts at `i` (after its magic number):
    /// where the next starts.
    fn frame(&mut self, src: &[u8], mut i: usize, out: &mut Out) -> Result<usize> {
        let fhd = *src.get(i).ok_or_else(|| bad("truncated"))?;
        i += 1;
        if fhd & 0x08 != 0 {
            return Err(bad("a reserved bit set"));
        }
        let single = fhd & 0x20 != 0;
        let checksum = fhd & 0x04 != 0;
        if !single {
            i += 1; // the window descriptor: the whole output is kept
        }
        let dict = [0, 1, 2, 4][usize::from(fhd & 3)];
        if le(src, i, dict)? != 0 {
            return Err(unsupported("ZSTD: a frame with a dictionary"));
        }
        i += dict;
        let fcs_bytes = match fhd >> 6 {
            0 => usize::from(single),
            1 => 2,
            2 => 4,
            _ => 8,
        };
        let content = if fcs_bytes == 0 {
            None
        } else {
            let v = le(src, i, fcs_bytes)?;
            Some(if fcs_bytes == 2 { v + 256 } else { v })
        };
        i += fcs_bytes;
        let start = out.pos;
        if let Some(c) = content {
            let room = out.limit - start;
            if c > room as u64 {
                return Err(bad(format!("a frame of {c} bytes, more than {room}")));
            }
            out.room(c as usize)?;
        }
        self.rep = [1, 4, 8];
        self.huf = None;
        self.ll = None;
        self.of = None;
        self.ml = None;
        loop {
            let h = le(src, i, 3)? as usize;
            i += 3;
            let (last, kind, size) = (h & 1 != 0, (h >> 1) & 3, h >> 3);
            if size > BLOCK_MAX {
                return Err(bad("a block over 128 KiB"));
            }
            match kind {
                0 => {
                    let b = src.get(i..i + size).ok_or_else(|| bad("truncated"))?;
                    out.push(b)?;
                    i += size;
                }
                1 => {
                    let b = *src.get(i).ok_or_else(|| bad("truncated"))?;
                    out.room(size)?;
                    out.buf[out.pos..out.pos + size].fill(b);
                    out.pos += size;
                    i += 1;
                }
                2 => {
                    let b = src.get(i..i + size).ok_or_else(|| bad("truncated"))?;
                    self.block(b, out, start)?;
                    i += size;
                }
                _ => return Err(bad("a reserved block type")),
            }
            if last {
                break;
            }
        }
        if let Some(c) = content
            && (out.pos - start) as u64 != c
        {
            return Err(bad(format!(
                "a frame of {} bytes, declared {c}",
                out.pos - start
            )));
        }
        if checksum {
            let want = le(src, i, 4)? as u32;
            if xxh64(&out.buf[start..out.pos], 0) as u32 != want {
                return Err(bad("checksum mismatch"));
            }
            i += 4;
        }
        Ok(i)
    }

    /// A compressed block: its literals, then its sequences.
    fn block(&mut self, src: &[u8], out: &mut Out, start: usize) -> Result<()> {
        let n = self.literals(src)?;
        self.sequences(&src[n..], out, start)
    }

    /// The literals section into `self.lits`: the bytes it took.
    fn literals(&mut self, src: &[u8]) -> Result<usize> {
        let b = |k: usize| -> Result<usize> {
            src.get(k)
                .map(|&x| usize::from(x))
                .ok_or_else(|| bad("truncated literals"))
        };
        let b0 = b(0)?;
        let (kind, format) = (b0 & 3, (b0 >> 2) & 3);
        if kind < 2 {
            let (regen, hdr) = match format {
                0 | 2 => (b0 >> 3, 1),
                1 => ((b0 >> 4) | (b(1)? << 4), 2),
                _ => ((b0 >> 4) | (b(1)? << 4) | (b(2)? << 12), 3),
            };
            if regen > BLOCK_MAX {
                return Err(bad("literals over 128 KiB"));
            }
            self.lits.clear();
            self.nlits = regen;
            return if kind == 0 {
                let l = src
                    .get(hdr..hdr + regen)
                    .ok_or_else(|| bad("truncated literals"))?;
                self.lits.extend_from_slice(l);
                self.lits.resize(regen + SLACK, 0);
                Ok(hdr + regen)
            } else {
                self.lits.resize(regen, b(hdr)? as u8);
                self.lits.resize(regen + SLACK, 0);
                Ok(hdr + 1)
            };
        }
        let (hdr, bits) = match format {
            0 | 1 => (3, 10),
            2 => (4, 14),
            _ => (5, 18),
        };
        let v = le(src, 0, hdr)? as usize;
        let mask = (1 << bits) - 1;
        let regen = (v >> 4) & mask;
        let size = (v >> (4 + bits)) & mask;
        if regen > BLOCK_MAX {
            return Err(bad("literals over 128 KiB"));
        }
        let mut data = src
            .get(hdr..hdr + size)
            .ok_or_else(|| bad("truncated literals"))?;
        if kind == 2 {
            let (h, n) = Huffman::read(data)?;
            self.huf = Some(h);
            data = &data[n..];
        }
        let huf = self
            .huf
            .as_ref()
            .ok_or_else(|| bad("treeless literals with no table before"))?;
        self.lits.clear();
        self.lits.resize(regen + SLACK, 0);
        self.nlits = regen;
        let lits = &mut self.lits[..regen];
        if format == 0 {
            huf.stream(data, lits)?;
        } else {
            if data.len() < 6 {
                return Err(bad("truncated jump table"));
            }
            let s1 = le(data, 0, 2)? as usize;
            let s2 = le(data, 2, 2)? as usize;
            let s3 = le(data, 4, 2)? as usize;
            let rest = &data[6..];
            if s1 + s2 + s3 > rest.len() {
                return Err(bad("a jump table past the literals"));
            }
            let seg = regen.div_ceil(4);
            if 3 * seg > regen {
                return Err(bad("too few literals for four streams"));
            }
            let (o1, o2) = lits.split_at_mut(seg);
            let (o2, o3) = o2.split_at_mut(seg);
            let (o3, o4) = o3.split_at_mut(seg);
            let (d1, r) = rest.split_at(s1);
            let (d2, r) = r.split_at(s2);
            let (d3, d4) = r.split_at(s3);
            huf.streams4([d1, d2, d3, d4], [o1, o2, o3, o4])?;
        }
        Ok(hdr + size)
    }

    /// The sequences section, executed onto `out` with the literals.
    fn sequences(&mut self, src: &[u8], out: &mut Out, start: usize) -> Result<()> {
        let b = |k: usize| -> Result<usize> {
            src.get(k)
                .map(|&x| usize::from(x))
                .ok_or_else(|| bad("truncated sequences"))
        };
        let b0 = b(0)?;
        let (count, mut i) = if b0 < 128 {
            (b0, 1)
        } else if b0 < 255 {
            (((b0 - 128) << 8) + b(1)?, 2)
        } else {
            (b(1)? + (b(2)? << 8) + 0x7F00, 3)
        };
        if count == 0 {
            if i != src.len() {
                return Err(bad("bytes after no sequences"));
            }
            return out.push(&self.lits[..self.nlits]);
        }
        let modes = b(i)?;
        i += 1;
        if modes & 3 != 0 {
            return Err(bad("reserved bits set in the modes"));
        }
        let tables = tables();
        i += Fse::set(&mut self.ll, modes >> 6, &src[i..], &tables.ll, Codes::Ll)?;
        i += Fse::set(
            &mut self.of,
            (modes >> 4) & 3,
            &src[i..],
            &tables.of,
            Codes::Of,
        )?;
        i += Fse::set(
            &mut self.ml,
            (modes >> 2) & 3,
            &src[i..],
            &tables.ml,
            Codes::Ml,
        )?;
        let (ll, of, ml) = (
            self.ll.as_deref().unwrap(),
            self.of.as_deref().unwrap(),
            self.ml.as_deref().unwrap(),
        );
        // The block's room: what it may make, and the slack past it.
        let bound = BLOCK_MAX.min(out.limit - out.pos);
        out.room(bound)?;
        let end = out.pos + bound;
        let buf = &mut out.buf[..];
        let mut pos = out.pos;
        let lits = &self.lits[..];
        let nlits = self.nlits;
        let mut lp = 0usize;
        let mut rep = self.rep;
        let mut br = Back::new(&src[i..])?;
        let mut sll = br.read(ll.log) as usize;
        let mut sof = br.read(of.log) as usize;
        let mut sml = br.read(ml.log) as usize;
        br.reload();
        for k in 0..count {
            let lc = ll.cells[sll & CELLS_MASK];
            let mc = ml.cells[sml & CELLS_MASK];
            let oc = of.cells[sof & CELLS_MASK];
            // A reload leaves 57 bits or more: enough for the whole
            // sequence but for long lengths and offsets together.
            let long = u32::from(oc.extra) + u32::from(mc.extra) + u32::from(lc.extra) > 30;
            let ofv = u64::from(oc.value) + br.read(u32::from(oc.extra));
            if long {
                br.reload();
            }
            let mlen = mc.value as usize + br.read(u32::from(mc.extra)) as usize;
            let llen = lc.value as usize + br.read(u32::from(lc.extra)) as usize;
            if long {
                br.reload();
            }
            let offset = if ofv > 3 {
                let o = (ofv - 3) as usize;
                rep = [o, rep[0], rep[1]];
                o
            } else {
                match ofv as usize - 1 + usize::from(llen == 0) {
                    0 => rep[0],
                    1 => {
                        rep.swap(0, 1);
                        rep[0]
                    }
                    2 => {
                        rep = [rep[2], rep[0], rep[1]];
                        rep[0]
                    }
                    _ => {
                        let o = rep[0]
                            .checked_sub(1)
                            .filter(|&o| o > 0)
                            .ok_or_else(|| bad("a repeated offset of 0"))?;
                        rep = [o, rep[0], rep[1]];
                        o
                    }
                }
            };
            if k + 1 < count {
                sll = usize::from(lc.base) + br.read(u32::from(lc.nb)) as usize;
                sml = usize::from(mc.base) + br.read(u32::from(mc.nb)) as usize;
                sof = usize::from(oc.base) + br.read(u32::from(oc.nb)) as usize;
                br.reload();
            }
            // Executed: the literals, then the match.
            if lp + llen > nlits {
                return Err(bad("a sequence past the literals"));
            }
            if pos + llen + mlen > end {
                return Err(bad("a block decompressed past its bound"));
            }
            if llen <= 16 {
                copy16(buf, pos, &lits[lp..lp + 16]);
            } else {
                buf[pos..pos + llen].copy_from_slice(&lits[lp..lp + llen]);
            }
            pos += llen;
            lp += llen;
            if offset > pos - start {
                return Err(bad("an offset before the frame"));
            }
            copy_match(buf, pos, offset, mlen);
            pos += mlen;
        }
        if !br.finished() {
            return Err(bad("sequences' bits left or overread"));
        }
        self.rep = rep;
        out.pos = pos;
        out.push(&lits[lp..nlits])
    }
}

/// 16 bytes of `src` written at `pos` (one load, one store).
#[inline(always)]
fn copy16(buf: &mut [u8], pos: usize, src: &[u8]) {
    let v: [u8; 16] = src[..16].try_into().unwrap();
    buf[pos..pos + 16].copy_from_slice(&v);
}

/// `len` bytes from `offset` back copied to `pos` (`offset` ≤ `pos`, the
/// slack past `pos + len`): in chunks of 16 bytes, or 8, as far apart as
/// the offset lets them be (a chunk never reads what it writes); a
/// shorter offset, a byte at a time.
#[inline(always)]
fn copy_match(buf: &mut [u8], pos: usize, offset: usize, len: usize) {
    let from = pos - offset;
    if offset >= 16 {
        let mut k = 0;
        while k < len {
            let v: [u8; 16] = buf[from + k..from + k + 16].try_into().unwrap();
            copy16(buf, pos + k, &v);
            k += 16;
        }
    } else if offset >= 8 {
        let mut k = 0;
        while k < len {
            let v: [u8; 8] = buf[from + k..from + k + 8].try_into().unwrap();
            buf[pos + k..pos + k + 8].copy_from_slice(&v);
            k += 8;
        }
    } else {
        for k in 0..len {
            buf[pos + k] = buf[from + k];
        }
    }
}

// ---------------------------------------------------------------------
// Reading bits backwards
// ---------------------------------------------------------------------

/// A stream read from its end towards its start, the most significant
/// bits first: its last byte's highest set bit marks where it starts.
/// `bits` holds the 8 bytes at `at`; `used` of its bits (from the top)
/// are read.  Past the start it reads zeros, and says so in
/// [`finished`](Self::finished).
struct Back<'a> {
    src: &'a [u8],
    at: usize,
    bits: u64,
    used: u32,
    /// The bits of `bits` that are the stream's (64, or fewer when the
    /// whole stream is shorter than 8 bytes: zeros below).
    end: u32,
}

impl<'a> Back<'a> {
    fn new(src: &'a [u8]) -> Result<Back<'a>> {
        let last = *src.last().ok_or_else(|| bad("an empty bit stream"))?;
        if last == 0 {
            return Err(bad("a bit stream without its end mark"));
        }
        let (at, bits, end) = if src.len() >= 8 {
            let at = src.len() - 8;
            (at, load(src, at), 64)
        } else {
            let mut b = [0u8; 8];
            b[8 - src.len()..].copy_from_slice(src);
            (0, u64::from_le_bytes(b), 8 * src.len() as u32)
        };
        Ok(Back {
            src,
            at,
            bits,
            used: last.leading_zeros() + 1,
            end,
        })
    }

    /// The next `n` bits (`n` ≤ 57 since the last reload).
    #[inline(always)]
    fn read(&mut self, n: u32) -> u64 {
        let v = self.peek(n);
        self.used += n;
        v
    }

    /// (Past the start, garbage: a stream read so is refused when it
    /// ends, [`finished`](Self::finished).)
    #[inline(always)]
    fn peek(&self, n: u32) -> u64 {
        (self.bits.wrapping_shl(self.used) >> 1) >> (63 - n)
    }

    /// Moves back whole bytes read, so 57 bits or more are there to read
    /// again (fewer near the start).
    #[inline(always)]
    fn reload(&mut self) {
        if self.end < 64 {
            return;
        }
        let n = ((self.used >> 3) as usize).min(self.at);
        if n > 0 {
            self.at -= n;
            self.used -= 8 * n as u32;
            self.bits = load(self.src, self.at);
        }
    }

    /// Whether every bit was read, and no more.
    fn finished(&self) -> bool {
        self.at == 0 && self.used == self.end
    }

    /// Whether more bits were read than there are.
    fn overread(&self) -> bool {
        self.at == 0 && self.used > self.end
    }
}

#[inline(always)]
fn load(src: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(src[at..at + 8].try_into().unwrap())
}

// ---------------------------------------------------------------------
// Huffman coded literals
// ---------------------------------------------------------------------

/// A Huffman table: indexed by the next `bits` bits, each entry its
/// symbol (low byte) and its code's length (high byte).
struct Huffman {
    bits: u32,
    table: Box<[u16; HUF_CELLS]>,
}

/// A Huffman table's most entries (codes of 11 bits at most).
const HUF_CELLS: usize = 1 << 11;

impl Huffman {
    /// The tree description at the start of `src`: the table, and the
    /// bytes it took.
    fn read(src: &[u8]) -> Result<(Huffman, usize)> {
        let h = usize::from(*src.first().ok_or_else(|| bad("truncated Huffman tree"))?);
        let mut weights = [0u8; 256];
        let (n, used) = if h >= 128 {
            let n = h - 127;
            let bytes = n.div_ceil(2);
            let w = src
                .get(1..1 + bytes)
                .ok_or_else(|| bad("truncated Huffman weights"))?;
            for k in 0..n {
                let b = w[k / 2];
                weights[k] = if k % 2 == 0 { b >> 4 } else { b & 15 };
            }
            (n, 1 + bytes)
        } else {
            let data = src
                .get(1..1 + h)
                .ok_or_else(|| bad("truncated Huffman weights"))?;
            (fse_weights(data, &mut weights)?, 1 + h)
        };
        // The last symbol's weight is what makes the sum a power of two.
        let mut sum = 0u32;
        for &w in &weights[..n] {
            if w > 11 {
                return Err(bad("a Huffman weight over 11"));
            }
            if w > 0 {
                sum += 1 << (w - 1);
            }
        }
        if sum == 0 || n >= 256 {
            return Err(bad("bad Huffman weights"));
        }
        let bits = 32 - sum.leading_zeros();
        let rest = (1u32 << bits) - sum;
        if !rest.is_power_of_two() || bits > 11 {
            return Err(bad("bad Huffman weights"));
        }
        weights[n] = rest.trailing_zeros() as u8 + 1;
        let n = n + 1;
        // Codes by weight, lightest (longest) first, each weight's symbols
        // in order: the table's ranges in that order.
        let mut start = [0u32; 13];
        for &w in &weights[..n] {
            if w > 0 {
                start[usize::from(w) + 1] += 1 << (w - 1);
            }
        }
        for w in 1..13 {
            start[w] += start[w - 1];
        }
        let mut table = Box::new([0u16; HUF_CELLS]);
        for (s, &w) in weights[..n].iter().enumerate() {
            if w == 0 {
                continue;
            }
            let w = usize::from(w);
            let len = 1usize << (w - 1);
            let at = start[w] as usize;
            let entry = s as u16 | ((bits as u16 + 1 - w as u16) << 8);
            table[at..at + len].fill(entry);
            start[w] += len as u32;
        }
        Ok((Huffman { bits, table }, used))
    }

    /// One stream decoded into all of `out`.
    fn stream(&self, src: &[u8], out: &mut [u8]) -> Result<()> {
        let mut br = Back::new(src)?;
        let (chunks, rest) = out.as_chunks_mut::<4>();
        for c in chunks {
            br.reload();
            for o in c {
                *o = self.next(&mut br);
            }
        }
        br.reload();
        for o in rest {
            *o = self.next(&mut br);
        }
        if !br.finished() {
            return Err(bad("a Huffman stream's bits left or overread"));
        }
        Ok(())
    }

    /// Four streams, each into its part, decoded in turn a few symbols
    /// at a time (four chains of work the processor overlaps).
    fn streams4(&self, src: [&[u8]; 4], out: [&mut [u8]; 4]) -> Result<()> {
        let mut br = [
            Back::new(src[0])?,
            Back::new(src[1])?,
            Back::new(src[2])?,
            Back::new(src[3])?,
        ];
        let [o0, o1, o2, o3] = out;
        // The first three are as long as each other, the last as long or
        // shorter.
        let common = o3.len();
        let mut k = 0;
        while k + 4 <= common {
            for b in br.iter_mut() {
                b.reload();
            }
            for j in k..k + 4 {
                o0[j] = self.next(&mut br[0]);
                o1[j] = self.next(&mut br[1]);
                o2[j] = self.next(&mut br[2]);
                o3[j] = self.next(&mut br[3]);
            }
            k += 4;
        }
        for (b, o) in br.iter_mut().zip([o0, o1, o2, o3]) {
            for x in &mut o[k..] {
                b.reload();
                *x = self.next(b);
            }
            if !b.finished() {
                return Err(bad("a Huffman stream's bits left or overread"));
            }
        }
        Ok(())
    }

    #[inline(always)]
    fn next(&self, br: &mut Back) -> u8 {
        let e = self.table[br.peek(self.bits) as usize & (HUF_CELLS - 1)];
        br.used += u32::from(e >> 8);
        e as u8
    }
}

/// Huffman weights coded by FSE (two states taking turns): how many.
fn fse_weights(src: &[u8], weights: &mut [u8; 256]) -> Result<usize> {
    let (max, max_log) = Codes::Weights.bounds();
    let (norm, log, used) = read_counts(src, max, max_log)?;
    let t = Fse::build(&norm, log, Codes::Weights)?;
    let mut br = Back::new(&src[used..])?;
    let mut s = [br.read(log) as usize, br.read(log) as usize];
    let mut n = 0;
    for k in [0, 1].into_iter().cycle() {
        if n >= 254 {
            return Err(bad("too many Huffman weights"));
        }
        br.reload();
        let c = t.cells[s[k] & CELLS_MASK];
        weights[n] = c.sym;
        n += 1;
        s[k] = usize::from(c.base) + br.read(u32::from(c.nb)) as usize;
        if br.overread() {
            // The other state's symbol is the last.
            weights[n] = t.cells[s[1 - k] & CELLS_MASK].sym;
            return Ok(n + 1);
        }
    }
    unreachable!()
}

// ---------------------------------------------------------------------
// FSE tables
// ---------------------------------------------------------------------

/// A state's cell: its symbol, the bits that make the next state and
/// what they are added to — and, for the sequences' codes, the value the
/// symbol stands for and the extra bits added to it.
#[derive(Clone, Copy, Default)]
struct Cell {
    sym: u8,
    nb: u8,
    base: u16,
    extra: u8,
    value: u32,
}

/// The most cells (an accuracy of 9), and the mask that keeps a state
/// among them.
const CELLS: usize = 512;
const CELLS_MASK: usize = CELLS - 1;

#[derive(Clone)]
struct Fse {
    log: u32,
    cells: [Cell; CELLS],
}

/// What a table's symbols are codes of.
#[derive(Clone, Copy)]
enum Codes {
    Ll,
    Of,
    Ml,
    /// Huffman weights: themselves.
    Weights,
}

impl Codes {
    /// The greatest symbol and accuracy.
    fn bounds(self) -> (usize, u32) {
        match self {
            Codes::Ll => (35, 9),
            Codes::Of => (31, 8),
            Codes::Ml => (52, 9),
            Codes::Weights => (11, 6),
        }
    }

    /// Symbol `s`'s value and extra bits.
    fn of(self, s: u8) -> (u32, u8) {
        let s = usize::from(s);
        match self {
            Codes::Ll => (LL_CODES[s].0, LL_CODES[s].1 as u8),
            Codes::Ml => (ML_CODES[s].0, ML_CODES[s].1 as u8),
            Codes::Of => (1 << s, s as u8),
            Codes::Weights => (s as u32, 0),
        }
    }
}

impl Fse {
    /// The table a sequences section's mode gives: the bytes its
    /// description took.
    fn set(
        slot: &mut Option<Box<Fse>>,
        mode: usize,
        src: &[u8],
        predefined: &Fse,
        codes: Codes,
    ) -> Result<usize> {
        let (max, max_log) = codes.bounds();
        match mode {
            0 => {
                *slot = Some(Box::new(predefined.clone()));
                Ok(0)
            }
            1 => {
                let s = *src.first().ok_or_else(|| bad("truncated sequences"))?;
                if usize::from(s) > max {
                    return Err(bad("a symbol out of range"));
                }
                let (value, extra) = codes.of(s);
                let mut t = Box::new(Fse {
                    log: 0,
                    cells: [Cell::default(); CELLS],
                });
                // A state of no bits is always 0 — and any other, read
                // from a corrupt stream, finds the same cell.
                t.cells.fill(Cell {
                    sym: s,
                    nb: 0,
                    base: 0,
                    extra,
                    value,
                });
                *slot = Some(t);
                Ok(1)
            }
            2 => {
                let (norm, log, used) = read_counts(src, max, max_log)?;
                *slot = Some(Box::new(Fse::build(&norm, log, codes)?));
                Ok(used)
            }
            _ => {
                if slot.is_none() {
                    return Err(bad("a repeated table with none before"));
                }
                Ok(0)
            }
        }
    }

    /// The decoding table of normalized counts `norm` (-1: a probability
    /// below one) of accuracy `log`.
    fn build(norm: &[i16], log: u32, codes: Codes) -> Result<Fse> {
        let size = 1usize << log;
        let mut cells = [Cell::default(); CELLS];
        let mut next = vec![0u32; norm.len()];
        let mut high = size;
        for (s, &p) in norm.iter().enumerate() {
            if p == -1 {
                high = high
                    .checked_sub(1)
                    .ok_or_else(|| bad("an FSE table overfull"))?;
                cells[high].sym = s as u8;
                next[s] = 1;
            } else {
                next[s] = p.max(0) as u32;
            }
        }
        let step = (size >> 1) + (size >> 3) + 3;
        let mask = size - 1;
        let mut pos = 0usize;
        for (s, &p) in norm.iter().enumerate() {
            for _ in 0..p.max(0) {
                cells[pos].sym = s as u8;
                loop {
                    pos = (pos + step) & mask;
                    if pos < high {
                        break;
                    }
                }
            }
        }
        if pos != 0 {
            return Err(bad("an FSE table's counts do not add up"));
        }
        for c in cells[..size].iter_mut() {
            (c.value, c.extra) = codes.of(c.sym);
            let x = &mut next[usize::from(c.sym)];
            let state = *x;
            *x += 1;
            let nb = log - (31 - state.leading_zeros());
            c.nb = nb as u8;
            c.base = ((state << nb) as usize - size) as u16;
        }
        Ok(Fse { log, cells })
    }
}

/// An FSE table's description: its normalized counts, accuracy and
/// the bytes it took (read forwards, low bits first).
fn read_counts(src: &[u8], max: usize, max_log: u32) -> Result<(Vec<i16>, u32, usize)> {
    let mut pos = 0usize; // in bits
    let peek = |pos: usize, n: u32| -> u32 {
        let mut v = 0u64;
        for k in 0..5 {
            if let Some(&b) = src.get(pos / 8 + k) {
                v |= u64::from(b) << (8 * k);
            }
        }
        ((v >> (pos % 8)) & ((1u64 << n) - 1)) as u32
    };
    let log = peek(pos, 4) + 5;
    pos += 4;
    if log > max_log {
        return Err(bad("an FSE accuracy too high"));
    }
    let mut norm = Vec::with_capacity(max + 1);
    let mut remaining = (1i32 << log) + 1;
    let mut threshold = 1i32 << log;
    let mut nb = log + 1;
    while remaining > 1 {
        if norm.len() > max {
            return Err(bad("an FSE symbol out of range"));
        }
        let most = 2 * threshold - 1 - remaining;
        let v = peek(pos, nb) as i32;
        let count = if v & (threshold - 1) < most {
            pos += nb as usize - 1;
            v & (threshold - 1)
        } else {
            pos += nb as usize;
            let c = v & (2 * threshold - 1);
            if c >= threshold { c - most } else { c }
        };
        let p = count - 1;
        remaining -= p.abs();
        norm.push(p as i16);
        if p == 0 {
            loop {
                let r = peek(pos, 2);
                pos += 2;
                norm.extend(std::iter::repeat_n(0, r as usize));
                if r != 3 {
                    break;
                }
                if norm.len() > max + 1 {
                    return Err(bad("an FSE symbol out of range"));
                }
            }
        }
        while remaining < threshold && nb > 1 {
            nb -= 1;
            threshold >>= 1;
        }
    }
    let used = pos.div_ceil(8);
    if remaining != 1 || norm.len() > max + 1 || used > src.len() {
        return Err(bad("a bad FSE table description"));
    }
    Ok((norm, log, used))
}

// ---------------------------------------------------------------------
// The sequences' codes and predefined tables (RFC 8878 §3.1.1.3.2)
// ---------------------------------------------------------------------

/// Literal length codes: (baseline, extra bits).
#[rustfmt::skip]
const LL_CODES: [(u32, u32); 36] = [
    (0, 0), (1, 0), (2, 0), (3, 0), (4, 0), (5, 0), (6, 0), (7, 0),
    (8, 0), (9, 0), (10, 0), (11, 0), (12, 0), (13, 0), (14, 0), (15, 0),
    (16, 1), (18, 1), (20, 1), (22, 1), (24, 2), (28, 2), (32, 3), (40, 3),
    (48, 4), (64, 6), (128, 7), (256, 8), (512, 9), (1024, 10), (2048, 11),
    (4096, 12), (8192, 13), (16384, 14), (32768, 15), (65536, 16),
];

/// Match length codes: (baseline, extra bits).
#[rustfmt::skip]
const ML_CODES: [(u32, u32); 53] = [
    (3, 0), (4, 0), (5, 0), (6, 0), (7, 0), (8, 0), (9, 0), (10, 0),
    (11, 0), (12, 0), (13, 0), (14, 0), (15, 0), (16, 0), (17, 0), (18, 0),
    (19, 0), (20, 0), (21, 0), (22, 0), (23, 0), (24, 0), (25, 0), (26, 0),
    (27, 0), (28, 0), (29, 0), (30, 0), (31, 0), (32, 0), (33, 0), (34, 0),
    (35, 1), (37, 1), (39, 1), (41, 1), (43, 2), (47, 2), (51, 3), (59, 3),
    (67, 4), (83, 4), (99, 5), (131, 7), (259, 8), (515, 9), (1027, 10),
    (2051, 11), (4099, 12), (8195, 13), (16387, 14), (32771, 15), (65539, 16),
];

const LL_DEFAULT: [i16; 36] = [
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1,
    -1, -1, -1, -1,
];

const ML_DEFAULT: [i16; 53] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];

const OF_DEFAULT: [i16; 29] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];

struct Predefined {
    ll: Fse,
    of: Fse,
    ml: Fse,
}

fn tables() -> &'static Predefined {
    static T: std::sync::OnceLock<Predefined> = std::sync::OnceLock::new();
    T.get_or_init(|| Predefined {
        ll: Fse::build(&LL_DEFAULT, 6, Codes::Ll).expect("the predefined literal lengths"),
        of: Fse::build(&OF_DEFAULT, 5, Codes::Of).expect("the predefined offsets"),
        ml: Fse::build(&ML_DEFAULT, 6, Codes::Ml).expect("the predefined match lengths"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(name)
    }

    /// The next of xorshift64's numbers.
    fn next(x: &mut u64) -> u64 {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x
    }

    /// `n` bytes of text: words picked by xorshift64, twelve to a line.
    fn words(n: usize) -> Vec<u8> {
        const WORDS: [&str; 16] = [
            "the",
            "database",
            "of",
            "a",
            "commit",
            "replica",
            "and",
            "page",
            "is",
            "to",
            "Zstandard",
            "with",
            "sequence",
            "literal",
            "in",
            "offset",
        ];
        let mut x: u64 = 0x2545_F491_4F6C_DD1D;
        let mut out = Vec::new();
        let mut k = 0;
        while out.len() < n {
            out.extend_from_slice(WORDS[(next(&mut x) % 16) as usize].as_bytes());
            k += 1;
            out.push(if k % 12 == 0 { b'\n' } else { b' ' });
        }
        out.truncate(n);
        out
    }

    /// tests/gen_zstd.py's inputs, made again.
    fn inputs() -> Vec<(&'static str, Vec<u8>)> {
        let text = words(30_000);
        let numbers: Vec<u8> = (0..3000i64)
            .flat_map(|i| {
                let mut b = i.to_le_bytes().to_vec();
                b.extend_from_slice(&(i as f64 * 0.5).to_le_bytes());
                b
            })
            .collect();
        let zeros = vec![0u8; 200_000];
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut noise = Vec::new();
        while noise.len() < 2000 {
            noise.extend_from_slice(&next(&mut x).to_le_bytes());
        }
        noise.truncate(2000);
        let mixed = [
            &text[..],
            &text,
            &noise,
            &zeros[..5000],
            &numbers,
            &text,
            &text,
        ]
        .concat();
        vec![
            ("text", text),
            ("numbers", numbers),
            ("zeros", zeros),
            ("noise", noise),
            ("mixed", mixed),
        ]
    }

    /// What the reference implementation wrote, at three levels, with a
    /// checksum and without: read back exactly — also of a size not known
    /// before, also within a smaller bound refused.
    #[test]
    fn the_reference_implementations_frames() {
        for (name, want) in inputs() {
            for level in ["1", "3", "19"] {
                let z =
                    std::fs::read(data(&format!("tests/data/zstd/{name}-{level}.zst"))).unwrap();
                let got =
                    decompress(&z, want.len()).unwrap_or_else(|e| panic!("{name}-{level}: {e}"));
                assert!(got == want, "{name}-{level}");
                assert!(decompress_up_to(&z, want.len()).unwrap() == want);
                assert!(decompress(&z, want.len() - 1).is_err());
                assert!(decompress(&z, want.len() + 1).is_err());
                assert!(decompress_up_to(&z, want.len() - 1).is_err());
            }
        }
    }

    /// Frames one after the other, a skippable frame among them; a frame
    /// with its checksum wrong is refused.
    #[test]
    fn frames_in_a_row_and_checksums() {
        let a = std::fs::read(data("tests/data/zstd/text-1.zst")).unwrap();
        let b = std::fs::read(data("tests/data/zstd/numbers-3.zst")).unwrap();
        let inputs = inputs();
        let want = [&inputs[0].1[..], &inputs[1].1].concat();
        let mut two = a.clone();
        two.extend_from_slice(&0x184D_2A5Fu32.to_le_bytes());
        two.extend_from_slice(&3u32.to_le_bytes());
        two.extend_from_slice(b"abc");
        two.extend_from_slice(&b);
        assert!(decompress(&two, want.len()).unwrap() == want);
        // text-1 has a checksum, its last four bytes.
        let mut wrong = a.clone();
        let n = wrong.len();
        wrong[n - 1] ^= 1;
        assert!(decompress(&wrong, inputs[0].1.len()).is_err());
        assert!(decompress(&[], 0).is_err());
        assert!(decompress(b"\x28\xb5\x2f", 0).is_err());
    }

    /// Every byte of a frame changed, and every frame cut short: an error
    /// or some output, never a panic, never past the bound.
    #[test]
    fn damaged_frames_do_not_panic() {
        for file in ["text-19.zst", "numbers-1.zst", "mixed-3.zst"] {
            let z = std::fs::read(data(&format!("tests/data/zstd/{file}"))).unwrap();
            let step = (z.len() / 3000).max(1);
            for i in (0..z.len()).step_by(step) {
                for flip in [1u8, 0x80, 0xff] {
                    let mut d = z.clone();
                    d[i] ^= flip;
                    if let Ok(out) = decompress_up_to(&d, 1 << 20) {
                        assert!(out.len() <= 1 << 20);
                    }
                }
                let _ = decompress_up_to(&z[..i], 1 << 20);
            }
        }
    }
}
