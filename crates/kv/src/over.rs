// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Writes held over a transaction that is being read (PLAN.md §M30 A8): a
//! routine called while a statement runs reads and writes [`Over`] the
//! statement's transaction.  It sees what it wrote, and so does the next
//! routine; the statement goes on reading what it began with.  Once that
//! is read, the [`Changes`] go to the transaction itself
//! ([`Changes::apply`]).

use std::collections::BTreeMap;
use std::ops::Bound;
use std::time::Duration;

use crate::{Error, Fill, KvChunks, KvIter, KvRead, KvTxn, Result, Timestamp, chunks_of};

/// What a changed key costs beside its bytes.
const EACH: usize = 96;

struct Append {
    head: Vec<u8>,
    entries: Vec<u8>,
    value: Vec<u8>,
    fill: Fill,
}

/// A key and what the changes said of it before (`None`: nothing).
type Undo = (Vec<u8>, Option<Option<Vec<u8>>>);

/// Ranges of keys, `[start, end)`.
type Watched = &'static [(&'static [u8], &'static [u8])];

/// Writes not yet in their transaction.
#[derive(Default)]
pub struct Changes {
    keys: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    appends: Vec<Append>,
    bytes: usize,
    /// The most `bytes` may be (0: any).
    most: usize,
    /// The keys whose change [`KvTxn::watched_as_at`] tells: whether one
    /// was.
    watched: Watched,
    touched: bool,
    /// What was there before each change since the first savepoint, and
    /// where each savepoint is in it and in the appends.
    undo: Vec<Undo>,
    marks: Vec<(usize, usize)>,
}

impl Changes {
    /// None yet, of at most `most` bytes; a change of a key in `watched`
    /// is one a cache of what is there must not outlive.
    pub fn new(most: usize, watched: Watched) -> Self {
        Self {
            most,
            watched,
            ..Self::default()
        }
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.appends.is_empty()
    }

    /// How many keys changed.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// The keys that changed, in order.
    pub fn keys(&self) -> impl Iterator<Item = &[u8]> {
        self.keys.keys().map(Vec::as_slice)
    }

    /// Writes them to `txn`.
    pub fn apply(self, txn: &mut dyn KvTxn) -> Result<()> {
        for (k, v) in self.keys {
            match v {
                Some(v) => txn.put(&k, &v)?,
                None => txn.delete(&k)?,
            }
        }
        for a in self.appends {
            txn.append(&a.head, &a.entries, &a.value, a.fill)?;
        }
        Ok(())
    }

    fn set(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        let size = |v: &Option<Vec<u8>>| v.as_ref().map_or(0, Vec::len);
        let new = value.map(<[u8]>::to_vec);
        self.bytes += size(&new);
        self.touched |= self.watched.iter().any(|(a, b)| *a <= key && key < *b);
        let before = match self.keys.get_mut(key) {
            Some(v) => {
                self.bytes -= size(v);
                Some(std::mem::replace(v, new))
            }
            None => {
                self.bytes += key.len() + EACH;
                self.keys.insert(key.to_vec(), new);
                None
            }
        };
        if !self.marks.is_empty() {
            self.undo.push((key.to_vec(), before));
        }
        if self.most > 0 && self.bytes > self.most {
            return Err(Error::Storage(
                format!(
                    "a statement's routines wrote more than {} MB",
                    self.most >> 20
                )
                .into(),
            ));
        }
        Ok(())
    }

    fn back_to(&mut self, (undo, appends): (usize, usize)) {
        for (key, before) in self.undo.drain(undo..).rev() {
            let size = |v: Option<&Option<Vec<u8>>>| {
                v.map_or(0, |v| key.len() + EACH + v.as_ref().map_or(0, Vec::len))
            };
            self.bytes += size(before.as_ref());
            self.bytes -= size(self.keys.get(&key));
            match before {
                Some(v) => self.keys.insert(key, v),
                None => self.keys.remove(&key),
            };
        }
        self.appends.truncate(appends);
    }

    fn range(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> std::collections::btree_map::Range<'_, Vec<u8>, Option<Vec<u8>>> {
        // (An empty range is one `BTreeMap::range` may panic on.)
        let empty = match (start, end) {
            (Bound::Included(a), Bound::Included(b)) => a > b,
            (Bound::Unbounded, _) | (_, Bound::Unbounded) => false,
            (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
                a >= b
            }
        };
        let nothing = (Bound::Included(&b""[..]), Bound::Excluded(&b""[..]));
        self.keys
            .range::<[u8], _>(if empty { nothing } else { (start, end) })
    }

