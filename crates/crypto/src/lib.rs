// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! nucleus's cryptographic primitives, without dependencies: SHA-256
//! (FIPS 180-4), HMAC-SHA-256 (RFC 2104), PBKDF2-HMAC-SHA-256 (RFC 8018),
//! MD5 (RFC 1321, for `md5()` only — not for security), base64 (RFC
//! 4648), a constant-time comparison, SCRAM-SHA-256 verifiers (RFC
//! 5802, RFC 7677) in PostgreSQL's text form, ChaCha20-Poly1305 (RFC
//! 8439, [`aead`]), a deterministic misuse-resistant AEAD on it
//! ([`siv`]: RFC 8452's structure), and keys with their wrapping under a
//! root key ([`keys`]).

pub mod aead;
pub mod keys;
pub mod siv;

use std::collections::VecDeque;
use std::sync::Mutex;

/// SHA-256 (FIPS 180-4).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let h = sha256_state(
        [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ],
        data,
    );
    let mut out = [0u8; 32];
    for (o, x) in out.chunks_mut(4).zip(h) {
        o.copy_from_slice(&x.to_be_bytes());
    }
    out
}

/// SHA-224 (FIPS 180-4 §6.3): SHA-256 from its own initial words, the
/// first seven of the result.
pub fn sha224(data: &[u8]) -> [u8; 28] {
    let h = sha256_state(
        [
            0xc1059ed8, 0x367cd507, 0x3070dd17, 0xf70e5939, 0xffc00b31, 0x68581511, 0x64f98fa7,
            0xbefa4fa4,
        ],
        data,
    );
    let mut out = [0u8; 28];
    for (o, x) in out.chunks_mut(4).zip(h) {
        o.copy_from_slice(&x.to_be_bytes());
    }
    out
}

/// SHA-512 (FIPS 180-4 §6.4).
pub fn sha512(data: &[u8]) -> [u8; 64] {
    let h = sha512_state(
        [
            0x6a09e667f3bcc908,
            0xbb67ae8584caa73b,
            0x3c6ef372fe94f82b,
            0xa54ff53a5f1d36f1,
            0x510e527fade682d1,
            0x9b05688c2b3e6c1f,
            0x1f83d9abfb41bd6b,
            0x5be0cd19137e2179,
        ],
        data,
    );
    let mut out = [0u8; 64];
    for (o, x) in out.chunks_mut(8).zip(h) {
        o.copy_from_slice(&x.to_be_bytes());
    }
    out
}

/// SHA-384 (FIPS 180-4 §6.5): SHA-512 from its own initial words, the
/// first six of the result.
pub fn sha384(data: &[u8]) -> [u8; 48] {
    let h = sha512_state(
        [
            0xcbbb9d5dc1059ed8,
            0x629a292a367cd507,
            0x9159015a3070dd17,
            0x152fecd8f70e5939,
            0x67332667ffc00b31,
            0x8eb44a8768581511,
            0xdb0c2e0d64f98fa7,
            0x47b5481dbefa4fa4,
        ],
        data,
    );
    let mut out = [0u8; 48];
    for (o, x) in out.chunks_mut(8).zip(h) {
        o.copy_from_slice(&x.to_be_bytes());
    }
    out
}

