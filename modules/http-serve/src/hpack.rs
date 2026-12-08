// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! HPACK, HTTP/2's header compression (RFC 7541), for a server: header
//! blocks decoded — integers, strings, the Huffman code, the static and
//! the dynamic table and its size updates — and encoded as literals
//! never indexed, so an encoder holds no state and any thread encodes.

use std::collections::VecDeque;
use std::sync::OnceLock;

/// What a header block may not be: the reason.
pub type Error = &'static str;

/// A header block's decoder: its dynamic table, kept across a
/// connection's blocks.
#[derive(Debug)]
pub struct Decoder {
    table: VecDeque<(String, String)>,
    /// Its size: each entry's name and value and 32 (RFC 7541 §4.1).
    size: usize,
    /// The largest size a size update may set (our
    /// `SETTINGS_HEADER_TABLE_SIZE`).
    limit: usize,
    /// The size set now.
    max: usize,
}

impl Decoder {
    /// A decoder whose table may grow to `limit` bytes.
    pub fn new(limit: usize) -> Self {
        Self {
            table: VecDeque::new(),
            size: 0,
            limit,
            max: limit,
        }
    }

    /// The dynamic table's size now.
    pub fn size(&self) -> usize {
        self.size
    }

    /// The fields of `block`, in order; at most `most` bytes of names and
    /// values (and 32 each) in all.
    pub fn decode(&mut self, block: &[u8], most: usize) -> Result<Vec<(String, String)>, Error> {
        let mut out = Vec::new();
        let mut listed = 0usize;
        let mut i = 0;
        let mut fields_seen = false;
        while i < block.len() {
            let b = block[i];
            let field = if b & 0x80 != 0 {
                // Indexed (§6.1).
                let n = integer(block, &mut i, 7)?;
                self.entry(n)?
            } else if b & 0xc0 == 0x40 {
                // Literal, then indexed (§6.2.1).
                let f = self.literal(block, &mut i, 6)?;
                self.insert(f.clone());
                f
            } else if b & 0xe0 == 0x20 {
                // A size update (§6.3): only before the first field.
                if fields_seen {
                    return Err("a table size update after a field");
                }
                let n = integer(block, &mut i, 5)?;
                if n > self.limit {
                    return Err("a table size update past the limit");
                }
                self.max = n;
                self.evict(0);
                continue;
            } else {
                // Literal, without indexing or never indexed (§6.2.2, §6.2.3).
                self.literal(block, &mut i, 4)?
            };
            fields_seen = true;
            listed += field.0.len() + field.1.len() + 32;
            if listed > most {
                return Err("a header list too large");
            }
            out.push(field);
        }
        Ok(out)
    }

    fn entry(&self, n: usize) -> Result<(String, String), Error> {
        match n {
            0 => Err("index 0"),
            1..=61 => {
                let (k, v) = STATIC[n - 1];
                Ok((k.into(), v.into()))
            }
            _ => self
                .table
                .get(n - 62)
                .cloned()
                .ok_or("an index past the table"),
        }
    }

    fn literal(
        &mut self,
        block: &[u8],
        i: &mut usize,
        prefix: u8,
    ) -> Result<(String, String), Error> {
        let n = integer(block, i, prefix)?;
        let name = if n == 0 {
            string(block, i)?
        } else {
            self.entry(n)?.0
        };
        let value = string(block, i)?;
        Ok((name, value))
    }

    fn insert(&mut self, f: (String, String)) {
        let need = f.0.len() + f.1.len() + 32;
        self.evict(need);
        if need <= self.max {
            self.size += need;
            self.table.push_front(f);
        }
    }

    /// Drops the oldest entries until `room` more bytes fit (all of them
    /// when it never will: §4.4).
    fn evict(&mut self, room: usize) {
        while self.size + room > self.max {
            let Some((k, v)) = self.table.pop_back() else {
                break;
            };
            self.size -= k.len() + v.len() + 32;
        }
    }
}