    fn none_in(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> bool {
        self.keys.is_empty() || self.range(start, end).next().is_none()
    }
}

/// A transaction with [`Changes`] over it.
pub struct Over<'a> {
    base: &'a (dyn KvTxn + Sync),
    changes: Changes,
}

impl<'a> Over<'a> {
    /// `base` as `changes` change it.
    pub fn new(base: &'a (dyn KvTxn + Sync), changes: Changes) -> Self {
        Self { base, changes }
    }

    /// The changes, with those made since.
    pub fn into_changes(self) -> Changes {
        self.changes
    }

    fn merged<'b>(
        &'b self,
        entries: KvIter<'b>,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> KvIter<'b> {
        Box::new(Merged {
            under: entries.peekable(),
            over: self.changes.range(start, end).peekable(),
        })
    }
}

/// A scan and the changes in its range, in one order.
struct Merged<'a> {
    under: std::iter::Peekable<KvIter<'a>>,
    over: std::iter::Peekable<std::collections::btree_map::Range<'a, Vec<u8>, Option<Vec<u8>>>>,
}

impl Iterator for Merged<'_> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let ours = match (self.under.peek(), self.over.peek()) {
                (Some(Ok((k, _))), Some((o, _))) => match (*o).cmp(k) {
                    std::cmp::Ordering::Greater => false,
                    std::cmp::Ordering::Less => true,
                    std::cmp::Ordering::Equal => {
                        self.under.next();
                        true
                    }
                },
                (None, Some(_)) => true,
                _ => false,
            };
            if !ours {
                return self.under.next();
            }
            // (A key deleted: the next.)
            if let Some((k, Some(v))) = self.over.next() {
                return Some(Ok((k.clone(), v.clone())));
            }
        }
    }
}

