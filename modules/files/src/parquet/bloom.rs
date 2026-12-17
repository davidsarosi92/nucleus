// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Parquet's split-block Bloom filters (`BloomFilter.md`, after Putze,
//! Sanders and Singler's cache-efficient blocked Bloom filters): 256-bit
//! blocks of eight 32-bit words; a value's XXH64 (seed 0) over its PLAIN
//! encoding picks a block by its high 32 bits and one bit in each word by
//! its low 32 bits times the eight salts.

const SALT: [u32; 8] = [
    0x47b6_137b,
    0x4497_4d91,
    0x8824_ad5b,
    0xa2b7_289d,
    0x7054_95c7,
    0x2df1_424b,
    0x9efc_4947,
    0x5c6b_fb31,
];

/// A filter's bitset.
#[derive(Clone, Debug)]
pub struct BloomFilter {
    words: Vec<u32>,
}

impl BloomFilter {
    /// A filter of a bitset (a multiple of 32 bytes, little-endian words).
    pub fn new(bitset: &[u8]) -> Option<BloomFilter> {
        if bitset.is_empty() || !bitset.len().is_multiple_of(32) {
            return None;
        }
        let words = bitset
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        Some(BloomFilter { words })
    }

    /// Whether the hash may have been inserted (`false`: certainly not).
    pub fn check_hash(&self, h: u64) -> bool {
        let blocks = (self.words.len() / 8) as u64;
        let i = (((h >> 32) * blocks) >> 32) as usize;
        let x = h as u32;
        let block = &self.words[i * 8..i * 8 + 8];
        SALT.iter().zip(block).all(|(&s, &w)| {
            let bit = x.wrapping_mul(s) >> 27;
            w & (1 << bit) != 0
        })
    }

    /// Whether `plain` (a value's PLAIN encoding, a byte array's without
    /// its length) may be in the set.
    pub fn check(&self, plain: &[u8]) -> bool {
        self.check_hash(crate::hash::xxh64(plain, 0))
    }

    /// Inserts a hash (tests build filters with it).
    #[cfg(test)]
    pub(crate) fn insert_hash(&mut self, h: u64) {
        let blocks = (self.words.len() / 8) as u64;
        let i = (((h >> 32) * blocks) >> 32) as usize;
        let x = h as u32;
        for (k, &s) in SALT.iter().enumerate() {
            self.words[i * 8 + k] |= 1 << (x.wrapping_mul(s) >> 27);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserted_values_are_found() {
        let mut f = BloomFilter::new(&[0u8; 32 * 16]).unwrap();
        for v in 0..200u32 {
            f.insert_hash(crate::hash::xxh64(&v.to_le_bytes(), 0));
        }
        for v in 0..200u32 {
            assert!(f.check(&v.to_le_bytes()));
        }
        let misses = (1000..2000u32)
            .filter(|v| f.check(&v.to_le_bytes()))
            .count();
        assert!(misses < 300, "{misses}");
        assert!(BloomFilter::new(&[0u8; 31]).is_none());
    }
}
