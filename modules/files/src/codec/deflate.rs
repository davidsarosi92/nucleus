// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! DEFLATE (RFC 1951) and gzip (RFC 1952), written from the RFCs: stored,
//! fixed-Huffman and dynamic-Huffman blocks; gzip members one after
//! another, each checked by its CRC-32 and length.
//!
//! Huffman codes are decoded through a table of the codes up to
//! [`FAST_BITS`] long, indexed by the next bits of the stream (the codes
//! reversed, as DEFLATE packs them most significant bit first into a
//! stream read from the least significant bit); longer codes are decoded
//! bit by bit from the canonical code's counts (RFC 1951 §3.2.2).

use crate::{Result, corrupt};

fn bad(m: &str) -> crate::Error {
    corrupt(format!("GZIP: {m}"))
}

type R<T> = std::result::Result<T, &'static str>;

/// The bits of a DEFLATE stream, least significant first.
struct Bits<'a> {
    input: &'a [u8],
    pos: usize,
    buf: u64,
    n: u32,
}

impl<'a> Bits<'a> {
    fn new(input: &'a [u8]) -> Self {
        Bits {
            input,
            pos: 0,
            buf: 0,
            n: 0,
        }
    }

    fn refill(&mut self) {
        while self.n <= 56 {
            match self.input.get(self.pos) {
                Some(&b) => {
                    self.buf |= u64::from(b) << self.n;
                    self.pos += 1;
                    self.n += 8;
                }
                None => break,
            }
        }
    }

    /// The next `k` bits without taking them (zeros past the end).
    fn peek(&mut self, k: u32) -> u32 {
        if self.n < k {
            self.refill();
        }
        (self.buf & ((1u64 << k) - 1)) as u32
    }

    fn consume(&mut self, k: u32) -> R<()> {
        if self.n < k {
            self.refill();
            if self.n < k {
                return Err("truncated stream");
            }
        }
        self.buf >>= k;
        self.n -= k;
        Ok(())
    }

    fn bits(&mut self, k: u32) -> R<u32> {
        if k == 0 {
            return Ok(0);
        }
        let v = self.peek(k);
        self.consume(k)?;
        Ok(v)
    }

    /// Drops the bits up to the next byte boundary.
    fn align(&mut self) {
        let r = self.n % 8;
        self.buf >>= r;
        self.n -= r;
    }

    /// The byte position after what has been taken (whole bytes still in
    /// the buffer given back).
    fn byte_pos(&self) -> usize {
        self.pos - (self.n / 8) as usize
    }
}

const FAST_BITS: u32 = 9;
const MAX_BITS: usize = 15;