impl KvTxn for Over<'_> {
    fn read_ts(&self) -> Timestamp {
        self.base.read_ts()
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.changes.keys.get(key) {
            Some(v) => Ok(v.clone()),
            None => self.base.get(key),
        }
    }

    fn get_many(&self, keys: &[&[u8]], out: &mut Vec<Option<Vec<u8>>>) -> Result<()> {
        self.base.get_many(keys, out)?;
        if !self.changes.keys.is_empty() {
            for (k, v) in keys.iter().zip(out) {
                if let Some(ours) = self.changes.keys.get(*k) {
                    v.clone_from(ours);
                }
            }
        }
        Ok(())
    }

    fn scan<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let under = self.base.scan(start, end)?;
        if self.changes.none_in(start, end) {
            return Ok(under);
        }
        Ok(self.merged(under, start, end))
    }

    fn scan_rev<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Option<KvIter<'a>>> {
        if self.changes.none_in(start, end) {
            return self.base.scan_rev(start, end);
        }
        Ok(None)
    }

    fn scan_few(
        &self,
        start: &[u8],
        end: &[u8],
        max: usize,
        out: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<bool> {
        if (self.changes).none_in(Bound::Included(start), Bound::Excluded(end)) {
            return self.base.scan_few(start, end, max, out);
        }
        out.clear();
        Ok(false)
    }

    fn scan_many(
        &self,
        spans: &[(&[u8], &[u8])],
        out: &mut Vec<Vec<(Vec<u8>, Vec<u8>)>>,
    ) -> Result<()> {
        self.base.scan_many(spans, out)?;
        for ((a, b), rows) in spans.iter().zip(out) {
            let (a, b) = (Bound::Included(*a), Bound::Excluded(*b));
            if !self.changes.none_in(a, b) {
                let under = std::mem::take(rows).into_iter().map(Ok);
                *rows = self.merged(Box::new(under), a, b).collect::<Result<_>>()?;
            }
        }
        Ok(())
    }

    // (What the transaction reads is its premise, changed here or not.)
    fn get_validated(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let under = self.base.get_validated(key)?;
        Ok(match self.changes.keys.get(key) {
            Some(v) => v.clone(),
            None => under,
        })
    }

    fn premise(&self, key: &[u8]) -> Result<bool> {
        self.base.premise(key)
    }

    fn tells_changes(&self) -> bool {
        self.base.tells_changes()
    }

    fn scan_validated<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let under = self.base.scan_validated(start, end)?;
        if self.changes.none_in(start, end) {
            return Ok(under);
        }
        Ok(self.merged(under, start, end))
    }

    fn validate_range(&self, start: &[u8], end: &[u8]) -> Result<()> {
        self.base.validate_range(start, end)
    }

    fn scan_chunks<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>> {
        if self.changes.none_in(start, end) {
            return self.base.scan_chunks(start, end);
        }
        Ok(chunks_of(self.scan(start, end)?))
    }

    fn scan_chunks_validated<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>> {
        if self.changes.none_in(start, end) {
            return self.base.scan_chunks_validated(start, end);
        }
        Ok(chunks_of(self.scan_validated(start, end)?))
    }

    fn shared(&self) -> Option<&dyn KvRead> {
        match self.changes.keys.is_empty() {
            true => self.base.shared(),
            false => None,
        }
    }

    fn sync(&self) -> Option<&(dyn KvTxn + Sync)> {
        Some(self)
    }

    fn instance(&self) -> u64 {
        self.base.instance()
    }

    fn sql_objects(&self) -> Result<()> {
        self.base.sql_objects()
    }

    fn first(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        if self.changes.none_in(start, end) {
            return self.base.first(start, end);
        }
        self.scan(start, end)?.next().transpose()
    }

    fn split_points(&self, start: &[u8], end: Option<&[u8]>, parts: usize) -> Result<Vec<Vec<u8>>> {
        self.base.split_points(start, end, parts)
    }

    fn split_points_fine(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        parts: usize,
    ) -> Result<Vec<Vec<u8>>> {
        self.base.split_points_fine(start, end, parts)
    }

    fn approx_bytes(&self, start: &[u8], end: Option<&[u8]>) -> Result<Option<u64>> {
        self.base.approx_bytes(start, end)
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.changes.set(key, Some(value))
    }

    fn delete(&mut self, key: &[u8]) -> Result<()> {
        self.changes.set(key, None)
    }

    fn append(&mut self, head: &[u8], entries: &[u8], value: &[u8], fill: Fill) -> Result<()> {
        self.changes.appends.push(Append {
            head: head.to_vec(),
            entries: entries.to_vec(),
            value: value.to_vec(),
            fill,
        });
        Ok(())
    }

    fn wait_commit(&self, ts: u64, timeout: Duration) -> Result<bool> {
        self.base.wait_commit(ts, timeout)
    }

    fn wait_appended(&self, head: &[u8], after: u64, timeout: Duration) -> Result<u64> {
        self.base.wait_appended(head, after, timeout)
    }

    fn engine_of(&self, start: &[u8], end: &[u8]) -> Result<Option<String>> {
        self.base.engine_of(start, end)
    }

    fn reads_snapshot(&self) -> bool {
        self.changes.keys.is_empty() && self.base.reads_snapshot()
    }

    fn wrote_nothing(&self) -> bool {
        self.changes.is_empty() && self.base.wrote_nothing()
    }

    fn takes_fragments(&self) -> bool {
        self.base.takes_fragments()
    }

    fn scan_chunks_where<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        validated: bool,
        fragment: &[u8],
    ) -> Result<Option<Box<dyn KvChunks + 'a>>> {
        match self.changes.none_in(start, end) {
            true => (self.base).scan_chunks_where(start, end, validated, fragment),
            false => Ok(None),
        }
    }

    fn scan_aggregated<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        fragment: &[u8],
    ) -> Result<Option<KvIter<'a>>> {
        match self.changes.none_in(start, end) {
            true => self.base.scan_aggregated(start, end, fragment),
            false => Ok(None),
        }
    }

    fn watched_as_at(&self, at: Timestamp) -> bool {
        !self.changes.touched && self.base.watched_as_at(at)
    }

    fn commit(self: Box<Self>) -> Result<Timestamp> {
        Err(Error::ReadOnly)
    }

    fn rollback(self: Box<Self>) {}

    fn savepoint(&mut self) -> Result<()> {
        let c = &mut self.changes;
        c.marks.push((c.undo.len(), c.appends.len()));
        Ok(())
    }

    fn release_savepoint(&mut self) {
        self.changes.marks.pop();
        if self.changes.marks.is_empty() {
            self.changes.undo = Vec::new();
        }
    }

    fn rollback_to_savepoint(&mut self) -> Result<()> {
        // (The savepoint stays, as the transaction's own does.)
        let mark = self.changes.marks.last().copied();
        let mark = mark.ok_or_else(|| Error::Storage("no savepoint".into()))?;
        self.changes.back_to(mark);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{Database, Kv, Options, TxnOptions};

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    type Rows = Vec<(Vec<u8>, Vec<u8>)>;

    fn all(i: KvIter<'_>) -> Rows {
        i.collect::<Result<_>>().unwrap()
    }

    fn chunks(mut c: Box<dyn KvChunks + '_>) -> Rows {
        let (mut out, mut chunk) = (Rows::new(), crate::Chunk::default());
        while c.next_chunk(&mut chunk).unwrap() {
            out.extend((0..chunk.len()).map(|i| (chunk.key(i).to_vec(), chunk.value(i).to_vec())));
        }
        out
    }

    /// Random writes, savepoints and reads over a transaction, held
    /// against a map: every way to read gives what the map holds, the
    /// transaction under it stays as it was until they are applied.
    #[test]
    fn as_a_map() {
        for seed in 1..=60u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let key = |n: usize| format!("k{n:02}").into_bytes();
            let kv = Database::open_in_memory(Options::in_memory()).unwrap();
            let mut txn = kv.begin(TxnOptions::default()).unwrap();
            let mut map: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
            for _ in 0..rng.below(30) {
                let (k, v) = (key(rng.below(40)), vec![0; rng.below(4)]);
                txn.put(&k, &v).unwrap();
                map.insert(k, v);
            }
            let under = map.clone();
            let mut over = Over::new(txn.sync().unwrap(), Changes::new(0, &[(b"k00", b"k05")]));
            let mut saved: Vec<BTreeMap<Vec<u8>, Vec<u8>>> = Vec::new();
            for step in 0..120u8 {
                let k = key(rng.below(40));
                match rng.below(9) {
                    0..=2 => {
                        let v = vec![step; rng.below(4)];
                        over.put(&k, &v).unwrap();
                        map.insert(k, v);
                    }
                    3 | 4 => {
                        over.delete(&k).unwrap();
                        map.remove(&k);
                    }
                    5 => {
                        over.savepoint().unwrap();
                        saved.push(map.clone());
                    }
                    6 if !saved.is_empty() => {
                        over.rollback_to_savepoint().unwrap();
                        map.clone_from(saved.last().unwrap());
                    }
                    7 if !saved.is_empty() => {
                        over.release_savepoint();
                        saved.pop();
                    }
                    _ => {}
                }
                let k = key(rng.below(40));
                assert_eq!(over.get(&k).unwrap(), map.get(&k).cloned());
                let (a, b) = (rng.below(41), rng.below(41));
                let (a, b) = (key(a.min(b)), key(a.max(b)));
                let ends = [
                    (Bound::Included(&a[..]), Bound::Excluded(&b[..])),
                    (Bound::Excluded(&a[..]), Bound::Included(&b[..])),
                    (Bound::Included(&b[..]), Bound::Included(&b[..])),
                    (Bound::Unbounded, Bound::Included(&b[..])),
                    (Bound::Included(&a[..]), Bound::Unbounded),
                ];
                for (start, end) in ends {
                    if matches!((start, end), (Bound::Excluded(x), Bound::Included(y)) if x == y) {
                        continue;
                    }
                    let want: Rows = (map.range::<[u8], _>((start, end)))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    assert_eq!(all(over.scan(start, end).unwrap()), want, "seed {seed}");
                    assert_eq!(all(over.scan_validated(start, end).unwrap()), want);
                    assert_eq!(chunks(over.scan_chunks(start, end).unwrap()), want);
                    assert_eq!(over.first(start, end).unwrap(), want.first().cloned());
                    if let Some(r) = over.scan_rev(start, end).unwrap() {
                        assert!(all(r).into_iter().eq(want.iter().rev().cloned()));
                    }
                }
                let mut many = Vec::new();
                over.scan_many(&[(&a, &b)], &mut many).unwrap();
                assert_eq!(many, [all(over.scan(ends[0].0, ends[0].1).unwrap())]);
                let mut got = Vec::new();
                over.get_many(&[&a, &b], &mut got).unwrap();
                assert_eq!(got, [map.get(&a).cloned(), map.get(&b).cloned()]);
            }
            let changes = over.into_changes();
            let bytes: usize = (changes.keys.iter())
                .map(|(k, v)| k.len() + EACH + v.as_ref().map_or(0, Vec::len))
                .sum();
            assert_eq!(changes.bytes, bytes, "seed {seed}");
            let whole = |t: &dyn KvTxn| all(t.scan(Bound::Unbounded, Bound::Unbounded).unwrap());
            assert!(whole(&*txn).into_iter().eq(under));
            changes.apply(txn.as_mut()).unwrap();
            assert!(whole(&*txn).into_iter().eq(map));
        }
    }

    #[test]
    fn no_more_than_it_may() {
        let kv = Database::open_in_memory(Options::in_memory()).unwrap();
        let txn = kv.begin(TxnOptions::default()).unwrap();
        let mut over = Over::new(txn.sync().unwrap(), Changes::new(1000, &[]));
        over.put(b"a", &[0; 500]).unwrap();
        over.put(b"a", &[0; 600]).unwrap();
        assert!(over.put(b"b", &[0; 500]).is_err());
    }
}