/// An integer of an `n`-bit prefix at `block[*i]` (§5.1).
fn integer(block: &[u8], i: &mut usize, n: u8) -> Result<usize, Error> {
    let mask = (1u16 << n) as usize - 1;
    let first = *block.get(*i).ok_or("a block cut short")? as usize & mask;
    *i += 1;
    if first < mask {
        return Ok(first);
    }
    // Summed in 64 bits: at most five continuation bytes give < 2^36,
    // which a 32-bit usize may not hold (a peer's value, not a panic).
    let mut value = mask as u64;
    let mut shift = 0u32;
    loop {
        let b = *block.get(*i).ok_or("a block cut short")?;
        *i += 1;
        if shift > 28 {
            return Err("an integer too large");
        }
        value += u64::from(b & 0x7f) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            return usize::try_from(value).map_err(|_| "an integer too large");
        }
    }
}

/// A string literal (§5.2): raw or Huffman-coded.
fn string(block: &[u8], i: &mut usize) -> Result<String, Error> {
    let huffman = block.get(*i).ok_or("a block cut short")? & 0x80 != 0;
    let n = integer(block, i, 7)?;
    let bytes = block.get(*i..*i + n).ok_or("a string cut short")?;
    *i += n;
    let bytes = if huffman {
        huffman_decode(bytes)?
    } else {
        bytes.to_vec()
    };
    String::from_utf8(bytes).map_err(|_| "a header not UTF-8")
}

/// The Huffman code's tree: each node's two children (a leaf: the symbol
/// with the top bit set).
fn tree() -> &'static Vec<[u16; 2]> {
    static TREE: OnceLock<Vec<[u16; 2]>> = OnceLock::new();
    TREE.get_or_init(|| {
        let mut nodes = vec![[0u16; 2]];
        for (sym, &(code, bits)) in CODES.iter().enumerate() {
            let mut at = 0usize;
            for k in (0..bits).rev() {
                let bit = ((code >> k) & 1) as usize;
                if k == 0 {
                    nodes[at][bit] = 0x8000 | sym as u16;
                } else {
                    if nodes[at][bit] == 0 {
                        nodes.push([0, 0]);
                        nodes[at][bit] = (nodes.len() - 1) as u16;
                    }
                    at = nodes[at][bit] as usize;
                }
            }
        }
        nodes
    })
}

/// A Huffman-coded string decoded (§5.2): its padding at most 7 bits,
/// all ones, and no EOS.
pub fn huffman_decode(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    let tree = tree();
    let mut out = Vec::with_capacity(bytes.len() * 8 / 5);
    let mut at = 0usize;
    // Bits since the last symbol, and whether all were ones.
    let mut pending = 0u32;
    let mut ones = true;
    for &b in bytes {
        for k in (0..8).rev() {
            let bit = ((b >> k) & 1) as usize;
            pending += 1;
            ones &= bit == 1;
            let next = tree[at][bit];
            if next & 0x8000 != 0 {
                let sym = next & 0x7fff;
                if sym == 256 {
                    return Err("EOS in a string");
                }
                out.push(sym as u8);
                at = 0;
                pending = 0;
                ones = true;
            } else {
                at = next as usize;
            }
        }
    }
    if pending > 7 || !ones {
        return Err("a Huffman string's padding");
    }
    Ok(out)
}

/// Encodes `fields` as literals never indexed, names lowercase as given,
/// a static table's name by its index (`:status` 200 indexed whole).
pub fn encode(fields: &[(&str, &str)], out: &mut Vec<u8>) {
    for &(name, value) in fields {
        if name == ":status" && value == "200" {
            out.push(0x88);
            continue;
        }
        match STATIC.iter().position(|(k, _)| *k == name) {
            Some(n) => put_integer(out, 0x10, 4, n + 1),
            None => {
                out.push(0x10);
                put_string(out, name);
            }
        }
        put_string(out, value);
    }
}