/// SHA-512's compression over `data`, padded, from the words `h`.
fn sha512_state(mut h: [u64; 8], data: &[u8]) -> [u64; 8] {
    const K: [u64; 80] = [
        0x428a2f98d728ae22,
        0x7137449123ef65cd,
        0xb5c0fbcfec4d3b2f,
        0xe9b5dba58189dbbc,
        0x3956c25bf348b538,
        0x59f111f1b605d019,
        0x923f82a4af194f9b,
        0xab1c5ed5da6d8118,
        0xd807aa98a3030242,
        0x12835b0145706fbe,
        0x243185be4ee4b28c,
        0x550c7dc3d5ffb4e2,
        0x72be5d74f27b896f,
        0x80deb1fe3b1696b1,
        0x9bdc06a725c71235,
        0xc19bf174cf692694,
        0xe49b69c19ef14ad2,
        0xefbe4786384f25e3,
        0x0fc19dc68b8cd5b5,
        0x240ca1cc77ac9c65,
        0x2de92c6f592b0275,
        0x4a7484aa6ea6e483,
        0x5cb0a9dcbd41fbd4,
        0x76f988da831153b5,
        0x983e5152ee66dfab,
        0xa831c66d2db43210,
        0xb00327c898fb213f,
        0xbf597fc7beef0ee4,
        0xc6e00bf33da88fc2,
        0xd5a79147930aa725,
        0x06ca6351e003826f,
        0x142929670a0e6e70,
        0x27b70a8546d22ffc,
        0x2e1b21385c26c926,
        0x4d2c6dfc5ac42aed,
        0x53380d139d95b3df,
        0x650a73548baf63de,
        0x766a0abb3c77b2a8,
        0x81c2c92e47edaee6,
        0x92722c851482353b,
        0xa2bfe8a14cf10364,
        0xa81a664bbc423001,
        0xc24b8b70d0f89791,
        0xc76c51a30654be30,
        0xd192e819d6ef5218,
        0xd69906245565a910,
        0xf40e35855771202a,
        0x106aa07032bbd1b8,
        0x19a4c116b8d2d0c8,
        0x1e376c085141ab53,
        0x2748774cdf8eeb99,
        0x34b0bcb5e19b48a8,
        0x391c0cb3c5c95a63,
        0x4ed8aa4ae3418acb,
        0x5b9cca4f7763e373,
        0x682e6ff3d6b2b8a3,
        0x748f82ee5defb2fc,
        0x78a5636f43172f60,
        0x84c87814a1f0ab72,
        0x8cc702081a6439ec,
        0x90befffa23631e28,
        0xa4506cebde82bde9,
        0xbef9a3f7b2c67915,
        0xc67178f2e372532b,
        0xca273eceea26619c,
        0xd186b8c721c0c207,
        0xeada7dd6cde0eb1e,
        0xf57d4f7fee6ed178,
        0x06f067aa72176fba,
        0x0a637dc5a2c898a6,
        0x113f9804bef90dae,
        0x1b710b35131c471b,
        0x28db77f523047d84,
        0x32caab7b40c72493,
        0x3c9ebe0a15c9bebc,
        0x431d67c49c100d4c,
        0x4cc5d4becb3e42b6,
        0x597f299cfc657e2a,
        0x5fcb6fab3ad6faec,
        0x6c44198c4a475817,
    ];
    let mut m = data.to_vec();
    m.push(0x80);
    while m.len() % 128 != 112 {
        m.push(0);
    }
    m.extend_from_slice(&(data.len() as u128).wrapping_mul(8).to_be_bytes());
    for block in m.chunks(128) {
        let mut w = [0u64; 80];
        for (i, word) in block.chunks(8).enumerate() {
            w[i] = u64::from_be_bytes(word.try_into().expect("8 bytes"));
        }
        for i in 16..80 {
            let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
            let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..80 {
            let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    h
}

/// SHA-256's compression over `data`, padded, from the words `h`.
fn sha256_state(mut h: [u32; 8], data: &[u8]) -> [u32; 8] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    for block in padded(data, true).chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes(word.try_into().expect("4 bytes"));
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    h
}

/// MD5 (RFC 1321) — for `md5()`, not for security.
pub fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64)
        .map(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32)
        .collect();
    let mut h: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    for block in padded(data, false).chunks(64) {
        let m: Vec<u32> = block
            .chunks(4)
            .map(|w| u32::from_le_bytes(w.try_into().expect("4 bytes")))
            .collect();
        let [mut a, mut b, mut c, mut d] = h;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 16];
    for (o, x) in out.chunks_mut(4).zip(h) {
        o.copy_from_slice(&x.to_le_bytes());
    }
    out
}

/// SHA-1 (FIPS 180-4) — for WebSocket's handshake (RFC 6455), not for
/// security.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    for block in padded(data, true).chunks(64) {
        let mut w = [0u32; 80];
        for (i, x) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes(x.try_into().expect("4 bytes"));
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => ((b & c) | (!b & d), 0x5a827999),
                1 => (b ^ c ^ d, 0x6ed9eba1),
                2 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 20];
    for (o, x) in out.chunks_mut(4).zip(h) {
        o.copy_from_slice(&x.to_be_bytes());
    }
    out
}

/// HMAC-SHA-256 of `data` under `key`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&sha256(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + data.len());
    inner.extend(k.iter().map(|b| b ^ 0x36));
    inner.extend_from_slice(data);
    let mut outer = Vec::with_capacity(96);
    outer.extend(k.iter().map(|b| b ^ 0x5c));
    outer.extend_from_slice(&sha256(&inner));
    sha256(&outer)
}

/// PBKDF2-HMAC-SHA-256: a 32-byte key from `password` and `salt`.
pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut first = salt.to_vec();
    first.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &first);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for (o, x) in out.iter_mut().zip(u) {
            *o ^= x;
        }
    }
    out
}

