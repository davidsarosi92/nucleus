// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A range's descriptor and where it is kept (PLAN.md §M18, D26).
//!
//! Descriptors are keys of the database itself (principle 8), each keyed
//! by its range's *end* key — CockroachDB's meta2 records and Bigtable's
//! METADATA rows are so — so the first record after a key names the range
//! holding it, and a branch made of a database has its ranges.

/// The reserved keys of ranges: `00 26`.
pub const PREFIX: &[u8] = &[0x00, 0x26];
/// The next range id (`u64`, big-endian).
pub const NEXT_ID_KEY: &[u8] = &[0x00, 0x26, 0x00];
/// The second level of the index: a record a range, keyed by its end key
/// (`01 <end>`, or `02` for the range without an end).  `00 26 01` is
/// kept for a first level, once this one is cut into ranges of its own.
pub const META: &[u8] = &[0x00, 0x26, 0x02];

/// A range: the keys from `start` (included) to `end` (excluded; `None`:
/// every key after `start`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Descriptor {
    /// Its id: kept by the left side of a split and of a merge.
    pub id: u64,
    /// Its first key.
    pub start: Vec<u8>,
    /// The key after its last (`None`: none).
    pub end: Option<Vec<u8>>,
    /// Raised by each split and merge (TiKV's epoch `version`): a request
    /// cut for another generation is refused.
    pub generation: u64,
    /// Its start was set by hand (`SPLIT AT`): no merge takes it away
    /// unless forced.
    pub sticky: bool,
    /// Its start is a boundary no merge takes away (a route's: one engine
    /// a range).
    pub forced: bool,
}

/// The descriptor format's version.
const VERSION: u8 = 1;

impl Descriptor {
    /// The range of every key: a database's first.
    pub fn whole(id: u64, generation: u64) -> Self {
        Self {
            id,
            start: Vec::new(),
            end: None,
            generation,
            sticky: false,
            forced: false,
        }
    }

    /// Whether `key` is in it.
    pub fn contains(&self, key: &[u8]) -> bool {
        key >= self.start.as_slice() && self.end.as_deref().is_none_or(|e| key < e)
    }

    /// Its record's place among the others: its end key as ordered
    /// (`01 <end>`, `02` for none).
    pub fn order(&self) -> Vec<u8> {
        end_order(self.end.as_deref())
    }

    /// Its record's key.
    pub fn meta_key(&self) -> Vec<u8> {
        let mut k = META.to_vec();
        k.extend_from_slice(&self.order());
        k
    }

    /// Its record: version, id, generation, flags (1 sticky, 2 forced),
    /// start, end.
    pub fn encode(&self) -> Vec<u8> {
        let mut v = vec![VERSION];
        v.extend_from_slice(&self.id.to_be_bytes());
        v.extend_from_slice(&self.generation.to_be_bytes());
        v.push(u8::from(self.sticky) | u8::from(self.forced) << 1);
        put_bytes(&mut v, &self.start);
        match &self.end {
            None => v.push(0),
            Some(e) => {
                v.push(1);
                put_bytes(&mut v, e);
            }
        }
        v
    }

    /// The descriptor a record holds.
    pub fn decode(v: &[u8]) -> Result<Self, String> {
        let bad = || "a range's descriptor is unreadable".to_string();
        let mut r = v;
        if take(&mut r, 1).ok_or_else(bad)?[0] != VERSION {
            return Err(bad());
        }
        let u64_of = |r: &mut &[u8]| -> Option<u64> {
            Some(u64::from_be_bytes(take(r, 8)?.try_into().ok()?))
        };
        let id = u64_of(&mut r).ok_or_else(bad)?;
        let generation = u64_of(&mut r).ok_or_else(bad)?;
        let flags = take(&mut r, 1).ok_or_else(bad)?[0];
        if flags > 3 {
            return Err(bad());
        }
        let (sticky, forced) = (flags & 1 != 0, flags & 2 != 0);
        let start = take_bytes(&mut r).ok_or_else(bad)?;
        let end = match take(&mut r, 1).ok_or_else(bad)?[0] {
            0 => None,
            1 => Some(take_bytes(&mut r).ok_or_else(bad)?),
            _ => return Err(bad()),
        };
        if !r.is_empty() {
            return Err(bad());
        }
        Ok(Self {
            id,
            start,
            end,
            generation,
            sticky,
            forced,
        })
    }
}

/// An end key as the records are ordered: `01 <end>`, `02` for none —
/// so the first record ordered after `01 <key>` is the range holding
/// `key`.
pub fn end_order(end: Option<&[u8]>) -> Vec<u8> {
    match end {
        Some(e) => {
            let mut o = Vec::with_capacity(e.len() + 1);
            o.push(1);
            o.extend_from_slice(e);
            o
        }
        None => vec![2],
    }
}

/// Where the range holding `key` is found: its record is the first
/// ordered after this.
pub fn key_order(key: &[u8]) -> Vec<u8> {
    end_order(Some(key))
}

fn put_bytes(v: &mut Vec<u8>, b: &[u8]) {
    v.extend_from_slice(&u32::try_from(b.len()).unwrap_or(u32::MAX).to_be_bytes());
    v.extend_from_slice(b);
}

fn take<'a>(r: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if r.len() < n {
        return None;
    }
    let (a, b) = r.split_at(n);
    *r = b;
    Some(a)
}

fn take_bytes(r: &mut &[u8]) -> Option<Vec<u8>> {
    let n = u32::from_be_bytes(take(r, 4)?.try_into().ok()?) as usize;
    Some(take(r, n)?.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_descriptor_round_trips() {
        for d in [
            Descriptor::whole(1, 1),
            Descriptor {
                id: 7,
                start: b"a".to_vec(),
                end: Some(b"m\x00".to_vec()),
                generation: 9,
                sticky: true,
                forced: false,
            },
            Descriptor {
                id: 8,
                start: b"b".to_vec(),
                end: None,
                generation: 2,
                sticky: false,
                forced: true,
            },
        ] {
            let v = d.encode();
            assert_eq!(Descriptor::decode(&v).unwrap(), d);
            assert!(Descriptor::decode(&v[..v.len() - 1]).is_err());
            let mut longer = v.clone();
            longer.push(0);
            assert!(Descriptor::decode(&longer).is_err());
        }
    }

    #[test]
    fn records_are_found_by_the_key_after() {
        // [, b) [b, m) [m, ): the first record ordered after a key's
        // holds it.
        let ends = [
            end_order(Some(b"b")),
            end_order(Some(b"m")),
            end_order(None),
        ];
        let find = |k: &[u8]| {
            ends.iter()
                .position(|e| e.as_slice() > key_order(k).as_slice())
        };
        assert_eq!(find(b""), Some(0));
        assert_eq!(find(b"a\xff"), Some(0));
        assert_eq!(find(b"b"), Some(1));
        assert_eq!(find(b"lzz"), Some(1));
        assert_eq!(find(b"m"), Some(2));
        assert_eq!(find(b"\xff\xff\xff"), Some(2));
    }
}