fn put_integer(out: &mut Vec<u8>, flags: u8, n: u8, mut value: usize) {
    let mask = (1usize << n) - 1;
    if value < mask {
        out.push(flags | value as u8);
        return;
    }
    out.push(flags | mask as u8);
    value -= mask;
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn put_string(out: &mut Vec<u8>, s: &str) {
    put_integer(out, 0, 7, s.len());
    out.extend_from_slice(s.as_bytes());
}

/// RFC 7541 Appendix A: the static table (index 1 first).
pub(crate) const STATIC: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

/// RFC 7541 Appendix B: each symbol's code (left-aligned in its
/// low `bits` bits) and length; 256 is EOS.
pub(crate) const CODES: [(u32, u8); 257] = [
    (0x1ff8, 13),
    (0x7fffd8, 23),
    (0xfffffe2, 28),
    (0xfffffe3, 28),
    (0xfffffe4, 28),
    (0xfffffe5, 28),
    (0xfffffe6, 28),
    (0xfffffe7, 28),
    (0xfffffe8, 28),
    (0xffffea, 24),
    (0x3ffffffc, 30),
    (0xfffffe9, 28),
    (0xfffffea, 28),
    (0x3ffffffd, 30),
    (0xfffffeb, 28),
    (0xfffffec, 28),
    (0xfffffed, 28),
    (0xfffffee, 28),
    (0xfffffef, 28),
    (0xffffff0, 28),
    (0xffffff1, 28),
    (0xffffff2, 28),
    (0x3ffffffe, 30),
    (0xffffff3, 28),
    (0xffffff4, 28),
    (0xffffff5, 28),
    (0xffffff6, 28),
    (0xffffff7, 28),
    (0xffffff8, 28),
    (0xffffff9, 28),
    (0xffffffa, 28),
    (0xffffffb, 28),
    (0x14, 6),
    (0x3f8, 10),
    (0x3f9, 10),
    (0xffa, 12),
    (0x1ff9, 13),
    (0x15, 6),
    (0xf8, 8),
    (0x7fa, 11),
    (0x3fa, 10),
    (0x3fb, 10),
    (0xf9, 8),
    (0x7fb, 11),
    (0xfa, 8),
    (0x16, 6),
    (0x17, 6),
    (0x18, 6),
    (0x0, 5),
    (0x1, 5),
    (0x2, 5),
    (0x19, 6),
    (0x1a, 6),
    (0x1b, 6),
    (0x1c, 6),
    (0x1d, 6),
    (0x1e, 6),
    (0x1f, 6),
    (0x5c, 7),
    (0xfb, 8),
    (0x7ffc, 15),
    (0x20, 6),
    (0xffb, 12),
    (0x3fc, 10),
    (0x1ffa, 13),
    (0x21, 6),
    (0x5d, 7),
    (0x5e, 7),
    (0x5f, 7),
    (0x60, 7),
    (0x61, 7),
    (0x62, 7),
    (0x63, 7),
    (0x64, 7),
    (0x65, 7),
    (0x66, 7),
    (0x67, 7),
    (0x68, 7),
    (0x69, 7),
    (0x6a, 7),
    (0x6b, 7),
    (0x6c, 7),
    (0x6d, 7),
    (0x6e, 7),
    (0x6f, 7),
    (0x70, 7),
    (0x71, 7),
    (0x72, 7),
    (0xfc, 8),
    (0x73, 7),
    (0xfd, 8),
    (0x1ffb, 13),
    (0x7fff0, 19),
    (0x1ffc, 13),
    (0x3ffc, 14),
    (0x22, 6),
    (0x7ffd, 15),
    (0x3, 5),
    (0x23, 6),
    (0x4, 5),
    (0x24, 6),
    (0x5, 5),
    (0x25, 6),
    (0x26, 6),
    (0x27, 6),
    (0x6, 5),
    (0x74, 7),
    (0x75, 7),
    (0x28, 6),
    (0x29, 6),
    (0x2a, 6),
    (0x7, 5),
    (0x2b, 6),
    (0x76, 7),
    (0x2c, 6),
    (0x8, 5),
    (0x9, 5),
    (0x2d, 6),
    (0x77, 7),
    (0x78, 7),
    (0x79, 7),
    (0x7a, 7),
    (0x7b, 7),
    (0x7ffe, 15),
    (0x7fc, 11),
    (0x3ffd, 14),
    (0x1ffd, 13),
    (0xffffffc, 28),
    (0xfffe6, 20),
    (0x3fffd2, 22),
    (0xfffe7, 20),
    (0xfffe8, 20),
    (0x3fffd3, 22),
    (0x3fffd4, 22),
    (0x3fffd5, 22),
    (0x7fffd9, 23),
    (0x3fffd6, 22),
    (0x7fffda, 23),
    (0x7fffdb, 23),
    (0x7fffdc, 23),
    (0x7fffdd, 23),
    (0x7fffde, 23),
    (0xffffeb, 24),
    (0x7fffdf, 23),
    (0xffffec, 24),
    (0xffffed, 24),
    (0x3fffd7, 22),
    (0x7fffe0, 23),
    (0xffffee, 24),
    (0x7fffe1, 23),
    (0x7fffe2, 23),
    (0x7fffe3, 23),
    (0x7fffe4, 23),
    (0x1fffdc, 21),
    (0x3fffd8, 22),
    (0x7fffe5, 23),
    (0x3fffd9, 22),
    (0x7fffe6, 23),
    (0x7fffe7, 23),
    (0xffffef, 24),
    (0x3fffda, 22),
    (0x1fffdd, 21),
    (0xfffe9, 20),
    (0x3fffdb, 22),
    (0x3fffdc, 22),
    (0x7fffe8, 23),
    (0x7fffe9, 23),
    (0x1fffde, 21),
    (0x7fffea, 23),
    (0x3fffdd, 22),
    (0x3fffde, 22),
    (0xfffff0, 24),
    (0x1fffdf, 21),
    (0x3fffdf, 22),
    (0x7fffeb, 23),
    (0x7fffec, 23),
    (0x1fffe0, 21),
    (0x1fffe1, 21),
    (0x3fffe0, 22),
    (0x1fffe2, 21),
    (0x7fffed, 23),
    (0x3fffe1, 22),
    (0x7fffee, 23),
    (0x7fffef, 23),
    (0xfffea, 20),
    (0x3fffe2, 22),
    (0x3fffe3, 22),
    (0x3fffe4, 22),
    (0x7ffff0, 23),
    (0x3fffe5, 22),
    (0x3fffe6, 22),
    (0x7ffff1, 23),
    (0x3ffffe0, 26),
    (0x3ffffe1, 26),
    (0xfffeb, 20),
    (0x7fff1, 19),
    (0x3fffe7, 22),
    (0x7ffff2, 23),
    (0x3fffe8, 22),
    (0x1ffffec, 25),
    (0x3ffffe2, 26),
    (0x3ffffe3, 26),
    (0x3ffffe4, 26),
    (0x7ffffde, 27),
    (0x7ffffdf, 27),
    (0x3ffffe5, 26),
    (0xfffff1, 24),
    (0x1ffffed, 25),
    (0x7fff2, 19),
    (0x1fffe3, 21),
    (0x3ffffe6, 26),
    (0x7ffffe0, 27),
    (0x7ffffe1, 27),
    (0x3ffffe7, 26),
    (0x7ffffe2, 27),
    (0xfffff2, 24),
    (0x1fffe4, 21),
    (0x1fffe5, 21),
    (0x3ffffe8, 26),
    (0x3ffffe9, 26),
    (0xffffffd, 28),
    (0x7ffffe3, 27),
    (0x7ffffe4, 27),
    (0x7ffffe5, 27),
    (0xfffec, 20),
    (0xfffff3, 24),
    (0xfffed, 20),
    (0x1fffe6, 21),
    (0x3fffe9, 22),
    (0x1fffe7, 21),
    (0x1fffe8, 21),
    (0x7ffff3, 23),
    (0x3fffea, 22),
    (0x3fffeb, 22),
    (0x1ffffee, 25),
    (0x1ffffef, 25),
    (0xfffff4, 24),
    (0xfffff5, 24),
    (0x3ffffea, 26),
    (0x7ffff4, 23),
    (0x3ffffeb, 26),
    (0x7ffffe6, 27),
    (0x3ffffec, 26),
    (0x3ffffed, 26),
    (0x7ffffe7, 27),
    (0x7ffffe8, 27),
    (0x7ffffe9, 27),
    (0x7ffffea, 27),
    (0x7ffffeb, 27),
    (0xffffffe, 28),
    (0x7ffffec, 27),
    (0x7ffffed, 27),
    (0x7ffffee, 27),
    (0x7ffffef, 27),
    (0x7fffff0, 27),
    (0x3ffffee, 26),
    (0x3fffffff, 30),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn fields(f: &[(&str, &str)]) -> Vec<(String, String)> {
        f.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn integers_as_rfc_7541_writes_them() {
        // C.1: 10 in 5 bits, 1337 in 5 bits, 42 in 8.
        for (bytes, n, value) in [
            (vec![0x0a], 5, 10),
            (vec![0x1f, 0x9a, 0x0a], 5, 1337),
            (vec![0x2a], 8, 42),
        ] {
            let mut i = 0;
            assert_eq!(integer(&bytes, &mut i, n).unwrap(), value);
            assert_eq!(i, bytes.len());
            let mut out = Vec::new();
            put_integer(&mut out, 0, n, value);
            assert_eq!(out, bytes);
        }
        let mut i = 0;
        assert!(integer(&[0x1f, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01], &mut i, 5).is_err());
        let mut i = 0;
        assert!(integer(&[0x1f, 0x9a], &mut i, 5).is_err());
        // The largest five bytes allow: 2^35 + 30 on 64 bits, too large
        // (not an overflow) on 32.
        let mut i = 0;
        let largest = integer(&[0x1f, 0xff, 0xff, 0xff, 0xff, 0x7f], &mut i, 5);
        if usize::BITS == 64 {
            assert_eq!(largest.unwrap() as u64, 31 + (1u64 << 35) - 1);
        } else {
            assert!(largest.is_err());
        }
    }

    #[test]
    fn requests_with_huffman_strings() {
        // C.4: three requests on one connection.
        let mut d = Decoder::new(4096);
        let one = d
            .decode(&hex("8286 8441 8cf1 e3c2 e5f2 3a6b a0ab 90f4 ff"), 1 << 16)
            .unwrap();
        assert_eq!(
            one,
            fields(&[
                (":method", "GET"),
                (":scheme", "http"),
                (":path", "/"),
                (":authority", "www.example.com")
            ])
        );
        assert_eq!(d.size(), 57);
        let two = d
            .decode(&hex("8286 84be 5886 a8eb 1064 9cbf"), 1 << 16)
            .unwrap();
        assert_eq!(two[3], (":authority".into(), "www.example.com".into()));
        assert_eq!(two[4], ("cache-control".into(), "no-cache".into()));
        assert_eq!(d.size(), 110);
        let three = d
            .decode(
                &hex("8287 85bf 4088 25a8 49e9 5ba9 7d7f 8925 a849 e95b b8e8 b4bf"),
                1 << 16,
            )
            .unwrap();
        assert_eq!(
            three,
            fields(&[
                (":method", "GET"),
                (":scheme", "https"),
                (":path", "/index.html"),
                (":authority", "www.example.com"),
                ("custom-key", "custom-value")
            ])
        );
        assert_eq!(d.size(), 164);
        // Too large a list.
        let mut d = Decoder::new(4096);
        assert!(
            d.decode(&hex("8286 8441 8cf1 e3c2 e5f2 3a6b a0ab 90f4 ff"), 100)
                .is_err()
        );
    }

    #[test]
    fn responses_evict_the_oldest() {
        // C.6: a table of 256 bytes.
        let mut d = Decoder::new(256);
        let one = d
            .decode(
                &hex(
                    "4882 6402 5885 aec3 771a 4b61 96d0 7abe 9410 54d4 44a8 2005 \
                     9504 0b81 66e0 82a6 2d1b ff6e 919d 29ad 1718 63c7 8f0b 97c8 \
                     e9ae 82ae 43d3",
                ),
                1 << 16,
            )
            .unwrap();
        assert_eq!(
            one,
            fields(&[
                (":status", "302"),
                ("cache-control", "private"),
                ("date", "Mon, 21 Oct 2013 20:13:21 GMT"),
                ("location", "https://www.example.com")
            ])
        );
        assert_eq!(d.size(), 222);
        let two = d.decode(&hex("4883 640e ffc1 c0bf"), 1 << 16).unwrap();
        assert_eq!(two[0], (":status".into(), "307".into()));
        assert_eq!(
            two[3],
            ("location".into(), "https://www.example.com".into())
        );
        assert_eq!(d.size(), 222);
        let three = d
            .decode(
                &hex(
                    "88c1 6196 d07a be94 1054 d444 a820 0595 040b 8166 e084 a62d \
                     1bff c05a 839b d9ab 77ad 94e7 821d d7f2 e6c7 b335 dfdf cd5b \
                     3960 d5af 2708 7f36 72c1 ab27 0fb5 291f 9587 3160 65c0 03ed \
                     4ee5 b106 3d50 07",
                ),
                1 << 16,
            )
            .unwrap();
        assert_eq!(
            three[2],
            ("date".into(), "Mon, 21 Oct 2013 20:13:22 GMT".into())
        );
        assert_eq!(
            three[5],
            (
                "set-cookie".into(),
                "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1".into()
            )
        );
        assert_eq!(d.size(), 215);
    }

    #[test]
    fn size_updates_and_bad_blocks() {
        let mut d = Decoder::new(4096);
        d.decode(
            &hex("4088 25a8 49e9 5ba9 7d7f 8925 a849 e95b b8e8 b4bf"),
            1 << 16,
        )
        .unwrap();
        assert_eq!(d.size(), 54);
        // A size update to 0 empties the table; past the limit, refused;
        // after a field, refused.
        assert_eq!(d.decode(&[0x20], 1 << 16).unwrap(), vec![]);
        assert_eq!(d.size(), 0);
        assert!(d.decode(&[0xbe], 1 << 16).is_err());
        assert!(d.decode(&hex("3fe2 1f"), 1 << 16).is_err());
        assert!(d.decode(&hex("3fe1 1f"), 1 << 16).is_ok());
        assert!(d.decode(&[0x82, 0x20], 1 << 16).is_err());
        assert!(d.decode(&[0x80], 1 << 16).is_err());
        // Padding longer than 7 bits, or not ones; EOS.
        assert!(huffman_decode(&[0xff, 0xff]).is_err());
        assert!(huffman_decode(&hex("f1e3 c2e5 f23a 6ba0 ab90 f400")).is_err());
        // EOS (30 ones), then two ones of padding.
        assert!(huffman_decode(&[0xff, 0xff, 0xff, 0xff]).is_err());
        assert_eq!(
            huffman_decode(&hex("f1e3 c2e5 f23a 6ba0 ab90 f4ff")).unwrap(),
            b"www.example.com"
        );
    }

    #[test]
    fn what_is_encoded_decodes() {
        let sent = [
            (":status", "200"),
            ("content-type", "application/grpc"),
            ("grpc-status", "0"),
            ("grpc-message", &"x".repeat(300)),
        ];
        let mut block = Vec::new();
        encode(&sent, &mut block);
        let mut d = Decoder::new(4096);
        let got = d.decode(&block, 1 << 16).unwrap();
        assert_eq!(got, fields(&sent));
        assert_eq!(d.size(), 0);
        assert_eq!(block[0], 0x88);
    }
}