/// Whether `a` and `b` are equal, in time independent of where they differ.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Base64 with padding, on one line.
pub fn base64_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for chunk in b.chunks(3) {
        let n = chunk.len();
        let v = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for k in 0..4 {
            s.push(if k <= n {
                BASE64[(v >> (18 - 6 * k) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    s
}

/// Decodes [`base64_encode`]'s form (padding required; no whitespace).
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    for chunk in s.as_bytes().chunks(4) {
        let pad = chunk.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 {
            return None;
        }
        let mut v = 0u32;
        for &c in &chunk[..4 - pad] {
            v = v << 6 | BASE64.iter().position(|&x| x == c)? as u32;
        }
        v <<= 6 * pad as u32;
        out.extend_from_slice(&v.to_be_bytes()[1..4 - pad]);
    }
    Some(out)
}

/// A SCRAM-SHA-256 verifier: what a server keeps instead of a password
/// (PostgreSQL's text form, `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScramVerifier {
    /// PBKDF2 iterations.
    pub iterations: u32,
    /// The salt.
    pub salt: Vec<u8>,
    /// `H(HMAC(SaltedPassword, "Client Key"))`.
    pub stored_key: [u8; 32],
    /// `HMAC(SaltedPassword, "Server Key")`.
    pub server_key: [u8; 32],
}

/// Passwords that matched a verifier lately: the verifier's StoredKey and
/// `HMAC(ServerKey, password)` — never the password.  The same password
/// checked against the same verifier again (a login per request, over
/// HTTP) is known without the thousands of rounds of its key derivation,
/// which were nearly all of such a request's cost; a changed password is
/// another verifier.  Only a match is kept, at most [`MATCHED_MAX`], the
/// oldest dropped.  (The proxies before serverless PostgreSQL cache a
/// password's check alike.)
static MATCHED: Mutex<VecDeque<([u8; 32], [u8; 32])>> = Mutex::new(VecDeque::new());

/// How many matches [`MATCHED`] keeps.
const MATCHED_MAX: usize = 256;

/// The iteration count new verifiers get (PostgreSQL's default).
pub const SCRAM_ITERATIONS: u32 = 4096;

/// The most PBKDF2 iterations a client accepts from a server (about a
/// second's work): a server that asks for more — 4 billion is a `u32` —
/// would hold the client in the key derivation for minutes (a fuzzing
/// find, PLAN.md §M14.29 S2).
pub const SCRAM_MAX_ITERATIONS: u32 = 1_000_000;

impl ScramVerifier {
    /// The verifier of `password` with `salt`.
    pub fn new(password: &str, salt: &[u8], iterations: u32) -> Self {
        let salted = pbkdf2_sha256(password.as_bytes(), salt, iterations);
        let client_key = hmac_sha256(&salted, b"Client Key");
        ScramVerifier {
            iterations,
            salt: salt.to_vec(),
            stored_key: sha256(&client_key),
            server_key: hmac_sha256(&salted, b"Server Key"),
        }
    }

    /// Whether `password` is the one it was made from.  A password that
    /// matched this verifier lately is known without its key derivation
    /// ([`MATCHED`]).
    pub fn matches(&self, password: &str) -> bool {
        let mac = hmac_sha256(&self.server_key, password.as_bytes());
        let known = |m: &VecDeque<([u8; 32], [u8; 32])>| {
            m.iter().any(|(stored, seen)| {
                constant_time_eq(stored, &self.stored_key) && constant_time_eq(seen, &mac)
            })
        };
        if known(&MATCHED.lock().unwrap_or_else(|e| e.into_inner())) {
            return true;
        }
        let other = ScramVerifier::new(password, &self.salt, self.iterations);
        let good = constant_time_eq(&other.stored_key, &self.stored_key)
            && constant_time_eq(&other.server_key, &self.server_key);
        if good {
            let mut m = MATCHED.lock().unwrap_or_else(|e| e.into_inner());
            if m.len() >= MATCHED_MAX {
                m.pop_front();
            }
            m.push_back((self.stored_key, mac));
        }
        good
    }

    /// The text form.
    pub fn to_text(&self) -> String {
        format!(
            "SCRAM-SHA-256${}:{}${}:{}",
            self.iterations,
            base64_encode(&self.salt),
            base64_encode(&self.stored_key),
            base64_encode(&self.server_key)
        )
    }

    /// Parses the text form.
    pub fn parse(s: &str) -> Option<Self> {
        let rest = s.strip_prefix("SCRAM-SHA-256$")?;
        let (head, keys) = rest.split_once('$')?;
        let (iterations, salt) = head.split_once(':')?;
        let (stored, server) = keys.split_once(':')?;
        Some(ScramVerifier {
            iterations: iterations.parse().ok().filter(|&i| i > 0)?,
            salt: base64_decode(salt)?,
            stored_key: base64_decode(stored)?.try_into().ok()?,
            server_key: base64_decode(server)?.try_into().ok()?,
        })
    }
}

/// `data`, a `1` bit, zeros, and its bit length (big- or little-endian),
/// to a multiple of 64 bytes.
fn padded(data: &[u8], big_endian: bool) -> Vec<u8> {
    let mut m = data.to_vec();
    m.push(0x80);
    while m.len() % 64 != 56 {
        m.push(0);
    }
    let bits = (data.len() as u64).wrapping_mul(8);
    m.extend_from_slice(&if big_endian {
        bits.to_be_bytes()
    } else {
        bits.to_le_bytes()
    });
    m
}

// ------------------------------------------------------- SCRAM exchange

/// The mechanism a server names when a login can be bound to the TLS 1.3
/// session itself (`tls-exporter`, RFC 9266), not only to the server's
/// certificate as SCRAM-SHA-256-PLUS's is here.
pub const EXPORTER: &str = "SCRAM-SHA-256-EXPORTER";

/// What a TLS session exports for it: RFC 9266's label (with an empty
/// context, 32 bytes).
pub const EXPORTER_LABEL: &[u8] = b"EXPORTER-Channel-Binding";

const EXPORTER_GS2: &str = "p=tls-exporter,,";

/// What the nonce of a client begins with that could bind by
/// `tls-exporter` and was not offered it: a server that did offer knows by
/// it that somebody between them took the offer out (the nonce is under
/// both ends' proofs, as TLS 1.3 marks a downgrade in its random).
const COULD_EXPORT: &str = "tls-exporter.";

/// A SCRAM-SHA-256 exchange, the server's side (RFC 5802): it never sees
/// the password, only the client's proof that it knows it.
#[derive(Debug)]
pub struct ScramServer {
    verifier: ScramVerifier,
    /// Whether the verifier is a stand-in (an unknown user): the exchange
    /// runs to its end and fails, so a client cannot tell names apart.
    fake: bool,
    server_nonce: String,
    /// The `tls-server-end-point` channel binding the server offers
    /// (SCRAM-SHA-256-PLUS, RFC 5929), if any.
    binding: Option<Vec<u8>>,
    /// The `tls-exporter` one (RFC 9266), if any.
    exporter: Option<Vec<u8>>,
    /// The client's GS2 header (`n,,`, `y,,`, `p=tls-server-end-point,,`,
    /// `p=tls-exporter,,`).
    gs2: String,
    client_first_bare: String,
    server_first: String,
    nonce: String,
}

/// Why an exchange failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScramError {
    /// A message is not what SCRAM-SHA-256 sends.
    Malformed,
    /// The proof is wrong (or the user unknown).
    Rejected,
}

fn attr(msg: &str, key: char) -> Option<&str> {
    msg.split(',')
        .find_map(|p| p.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

impl ScramServer {
    /// An exchange against `verifier` (`None`: an unknown user, whose
    /// stand-in salt `fake_salt` should be stable per name), with
    /// `server_nonce` (random, printable, no commas).
    pub fn new(verifier: Option<ScramVerifier>, fake_salt: &[u8], server_nonce: &str) -> Self {
        let fake = verifier.is_none();
        ScramServer {
            verifier: verifier.unwrap_or_else(|| ScramVerifier {
                iterations: SCRAM_ITERATIONS,
                salt: fake_salt.to_vec(),
                stored_key: [0; 32],
                server_key: [0; 32],
            }),
            fake,
            server_nonce: server_nonce.to_string(),
            binding: None,
            exporter: None,
            gs2: String::new(),
            client_first_bare: String::new(),
            server_first: String::new(),
            nonce: String::new(),
        }
    }

    /// The same exchange, offering channel binding: `data` is the TLS
    /// session's `tls-server-end-point` value (the hash of the server's
    /// certificate), and a client may bind its proof to it
    /// (SCRAM-SHA-256-PLUS) — a proof made over another TLS session, as a
    /// man in the middle's would be, then fails.
    pub fn with_channel_binding(mut self, data: Vec<u8>) -> Self {
        self.binding = Some(data);
        self
    }

    /// The same exchange, offering [`EXPORTER`] too: `data` is what the TLS
    /// 1.3 session exports for it (RFC 9266), known to its two ends alone —
    /// so a proof bound to it is worth nothing on another connection, even
    /// to one who has the server's private key.
    pub fn with_exporter(mut self, data: Vec<u8>) -> Self {
        self.exporter = Some(data);
        self
    }

    /// Whether the client bound its proof to the channel (after
    /// [`ScramServer::first`]).
    pub fn channel_bound(&self) -> bool {
        self.gs2.starts_with("p=")
    }

    /// The client's first message (`n,,n=…,r=…`) → the server's first.
    pub fn first(&mut self, client_first: &str) -> Result<String, ScramError> {
        // The GS2 header: "n,," (the client does not bind), "y,," (it would,
        // but thinks the server cannot — a downgrade if the server can, so
        // refused then, RFC 5802 §6), "p=tls-server-end-point,," (it binds;
        // only if offered).  No authorization identity.
        let (gs2, bare) = if let Some(b) = client_first.strip_prefix("n,,") {
            ("n,,", b)
        } else if let Some(b) = client_first.strip_prefix("y,,") {
            if self.binding.is_some() {
                return Err(ScramError::Rejected);
            }
            ("y,,", b)
        } else if let Some(b) = client_first.strip_prefix("p=tls-server-end-point,,") {
            if self.binding.is_none() {
                return Err(ScramError::Malformed);
            }
            ("p=tls-server-end-point,,", b)
        } else if let Some(b) = client_first.strip_prefix(EXPORTER_GS2) {
            if self.exporter.is_none() {
                return Err(ScramError::Malformed);
            }
            (EXPORTER_GS2, b)
        } else {
            return Err(ScramError::Malformed);
        };
        self.gs2 = gs2.to_string();
        let client_nonce = attr(bare, 'r').ok_or(ScramError::Malformed)?;
        if client_nonce.is_empty() {
            return Err(ScramError::Malformed);
        }
        if self.exporter.is_some()
            && self.gs2 != EXPORTER_GS2
            && client_nonce.starts_with(COULD_EXPORT)
        {
            return Err(ScramError::Rejected);
        }
        self.nonce = format!("{client_nonce}{}", self.server_nonce);
        self.client_first_bare = bare.to_string();
        self.server_first = format!(
            "r={},s={},i={}",
            self.nonce,
            base64_encode(&self.verifier.salt),
            self.verifier.iterations
        );
        Ok(self.server_first.clone())
    }

    /// The client's final message (`c=biws,r=…,p=…`) → the server's final
    /// (`v=…`, its signature), if the proof holds.
    pub fn finish(&self, client_final: &str) -> Result<String, ScramError> {
        let (without_proof, proof) = client_final
            .rsplit_once(",p=")
            .ok_or(ScramError::Malformed)?;
        // c= repeats the GS2 header ("n,," is "biws", "y,," is "eSws"), and
        // when bound, the channel's data after it.
        let mut c = self.gs2.as_bytes().to_vec();
        if self.channel_bound() {
            let data = match self.gs2 == EXPORTER_GS2 {
                true => &self.exporter,
                false => &self.binding,
            };
            // (Offered, or `first` had refused it.)
            c.extend_from_slice(data.as_deref().ok_or(ScramError::Malformed)?);
        }
        let binding = base64_encode(&c);
        if attr(without_proof, 'c') != Some(binding.as_str())
            || attr(without_proof, 'r') != Some(&self.nonce)
        {
            return Err(ScramError::Malformed);
        }
        let proof = base64_decode(proof).ok_or(ScramError::Malformed)?;
        if proof.len() != 32 {
            return Err(ScramError::Malformed);
        }
        let auth = format!(
            "{},{},{without_proof}",
            self.client_first_bare, self.server_first
        );
        let signature = hmac_sha256(&self.verifier.stored_key, auth.as_bytes());
        let client_key: Vec<u8> = proof.iter().zip(signature).map(|(a, b)| a ^ b).collect();
        if self.fake || !constant_time_eq(&sha256(&client_key), &self.verifier.stored_key) {
            return Err(ScramError::Rejected);
        }
        let server_signature = hmac_sha256(&self.verifier.server_key, auth.as_bytes());
        Ok(format!("v={}", base64_encode(&server_signature)))
    }
}

/// A SCRAM-SHA-256 exchange, the client's side.
#[derive(Debug)]
pub struct ScramClient {
    password: String,
    /// The GS2 header, and the channel binding data it binds to (if `p=`).
    gs2: &'static str,
    binding: Vec<u8>,
    client_first_bare: String,
    auth: String,
    server_key: [u8; 32],
}

impl ScramClient {
    /// An exchange for `password`, with `client_nonce` (random, printable,
    /// no commas).
    pub fn new(password: &str, client_nonce: &str) -> Self {
        ScramClient {
            password: password.to_string(),
            gs2: "n,,",
            binding: Vec::new(),
            client_first_bare: format!("n=,r={client_nonce}"),
            auth: String::new(),
            server_key: [0; 32],
        }
    }

    /// The same exchange naming `user` in its first message (`n=`) — for
    /// protocols that carry the user there (MongoDB's), not in a message
    /// of their own.  `,` and `=` in the name are escaped (RFC 5802).
    pub fn with_user(mut self, user: &str) -> Self {
        let name = user.replace('=', "=3D").replace(',', "=2C");
        self.client_first_bare = self
            .client_first_bare
            .replacen("n=,", &format!("n={name},"), 1);
        self
    }

    /// The same exchange over a TLS session whose `tls-server-end-point`
    /// value is `data`: bound to it if the server `offered` binding
    /// (SCRAM-SHA-256-PLUS), else saying it could have ("y") — so a server
    /// that can bind, reached through someone who stripped the offer,
    /// refuses.
    pub fn with_channel_binding(mut self, data: Vec<u8>, offered: bool) -> Self {
        if offered {
            self.gs2 = "p=tls-server-end-point,,";
            self.binding = data;
        } else {
            self.gs2 = "y,,";
        }
        self
    }

    /// The same exchange bound to the TLS 1.3 session itself, whose
    /// `tls-exporter` value is `data`: for a server that offers
    /// [`EXPORTER`].
    pub fn with_exporter(mut self, data: Vec<u8>) -> Self {
        self.gs2 = EXPORTER_GS2;
        self.binding = data;
        self
    }

    /// The same exchange with a server that did not offer [`EXPORTER`],
    /// saying that it would have been taken: one that did offer it refuses.
    pub fn without_exporter(mut self) -> Self {
        self.client_first_bare =
            self.client_first_bare
                .replacen(",r=", &format!(",r={COULD_EXPORT}"), 1);
        self
    }

    /// The first message.
    pub fn first(&self) -> String {
        format!("{}{}", self.gs2, self.client_first_bare)
    }

    /// The server's first message → the client's final one.
    pub fn respond(&mut self, server_first: &str) -> Result<String, ScramError> {
        let nonce = attr(server_first, 'r').ok_or(ScramError::Malformed)?;
        let own = attr(&self.client_first_bare, 'r').unwrap_or_default();
        if !nonce.starts_with(own) || nonce.len() == own.len() {
            return Err(ScramError::Malformed);
        }
        let salt = attr(server_first, 's')
            .and_then(base64_decode)
            .ok_or(ScramError::Malformed)?;
        let iterations: u32 = attr(server_first, 'i')
            .and_then(|i| i.parse().ok())
            .filter(|&i| i > 0 && i <= SCRAM_MAX_ITERATIONS)
            .ok_or(ScramError::Malformed)?;
        let salted = pbkdf2_sha256(self.password.as_bytes(), &salt, iterations);
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key = sha256(&client_key);
        self.server_key = hmac_sha256(&salted, b"Server Key");
        let mut c = self.gs2.as_bytes().to_vec();
        c.extend_from_slice(&self.binding);
        let without_proof = format!("c={},r={nonce}", base64_encode(&c));
        self.auth = format!("{},{server_first},{without_proof}", self.client_first_bare);
        let signature = hmac_sha256(&stored_key, self.auth.as_bytes());
        let proof: Vec<u8> = client_key
            .iter()
            .zip(signature)
            .map(|(a, b)| a ^ b)
            .collect();
        Ok(format!("{without_proof},p={}", base64_encode(&proof)))
    }

    /// Checks the server's final message: the server knew the verifier too.
    pub fn verify(&self, server_final: &str) -> Result<(), ScramError> {
        let v = attr(server_final, 'v')
            .and_then(base64_decode)
            .ok_or(ScramError::Malformed)?;
        let want = hmac_sha256(&self.server_key, self.auth.as_bytes());
        if constant_time_eq(&v, &want) {
            Ok(())
        } else {
            Err(ScramError::Rejected)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn sha2_family() {
        // FIPS 180-4's examples (NIST's "abc", the empty message, and a
        // message past one block).
        assert_eq!(
            hex(&sha224(b"abc")),
            "23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7"
        );
        assert_eq!(
            hex(&sha384(b"abc")),
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        );
        assert_eq!(
            hex(&sha512(b"abc")),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        assert_eq!(
            hex(&sha512(b"")),
            "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
        );
        assert_eq!(
            hex(&sha512(b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu")),
            "8e959b75dae313da8cf4f72814fc143f8f7779c6eb9f7fa17299aeadb6889018501d289e4900f7e4331b99dec4b5433ac7d329eeb6dd26545e96e55b874be909"
        );
        assert_eq!(
            hex(&sha224(b"")),
            "d14a028c2a3a2bc9476102bb288234c415a2b01f828ea62ac5b3e42f"
        );
    }

    #[test]
    fn digests() {
        // FIPS 180-4 and RFC 1321 test vectors.
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(hex(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(&md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        // RFC 6455 1.3's example key.
        assert_eq!(
            base64_encode(&sha1(
                b"dGhlIHNhbXBsZSBub25jZQ==258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
            )),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn hmac_and_pbkdf2() {
        // RFC 4231 test case 2; RFC 7914 §11's PBKDF2-HMAC-SHA-256 vector.
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hex(&pbkdf2_sha256(b"passwd", b"salt", 1))[..64],
            *"55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc"
        );
    }

    #[test]
    fn base64_round_trips() {
        for b in [&b""[..], b"f", b"fo", b"foo", b"foob", b"\0\xff"] {
            assert_eq!(base64_decode(&base64_encode(b)).unwrap(), b);
        }
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert!(base64_decode("Zm9").is_none());
    }

    #[test]
    fn scram_exchanges() {
        let v = ScramVerifier::new("pencil", b"salt-salt-salt!!", 4096);
        let run = |verifier: Option<ScramVerifier>, password: &str| {
            let mut server = ScramServer::new(verifier, b"fake", "SNONCE");
            let mut client = ScramClient::new(password, "CNONCE");
            let first = server.first(&client.first()).unwrap();
            let fin = client.respond(&first).unwrap();
            server.finish(&fin).map(|f| client.verify(&f))
        };
        assert_eq!(run(Some(v.clone()), "pencil"), Ok(Ok(())));
        assert_eq!(run(Some(v.clone()), "pen"), Err(ScramError::Rejected));
        assert_eq!(run(None, "pencil"), Err(ScramError::Rejected));
        // A server that does not know the verifier cannot sign.
        let mut client = ScramClient::new("pencil", "CNONCE");
        let mut server = ScramServer::new(Some(v), b"", "S");
        client
            .respond(&server.first(&client.first()).unwrap())
            .unwrap();
        assert_eq!(client.verify("v=AAAA"), Err(ScramError::Rejected));
    }

    /// A client that could bind to the channel but thinks the server
    /// cannot ("y,,", as libpq over TLS) is accepted, its c= checked.
    #[test]
    fn scram_takes_a_y_header() {
        let salt = [7u8; 16];
        let v = ScramVerifier::new("pw", &salt, 4096);
        let run = |binding: &str| {
            let mut server = ScramServer::new(Some(v.clone()), &[0; 16], "srv");
            let first = server.first("y,,n=,r=cli").unwrap();
            let nonce = attr(&first, 'r').unwrap().to_string();
            let salted = pbkdf2_sha256(b"pw", &salt, 4096);
            let client_key = hmac_sha256(&salted, b"Client Key");
            let without = format!("c={binding},r={nonce}");
            let auth = format!("n=,r=cli,{first},{without}");
            let sig = hmac_sha256(&sha256(&client_key), auth.as_bytes());
            let proof: Vec<u8> = client_key.iter().zip(sig).map(|(a, b)| a ^ b).collect();
            server.finish(&format!("{without},p={}", base64_encode(&proof)))
        };
        assert!(run("eSws").is_ok());
        assert_eq!(run("biws"), Err(ScramError::Malformed));
        let mut server = ScramServer::new(Some(v.clone()), &[0; 16], "srv");
        assert_eq!(
            server.first("p=tls-server-end-point,,n=,r=x"),
            Err(ScramError::Malformed)
        );
    }

    /// SCRAM-SHA-256-PLUS: a proof bound to the channel's data passes, one
    /// bound to other data (another TLS session) fails, and "y" — a
    /// client that thinks the server cannot bind — is refused when it can.
    #[test]
    fn scram_binds_to_the_channel() {
        let salt = [9u8; 16];
        let v = ScramVerifier::new("pw", &salt, 4096);
        let channel = vec![0xAB; 32];
        let run = |client_channel: &[u8]| {
            let mut server = ScramServer::new(Some(v.clone()), &[0; 16], "srv")
                .with_channel_binding(channel.clone());
            let header = "p=tls-server-end-point,,";
            let first = server.first(&format!("{header}n=,r=cli")).unwrap();
            assert!(server.channel_bound());
            let nonce = attr(&first, 'r').unwrap().to_string();
            let salted = pbkdf2_sha256(b"pw", &salt, 4096);
            let client_key = hmac_sha256(&salted, b"Client Key");
            let mut c = header.as_bytes().to_vec();
            c.extend_from_slice(client_channel);
            let without = format!("c={},r={nonce}", base64_encode(&c));
            let auth = format!("n=,r=cli,{first},{without}");
            let sig = hmac_sha256(&sha256(&client_key), auth.as_bytes());
            let proof: Vec<u8> = client_key.iter().zip(sig).map(|(a, b)| a ^ b).collect();
            server.finish(&format!("{without},p={}", base64_encode(&proof)))
        };
        assert!(run(&channel).is_ok());
        assert_eq!(run(&[0xCD; 32]), Err(ScramError::Malformed));
        let mut server =
            ScramServer::new(Some(v.clone()), &[0; 16], "srv").with_channel_binding(channel);
        assert_eq!(server.first("y,,n=,r=cli"), Err(ScramError::Rejected));
        let mut server = ScramServer::new(Some(v), &[0; 16], "srv").with_channel_binding(vec![1]);
        assert!(server.first("n,,n=,r=cli").is_ok() && !server.channel_bound());
    }

    /// A server asking for more iterations than a client will do is
    /// refused at once (the fuzzer's timeout: `i=4094096…`).
    #[test]
    fn scram_client_refuses_too_many_iterations() {
        let mut c = ScramClient::new("pw", "cli");
        let first = |i: u64| format!("r=cliserver,s={},i={i}", base64_encode(b"salt"));
        let t = std::time::Instant::now();
        for i in [
            0,
            u64::from(SCRAM_MAX_ITERATIONS) + 1,
            4_094_096_255,
            u64::from(u32::MAX),
        ] {
            assert_eq!(c.respond(&first(i)), Err(ScramError::Malformed), "i={i}");
        }
        assert!(t.elapsed() < std::time::Duration::from_millis(100));
        assert!(c.respond(&first(4096)).is_ok());
    }

    /// The client's side of channel binding against the server's.
    #[test]
    fn scram_client_binds() {
        let v = ScramVerifier::new("pw", &[3; 16], 4096);
        let run = |server_data: Option<Vec<u8>>, client_data: Vec<u8>, offered: bool| {
            let mut server = ScramServer::new(Some(v.clone()), &[0; 16], "srv");
            if let Some(d) = server_data {
                server = server.with_channel_binding(d);
            }
            let mut client =
                ScramClient::new("pw", "cli").with_channel_binding(client_data, offered);
            let first = server.first(&client.first())?;
            let last = client.respond(&first)?;
            client.verify(&server.finish(&last)?)
        };
        assert_eq!(run(Some(vec![1; 32]), vec![1; 32], true), Ok(()));
        // Another session's data: a relayed proof.
        assert_eq!(
            run(Some(vec![1; 32]), vec![2; 32], true),
            Err(ScramError::Malformed)
        );
        // The offer stripped on the way.
        assert_eq!(
            run(Some(vec![1; 32]), vec![1; 32], false),
            Err(ScramError::Rejected)
        );
        // A server that cannot bind takes "y".
        assert_eq!(run(None, vec![1; 32], false), Ok(()));
    }

    #[test]
    fn scram_verifiers() {
        // RFC 7677's example: user "user", password "pencil", salt
        // W22ZaJ0SNY7soEsUEjb6gQ==, 4096 iterations.
        let salt = base64_decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let v = ScramVerifier::new("pencil", &salt, 4096);
        let salted = pbkdf2_sha256(b"pencil", &salt, 4096);
        // Its ServerSignature in the RFC follows from ServerKey; check the
        // derivation by the client proof the RFC gives.
        let client_key = hmac_sha256(&salted, b"Client Key");
        let auth = "n=user,r=rOprNGfwEbeRWgbNEkqO,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096,c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        let signature = hmac_sha256(&v.stored_key, auth.as_bytes());
        let proof: Vec<u8> = client_key
            .iter()
            .zip(signature)
            .map(|(a, b)| a ^ b)
            .collect();
        assert_eq!(
            base64_encode(&proof),
            "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );
        let server_signature = hmac_sha256(&v.server_key, auth.as_bytes());
        assert_eq!(
            base64_encode(&server_signature),
            "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        );
        assert!(v.matches("pencil") && !v.matches("pencil2"));
        assert_eq!(ScramVerifier::parse(&v.to_text()), Some(v));
    }

    #[test]
    fn a_match_is_known_again_and_only_it() {
        let v = ScramVerifier::new("known", b"salt of a test", 64);
        assert!(v.matches("known"));
        // Known now: again a match, another password still none (and
        // none twice: a refusal is not kept).
        assert!(v.matches("known") && !v.matches("known!") && !v.matches(""));
        assert!(!v.matches("known!"));
        // The same password for another verifier (another salt, or the
        // password changed) is derived anew.
        let w = ScramVerifier::new("other", b"salt of a test", 64);
        assert!(!w.matches("known") && w.matches("other"));
        // A verifier with the known one's StoredKey but another ServerKey
        // does not take its match.
        let forged = ScramVerifier {
            server_key: w.server_key,
            ..v.clone()
        };
        assert!(!forged.matches("known"));
        // Nor one with its ServerKey and another StoredKey.
        let forged = ScramVerifier {
            stored_key: w.stored_key,
            ..v.clone()
        };
        assert!(!forged.matches("known"));
        // Bounded: many matches later the first is derived anew, and
        // still a match.
        for i in 0..MATCHED_MAX + 1 {
            let p = format!("p{i}");
            assert!(ScramVerifier::new(&p, b"s", 1).matches(&p));
        }
        let len = MATCHED.lock().unwrap().len();
        assert!(len <= MATCHED_MAX, "{len}");
        assert!(v.matches("known"));
    }

    /// A login bound by `tls-exporter` holds on its own session alone, and
    /// only where it was offered.
    #[test]
    fn a_proof_is_worth_one_session() {
        let v = ScramVerifier::new("pw", &[7; 16], 4096);
        let run = |offered: Option<u8>, client: u8| {
            let mut server = ScramServer::new(Some(v.clone()), &[0; 16], "srv")
                .with_channel_binding(vec![9; 32]);
            if let Some(d) = offered {
                server = server.with_exporter(vec![d; 32]);
            }
            let mut client = ScramClient::new("pw", "cli").with_exporter(vec![client; 32]);
            let first = server.first(&client.first())?;
            let done = server.finish(&client.respond(&first)?)?;
            assert!(server.channel_bound());
            client.verify(&done)
        };
        assert_eq!(run(Some(1), 1), Ok(()));
        // Another session's, and one never offered.
        assert_eq!(run(Some(1), 2), Err(ScramError::Malformed));
        assert_eq!(run(None, 1), Err(ScramError::Malformed));
        // The offer taken out between them: the server sees it was.
        let mut server = ScramServer::new(Some(v.clone()), &[0; 16], "srv")
            .with_channel_binding(vec![9; 32])
            .with_exporter(vec![1; 32]);
        let mut client = ScramClient::new("pw", "cli")
            .with_channel_binding(vec![9; 32], true)
            .without_exporter();
        assert_eq!(server.first(&client.first()), Err(ScramError::Rejected));
        // (One that never offered goes on.)
        let mut server =
            ScramServer::new(Some(v.clone()), &[0; 16], "srv").with_channel_binding(vec![9; 32]);
        let first = server.first(&client.first()).unwrap();
        let done = server.finish(&client.respond(&first).unwrap()).unwrap();
        assert_eq!(client.verify(&done), Ok(()));
        // The certificate's value does not pass for the session's.
        assert_eq!(run(Some(1), 9), Err(ScramError::Malformed));
    }
}