/// A canonical Huffman code.
struct Huffman {
    counts: [u16; MAX_BITS + 1],
    symbols: Vec<u16>,
    /// By the next `FAST_BITS` bits: `symbol | length << 16`, or 0 when the
    /// code is longer.
    fast: Vec<u32>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> R<Huffman> {
        let mut counts = [0u16; MAX_BITS + 1];
        for &l in lengths {
            counts[usize::from(l)] += 1;
        }
        counts[0] = 0;
        let mut left: i32 = 1;
        for &c in &counts[1..] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err("over-subscribed Huffman code");
            }
        }
        let mut offs = [0u16; MAX_BITS + 2];
        for l in 1..=MAX_BITS {
            offs[l + 1] = offs[l] + counts[l];
        }
        let mut symbols = vec![0u16; usize::from(offs[MAX_BITS + 1])];
        for (s, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbols[usize::from(offs[usize::from(l)])] = s as u16;
                offs[usize::from(l)] += 1;
            }
        }
        // The fast table: walk the codes in canonical order.
        let mut fast = vec![0u32; 1 << FAST_BITS];
        let mut code = 0u32;
        let mut k = 0usize;
        for len in 1..=MAX_BITS as u32 {
            for _ in 0..counts[len as usize] {
                if len <= FAST_BITS {
                    let rev = code.reverse_bits() >> (32 - len);
                    let entry = u32::from(symbols[k]) | (len << 16);
                    let mut j = rev;
                    while j < (1 << FAST_BITS) {
                        fast[j as usize] = entry;
                        j += 1 << len;
                    }
                }
                code += 1;
                k += 1;
            }
            code <<= 1;
        }
        Ok(Huffman {
            counts,
            symbols,
            fast,
        })
    }

    fn decode(&self, bits: &mut Bits) -> R<u16> {
        let e = self.fast[bits.peek(FAST_BITS) as usize];
        if e != 0 {
            bits.consume(e >> 16)?;
            return Ok(e as u16);
        }
        // Bit by bit: codes of each length are consecutive integers.
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..=MAX_BITS {
            code |= bits.bits(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - first < count {
                return Ok(self.symbols[(index + code - first) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("invalid Huffman code")
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
/// The order of the code-length code's lengths (RFC 1951 §3.2.7).
const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

fn fixed() -> (Huffman, Huffman) {
    let mut l = [0u8; 288];
    l[..144].fill(8);
    l[144..256].fill(9);
    l[256..280].fill(7);
    l[280..].fill(8);
    let lit = Huffman::new(&l).expect("the fixed code is complete");
    let dist = Huffman::new(&[5u8; 30]).expect("the fixed code is valid");
    (lit, dist)
}

fn dynamic(bits: &mut Bits) -> R<(Huffman, Huffman)> {
    let hlit = bits.bits(5)? as usize + 257;
    let hdist = bits.bits(5)? as usize + 1;
    let hclen = bits.bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err("too many codes");
    }
    let mut cl = [0u8; 19];
    for &i in &CL_ORDER[..hclen] {
        cl[i] = bits.bits(3)? as u8;
    }
    let clh = Huffman::new(&cl)?;
    let mut lengths = vec![0u8; hlit + hdist];
    let mut i = 0;
    while i < lengths.len() {
        let sym = clh.decode(bits)?;
        let (v, n) = match sym {
            0..=15 => (sym as u8, 1),
            16 => {
                let prev = *lengths[..i]
                    .last()
                    .ok_or("repeat with no previous length")?;
                (prev, 3 + bits.bits(2)? as usize)
            }
            17 => (0, 3 + bits.bits(3)? as usize),
            _ => (0, 11 + bits.bits(7)? as usize),
        };
        if i + n > lengths.len() {
            return Err("code lengths overrun");
        }
        lengths[i..i + n].fill(v);
        i += n;
    }
    if lengths[256] == 0 {
        return Err("no end-of-block code");
    }
    Ok((
        Huffman::new(&lengths[..hlit])?,
        Huffman::new(&lengths[hlit..])?,
    ))
}

/// A raw DEFLATE stream decompressed onto `out` (at most `limit` bytes in
/// all); the input's bytes it took.
pub fn inflate_into(input: &[u8], out: &mut Vec<u8>, limit: usize) -> Result<usize> {
    let mut bits = Bits::new(input);
    inflate_bits(&mut bits, out, limit).map_err(bad)?;
    Ok(bits.byte_pos())
}

fn inflate_bits(bits: &mut Bits, out: &mut Vec<u8>, limit: usize) -> R<()> {
    let start = out.len();
    loop {
        let last = bits.bits(1)? == 1;
        match bits.bits(2)? {
            0 => {
                bits.align();
                let len = bits.bits(16)?;
                let nlen = bits.bits(16)?;
                if len != !nlen & 0xffff {
                    return Err("stored block's length check fails");
                }
                if out.len() + len as usize > limit {
                    return Err("output longer than declared");
                }
                for _ in 0..len {
                    out.push(bits.bits(8)? as u8);
                }
            }
            t @ (1 | 2) => {
                let (lit, dist) = if t == 1 { fixed() } else { dynamic(bits)? };
                loop {
                    let sym = lit.decode(bits)?;
                    match sym {
                        0..=255 => {
                            if out.len() >= limit {
                                return Err("output longer than declared");
                            }
                            out.push(sym as u8);
                        }
                        256 => break,
                        257..=285 => {
                            let k = usize::from(sym - 257);
                            let n = usize::from(LEN_BASE[k])
                                + bits.bits(u32::from(LEN_EXTRA[k]))? as usize;
                            let d = usize::from(dist.decode(bits)?);
                            if d >= 30 {
                                return Err("invalid distance code");
                            }
                            let offset = usize::from(DIST_BASE[d])
                                + bits.bits(u32::from(DIST_EXTRA[d]))? as usize;
                            if offset > out.len() - start {
                                return Err("distance before the start");
                            }
                            super::snappy::copy_back(out, offset, n, limit)?;
                        }
                        _ => return Err("invalid length code"),
                    }
                }
            }
            _ => return Err("invalid block type"),
        }
        if last {
            return Ok(());
        }
    }
}

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC: [u32; 256] = crc_table();

/// CRC-32 (ISO 3309, as gzip uses it; RFC 1952 §8).
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c = CRC[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// gzip data (one or more members) decompressed: exactly `len` bytes.
pub fn gunzip(input: &[u8], len: usize) -> Result<Vec<u8>> {
    gunzip_with(input, len, len)
}

/// gzip data (one or more members) decompressed, of any length up to
/// `limit` bytes (a whole `.gz` file; more is an error).
pub fn gunzip_up_to(input: &[u8], limit: usize) -> Result<Vec<u8>> {
    gunzip_with(input, input.len().saturating_mul(4).min(limit), limit)
}

fn gunzip_with(input: &[u8], capacity: usize, len: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(capacity);
    let mut i = 0;
    loop {
        let start = out.len();
        let h = input
            .get(i..i + 10)
            .ok_or_else(|| bad("truncated header"))?;
        if h[0] != 31 || h[1] != 139 {
            return Err(bad("not gzip data"));
        }
        if h[2] != 8 {
            return Err(bad("compression method is not DEFLATE"));
        }
        let flags = h[3];
        i += 10;
        if flags & 4 != 0 {
            let x = input.get(i..i + 2).ok_or_else(|| bad("truncated header"))?;
            i += 2 + usize::from(u16::from_le_bytes([x[0], x[1]]));
        }
        for flag in [8u8, 16] {
            if flags & flag != 0 {
                let z = input
                    .get(i..)
                    .and_then(|r| r.iter().position(|&b| b == 0))
                    .ok_or_else(|| bad("truncated header"))?;
                i += z + 1;
            }
        }
        if flags & 2 != 0 {
            i += 2;
        }
        let body = input.get(i..).ok_or_else(|| bad("truncated header"))?;
        i += inflate_into(body, &mut out, len)?;
        let t = input
            .get(i..i + 8)
            .ok_or_else(|| bad("truncated trailer"))?;
        i += 8;
        let crc = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
        let size = u32::from_le_bytes([t[4], t[5], t[6], t[7]]);
        if crc32(&out[start..]) != crc {
            return Err(bad("CRC-32 mismatch"));
        }
        if (out.len() - start) as u32 != size {
            return Err(bad("length mismatch"));
        }
        // Another member, or the end (zero padding after the last is
        // tolerated).
        if input[i..].iter().all(|&b| b == 0) {
            return Ok(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A gzip member of `body` (a raw DEFLATE stream) for `data`.
    fn member(body: &[u8], data: &[u8]) -> Vec<u8> {
        let mut m = vec![31, 139, 8, 0, 0, 0, 0, 0, 0, 255];
        m.extend_from_slice(body);
        m.extend_from_slice(&crc32(data).to_le_bytes());
        m.extend_from_slice(&(data.len() as u32).to_le_bytes());
        m
    }

    #[test]
    fn crc32_known_answer() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn stored_block() {
        // BFINAL=1, BTYPE=00, then LEN=5, NLEN.
        let body = [0x01, 5, 0, !5u8, 0xff, b'h', b'e', b'l', b'l', b'o'];
        assert_eq!(gunzip(&member(&body, b"hello"), 5).unwrap(), b"hello");
    }

    #[test]
    fn fixed_huffman_block() {
        // zlib's raw DEFLATE of "hello hello hello" at level 9 (fixed codes,
        // a back-reference).
        let body = hex("cb48cdc9c957c8409000");
        let want = b"hello hello hello";
        assert_eq!(gunzip(&member(&body, want), want.len()).unwrap(), want);
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn dynamic_huffman_block() {
        // zlib's raw DEFLATE (level 9) of the text below: one dynamic block.
        let want: Vec<u8> = (0..120)
            .map(|i| format!("{i}:{}", &"abcdefghij"[..i % 10]))
            .collect::<Vec<_>>()
            .join(" ")
            .into_bytes();
        let body = hex(concat!(
            "55d3c97503211045d15408a19841d9c896a7fc1330d4f8b50156f7d04d3d7aa4fc78a6f2787ea47a96cfd4eefa4a9db7af",
            "3464ff4e530f3f69d9e9376d3ffea54cc7ba58662d0b97d5cb066617739019cc8c683968e11b325a042d8a16438ba325d002",
            "6841b41eb45eb4ca770b5a15ad8656476ba015d08a683b68bb6863b4e9df54b419da1c6d8136401ba2fda0fda29dd12e68b7",
            "3732b43bda03ed807644c741c74507a343d0a1e8f0977774043a001d88ce83ce8b4e46a7a053d169e88c790a74023a115d07",
            "5d175d8c2e4197a2cbd0e5e88229057421ba0fba2fba19dd826e45b7a1dbd11de8c6d97f1ffe3bfdc4e34f32ffa401901540",
            "9e00450304111056406fbcc4c5bce6657d7960511824868dbd458695fd03"
        ));
        assert_eq!(want.len(), 1029);
        let mut out = Vec::new();
        assert_eq!(
            inflate_into(&body, &mut out, want.len()).unwrap(),
            body.len()
        );
        assert_eq!(out, want);
        assert_eq!(gunzip(&member(&body, &want), want.len()).unwrap(), want);
        // Every truncation fails.
        for cut in [1, 10, 100, body.len() - 1] {
            let mut out = Vec::new();
            assert!(
                inflate_into(&body[..cut], &mut out, want.len()).is_err(),
                "{cut}"
            );
        }
    }

    #[test]
    fn several_members_and_checks() {
        let body = [0x01, 2, 0, !2u8, 0xff, b'a', b'b'];
        let mut two = member(&body, b"ab");
        two.extend(member(&body, b"ab"));
        assert_eq!(gunzip(&two, 4).unwrap(), b"abab");
        // Zero padding after the last member.
        let mut padded = member(&body, b"ab");
        padded.extend_from_slice(&[0, 0, 0]);
        assert_eq!(gunzip(&padded, 2).unwrap(), b"ab");
        // A wrong CRC, a wrong length, a wrong magic, too much output.
        let mut bad_crc = member(&body, b"ab");
        let n = bad_crc.len();
        bad_crc[n - 8] ^= 1;
        assert!(gunzip(&bad_crc, 2).is_err());
        let mut bad_len = member(&body, b"ab");
        bad_len[n - 4] = 3;
        assert!(gunzip(&bad_len, 2).is_err());
        assert!(gunzip(&[0x78, 0x9c, 0, 0, 0, 0, 0, 0, 0, 0], 0).is_err());
        assert!(gunzip(&member(&body, b"ab"), 1).is_err());
    }

    #[test]
    fn header_fields_are_skipped() {
        let body = [0x01, 1, 0, !1u8, 0xff, b'z'];
        let mut m = vec![31, 139, 8, 4 | 8 | 16 | 2, 0, 0, 0, 0, 0, 255];
        m.extend_from_slice(&[3, 0, 1, 2, 3]); // FEXTRA
        m.extend_from_slice(b"name\0comment\0");
        m.extend_from_slice(&[0, 0]); // FHCRC
        m.extend_from_slice(&body);
        m.extend_from_slice(&crc32(b"z").to_le_bytes());
        m.extend_from_slice(&1u32.to_le_bytes());
        assert_eq!(gunzip(&m, 1).unwrap(), b"z");
    }

    #[test]
    fn huffman_rejects_over_subscribed_codes() {
        assert!(Huffman::new(&[1, 1, 1]).is_err());
        assert!(Huffman::new(&[1, 1]).is_ok());
    }
}
