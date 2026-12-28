// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The LSM tree (PLAN.md §M14.28 L2): an engine behind the store for
//! tables written far more than they are read per key.
//!
//! Writes go to a **memtable** (a sorted map in memory: puts, point
//! tombstones, and range tombstones for `DROP` / `TRUNCATE` / a covering
//! write); the store's WAL is its log, so it has none of its own.  At a
//! checkpoint the memtable is set apart under the branch's write lock
//! ([`Engine::prepare`], a pointer swap, with the runs as they are:
//! [`Engine::saver`]) and written as an immutable, sorted **run** with no
//! lock held — reads and writes go on (§M14.28 L4a) — and a **manifest**
//! naming the runs is written in the file the checkpoint's LSN names,
//! before the checkpoint commits.  The run joins the levels at the next
//! change.
//! A run is never changed: branches share them by name (a branch forks
//! its parent's runs), and the store removes a run's file once no
//! branch's manifest names it.
//!
//! **Reads merge** the memtable(s) and the runs, newest first: the first
//! source holding a key decides (a value, or a tombstone), and a range
//! tombstone hides the key in every older source.  Within one source a
//! point is newer than its range tombstones (a memtable drops the points
//! a range tombstone covers when it takes it), so a source's own points
//! are never hidden by its own ranges.
//!
//! **A run's file**: blocks of about 4 KiB of entries (a key, put or
//! tombstone, a value), each compressed when that pays and closed by a
//! CRC-32C (D6's checksummed blocks); then the block index (each block's
//! first key), a split-block Bloom filter of the keys (Apache Parquet's:
//! a 256-bit block a key, eight bits set, one in each 32-bit word — one
//! cache line a probe, about 1 % false positives at 10 bits a key), the
//! range tombstones, its own CRC-32C, and a footer with the format's
//! magic.  Versioned: a later format reads this one (D15).
//!
//! **Compaction**: lazy leveling (Dostoevsky, Dayan and Idreos 2018) with
//! a fan-in [`FANIN`]: the upper levels are tiered — a level holds up to
//! `FANIN` runs, merged into one run of the next level when full — and
//! the last level is one run, which the runs arriving from the level
//! above merge into while it is at most `FANIN` times their size (a new
//! level forms above it when it is larger).  A merge into the last level
//! drops tombstones (nothing older is left for them to hide).  A merge is
//! a background **job** ([`Engine::job`], run by `Store::compact` on a
//! thread of its own, within an I/O budget): planned from the levels as
//! they are, written with no lock held, and installed under the write
//! lock ([`Engine::install`]) — its inputs are still the oldest runs of
//! their tier then (flushes since went first; one job at a time).  Its
//! run is durable with the next manifest; until then a crash opens the
//! last one, whose runs [`Engine::files`] keeps.
//!
//! **Bulk loads** (§M14.28 L4b): keys written in ascending order past all
//! the memtable holds (an index build's, a fresh range's) are appended to
//! a sorted tail, and past [`SPILL`] the loader writes that tail as a run
//! ([`Engine::spill`]) — a load is not held in memory whole.  Otherwise
//! the memtable is flushed at each checkpoint, so its memory is bounded
//! by the checkpoint interval.
//!
//! **Reads** go through a block cache for the process ([`CACHE`],
//! §M14.28 L4c): a block decoded once, searched in place.
//!
//! A merge drops what the layer above knows to be garbage (its
//! [`LeafFilter`], §M14.28 L4d: versions no snapshot sees); above the last
//! level it keeps what is garbage only because nothing older is left.
//! A scan is cut into parts for workers ([`Engine::split_keys`]) at its
//! runs' blocks' first keys and its memtables' sampled keys.
//!
//! A commit's filter drops it from the memtable too
//! ([`Engine::apply_filtered`], §M14.28 L5), among the versions of the
//! keys it writes.
//!
//! On an encrypted database its files are sealed below it (the store's
//! [`SealedFs`](crate::sealed::SealedFs), §M14.28 L4e): nothing here
//! knows.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::path::Path;
use std::sync::{Arc, Mutex};

use nucleus_platform::{File, FileSystem, OpenMode};

use crate::btree::{LeafEntry, LeafFilter};
use crate::crc32c::crc32c;
use crate::engines::{Done, Engine, Entries, Job, JobRoom, Ops, Saver};
use crate::{Error, PageId, Result, lz};

/// Runs a tiered level holds before they merge into one run of the next.
pub const FANIN: usize = 4;
/// A block's entries, before compression, about this many bytes.
const BLOCK: usize = 4096;
/// Bloom filter bits a key.
const BLOOM_BITS: usize = 10;
const RUN_MAGIC: &[u8; 8] = b"ncrun\0\0\x01";
const MANIFEST_MAGIC: &[u8; 8] = b"nclsm\0\0\x01";
/// The footer: the meta section's offset and length, the entries, the
/// magic.
const FOOTER: usize = 8 + 8 + 8 + 8;

fn corrupt(reason: &'static str) -> Error {
    Error::Corrupt {
        page: PageId(0),
        reason,
    }
}

/// A value, or a tombstone (`None`).
type Val = Option<Vec<u8>>;

// ------------------------------------------------------------ hashing

fn mix(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// A 64-bit hash of a key (SplitMix64's finalizer over its words).
fn hash64(b: &[u8]) -> u64 {
    let mut h = mix((b.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let (words, r) = b.as_chunks::<8>();
    for w in words {
        h = mix(h ^ u64::from_le_bytes(*w));
    }
    if !r.is_empty() {
        let mut w = [0u8; 8];
        w[..r.len()].copy_from_slice(r);
        h = mix(h ^ u64::from_le_bytes(w) ^ 0xa5a5_a5a5_0000_0000);
    }
    h
}

/// `key` up to and including its first `00 00` — the transaction
/// layer's terminator, after which a version's timestamp follows
/// (`nucleus_txn::mvcc`): what a user key's versions share —, else all
/// of it.
fn prefix(key: &[u8]) -> &[u8] {
    match key.windows(2).position(|w| w == [0, 0]) {
        Some(i) => &key[..i + 2],
        None => key,
    }
}

// ------------------------------------------------------------ the filter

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

/// A split-block Bloom filter (Apache Parquet's): 256-bit blocks.
#[derive(Clone, Default)]
struct Bloom {
    blocks: Vec<[u32; 8]>,
}

impl Bloom {
    fn with_hashes(hashes: &[u64]) -> Self {
        let n = (hashes.len() * BLOOM_BITS).div_ceil(256).max(1);
        let mut b = Bloom {
            blocks: vec![[0; 8]; n],
        };
        for &h in hashes {
            let i = b.block(h);
            let m = Self::mask(h as u32);
            for (w, m) in b.blocks[i].iter_mut().zip(m) {
                *w |= m;
            }
        }
        b
    }

    fn block(&self, h: u64) -> usize {
        (((h >> 32) * self.blocks.len() as u64) >> 32) as usize
    }

    fn mask(h: u32) -> [u32; 8] {
        SALT.map(|s| 1u32 << (h.wrapping_mul(s) >> 27))
    }

    /// Whether the key whose hash is `h` may be in the set.
    fn may(&self, h: u64) -> bool {
        if self.blocks.is_empty() {
            return true;
        }
        let blk = &self.blocks[self.block(h)];
        blk.iter()
            .zip(Self::mask(h as u32))
            .all(|(w, m)| w & m == m)
    }
}

// ------------------------------------------------------------ ranges

/// Range tombstones: `[start, end)` ranges, apart and sorted.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
struct Ranges(Vec<(Vec<u8>, Vec<u8>)>);

impl Ranges {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Adds `[start, end)`, joining the ranges it meets.
    fn add(&mut self, start: &[u8], end: &[u8]) {
        if start >= end {
            return;
        }
        let (mut s, mut e) = (start.to_vec(), end.to_vec());
        // The ranges that end at or after `start` and begin at or before
        // `end` meet it.
        let first = self.0.partition_point(|r| r.1.as_slice() < start);
        let last = self.0.partition_point(|r| r.0.as_slice() <= end);
        if first < last {
            if self.0[first].0 < s {
                s = self.0[first].0.clone();
            }
            if self.0[last - 1].1 > e {
                e = self.0[last - 1].1.clone();
            }
        }
        self.0.splice(first..last, [(s, e)]);
    }

    /// [`add`](Self::add) of each of `new` at once: both lists merged in
    /// one pass, those that meet joined — as many adds would leave them,
    /// without moving the rest for each (a replayed vacuum's thousands of
    /// ranges, each into the middle).
    fn add_all(&mut self, new: &[(Vec<u8>, Vec<u8>)]) {
        let mut new: Vec<&(Vec<u8>, Vec<u8>)> = new.iter().filter(|r| r.0 < r.1).collect();
        if new.is_empty() {
            return;
        }
        if !new.windows(2).all(|w| w[0].0 <= w[1].0) {
            new.sort_by(|a, b| a.0.cmp(&b.0));
        }
        let old = std::mem::take(&mut self.0);
        let mut out: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(old.len() + new.len());
        let mut old = old.into_iter().peekable();
        let mut new = new.into_iter().peekable();
        loop {
            let next = match (old.peek(), new.peek()) {
                (Some(o), Some(n)) if o.0 <= n.0 => old.next().expect("peeked"),
                (_, Some(_)) => new.next().expect("peeked").clone(),
                (Some(_), None) => old.next().expect("peeked"),
                (None, None) => break,
            };
            match out.last_mut() {
                Some(last) if next.0 <= last.1 => {
                    if next.1 > last.1 {
                        last.1 = next.1;
                    }
                }
                _ => out.push(next),
            }
        }
        self.0 = out;
    }

    fn covers(&self, key: &[u8]) -> bool {
        let i = self.0.partition_point(|r| r.0.as_slice() <= key);
        i > 0 && key < self.0[i - 1].1.as_slice()
    }

    fn union(&mut self, other: &Ranges) {
        for (s, e) in &other.0 {
            self.add(s, e);
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.0.len() as u32).to_le_bytes());
        for (s, e) in &self.0 {
            put_bytes(out, s);
            put_bytes(out, e);
        }
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let n = r.u32()?;
        let mut v = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let s = r.bytes()?.to_vec();
            let e = r.bytes()?.to_vec();
            v.push((s, e));
        }
        Ok(Ranges(v))
    }
}

// ------------------------------------------------------------ bytes

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(corrupt("an LSM file ends early"));
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4")))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8")))
    }

    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

fn read_all(file: &dyn File, at: u64, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0; len];
    read_exact(file, at, &mut buf)?;
    Ok(buf)
}

fn read_exact(file: &dyn File, at: u64, buf: &mut [u8]) -> Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = file.read_at(&mut buf[done..], at + done as u64)?;
        if n == 0 {
            return Err(corrupt("an LSM run ends early"));
        }
        done += n;
    }
    Ok(())
}

// ------------------------------------------------------------ memtable

/// Writes not yet in a run.
///
/// Keys written in ascending order past every key it holds — a bulk load
/// into a fresh range, an index built (D16 writes come so) — go to a
/// sorted vector at its end, appended, not into the map: no search, no
/// node a key (§M14.28 L4b).  A key that falls among them moves them into
/// the map first.  Grown past [`SPILL`], the vector is written as a run
/// ([`Engine::spill`]), so a load is not held in memory whole.
#[derive(Clone, Default)]
struct Memtable {
    points: BTreeMap<Vec<u8>, Val>,
    /// About every [`SPLIT_STRIDE`]th key put in `points` (those whose
    /// hash it divides), where a scan may be cut into parts
    /// ([`Engine::split_keys`]) without walking `points`; a key since
    /// removed stays (a cut needs no entry).
    sample: BTreeSet<Vec<u8>>,
    /// Keys above every key of `points`, ascending (shared with a spill
    /// writing them).
    tail: Arc<Vec<(Vec<u8>, Val)>>,
    /// The bytes of `tail`'s keys and values.
    tail_bytes: usize,
    ranges: Ranges,
}

/// The map's keys a commit's user key may be among for its garbage to be
/// found by one walk over the map rather than a look for each
/// ([`Memtable::garbage_of_all`]).
const WALK_EVERY: usize = 32;

fn drop_all(points: &mut BTreeMap<Vec<u8>, Val>, keys: Vec<Vec<u8>>) {
    for k in keys {
        points.remove(&k);
    }
}

/// A memtable's entries counted as one block when a scan is cut into
/// parts ([`Engine::split_keys`]): about a block's of small rows.
const SPLIT_STRIDE: usize = 64;

/// The most memtable entries an LSM tree's size estimate sums one by one
/// ([`Engine::approx_bytes`]).
const APPROX_POINTS: usize = 4096;

/// The bytes of a memtable's ascending tail past which it is spilled as a
/// run (a few KiB in the unit tests, so the model test spills often).
pub const SPILL: usize = if cfg!(test) { 1 << 10 } else { 64 << 20 };

fn entry_bytes(k: &[u8], v: &Val) -> usize {
    k.len() + v.as_ref().map_or(0, Vec::len)
}

impl Memtable {
    fn is_empty(&self) -> bool {
        self.points.is_empty() && self.tail.is_empty() && self.ranges.is_empty()
    }

    /// The last key it holds.
    fn last(&self) -> Option<&[u8]> {
        match self.tail.last() {
            Some((k, _)) => Some(k),
            None => self.points.last_key_value().map(|(k, _)| k.as_slice()),
        }
    }

    /// The tail moved into the map.
    fn untail(&mut self) {
        let tail = std::mem::take(&mut self.tail);
        for (k, _) in tail.iter() {
            self.sampled(k);
        }
        self.points.extend(Arc::unwrap_or_clone(tail));
        self.tail_bytes = 0;
    }

    fn put(&mut self, key: &[u8], v: Val) {
        self.put_owned(key.to_vec(), v);
    }

    /// [`put`](Self::put), the key handed over.
    fn put_owned(&mut self, key: Vec<u8>, v: Val) {
        if self.last().is_none_or(|l| key.as_slice() > l) {
            self.tail_bytes += entry_bytes(&key, &v);
            Arc::make_mut(&mut self.tail).push((key, v));
            return;
        }
        if self.tail.first().is_some_and(|(f, _)| key >= *f) {
            self.untail();
        }
        self.sampled(&key);
        self.points.insert(key, v);
    }

    /// `key`, put in `points`, kept in `sample` if it is one of the keys
    /// sampled.
    fn sampled(&mut self, key: &[u8]) {
        if hash64(key).is_multiple_of(SPLIT_STRIDE as u64) {
            self.sample.insert(key.to_vec());
        }
    }

    /// What `filter` finds garbage among the entries sharing a prefix
    /// ([`prefix`]: a user key's versions) with a key of `ops`, dropped
    /// from the map — as a B+tree drops it from the leaves a commit
    /// rewrites.  Without it a key updated often keeps every version here
    /// until a save, and a read of it steps over them all (YCSB A on a hot
    /// key: 5000 versions, a read 12 → 420 µs).  Older entries of the key
    /// may be in runs, so the filter sees them as above a last level; the
    /// tail (a load's keys, written once) is left as it is.
    fn drop_garbage(&mut self, ops: &Ops, filter: &dyn LeafFilter) {
        let mut end = Vec::new();
        let mut last: Option<&[u8]> = None;
        for (k, _) in ops {
            let p = prefix(k);
            if p.len() == k.len() || last == Some(p) {
                continue; // not a version, or its prefix seen
            }
            last = Some(p);
            self.garbage_of(p, &mut end, filter);
        }
    }

    /// [`drop_garbage`](Self::drop_garbage) for the user keys `users`
    /// (each ending at its `ends`, ascending).  Where they are many among
    /// the map's keys, one walk over the map from the first, beside them
    /// (a merge join, each key compared once) instead of a look for each
    /// (two descents of the map: a quarter of a `DELETE`'s time on an LSM
    /// table, issue #12).
    fn garbage_of_all(&mut self, users: &[u8], ends: &[usize], filter: &dyn LeafFilter) {
        let Some(&first_end) = ends.first() else {
            return;
        };
        let starts = std::iter::once(0).chain(ends.iter().copied());
        let each = starts.zip(ends.iter().copied());
        if ends.len() * WALK_EVERY < self.points.len() {
            let mut end = Vec::new();
            for (a, b) in each {
                self.garbage_of(&users[a..b], &mut end, filter);
            }
            return;
        }
        let mut gone: Vec<Vec<u8>> = Vec::new();
        let mut it = self
            .points
            .range::<[u8], _>((Bound::Included(&users[..first_end]), Bound::Unbounded))
            .peekable();
        let mut live: Vec<(&Vec<u8>, &[u8])> = Vec::new();
        let (mut entries, mut drop) = (Vec::new(), Vec::new());
        for (a, b) in each {
            let p = &users[a..b];
            while it.next_if(|(k, _)| k.as_slice() < p).is_some() {}
            live.clear();
            while let Some((k, v)) = it.next_if(|(k, _)| k.starts_with(p)) {
                if let Some(v) = v {
                    live.push((k, v));
                }
            }
            if live.len() < 2 {
                continue;
            }
            entries.clear();
            entries.extend(live.iter().map(|&(key, v)| LeafEntry {
                key,
                inline: Some(v),
            }));
            drop.clear();
            drop.resize(entries.len(), false);
            filter.drops_above(&entries, &mut drop);
            gone.extend(
                live.iter()
                    .zip(&drop)
                    .filter(|&(_, &d)| d)
                    .map(|((k, _), _)| (*k).clone()),
            );
        }
        drop_all(&mut self.points, gone);
    }

    /// [`drop_garbage`](Self::drop_garbage) for one prefix `p` (`end` a
    /// buffer reused).  Most prefixes a commit writes have one version
    /// here: found by looking at two entries, nothing allocated.
    fn garbage_of(&mut self, p: &[u8], end: &mut Vec<u8>, filter: &dyn LeafFilter) {
        end.clear();
        end.extend_from_slice(p);
        *end.last_mut().expect("a prefix ends 00 00") = 1;
        let span = (Bound::Included(p), Bound::Excluded(end.as_slice()));
        let mut live = self
            .points
            .range::<[u8], _>(span)
            .filter(|(_, v)| v.is_some());
        if live.next().is_none() || live.next().is_none() {
            return;
        }
        let live: Vec<(&Vec<u8>, &[u8])> = self
            .points
            .range::<[u8], _>(span)
            .filter_map(|(k, v)| Some((k, v.as_deref()?)))
            .collect();
        let entries: Vec<LeafEntry> = live
            .iter()
            .map(|&(key, v)| LeafEntry {
                key,
                inline: Some(v),
            })
            .collect();
        let mut drop = vec![false; entries.len()];
        filter.drops_above(&entries, &mut drop);
        let gone: Vec<Vec<u8>> = live
            .iter()
            .zip(&drop)
            .filter(|&(_, &d)| d)
            .map(|((k, _), _)| (*k).clone())
            .collect();
        for k in gone {
            self.points.remove(&k);
        }
    }

    /// The tail's entries in `(start, end)`: their positions.
    fn tail_span(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> std::ops::Range<usize> {
        let t = &self.tail;
        let a = match start {
            Bound::Included(s) => t.partition_point(|(k, _)| k.as_slice() < s),
            Bound::Excluded(s) => t.partition_point(|(k, _)| k.as_slice() <= s),
            Bound::Unbounded => 0,
        };
        let b = match end {
            Bound::Included(e) => t.partition_point(|(k, _)| k.as_slice() <= e),
            Bound::Excluded(e) => t.partition_point(|(k, _)| k.as_slice() < e),
            Bound::Unbounded => t.len(),
        };
        a..b.max(a)
    }

    /// Whether it holds a point or a range tombstone in `[first, last]`.
    fn touches(&self, first: &[u8], last: &[u8]) -> bool {
        let span = (Bound::Included(first), Bound::Included(last));
        self.points.range::<[u8], _>(span).next().is_some()
            || !self.tail_span(span.0, span.1).is_empty()
            || self
                .ranges
                .0
                .iter()
                .any(|(s, e)| s.as_slice() <= last && e.as_slice() > first)
    }

    fn remove_range(&mut self, start: &[u8], end: &[u8]) {
        if start >= end {
            return;
        }
        let keys: Vec<Vec<u8>> = self
            .points
            .range::<[u8], _>((Bound::Included(start), Bound::Excluded(end)))
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            self.points.remove(&k);
        }
        let span = self.tail_span(Bound::Included(start), Bound::Excluded(end));
        if !span.is_empty() {
            let gone: usize = Arc::make_mut(&mut self.tail)
                .drain(span)
                .map(|(k, v)| entry_bytes(&k, &v))
                .sum();
            self.tail_bytes -= gone;
        }
        self.ranges.add(start, end);
    }

    /// [`remove_range`](Self::remove_range) of each of `ranges`, their
    /// tombstones added at once.
    fn remove_ranges(&mut self, ranges: &[(Vec<u8>, Vec<u8>)]) {
        for (start, end) in ranges {
            if start >= end {
                continue;
            }
            let keys: Vec<Vec<u8>> = self
                .points
                .range::<[u8], _>((Bound::Included(&start[..]), Bound::Excluded(&end[..])))
                .map(|(k, _)| k.clone())
                .collect();
            for k in keys {
                self.points.remove(&k);
            }
            let span = self.tail_span(Bound::Included(start), Bound::Excluded(end));
            if !span.is_empty() {
                let gone: usize = Arc::make_mut(&mut self.tail)
                    .drain(span)
                    .map(|(k, v)| entry_bytes(&k, &v))
                    .sum();
                self.tail_bytes -= gone;
            }
        }
        self.ranges.add_all(ranges);
    }

    /// Every point, ascending.
    fn entries(&self) -> impl Iterator<Item = (&Vec<u8>, &Val)> {
        self.points
            .iter()
            .chain(self.tail.iter().map(|(k, v)| (k, v)))
    }

    /// `newer` written over this one.
    fn absorb(&mut self, newer: &Memtable) {
        for (s, e) in &newer.ranges.0 {
            self.remove_range(s, e);
        }
        for (k, v) in newer.entries() {
            self.put(k, v.clone());
        }
    }

    fn lookup(&self, key: &[u8]) -> Option<Val> {
        if let Some(v) = self.points.get(key) {
            return Some(v.clone());
        }
        if let Ok(i) = self.tail.binary_search_by(|(k, _)| k.as_slice().cmp(key)) {
            return Some(self.tail[i].1.clone());
        }
        self.ranges.covers(key).then_some(None)
    }
}

// ------------------------------------------------------------ runs

/// A block's place in a run.
#[derive(Clone)]
struct BlockRef {
    first: Vec<u8>,
    offset: u64,
    len: u32,
}

/// An immutable sorted run in its file.
pub(crate) struct Run {
    /// Its number in this process, for the block cache.
    id: u64,
    name: String,
    file: Box<dyn File>,
    index: Vec<BlockRef>,
    last: Vec<u8>,
    bloom: Bloom,
    ranges: Ranges,
    size: u64,
}

impl Run {
    fn open(fs: &dyn FileSystem, dir: &Path, name: &str) -> Result<Arc<Run>> {
        let file = fs.open(&dir.join(name), OpenMode::ReadOnly)?;
        let size = file.size()?;
        if size < FOOTER as u64 {
            return Err(corrupt("an LSM run too short"));
        }
        let foot = read_all(&*file, size - FOOTER as u64, FOOTER)?;
        let mut f = Reader(&foot);
        let (meta_at, meta_len, _entries) = (f.u64()?, f.u64()?, f.u64()?);
        if f.take(8)? != RUN_MAGIC {
            return Err(corrupt("not an LSM run"));
        }
        if meta_at.checked_add(meta_len) != Some(size - FOOTER as u64) || meta_len < 4 {
            return Err(corrupt("an LSM run's footer is wrong"));
        }
        let meta = read_all(&*file, meta_at, meta_len as usize)?;
        let (body, sum) = meta.split_at(meta.len() - 4);
        if crc32c(body).to_le_bytes() != sum {
            return Err(corrupt("an LSM run's index fails its checksum"));
        }
        let mut r = Reader(body);
        let n = r.u32()? as usize;
        let mut index = Vec::with_capacity(n);
        for _ in 0..n {
            let first = r.bytes()?.to_vec();
            let offset = r.u64()?;
            let len = r.u32()?;
            index.push(BlockRef { first, offset, len });
        }
        let last = r.bytes()?.to_vec();
        let words = r.u32()? as usize;
        let mut blocks = Vec::with_capacity(words / 8);
        for _ in 0..words / 8 {
            let mut b = [0u32; 8];
            for w in &mut b {
                *w = r.u32()?;
            }
            blocks.push(b);
        }
        let ranges = Ranges::decode(&mut r)?;
        Ok(Arc::new(Run {
            id: next_run_id(),
            name: name.to_owned(),
            file,
            index,
            last,
            bloom: Bloom { blocks },
            ranges,
            size,
        }))
    }

    /// Block `i`, read, checked and decoded.
    fn read_block(&self, i: usize) -> Result<Decoded> {
        let b = &self.index[i];
        Self::decode(&read_all(&*self.file, b.offset, b.len as usize)?)
    }

    /// A block from its stored bytes: checked, decompressed, decoded.
    fn decode(stored: &[u8]) -> Result<Decoded> {
        if stored.len() < 9 {
            return Err(corrupt("an LSM block too short"));
        }
        let (body, sum) = stored.split_at(stored.len() - 4);
        if crc32c(body).to_le_bytes() != sum {
            return Err(corrupt("an LSM block fails its checksum"));
        }
        let codec = body[0];
        let raw_len = u32::from_le_bytes(body[1..5].try_into().expect("4")) as usize;
        let payload = &body[5..];
        let data = match codec {
            0 => payload.to_vec(),
            1 => {
                let mut out = Vec::new();
                lz::decompress(payload, raw_len, &mut out)
                    .ok_or(corrupt("an LSM block does not decompress"))?;
                out
            }
            _ => return Err(corrupt("an LSM block's codec is unknown")),
        };
        Decoded::new(data)
    }

    /// Block `i` from the block cache, else from `ahead`'s bytes when it
    /// holds them, else read alone (put in the cache when `fill`).
    fn block_from(
        &self,
        i: usize,
        fill: bool,
        ahead: &mut Ahead,
        limit: usize,
    ) -> Result<Arc<Decoded>> {
        let key = (self.id, i as u32);
        if let Some(d) = CACHE.get(key) {
            return Ok(d);
        }
        let d = match ahead.bytes_of(self, i, limit) {
            Some(stored) => Arc::new(Self::decode(stored)?),
            None => Arc::new(self.read_block(i)?),
        };
        if fill {
            CACHE.put(key, Arc::clone(&d));
        }
        Ok(d)
    }

    /// Block `i`, from the block cache (put there when `fill`: lookups and
    /// scans, not compactions).
    fn block(&self, i: usize, fill: bool) -> Result<Arc<Decoded>> {
        let key = (self.id, i as u32);
        if let Some(d) = CACHE.get(key) {
            return Ok(d);
        }
        let d = Arc::new(self.read_block(i)?);
        if fill {
            CACHE.put(key, Arc::clone(&d));
        }
        Ok(d)
    }

    /// The block that would hold `key`.
    fn block_of(&self, key: &[u8]) -> Option<usize> {
        let i = self.index.partition_point(|b| b.first.as_slice() <= key);
        (i > 0).then(|| i - 1)
    }

    fn lookup(&self, key: &[u8], h: u64) -> Result<Option<Val>> {
        if !self.index.is_empty()
            && key >= self.index[0].first.as_slice()
            && key <= self.last.as_slice()
            && self.bloom.may(h)
            && let Some(i) = self.block_of(key)
        {
            let d = self.block(i, true)?;
            if let Ok(j) = d.find(key) {
                return Ok(Some(d.value(j).map(<[u8]>::to_vec)));
            }
        }
        Ok(self.ranges.covers(key).then_some(None))
    }
}

/// Writes a run's file entry by entry.
struct RunWriter<'f> {
    fs: &'f dyn FileSystem,
    tmp: std::path::PathBuf,
    path: std::path::PathBuf,
    name: String,
    file: Box<dyn File>,
    /// Bytes written so far, `out` among them.
    at: u64,
    /// What is written and not yet in the file: one large write instead of
    /// one a block.
    out: Vec<u8>,
    block: Vec<u8>,
    first: Option<Vec<u8>>,
    index: Vec<BlockRef>,
    hashes: Vec<u64>,
    last: Vec<u8>,
    entries: u64,
}

impl<'f> RunWriter<'f> {
    fn new(fs: &'f dyn FileSystem, dir: &Path, name: &str) -> Result<Self> {
        let path = dir.join(name);
        let tmp = dir.join(format!("{name}.tmp"));
        if fs.exists(&tmp)? {
            fs.remove_file(&tmp)?;
        }
        let file = fs.open(&tmp, OpenMode::CreateNew)?;
        Ok(RunWriter {
            fs,
            tmp,
            path,
            name: name.to_owned(),
            file,
            at: 0,
            out: Vec::new(),
            block: Vec::new(),
            first: None,
            index: Vec::new(),
            hashes: Vec::new(),
            last: Vec::new(),
            entries: 0,
        })
    }

    fn add(&mut self, key: &[u8], v: &Val) -> Result<()> {
        debug_assert!(self.entries == 0 || key > self.last.as_slice());
        if self.first.is_none() {
            self.first = Some(key.to_vec());
        }
        put_bytes(&mut self.block, key);
        match v {
            Some(v) => {
                self.block.push(0);
                put_bytes(&mut self.block, v);
            }
            None => self.block.push(1),
        }
        self.hashes.push(hash64(key));
        self.last.clear();
        self.last.extend_from_slice(key);
        self.entries += 1;
        if self.block.len() >= BLOCK {
            self.flush_block()?;
        }
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        /// Bytes gathered before they go to the file.
        const OUT: usize = 1 << 20;
        self.out.extend_from_slice(bytes);
        self.at += bytes.len() as u64;
        if self.out.len() >= OUT {
            self.flush_out()?;
        }
        Ok(())
    }

    fn flush_out(&mut self) -> Result<()> {
        if !self.out.is_empty() {
            let from = self.at - self.out.len() as u64;
            self.file.write_all_at(&self.out, from)?;
            self.out.clear();
        }
        Ok(())
    }

    fn flush_block(&mut self) -> Result<()> {
        let Some(first) = self.first.take() else {
            return Ok(());
        };
        let mut packed = Vec::new();
        lz::compress(&self.block, &mut packed);
        let mut stored = Vec::with_capacity(self.block.len() + 9);
        if packed.len() + packed.len() / 8 < self.block.len() {
            stored.push(1);
            stored.extend_from_slice(&(self.block.len() as u32).to_le_bytes());
            stored.extend_from_slice(&packed);
        } else {
            stored.push(0);
            stored.extend_from_slice(&(self.block.len() as u32).to_le_bytes());
            stored.extend_from_slice(&self.block);
        }
        stored.extend_from_slice(&crc32c(&stored).to_le_bytes());
        self.index.push(BlockRef {
            first,
            offset: self.at,
            len: stored.len() as u32,
        });
        self.write(&stored)?;
        self.block.clear();
        Ok(())
    }

    /// Its file removed: the run not made.
    fn abandon(self) -> Result<()> {
        drop(self.file);
        Ok(self.fs.remove_file(&self.tmp)?)
    }

    /// The run, durable under its name (its directory entry made durable
    /// by the manifest's write after it); `None` when it holds nothing.
    fn finish(mut self, ranges: Ranges) -> Result<Option<Arc<Run>>> {
        self.flush_block()?;
        if self.entries == 0 && ranges.is_empty() {
            drop(self.file);
            self.fs.remove_file(&self.tmp)?;
            return Ok(None);
        }
        let bloom = Bloom::with_hashes(&self.hashes);
        let mut meta = Vec::new();
        meta.extend_from_slice(&(self.index.len() as u32).to_le_bytes());
        for b in &self.index {
            put_bytes(&mut meta, &b.first);
            meta.extend_from_slice(&b.offset.to_le_bytes());
            meta.extend_from_slice(&b.len.to_le_bytes());
        }
        put_bytes(&mut meta, &self.last);
        meta.extend_from_slice(&((bloom.blocks.len() * 8) as u32).to_le_bytes());
        for b in &bloom.blocks {
            for w in b {
                meta.extend_from_slice(&w.to_le_bytes());
            }
        }
        ranges.encode(&mut meta);
        meta.extend_from_slice(&crc32c(&meta).to_le_bytes());
        let meta_at = self.at;
        self.write(&meta)?;
        let mut foot = Vec::with_capacity(FOOTER);
        foot.extend_from_slice(&meta_at.to_le_bytes());
        foot.extend_from_slice(&(meta.len() as u64).to_le_bytes());
        foot.extend_from_slice(&self.entries.to_le_bytes());
        foot.extend_from_slice(RUN_MAGIC);
        self.write(&foot)?;
        self.flush_out()?;
        self.file.sync()?;
        let size = self.at;
        drop(self.file);
        self.fs.rename(&self.tmp, &self.path)?;
        let file = self.fs.open(&self.path, OpenMode::ReadOnly)?;
        Ok(Some(Arc::new(Run {
            id: next_run_id(),
            name: self.name,
            file,
            index: self.index,
            last: self.last,
            bloom,
            ranges,
            size,
        })))
    }
}

// ------------------------------------------------------------ scans

/// One source's entries in `(start, end)`, one direction.  Each is read
/// where it lies — a memtable's entries by reference, a run's in its
/// decoded block — its next entry ([`Src::ready`], then [`Src::key`] and
/// [`Src::value`]) compared and given without being copied.
enum Src<'a> {
    Mem(MemScan<'a>),
    Run(RunScan<'a>),
}

/// A memtable's entries, the next one held.
struct MemScan<'a> {
    it: Box<dyn Iterator<Item = (&'a Vec<u8>, &'a Val)> + 'a>,
    head: Option<(&'a Vec<u8>, &'a Val)>,
}

impl Src<'_> {
    /// Whether an entry is next (its block read where it is a run's).
    #[inline]
    fn ready(&mut self) -> Result<bool> {
        match self {
            Src::Mem(m) => {
                if m.head.is_none() {
                    m.head = m.it.next();
                }
                Ok(m.head.is_some())
            }
            Src::Run(r) => r.ready(),
        }
    }

    /// The next entry's key ([`Src::ready`] said there is one).
    #[inline]
    fn key(&self) -> &[u8] {
        match self {
            Src::Mem(m) => m.head.expect("ready").0,
            Src::Run(r) => r.key(),
        }
    }

    /// The next entry's value (`None`: a tombstone).
    #[inline]
    fn value(&self) -> Option<&[u8]> {
        match self {
            Src::Mem(m) => m.head.expect("ready").1.as_deref(),
            Src::Run(r) => r.value(),
        }
    }

    /// Past the next entry.
    #[inline]
    fn bump(&mut self) {
        match self {
            Src::Mem(m) => m.head = None,
            Src::Run(r) => r.bump(),
        }
    }

    /// The next entry into `key` and `val` (their buffers reused); false
    /// at the end.
    fn next_into(&mut self, key: &mut Vec<u8>, val: &mut Val) -> Result<bool> {
        if !self.ready()? {
            return Ok(false);
        }
        set_entry(key, val, self.key(), self.value());
        self.bump();
        Ok(true)
    }

    /// [`Entries::leaf_entries`] forward: a run's block, or up to
    /// [`MEM_BATCH`] of a memtable's entries; tombstones passed over.
    fn batch(
        &mut self,
        key: &mut Vec<u8>,
        prev: &mut Vec<u8>,
        max: usize,
        each: &mut dyn FnMut(&[u8], &[u8], Option<&[u8]>) -> Result<bool>,
    ) -> Result<bool> {
        match self {
            Src::Mem(m) => {
                for _ in 0..MEM_BATCH {
                    if m.head.is_none() {
                        m.head = m.it.next();
                    }
                    let Some((k, v)) = m.head else {
                        return Ok(false);
                    };
                    if let Some(v) = v
                        && !give(key, prev, k, v, max, each)?
                    {
                        return Ok(true);
                    }
                    m.head = None;
                }
                Ok(true)
            }
            Src::Run(r) => r.batch(key, prev, max, each),
        }
    }
}

/// A memtable's entries [`Src::batch`] gives a call.
const MEM_BATCH: usize = 256;

/// An entry `k`, `v` to `each` as [`Entries::leaf_entries`] gives it:
/// false if declined (`key` and `prev` as they were).
fn give(
    key: &mut Vec<u8>,
    prev: &mut Vec<u8>,
    k: &[u8],
    v: &[u8],
    max: usize,
    each: &mut dyn FnMut(&[u8], &[u8], Option<&[u8]>) -> Result<bool>,
) -> Result<bool> {
    std::mem::swap(key, prev);
    key.clear();
    key.extend_from_slice(k);
    if each(prev, key, (v.len() <= max).then_some(v))? {
        return Ok(true);
    }
    std::mem::swap(key, prev);
    Ok(false)
}

/// `k` and `v` into `key` and `val`, their buffers reused.
fn set_entry(key: &mut Vec<u8>, val: &mut Val, k: &[u8], v: Option<&[u8]>) {
    key.clear();
    key.extend_from_slice(k);
    match (v, val.as_mut()) {
        (Some(v), Some(buf)) => {
            buf.clear();
            buf.extend_from_slice(v);
        }
        (v, _) => *val = v.map(<[u8]>::to_vec),
    }
}

fn mem_scan<'a>(m: &'a Memtable, start: Bound<&[u8]>, end: Bound<&[u8]>, rev: bool) -> Src<'a> {
    if empty_bounds(start, end) {
        return Src::Mem(MemScan {
            it: Box::new(std::iter::empty()),
            head: None,
        });
    }
    let r = m.points.range::<[u8], _>((start, end));
    let t = m.tail[m.tail_span(start, end)].iter().map(|(k, v)| (k, v));
    let it: Box<dyn Iterator<Item = _>> = if rev {
        Box::new(t.rev().chain(r.rev()))
    } else {
        Box::new(r.chain(t))
    };
    Src::Mem(MemScan { it, head: None })
}

/// Whether `(start, end)` holds no key (`BTreeMap::range` refuses them).
fn empty_bounds(start: Bound<&[u8]>, end: Bound<&[u8]>) -> bool {
    match (start, end) {
        (Bound::Included(s), Bound::Included(e)) => s > e,
        (Bound::Included(s), Bound::Excluded(e))
        | (Bound::Excluded(s), Bound::Included(e))
        | (Bound::Excluded(s), Bound::Excluded(e)) => s >= e,
        _ => false,
    }
}

fn above(start: &Bound<Vec<u8>>, k: &[u8]) -> bool {
    match start {
        Bound::Unbounded => true,
        Bound::Included(s) => k >= s.as_slice(),
        Bound::Excluded(s) => k > s.as_slice(),
    }
}

fn below(end: &Bound<Vec<u8>>, k: &[u8]) -> bool {
    match end {
        Bound::Unbounded => true,
        Bound::Included(e) => k <= e.as_slice(),
        Bound::Excluded(e) => k < e.as_slice(),
    }
}

/// Bytes a forward scan reads from a run's file at once, at most: its
/// next blocks, read ahead (issue #13: a cold scan read each ~2 KiB block
/// by a call of its own, most of its time in `pread`).
const READ_AHEAD: usize = 256 << 10;

/// A forward scan's blocks read ahead: the stored bytes of blocks
/// `from..to` — the range's blocks at once where they fit in
/// [`READ_AHEAD`] (a parallel scan's part), else reads growing from one
/// block, doubled each time, to it, so a short scan of a long range (a
/// `LIMIT`'s) reads little more than it uses.
#[derive(Default)]
struct Ahead {
    bytes: Vec<u8>,
    from: usize,
    to: usize,
    /// What the next read takes.
    next: usize,
}

impl Ahead {
    /// Block `i`'s stored bytes, read with the blocks after it (up to
    /// `last`, the range's) when they are not held — `None` for a scan's
    /// first block, read alone.
    fn bytes_of(&mut self, run: &Run, i: usize, limit: usize) -> Option<&[u8]> {
        if !(self.from..self.to).contains(&i) {
            if self.next == 0 {
                // The first read: the range's blocks whole where they fit
                // (a parallel scan's part), else this block alone.
                let span = (i < limit).then(|| {
                    let last = &run.index[limit - 1];
                    last.offset + u64::from(last.len) - run.index[i].offset
                });
                match span {
                    Some(n) if n as usize <= READ_AHEAD => self.next = n as usize,
                    _ => {
                        self.next = run.index[i].len as usize;
                        return None;
                    }
                }
            } else {
                self.next = (self.next * 2).min(READ_AHEAD);
            }
            let start = run.index[i].offset;
            let mut to = i;
            let mut end = start;
            while to < limit
                && run.index[to].offset == end
                && (to == i || end - start + u64::from(run.index[to].len) <= self.next as u64)
            {
                end += u64::from(run.index[to].len);
                to += 1;
            }
            if to == i {
                return None; // past the range's blocks: read alone
            }
            self.bytes.resize((end - start) as usize, 0);
            if read_exact(&*run.file, start, &mut self.bytes).is_err() {
                self.to = self.from;
                return None; // read alone, its error reported there
            }
            (self.from, self.to) = (i, to);
        }
        let first = run.index[self.from].offset;
        let b = &run.index[i];
        let at = (b.offset - first) as usize;
        Some(&self.bytes[at..at + b.len as usize])
    }
}

/// A run's entries in `(start, end)`, a block at a time.
struct RunScan<'a> {
    run: &'a Run,
    start: Bound<Vec<u8>>,
    end: Bound<Vec<u8>>,
    rev: bool,
    /// Whether the blocks read go into the block cache.
    fill: bool,
    /// The next block to read (forward) or the one past it (reverse).
    next: usize,
    /// The block being read, and the next entry of it (forward) or the
    /// one past it (reverse).
    block: Option<Arc<Decoded>>,
    at: usize,
    /// Whether the block is the first read (where the range starts).
    first: bool,
    /// Whether the block's entries from `at` on all lie within the range
    /// (none checked one by one).
    within: bool,
    /// Forward: the blocks read ahead, and the block past the last the
    /// range may reach.
    ahead: Ahead,
    limit: usize,
    done: bool,
}

impl<'a> RunScan<'a> {
    fn new(run: &'a Run, start: Bound<&[u8]>, end: Bound<&[u8]>, rev: bool, fill: bool) -> Self {
        let own = |b: Bound<&[u8]>| b.map(<[u8]>::to_vec);
        let next = if rev {
            match end {
                Bound::Unbounded => run.index.len(),
                Bound::Included(k) | Bound::Excluded(k) => run.block_of(k).map_or(0, |i| i + 1),
            }
        } else {
            match start {
                Bound::Unbounded => 0,
                Bound::Included(k) | Bound::Excluded(k) => run.block_of(k).unwrap_or(0),
            }
        };
        RunScan {
            run,
            start: own(start),
            end: own(end),
            rev,
            fill,
            next,
            block: None,
            at: 0,
            first: true,
            within: false,
            ahead: Ahead::default(),
            limit: match end {
                Bound::Unbounded => run.index.len(),
                Bound::Included(k) | Bound::Excluded(k) => run.block_of(k).map_or(0, |i| i + 1),
            },
            done: empty_bounds(start, end),
        }
    }

    /// Whether an entry is next: its block read, the range's end checked.
    #[inline]
    fn ready(&mut self) -> Result<bool> {
        loop {
            if self.done {
                return Ok(false);
            }
            if let Some(d) = &self.block {
                if self.rev && self.at == 0 || !self.rev && self.at >= d.len() {
                    self.block = None;
                    continue;
                }
                if self.within {
                    return Ok(true);
                }
                let k = d.key(self.at - usize::from(self.rev));
                let inside = if self.rev {
                    above(&self.start, k)
                } else {
                    below(&self.end, k)
                };
                if !inside {
                    self.done = true;
                    self.block = None;
                }
                return Ok(inside);
            }
            self.load()?;
        }
    }

    #[inline]
    fn key(&self) -> &[u8] {
        self.block
            .as_ref()
            .expect("ready")
            .key(self.at - usize::from(self.rev))
    }

    #[inline]
    fn value(&self) -> Option<&[u8]> {
        self.block
            .as_ref()
            .expect("ready")
            .value(self.at - usize::from(self.rev))
    }

    #[inline]
    fn bump(&mut self) {
        if self.rev {
            self.at -= 1;
        } else {
            self.at += 1;
        }
    }

    /// Forward, the rest of the block reached (the next read if none) to
    /// `each` ([`Src::batch`]); false once the range is done.
    fn batch(
        &mut self,
        key: &mut Vec<u8>,
        prev: &mut Vec<u8>,
        max: usize,
        each: &mut dyn FnMut(&[u8], &[u8], Option<&[u8]>) -> Result<bool>,
    ) -> Result<bool> {
        while self.block.is_none() && !self.done {
            self.load()?;
        }
        let Some(d) = self.block.clone() else {
            return Ok(false);
        };
        while self.at < d.len() {
            let k = d.key(self.at);
            if !below(&self.end, k) {
                self.done = true;
                return Ok(false);
            }
            if let Some(v) = d.value(self.at)
                && !give(key, prev, k, v, max, each)?
            {
                return Ok(true);
            }
            self.at += 1;
        }
        self.block = None;
        Ok(true)
    }

    /// The next block read (`done` if none is left), from where the range
    /// starts in it if it is the first.
    fn load(&mut self) -> Result<()> {
        {
            let i = if self.rev {
                if self.next == 0 {
                    self.done = true;
                    return Ok(());
                }
                self.next -= 1;
                self.next
            } else {
                if self.next >= self.run.index.len() {
                    self.done = true;
                    return Ok(());
                }
                self.next += 1;
                self.next - 1
            };
            let d = if self.rev {
                self.run.block(i, self.fill)?
            } else {
                self.run
                    .block_from(i, self.fill, &mut self.ahead, self.limit)?
            };
            // The first block: from where the range starts in it.
            self.at = if self.rev {
                if self.first {
                    match &self.end {
                        Bound::Unbounded => d.len(),
                        Bound::Included(e) => d.find(e).map_or_else(|p| p, |p| p + 1),
                        Bound::Excluded(e) => d.find(e).unwrap_or_else(|p| p),
                    }
                } else {
                    d.len()
                }
            } else if self.first {
                match &self.start {
                    Bound::Unbounded => 0,
                    Bound::Included(s) => d.find(s).unwrap_or_else(|p| p),
                    Bound::Excluded(s) => d.find(s).map_or_else(|p| p, |p| p + 1),
                }
            } else {
                0
            };
            self.first = false;
            // The block's far end within the range: so is all of it.
            self.within = d.len() > 0
                && if self.rev {
                    above(&self.start, d.key(0))
                } else {
                    below(&self.end, d.key(d.len() - 1))
                };
            self.block = Some(d);
        }
        Ok(())
    }
}

// ------------------------------------------------------------ blocks

/// A block decoded: its entries' bytes as stored (a key, a kind, a value)
/// and where each entry starts — searched and read in place, no entry
/// copied until it is returned.
pub(crate) struct Decoded {
    data: Vec<u8>,
    /// Each entry's key: (start, length); its kind byte follows the key.
    keys: Vec<(u32, u32)>,
}

impl Decoded {
    /// `data` checked whole: every entry's lengths within it, every kind
    /// known.
    fn new(data: Vec<u8>) -> Result<Self> {
        let mut keys = Vec::new();
        let mut r = Reader(&data);
        while !r.0.is_empty() {
            let at = data.len() - r.0.len();
            let k = r.bytes()?;
            keys.push(((at + 4) as u32, k.len() as u32));
            match r.u8()? {
                0 => {
                    r.bytes()?;
                }
                1 => {}
                _ => return Err(corrupt("an LSM entry's kind is unknown")),
            }
        }
        Ok(Decoded { data, keys })
    }

    fn len(&self) -> usize {
        self.keys.len()
    }

    fn key(&self, j: usize) -> &[u8] {
        let (a, n) = self.keys[j];
        &self.data[a as usize..(a + n) as usize]
    }

    fn value(&self, j: usize) -> Option<&[u8]> {
        let (a, n) = self.keys[j];
        let at = (a + n) as usize;
        match self.data[at] {
            0 => {
                let n = u32::from_le_bytes(self.data[at + 1..at + 5].try_into().expect("4"));
                Some(&self.data[at + 5..at + 5 + n as usize])
            }
            _ => None,
        }
    }

    /// Where `key` is (`Ok`), or would go (`Err`).
    fn find(&self, key: &[u8]) -> std::result::Result<usize, usize> {
        let (mut lo, mut hi) = (0, self.keys.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            match self.key(mid).cmp(key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(mid),
            }
        }
        Err(lo)
    }

    /// Bytes it holds in memory.
    fn bytes(&self) -> usize {
        self.data.len() + self.keys.len() * 8 + 64
    }
}

static RUN_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_run_id() -> u64 {
    RUN_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The block cache (PLAN.md §M14.28 L4c): runs' blocks decoded, shared by
/// every LSM tree of the process — a block read once is not read, checked
/// and decompressed again while it stays.  CLOCK replacement (a block
/// used since the hand passed it gets a second chance), in shards each
/// under its own lock, within [`set_block_cache_bytes`] — a budget it
/// shares with the page cache: it holds what the buffer pools' frames
/// leave of it, at least a quarter (issues #11 and #13: at a fixed
/// quarter of the default 128 MB, a 1M-row table's ~80 MB of blocks were
/// read and decompressed again by every scan).  Compactions
/// read through it without filling it.  A look-up takes its shard's lock
/// shared (a block's use marked by an atomic flag) and hashes the key by
/// [`mix`]: a merged scan's workers each look a block up every few dozen
/// entries (issue #11: a sixth of a merged scan's time waited on the
/// shards' locks).
pub(crate) static CACHE: BlockCache = BlockCache::new(true);

/// Each block of run `name` in `dir`, decompressed, with its offset
/// (issue #26: what the search for erased bytes reads of a run).  A run
/// that does not open — written partly, or removed meanwhile — holds
/// nothing to search.
pub(crate) fn search_run(
    fs: &dyn FileSystem,
    dir: &Path,
    name: &str,
    mut each: impl FnMut(u64, &[u8]),
) -> Result<()> {
    let Ok(run) = Run::open(fs, dir, name) else {
        return Ok(());
    };
    for i in 0..run.index.len() {
        if let Ok(d) = run.read_block(i) {
            each(run.index[i].offset, &d.data);
        }
    }
    Ok(())
}

const SHARDS: usize = 16;

pub(crate) struct BlockCache {
    shards: [std::sync::RwLock<Shard>; SHARDS],
    /// Bytes it may hold, all shards together.
    capacity: std::sync::atomic::AtomicUsize,
    /// Whether the page cache's frames take their part of `capacity`
    /// (the process's cache; not a test's).
    shared: bool,
}

struct Shard {
    map: Option<std::collections::HashMap<(u64, u32), usize, MixHash>>,
    slots: Vec<Slot>,
    hand: usize,
    bytes: usize,
}

struct Slot {
    key: (u64, u32),
    block: Arc<Decoded>,
    used: std::sync::atomic::AtomicBool,
}

/// The block cache's hasher: a key's words through [`mix`].
#[derive(Clone, Copy, Default)]
struct MixHash;

impl std::hash::BuildHasher for MixHash {
    type Hasher = MixHasher;

    fn build_hasher(&self) -> MixHasher {
        MixHasher(0)
    }
}

struct MixHasher(u64);

impl std::hash::Hasher for MixHasher {
    fn finish(&self) -> u64 {
        mix(self.0)
    }

    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(*b);
        }
    }

    fn write_u32(&mut self, n: u32) {
        self.0 = self.0.rotate_left(32) ^ u64::from(n);
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = mix(self.0 ^ n);
    }
}

/// The block cache's budget unless one is set: 64 MiB (less the page
/// cache's frames, down to a quarter).
pub const BLOCK_CACHE_BYTES: usize = 64 << 20;

/// Sets the block cache's budget: the largest a store asked for
/// ([`crate::StoreOptions::lsm_cache_bytes`]), [`BLOCK_CACHE_BYTES`] until
/// one does.
pub fn set_block_cache_bytes(bytes: usize) {
    CACHE
        .capacity
        .fetch_max(bytes, std::sync::atomic::Ordering::Relaxed);
}

impl BlockCache {
    const fn new(shared: bool) -> Self {
        BlockCache {
            shared,
            shards: [const {
                std::sync::RwLock::new(Shard {
                    map: None,
                    slots: Vec::new(),
                    hand: 0,
                    bytes: 0,
                })
            }; SHARDS],
            capacity: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// What it may hold now: the budget less the page cache's frames,
    /// down to a quarter of it.
    fn bytes(&self) -> usize {
        let budget = match self.capacity.load(std::sync::atomic::Ordering::Relaxed) {
            0 => BLOCK_CACHE_BYTES,
            c => c,
        };
        let pages = if self.shared {
            crate::buffer::FRAME_BYTES.load(std::sync::atomic::Ordering::Relaxed)
        } else {
            0
        };
        budget.saturating_sub(pages).max(budget / 4)
    }

    fn shard_of(key: (u64, u32)) -> usize {
        mix(key.0 ^ (u64::from(key.1) << 32)) as usize % SHARDS
    }

    fn get(&self, key: (u64, u32)) -> Option<Arc<Decoded>> {
        let s = self.shards[Self::shard_of(key)]
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let i = *s.map.as_ref()?.get(&key)?;
        let slot = &s.slots[i];
        // Marked only when not yet: no write to a line many share.
        if !slot.used.load(std::sync::atomic::Ordering::Relaxed) {
            slot.used.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Some(Arc::clone(&slot.block))
    }

    fn put(&self, key: (u64, u32), block: Arc<Decoded>) {
        let cap = self.bytes() / SHARDS;
        let size = block.bytes();
        if size > cap {
            return;
        }
        let mut guard = self.shards[Self::shard_of(key)]
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let s = &mut *guard;
        let map = s.map.get_or_insert_with(Default::default);
        if map.contains_key(&key) {
            return;
        }
        // Room made: the hand goes round, clearing the used and taking
        // the first not used since.
        while s.bytes + size > cap && !s.slots.is_empty() {
            if s.hand >= s.slots.len() {
                s.hand = 0;
            }
            if *s.slots[s.hand].used.get_mut() {
                *s.slots[s.hand].used.get_mut() = false;
                s.hand += 1;
                continue;
            }
            let gone = s.slots.swap_remove(s.hand);
            map.remove(&gone.key);
            s.bytes -= gone.block.bytes();
            if s.hand < s.slots.len() {
                map.insert(s.slots[s.hand].key, s.hand);
            }
        }
        s.bytes += size;
        map.insert(key, s.slots.len());
        s.slots.push(Slot {
            key,
            block,
            used: false.into(),
        });
    }
}

/// Sources merged, newest first: what a reader sees.  Each source's next
/// entry is compared where it lies (PLAN.md §M14.28, issue #11): an entry
/// is copied only into the buffers it is given in, and a forward scan
/// takes the merged entries a batch at a time ([`Entries::leaf_entries`]).
struct Merged<'a> {
    srcs: Vec<Src<'a>>,
    /// Whether each source has an entry next.
    live: Vec<bool>,
    /// Each source's range tombstones (they hide older sources' keys).
    ranges: Vec<&'a Ranges>,
    /// Whether any source has range tombstones.
    any_ranges: bool,
    rev: bool,
    /// Tombstones and hidden keys passed over (a compaction keeps them).
    keep_tombstones: bool,
    started: bool,
    /// The entry given last.
    key: Vec<u8>,
    cur: Val,
}

/// Merged entries [`Merged`]'s `leaf_entries` gives a call.
const MERGE_BATCH: usize = 256;

impl<'a> Merged<'a> {
    fn new(srcs: Vec<Src<'a>>, ranges: Vec<&'a Ranges>, rev: bool, keep_tombstones: bool) -> Self {
        let n = srcs.len();
        Merged {
            srcs,
            live: vec![false; n],
            any_ranges: ranges.iter().any(|r| !r.is_empty()),
            ranges,
            rev,
            keep_tombstones,
            started: false,
            key: Vec::new(),
            cur: None,
        }
    }

    /// The source whose next entry is the merge's next (a tombstone only
    /// when kept), the same key in older sources passed over; `None` at
    /// the end.  That entry stays its source's next.
    fn next_source(&mut self) -> Result<Option<usize>> {
        if !self.started {
            for (l, s) in self.live.iter_mut().zip(&mut self.srcs) {
                *l = s.ready()?;
            }
            self.started = true;
        }
        loop {
            // The least key (greatest, reverse), from the newest source
            // holding it; the older sources holding the same key marked
            // (one comparison a source).
            let mut best: Option<usize> = None;
            let mut same = 0u64;
            for i in 0..self.srcs.len() {
                if !self.live[i] {
                    continue;
                }
                let Some(b) = best else {
                    best = Some(i);
                    continue;
                };
                let o = self.srcs[i].key().cmp(self.srcs[b].key());
                match if self.rev { o.reverse() } else { o } {
                    std::cmp::Ordering::Less => {
                        best = Some(i);
                        same = 0;
                    }
                    std::cmp::Ordering::Equal if i < 64 => same |= 1 << i,
                    _ => {}
                }
            }
            let Some(b) = best else {
                return Ok(None);
            };
            // The same key in older sources: passed over (past the 64th
            // source, found again).
            while same != 0 {
                let i = same.trailing_zeros() as usize;
                same &= same - 1;
                self.srcs[i].bump();
                self.live[i] = self.srcs[i].ready()?;
            }
            for i in (b + 1).max(64)..self.srcs.len() {
                if self.live[i] && self.srcs[i].key() == self.srcs[b].key() {
                    self.srcs[i].bump();
                    self.live[i] = self.srcs[i].ready()?;
                }
            }
            let hidden = self.any_ranges
                && self.ranges[..b]
                    .iter()
                    .any(|r| r.covers(self.srcs[b].key()));
            if hidden || self.srcs[b].value().is_none() && !self.keep_tombstones {
                self.srcs[b].bump();
                self.live[b] = self.srcs[b].ready()?;
                continue;
            }
            return Ok(Some(b));
        }
    }

    /// Source `b` past its next entry.
    #[inline]
    fn pass(&mut self, b: usize) -> Result<()> {
        self.srcs[b].bump();
        self.live[b] = self.srcs[b].ready()?;
        Ok(())
    }

    /// The next entry, into `key` and `cur` (a tombstone only when kept);
    /// false at the end.
    fn advance(&mut self) -> Result<bool> {
        // One source: nothing to merge, its entries straight in.
        if let [src] = self.srcs.as_mut_slice() {
            while src.next_into(&mut self.key, &mut self.cur)? {
                if self.cur.is_some() || self.keep_tombstones {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let Some(b) = self.next_source()? else {
            return Ok(false);
        };
        let src = &self.srcs[b];
        set_entry(&mut self.key, &mut self.cur, src.key(), src.value());
        self.pass(b)?;
        Ok(true)
    }

    /// The next entry, owned (a compaction's).
    fn next_entry(&mut self) -> Result<Option<(Vec<u8>, Val)>> {
        Ok(self
            .advance()?
            .then(|| (self.key.clone(), self.cur.clone())))
    }
}

impl Entries for Merged<'_> {
    fn next_key_into(&mut self, key: &mut Vec<u8>) -> Result<bool> {
        if self.advance()? {
            // Its buffer given, the caller's taken for the next.
            std::mem::swap(key, &mut self.key);
            Ok(true)
        } else {
            self.cur = None;
            Ok(false)
        }
    }

    fn value_into(&mut self, val: &mut Vec<u8>) -> Result<()> {
        val.clear();
        if let Some(v) = &self.cur {
            val.extend_from_slice(v);
        }
        Ok(())
    }

    /// Forward, a batch at a time: one source's as it gives them
    /// ([`Src::batch`]), several sources' up to [`MERGE_BATCH`] merged
    /// entries, each given from where it lies.
    fn leaf_entries(
        &mut self,
        key: &mut Vec<u8>,
        prev: &mut Vec<u8>,
        max: usize,
        each: &mut dyn FnMut(&[u8], &[u8], Option<&[u8]>) -> Result<bool>,
    ) -> Result<Option<bool>> {
        if self.rev || self.keep_tombstones {
            return Ok(None);
        }
        if let [src] = self.srcs.as_mut_slice() {
            return Ok(Some(src.batch(key, prev, max, each)?));
        }
        for _ in 0..MERGE_BATCH {
            let Some(b) = self.next_source()? else {
                return Ok(Some(false));
            };
            let src = &self.srcs[b];
            let v = src.value().expect("tombstones passed over");
            if !give(key, prev, src.key(), v, max, each)? {
                return Ok(Some(true));
            }
            self.pass(b)?;
        }
        Ok(Some(true))
    }
}

// ------------------------------------------------------------ levels

/// The runs: tiered levels (each newest first), then the last level's
/// one run.
#[derive(Clone, Default)]
struct Levels {
    tiers: Vec<Vec<Arc<Run>>>,
    bottom: Option<Arc<Run>>,
}

impl Levels {
    fn is_empty(&self) -> bool {
        self.tiers.iter().all(Vec::is_empty) && self.bottom.is_none()
    }

    /// Newest first.
    fn runs(&self) -> impl Iterator<Item = &Arc<Run>> {
        self.tiers.iter().flatten().chain(self.bottom.iter())
    }

    fn names(&self) -> Vec<String> {
        self.runs().map(|r| r.name.clone()).collect()
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = MANIFEST_MAGIC.to_vec();
        out.extend_from_slice(&(self.tiers.len() as u32).to_le_bytes());
        for t in &self.tiers {
            out.extend_from_slice(&(t.len() as u32).to_le_bytes());
            for r in t {
                put_bytes(&mut out, r.name.as_bytes());
            }
        }
        match &self.bottom {
            Some(r) => {
                out.push(1);
                put_bytes(&mut out, r.name.as_bytes());
            }
            None => out.push(0),
        }
        out
    }

    fn decode(fs: &dyn FileSystem, dir: &Path, bytes: &[u8]) -> Result<Self> {
        let mut r = Reader(bytes);
        if r.take(8)? != MANIFEST_MAGIC {
            return Err(corrupt("not an LSM manifest"));
        }
        let name = |r: &mut Reader<'_>| -> Result<String> {
            String::from_utf8(r.bytes()?.to_vec()).map_err(|_| corrupt("an LSM run's name"))
        };
        let mut tiers = Vec::new();
        for _ in 0..r.u32()? {
            let mut t = Vec::new();
            for _ in 0..r.u32()? {
                t.push(Run::open(fs, dir, &name(&mut r)?)?);
            }
            tiers.push(t);
        }
        let bottom = match r.u8()? {
            0 => None,
            _ => Some(Run::open(fs, dir, &name(&mut r)?)?),
        };
        Ok(Levels { tiers, bottom })
    }
}

/// Merges `runs` (newest first) into one run named `name`; tombstones
/// dropped unless `keep`.  `None` when it holds nothing, or when `wrote`
/// (told the bytes written as they go) says to stop: then its file is
/// removed.
fn merge_runs(
    fs: &dyn FileSystem,
    dir: &Path,
    name: &str,
    runs: &[Arc<Run>],
    keep: bool,
    filter: Option<&dyn LeafFilter>,
    wrote: &dyn Fn(u64) -> bool,
) -> Result<Option<Arc<Run>>> {
    /// Bytes between two calls of `wrote`.
    const STEP: u64 = 1 << 20;
    /// Entries the filter is shown at a time (as a B+tree leaf).
    const CHUNK: usize = 512;
    let srcs = runs
        .iter()
        .map(|r| {
            Src::Run(RunScan::new(
                r,
                Bound::Unbounded,
                Bound::Unbounded,
                false,
                false,
            ))
        })
        .collect();
    let ranges = runs.iter().map(|r| &r.ranges).collect();
    let mut m = Merged::new(srcs, ranges, false, keep);
    let mut w = RunWriter::new(fs, dir, name)?;
    let mut told = 0;
    let mut chunk: Vec<(Vec<u8>, Val)> = Vec::with_capacity(CHUNK);
    let mut drop = Vec::with_capacity(CHUNK);
    loop {
        let next = m.next_entry()?;
        let end = next.is_none();
        if let Some(e) = next {
            chunk.push(e);
        }
        if chunk.len() < CHUNK && !end {
            continue;
        }
        // The garbage the layer above knows of dropped (§M14.28 L4d): it
        // sees the entries with values (tombstones pass as they are); a
        // merge above the last level keeps what only nothing older left
        // makes garbage.
        drop.clear();
        drop.resize(chunk.len(), false);
        if let Some(f) = filter {
            let live: Vec<usize> = (0..chunk.len()).filter(|&i| chunk[i].1.is_some()).collect();
            let entries: Vec<LeafEntry> = live
                .iter()
                .map(|&i| LeafEntry {
                    key: &chunk[i].0,
                    inline: chunk[i].1.as_deref(),
                })
                .collect();
            let mut gone = vec![false; entries.len()];
            if keep {
                f.drops_above(&entries, &mut gone);
            } else {
                f.drops(&entries, &mut gone);
            }
            for (j, &i) in live.iter().enumerate() {
                drop[i] = gone[j];
            }
        }
        for (i, (k, v)) in chunk.drain(..).enumerate() {
            if !drop[i] {
                w.add(&k, &v)?;
            }
        }
        if w.at >= told + STEP {
            if !wrote(w.at - told) {
                w.abandon()?;
                return Ok(None);
            }
            told = w.at;
        }
        if end {
            break;
        }
    }
    let mut ranges = Ranges::default();
    if keep {
        for r in runs {
            ranges.union(&r.ranges);
        }
    }
    let at = w.at;
    let run = w.finish(ranges)?;
    wrote(at - told);
    Ok(run)
}

// ------------------------------------------------------------ the engine

/// [`crate::EngineKind::Lsm`].
pub struct LsmEngine {
    mem: Memtable,
    /// The memtable a checkpoint set apart, until its run is taken in.
    sealed: Option<Arc<Memtable>>,
    levels: Levels,
    /// What its saves and its last manifest leave, shared with its savers.
    side: Arc<Mutex<Side>>,
}

/// What an engine's savers leave it.
#[derive(Default)]
struct Side {
    /// The run the last save wrote of the memtable set apart (`None`
    /// within when it held nothing), taken in at the next change.
    saved: Option<Option<Arc<Run>>>,
    /// The runs its last manifest names (written or loaded): kept while a
    /// crash would open it, whatever compaction has made of them since.
    manifest: Vec<String>,
}

/// Where a compaction's run goes.
enum Place {
    /// First in this tier.
    Tier(usize),
    /// The last level (the old one among the inputs).
    Bottom,
    /// A new tier after the last one, above the last level.
    NewTier,
}

/// A spill's result ([`Engine::install`]): the first `n` entries of the
/// memtable's tail, the last of them `last`, written as `run`.
struct Spilled {
    n: usize,
    last: Vec<u8>,
    run: Option<Arc<Run>>,
}

/// A compaction's result ([`Engine::install`]).
/// [`Engine::compact_all`]'s result: every run there was, `inputs`, now
/// `run` (the last level).
struct CompactedAll {
    inputs: Vec<String>,
    run: Option<Arc<Run>>,
}

struct Compacted {
    /// The tier merged: its oldest runs, these.
    tier: usize,
    inputs: Vec<String>,
    /// The last level's run, when merged too.
    bottom: Option<String>,
    run: Option<Arc<Run>>,
    place: Place,
}

impl Default for LsmEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl LsmEngine {
    /// An empty one.
    pub fn new() -> Self {
        LsmEngine {
            mem: Memtable::default(),
            sealed: None,
            levels: Levels::default(),
            side: Arc::default(),
        }
    }

    /// The one a manifest in `path` names, its runs in `dir`.
    pub fn load(fs: &dyn FileSystem, dir: &Path, path: &Path) -> Result<Self> {
        let bytes = crate::engines::read_file(fs, path)?;
        let mut e = Self::new();
        e.levels = Levels::decode(fs, dir, &bytes)?;
        e.side.lock().unwrap_or_else(|e| e.into_inner()).manifest = e.levels.names();
        Ok(e)
    }

    fn side(&self) -> std::sync::MutexGuard<'_, Side> {
        self.side.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The last save's run taken in (a change follows).
    fn settle(&mut self) {
        let saved = self.side().saved.take();
        if let Some(run) = saved {
            Self::put_first(&mut self.levels, run);
            self.sealed = None;
        }
    }

    /// `run` (a flush's) first in the first tier.
    fn put_first(levels: &mut Levels, run: Option<Arc<Run>>) {
        if let Some(r) = run {
            if levels.tiers.is_empty() {
                levels.tiers.push(Vec::new());
            }
            levels.tiers[0].insert(0, r);
        }
    }

    /// The runs now, with a save's not yet taken in.
    fn current(&self) -> Levels {
        let mut l = self.levels.clone();
        if let Some(run) = self.side().saved.clone() {
            Self::put_first(&mut l, run);
        }
        l
    }

    /// Newest first: the memtable, the one set apart, the runs.
    fn mems(&self) -> impl Iterator<Item = &Memtable> {
        std::iter::once(&self.mem).chain(self.sealed.as_deref())
    }

    /// The runs, per level: (tiers, bottom).
    pub fn shape(&self) -> (Vec<usize>, bool) {
        let l = self.current();
        (l.tiers.iter().map(Vec::len).collect(), l.bottom.is_some())
    }

    /// The next merge lazy leveling asks of `levels`: the first tier
    /// holding [`FANIN`] runs or more, merged whole — into the next tier,
    /// or at the last into the last level (when that is at most `FANIN`
    /// times their size; above it otherwise).
    fn plan(levels: &Levels) -> Option<(usize, Vec<Arc<Run>>, Option<Arc<Run>>, Place)> {
        let i = levels.tiers.iter().position(|t| t.len() >= FANIN)?;
        let runs = levels.tiers[i].clone();
        if i + 1 < levels.tiers.len() {
            return Some((i, runs, None, Place::Tier(i + 1)));
        }
        let size: u64 = runs.iter().map(|r| r.size).sum();
        Some(match &levels.bottom {
            None => (i, runs, None, Place::Bottom),
            Some(b) if b.size <= FANIN as u64 * size => {
                (i, runs, Some(Arc::clone(b)), Place::Bottom)
            }
            Some(_) => (i, runs, None, Place::NewTier),
        })
    }
}

impl Engine for LsmEngine {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        for m in self.mems() {
            if let Some(v) = m.lookup(key) {
                return Ok(v);
            }
        }
        let h = hash64(key);
        for r in self.levels.runs() {
            if let Some(v) = r.lookup(key, h)? {
                return Ok(v);
            }
        }
        Ok(None)
    }

    fn scan<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        reverse: bool,
    ) -> Result<Box<dyn Entries + 'a>> {
        let mut srcs = Vec::new();
        let mut ranges = Vec::new();
        // Sources that hold nothing here left out (one source is read
        // unmerged): an empty memtable, a run whose keys are all outside
        // and that has no range tombstone (which would hide older runs').
        for m in self.mems().filter(|m| !m.is_empty()) {
            srcs.push(mem_scan(m, start, end, reverse));
            ranges.push(&m.ranges);
        }
        let (s, e) = (start.map(<[u8]>::to_vec), end.map(<[u8]>::to_vec));
        for r in self.levels.runs() {
            let outside = r
                .index
                .first()
                .is_none_or(|f| !below(&e, &f.first) || !above(&s, &r.last));
            if outside && r.ranges.is_empty() {
                continue;
            }
            srcs.push(Src::Run(RunScan::new(r, start, end, reverse, true)));
            ranges.push(&r.ranges);
        }
        Ok(Box::new(Merged::new(srcs, ranges, reverse, false)))
    }

    fn apply(&mut self, ops: &Ops) -> Result<()> {
        self.settle();
        for (k, v) in ops {
            self.mem.put(k, v.clone());
        }
        Ok(())
    }

    /// The runs' blocks' first keys and every [`SPLIT_STRIDE`]th key of the
    /// memtables, evenly chosen: a block of any run, or as many entries in
    /// memory, about as much reading as another (§M14.28 L5 — without
    /// them an LSM table's scans ran on one thread, `count(*)` of a
    /// million rows 98 ms against the B+tree's 6.4).
    fn split_keys(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        parts: usize,
        min_blocks: usize,
    ) -> Result<Vec<Vec<u8>>> {
        if end.is_some_and(|e| e <= start) {
            return Ok(Vec::new());
        }
        let inside = |k: &[u8]| k > start && end.is_none_or(|e| k < e);
        let mut keys: Vec<&[u8]> = self
            .levels
            .runs()
            .flat_map(|r| r.index.iter().map(|b| b.first.as_slice()))
            .filter(|k| inside(k))
            .collect();
        let span = (
            Bound::Excluded(start),
            end.map_or(Bound::Unbounded, Bound::Excluded),
        );
        for m in self.mems() {
            let tail = &m.tail[m.tail_span(span.0, span.1)];
            keys.extend(tail.iter().step_by(SPLIT_STRIDE).map(|(k, _)| k.as_slice()));
            keys.extend(m.sample.range::<[u8], _>(span).map(Vec::as_slice));
        }
        keys.sort_unstable();
        keys.dedup();
        let parts = parts.min((keys.len() + 1) / min_blocks.max(1)).max(1);
        Ok((1..parts)
            .map(|j| keys[j * keys.len() / parts].to_vec())
            .collect())
    }

    /// The runs' blocks over the range (whole: an edge block counted as a
    /// block) and the memtables' entries in it — the first
    /// [`APPROX_POINTS`] summed, past them the sampled keys' count standing
    /// for the rest; a memtable's ascending tail by its share of the tail's
    /// bytes.  Read from the indexes in memory: no block read.
    fn approx_bytes(&self, start: &[u8], end: Option<&[u8]>) -> Result<Option<u64>> {
        if end.is_some_and(|e| e <= start) {
            return Ok(Some(0));
        }
        let mut total = 0u64;
        for r in self.levels.runs() {
            if r.index.is_empty() || r.last.as_slice() < start {
                continue;
            }
            // Block i holds [first i, first i + 1).
            let from = r
                .index
                .partition_point(|b| b.first.as_slice() <= start)
                .max(1)
                - 1;
            for b in &r.index[from..] {
                if end.is_some_and(|e| b.first.as_slice() >= e) {
                    break;
                }
                total += u64::from(b.len);
            }
        }
        let span = (
            Bound::Included(start),
            end.map_or(Bound::Unbounded, Bound::Excluded),
        );
        for m in self.mems() {
            let tail = m.tail_span(span.0, span.1);
            if !m.tail.is_empty() {
                total +=
                    (m.tail_bytes as u64).saturating_mul(tail.len() as u64) / m.tail.len() as u64;
            }
            let mut seen = 0usize;
            let mut bytes = 0u64;
            for (k, v) in m.points.range::<[u8], _>(span).take(APPROX_POINTS + 1) {
                seen += 1;
                bytes += entry_bytes(k, v) as u64;
            }
            if seen > APPROX_POINTS {
                let sampled = m.sample.range::<[u8], _>(span).count() * SPLIT_STRIDE;
                bytes = bytes * sampled.max(seen) as u64 / seen as u64;
            }
            total += bytes;
        }
        Ok(Some(total))
    }

    fn apply_filtered(&mut self, ops: &Ops, filter: &dyn LeafFilter) -> Result<()> {
        self.apply(ops)?;
        self.mem.drop_garbage(ops, filter);
        Ok(())
    }

    /// The keys and values moved into the memtable; with a filter, each
    /// user key's versions looked at once its last op is in (the ops are
    /// sorted, a key's versions together).
    fn apply_owned(
        &mut self,
        ops: Vec<(Vec<u8>, Val)>,
        filter: Option<&dyn LeafFilter>,
    ) -> Result<()> {
        self.settle();
        let Some(filter) = filter else {
            for (k, v) in ops {
                self.mem.put_owned(k, v);
            }
            return Ok(());
        };
        // The user keys written (each once, in order), in one buffer.
        let (mut users, mut ends) = (Vec::new(), Vec::new());
        for (k, _) in &ops {
            let p = prefix(k);
            let last = match ends.as_slice() {
                [.., a, b] => &users[*a..*b],
                [b] => &users[..*b],
                [] => &[][..],
            };
            if p.len() < k.len() && last != p {
                users.extend_from_slice(p);
                ends.push(users.len());
            }
        }
        for (k, v) in ops {
            self.mem.put_owned(k, v);
        }
        self.mem.garbage_of_all(&users, &ends, filter);
        Ok(())
    }

    fn remove_range(&mut self, start: &[u8], end: &[u8]) -> Result<()> {
        self.settle();
        self.mem.remove_range(start, end);
        Ok(())
    }

    fn remove_ranges(&mut self, ranges: &[(Vec<u8>, Vec<u8>)]) -> Result<()> {
        self.settle();
        self.mem.remove_ranges(ranges);
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.mems().all(Memtable::is_empty) && self.current().is_empty()
    }

    fn fork(&self) -> Box<dyn Engine> {
        let saved = self.side().saved.is_some();
        Box::new(LsmEngine {
            mem: self.mem.clone(),
            sealed: if saved { None } else { self.sealed.clone() },
            levels: self.current(),
            side: Arc::default(),
        })
    }

    fn prepare(&mut self) -> Result<()> {
        self.settle();
        if self.mem.is_empty() {
            return Ok(());
        }
        let mem = std::mem::take(&mut self.mem);
        self.sealed = Some(Arc::new(match self.sealed.take() {
            // A save that did not happen (its checkpoint failed): the
            // newer writes over the ones set apart then.
            Some(old) => {
                let mut m = Arc::unwrap_or_clone(old);
                m.absorb(&mem);
                m
            }
            None => mem,
        }));
        Ok(())
    }

    fn saver(&self) -> Saver {
        let levels = self.levels.clone();
        let sealed = self.sealed.clone();
        let side = Arc::clone(&self.side);
        Box::new(move |fs, dir, path, name| {
            let mut levels = levels.clone();
            let mut run = None;
            if let Some(m) = sealed.as_deref().filter(|m| !m.is_empty()) {
                // Tombstones kept while older runs may hold what they hide.
                let keep = !levels.is_empty();
                // `run-{name}-0`, or the first such name no file has: two
                // checkpoints may share an LSN (writes without the WAL
                // between them), and the earlier one's run is live.
                let mut file = format!("run-{name}-0");
                for n in 1.. {
                    if !fs.exists(&dir.join(&file))?
                        && !fs.exists(&dir.join(format!("{file}.tmp")))?
                    {
                        break;
                    }
                    file = format!("run-{name}-{n}");
                }
                let mut w = RunWriter::new(fs, dir, &file)?;
                for (k, v) in m.entries() {
                    if v.is_some() || keep {
                        w.add(k, v)?;
                    }
                }
                let ranges = if keep {
                    m.ranges.clone()
                } else {
                    Ranges::default()
                };
                run = w.finish(ranges)?;
                Self::put_first(&mut levels, run.clone());
            }
            crate::engines::write_file(fs, path, &levels.encode())?;
            let mut s = side.lock().unwrap_or_else(|e| e.into_inner());
            s.manifest = levels.names();
            s.saved = Some(run);
            Ok(())
        })
    }

    fn files(&self) -> Vec<String> {
        let mut names = self.current().names();
        names.extend(self.side().manifest.iter().cloned());
        names
    }

    fn job(&self) -> Option<Job> {
        let (tier, runs, bottom, place) = Self::plan(&self.current())?;
        Some(Box::new(move |room: &dyn JobRoom| {
            let inputs = runs.iter().map(|r| r.name.clone()).collect();
            let keep = !matches!(place, Place::Bottom);
            let mut all = runs;
            all.extend(bottom.iter().cloned());
            let name = room.name()?;
            let wrote = |n| room.wrote(n);
            let filter = room.filter();
            let run = merge_runs(
                room.fs(),
                room.dir(),
                &name,
                &all,
                keep,
                filter.as_deref().map(|f| f as &dyn LeafFilter),
                &wrote,
            )?;
            if run.is_none() && !room.wrote(0) {
                return Ok(None); // stopped
            }
            let done: Done = Box::new(Compacted {
                tier,
                inputs,
                bottom: bottom.map(|b| b.name.clone()),
                run,
                place,
            });
            Ok(Some(done))
        }))
    }

    fn compact_all(&self) -> Option<Job> {
        let levels = self.current();
        let runs: Vec<Arc<Run>> = levels.runs().cloned().collect();
        if runs.is_empty() {
            return None;
        }
        Some(Box::new(move |room: &dyn JobRoom| {
            let inputs = runs.iter().map(|r| r.name.clone()).collect();
            let name = room.name()?;
            let wrote = |n| room.wrote(n);
            let filter = room.filter();
            // Into the last level: its tombstones hide nothing older.
            let run = merge_runs(
                room.fs(),
                room.dir(),
                &name,
                &runs,
                false,
                filter.as_deref().map(|f| f as &dyn LeafFilter),
                &wrote,
            )?;
            if run.is_none() && !room.wrote(0) {
                return Ok(None); // stopped
            }
            let done: Done = Box::new(CompactedAll { inputs, run });
            Ok(Some(done))
        }))
    }

    fn spill(&self) -> Option<Job> {
        let m = &self.mem;
        if m.tail_bytes < SPILL {
            return None;
        }
        let (first, last) = (m.tail.first()?.0.clone(), m.tail.last()?.0.clone());
        // Below the memtable, the run must not be hidden by its range
        // tombstones, nor hide what the memtable set apart holds: neither
        // may touch its keys (a load into a fresh range never does).
        if m.ranges.0.iter().any(|(s, e)| *s <= last && *e > first)
            || self
                .sealed
                .as_ref()
                .is_some_and(|s| s.touches(&first, &last))
        {
            return None;
        }
        let tail = Arc::clone(&m.tail);
        Some(Box::new(move |room: &dyn JobRoom| {
            let name = room.name()?;
            let mut w = RunWriter::new(room.fs(), room.dir(), &name)?;
            for (k, v) in tail.iter() {
                w.add(k, v)?;
            }
            let run = w.finish(Ranges::default())?;
            let done: Done = Box::new(Spilled {
                n: tail.len(),
                last,
                run,
            });
            Ok(Some(done))
        }))
    }

    fn install(&mut self, done: Done) -> Result<()> {
        let c = match done.downcast::<Spilled>() {
            Ok(sp) => {
                self.settle();
                let t = &self.mem.tail;
                if t.len() >= sp.n && sp.n > 0 && t[sp.n - 1].0 == sp.last {
                    let tail = Arc::make_mut(&mut self.mem.tail);
                    let gone: usize = tail.drain(..sp.n).map(|(k, v)| entry_bytes(&k, &v)).sum();
                    self.mem.tail_bytes -= gone;
                    Self::put_first(&mut self.levels, sp.run);
                }
                return Ok(());
            }
            Err(d) => d,
        };
        let c = match c.downcast::<CompactedAll>() {
            Ok(all) => {
                self.settle();
                let l = &mut self.levels;
                // Every input still there (no other merge ran: the store
                // runs one at a time); the runs flushed since are newer
                // and stay above the one made of the inputs.
                let mut there: BTreeSet<&String> = l.runs().map(|r| &r.name).collect();
                if !all.inputs.iter().all(|n| there.remove(n)) {
                    return Ok(());
                }
                for t in &mut l.tiers {
                    t.retain(|r| !all.inputs.contains(&r.name));
                }
                l.bottom = all.run;
                while l.tiers.last().is_some_and(Vec::is_empty) {
                    l.tiers.pop();
                }
                return Ok(());
            }
            Err(d) => d,
        };
        let Ok(c) = c.downcast::<Compacted>() else {
            return Ok(());
        };
        self.settle();
        let l = &mut self.levels;
        // The inputs, as planned: the oldest runs of their tier (flushes
        // since went first), and the last level's run.
        let Some(t) = l.tiers.get(c.tier) else {
            return Ok(());
        };
        let n = c.inputs.len();
        let bottom = l.bottom.as_ref().map(|b| &b.name);
        let fits = t.len() >= n
            && t[t.len() - n..].iter().map(|r| &r.name).eq(c.inputs.iter())
            && match (&c.place, &c.bottom) {
                (_, Some(b)) => bottom == Some(b),
                (Place::Bottom, None) => bottom.is_none(),
                _ => true,
            };
        if !fits {
            return Ok(());
        }
        let keep = l.tiers[c.tier].len() - n;
        l.tiers[c.tier].truncate(keep);
        match c.place {
            Place::Tier(i) => {
                if let Some(r) = c.run {
                    l.tiers[i].insert(0, r);
                }
            }
            Place::Bottom => l.bottom = c.run,
            Place::NewTier => {
                if let Some(r) = c.run {
                    l.tiers.push(vec![r]);
                }
            }
        }
        while l.tiers.last().is_some_and(Vec::is_empty) {
            l.tiers.pop();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nucleus_platform::sim::SimPlatform;
    use nucleus_platform::{Platform, Rng, SplitMix64};

    use super::*;

    type Model = BTreeMap<Vec<u8>, Vec<u8>>;

    /// The keys the model test draws from: enough that the data outgrows
    /// a flush many times, so compaction makes every level.
    const KEYS: u64 = 4000;

    /// Keys shaped as the transaction layer's: a user key, `00 00`, a
    /// version — four to a user key.  In order with `i`.
    fn key(i: u64) -> Vec<u8> {
        let mut k = format!("k{:04}", i / 4).into_bytes();
        k.extend_from_slice(&[0, 0, (i % 4) as u8]);
        k
    }

    fn bound(rng: &SplitMix64) -> Bound<Vec<u8>> {
        match rng.below(3) {
            0 => Bound::Unbounded,
            1 => Bound::Included(key(rng.below(KEYS))),
            _ => Bound::Excluded(key(rng.below(KEYS))),
        }
    }

    fn borrow(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
        match b {
            Bound::Included(k) => Bound::Included(k.as_slice()),
            Bound::Excluded(k) => Bound::Excluded(k.as_slice()),
            Bound::Unbounded => Bound::Unbounded,
        }
    }

    fn collect(
        e: &LsmEngine,
        s: &Bound<Vec<u8>>,
        t: &Bound<Vec<u8>>,
        rev: bool,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut it = e.scan(borrow(s), borrow(t), rev).unwrap();
        let mut out = Vec::new();
        let (mut k, mut v) = (Vec::new(), Vec::new());
        while it.next_key_into(&mut k).unwrap() {
            it.value_into(&mut v).unwrap();
            out.push((k.clone(), v.clone()));
        }
        out
    }

    /// Batches [`collect_batched`] was given (the path is taken).
    static BATCHES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// A forward scan read a batch at a time where it can be
    /// ([`Entries::leaf_entries`]), each entry declined now and then (read
    /// on its own then, as the transaction layer reads a large value).
    fn collect_batched(
        e: &LsmEngine,
        s: &Bound<Vec<u8>>,
        t: &Bound<Vec<u8>>,
        rng: &SplitMix64,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut it = e.scan(borrow(s), borrow(t), false).unwrap();
        let mut out = Vec::new();
        let (mut k, mut prev, mut v) = (Vec::new(), Vec::new(), Vec::new());
        loop {
            let mut declined = false;
            let mut each = |p: &[u8], key: &[u8], val: Option<&[u8]>| {
                if rng.below(50) == 0 {
                    declined = true;
                    return Ok(false);
                }
                assert!(
                    out.last()
                        .is_none_or(|(l, _): &(Vec<u8>, _)| l.as_slice() == p)
                );
                out.push((key.to_vec(), val.expect("a value fits").to_vec()));
                Ok(true)
            };
            let got = it
                .leaf_entries(&mut k, &mut prev, usize::MAX, &mut each)
                .unwrap();
            if got.is_some() {
                BATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            match got {
                Some(true) if !declined => {}
                Some(false) => return out,
                Some(true) => {
                    // The declined entry, on its own.
                    assert!(it.next_key_into(&mut k).unwrap());
                    it.value_into(&mut v).unwrap();
                    out.push((k.clone(), v.clone()));
                    prev.clone_from(&k);
                }
                None => {
                    while it.next_key_into(&mut k).unwrap() {
                        it.value_into(&mut v).unwrap();
                        out.push((k.clone(), v.clone()));
                    }
                    return out;
                }
            }
        }
    }

    fn check(e: &LsmEngine, model: &Model, rng: &SplitMix64, ctx: &str) {
        for _ in 0..300 {
            let i = rng.below(KEYS);
            assert_eq!(
                e.get(&key(i)).unwrap().as_ref(),
                model.get(&key(i)),
                "{ctx}: get {i}"
            );
        }
        for _ in 0..20 {
            let (s, t) = (bound(rng), bound(rng));
            let want: Vec<(Vec<u8>, Vec<u8>)> = if empty_bounds(borrow(&s), borrow(&t)) {
                Vec::new()
            } else {
                model
                    .range::<[u8], _>((borrow(&s), borrow(&t)))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            };
            assert_eq!(collect(e, &s, &t, false), want, "{ctx}: scan {s:?} {t:?}");
            assert_eq!(
                collect_batched(e, &s, &t, rng),
                want,
                "{ctx}: batched {s:?} {t:?}"
            );
            let mut rev = collect(e, &s, &t, true);
            rev.reverse();
            assert_eq!(rev, want, "{ctx}: reverse scan {s:?} {t:?}");
        }
        // Cut into parts: inside the range, ascending, as many as asked.
        for parts in [2, 5, 9] {
            let (s, t) = (
                key(rng.below(KEYS / 2)),
                key(KEYS / 2 + rng.below(KEYS / 2)),
            );
            let cuts = e.split_keys(&s, Some(&t), parts, 1).unwrap();
            assert!(cuts.len() < parts, "{ctx}: {} cuts", cuts.len());
            assert!(
                cuts.windows(2).all(|w| w[0] < w[1]),
                "{ctx}: cuts out of order"
            );
            assert!(
                cuts.iter().all(|c| *c > s && *c < t),
                "{ctx}: a cut outside"
            );
        }
        // Within one prefix, as a point read reads a user key's versions:
        // from its first, or from one of them, up to the next user key.
        for _ in 0..100 {
            let i = rng.below(KEYS);
            let p = &key(i)[..5];
            let s = if rng.below(2) == 0 {
                Bound::Included([p, &[0, 0]].concat())
            } else {
                Bound::Included(key(i))
            };
            let t = Bound::Excluded([p, &[0, 1]].concat());
            let want: Vec<(Vec<u8>, Vec<u8>)> = model
                .range::<[u8], _>((borrow(&s), borrow(&t)))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            assert_eq!(collect(e, &s, &t, false), want, "{ctx}: versions of {p:?}");
        }
    }

    /// Jobs' room in a test: names counted up, no budget.
    struct TestRoom<'a> {
        fs: &'a dyn FileSystem,
        dir: &'a Path,
        n: std::cell::Cell<u64>,
    }

    impl JobRoom for TestRoom<'_> {
        fn fs(&self) -> &dyn FileSystem {
            self.fs
        }
        fn dir(&self) -> &Path {
            self.dir
        }
        fn name(&self) -> Result<String> {
            self.n.set(self.n.get() + 1);
            Ok(format!("run-c{}", self.n.get()))
        }
        fn wrote(&self, _bytes: u64) -> bool {
            true
        }
    }

    /// Random puts, deletes and range deletes against a model, with
    /// checkpoints (set apart, saved, taken in — and sometimes a save
    /// skipped, as a failed checkpoint leaves it), reloads from the
    /// manifest, and forks: the engine reads as the model throughout, and
    /// compaction leaves several levels.
    #[test]
    fn reads_as_a_model_through_flushes_compactions_and_reloads() {
        let mut deep = 0;
        let mut spills = 0;
        for seed in 1..=8u64 {
            let p = SimPlatform::new(seed);
            let fs = p.fs();
            let dir = Path::new("/lsm");
            fs.create_dir_all(dir).unwrap();
            let rng = SplitMix64::new(seed);
            let mut e = LsmEngine::new();
            let mut model = Model::new();
            let mut lsn = 0;
            let room = TestRoom {
                fs,
                dir,
                n: Default::default(),
            };
            for step in 0..400 {
                match rng.below(10) {
                    0..=5 => {
                        let n = 1 + rng.below(20);
                        let mut ops: Vec<(Vec<u8>, Val)> = (0..n)
                            .map(|_| {
                                let k = key(rng.below(KEYS));
                                let v = (rng.below(4) != 0)
                                    .then(|| vec![rng.below(256) as u8; rng.below(200) as usize]);
                                (k, v)
                            })
                            .collect();
                        ops.sort_by(|a, b| a.0.cmp(&b.0));
                        ops.dedup_by(|a, b| a.0 == b.0);
                        for (k, v) in &ops {
                            match v {
                                Some(v) => model.insert(k.clone(), v.clone()),
                                None => model.remove(k),
                            };
                        }
                        e.apply(&ops).unwrap();
                        // A tail grown past SPILL written out, as a bulk
                        // load's writer does.
                        while let Some(j) = e.spill() {
                            let d = j(&room).unwrap().expect("a spill");
                            e.install(d).unwrap();
                            spills += 1;
                        }
                    }
                    6 => {
                        // Narrow, so the data grows and the levels deepen.
                        let a = rng.below(KEYS);
                        let (s, t) = (key(a), key(a + rng.below(40)));
                        let gone: Vec<Vec<u8>> = model
                            .range::<[u8], _>((Bound::Included(&s[..]), Bound::Excluded(&t[..])))
                            .map(|(k, _)| k.clone())
                            .collect();
                        for k in gone {
                            model.remove(&k);
                        }
                        e.remove_range(&s, &t).unwrap();
                    }
                    7 | 8 => {
                        lsn += 1;
                        e.prepare().unwrap();
                        check(
                            &e,
                            &model,
                            &rng,
                            &format!("seed {seed} step {step} set apart"),
                        );
                        // Sometimes a compaction planned before the
                        // save and taken in after it.
                        let early = (rng.below(3) == 0).then(|| e.job()).flatten();
                        if rng.below(8) != 0 {
                            let path = dir.join(format!("m-{lsn}"));
                            e.saver()(fs, dir, &path, &format!("0-1-{lsn}")).unwrap();
                            check(&e, &model, &rng, &format!("seed {seed} step {step} saved"));
                            if let Some(j) = early
                                && let Some(d) = j(&room).unwrap()
                            {
                                e.install(d).unwrap();
                            }
                            while rng.below(4) != 0 {
                                let Some(j) = e.job() else { break };
                                if let Some(d) = j(&room).unwrap() {
                                    e.install(d).unwrap();
                                }
                                check(
                                    &e,
                                    &model,
                                    &rng,
                                    &format!("seed {seed} step {step} compacted"),
                                );
                            }
                            let (tiers, bottom) = e.shape();
                            if bottom && tiers.len() >= 2 {
                                deep += 1;
                            }
                            if rng.below(3) == 0 {
                                e = LsmEngine::load(fs, dir, &path).unwrap();
                            }
                        }
                        // A bulk load: keys ascending from a random one,
                        // batch after batch (into the memtable's tail when
                        // above what it holds), spilled as it grows.
                        if rng.below(3) == 0 {
                            let mut i = rng.below(KEYS);
                            for _ in 0..4 {
                                let n = 1 + rng.below(30);
                                let ops: Vec<(Vec<u8>, Val)> = (i..(i + n).min(KEYS))
                                    .map(|j| (key(j), Some(vec![j as u8; 8 + (j % 32) as usize])))
                                    .collect();
                                i += n;
                                for (k, v) in &ops {
                                    model.insert(k.clone(), v.clone().unwrap());
                                }
                                e.apply(&ops).unwrap();
                                while let Some(j) = e.spill() {
                                    let d = j(&room).unwrap().expect("a spill");
                                    e.install(d).unwrap();
                                    spills += 1;
                                }
                            }
                            check(&e, &model, &rng, &format!("seed {seed} step {step} load"));
                            while let Some(j) = e.job() {
                                if let Some(d) = j(&room).unwrap() {
                                    e.install(d).unwrap();
                                }
                            }
                        }
                    }
                    _ => {
                        let f = e.fork();
                        drop(f);
                    }
                }
                check(&e, &model, &rng, &format!("seed {seed} step {step}"));
            }
            assert!(!e.files().is_empty(), "seed {seed}: no runs");
        }
        // Compactions reached the last level with two tiers above it.
        assert!(deep > 0, "never a last level with two tiers above");
        assert!(spills > 0, "never a spill");
        let batches = BATCHES.load(std::sync::atomic::Ordering::Relaxed);
        assert!(batches > 0, "never a scan a batch at a time");
    }

    /// The size estimate (PLAN.md §M18 S3) against the bytes put: close
    /// for a wide range wherever the entries are — the memtable's map
    /// (past the entries summed one by one), its ascending tail, the runs
    /// a save and spills wrote — and nothing past the last key.
    #[test]
    fn approx_bytes_counts_memtables_and_runs() {
        let p = SimPlatform::new(3);
        let fs = p.fs();
        let dir = Path::new("/lsm");
        fs.create_dir_all(dir).unwrap();
        let rng = SplitMix64::new(3);
        let room = TestRoom {
            fs,
            dir,
            n: Default::default(),
        };
        let mut e = LsmEngine::new();
        let mut model: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        let k = |i: u64| format!("k{i:07}").into_bytes();
        let value = |rng: &SplitMix64| -> Vec<u8> {
            (0..20 + rng.below(200))
                .map(|_| rng.below(256) as u8)
                .collect()
        };
        let check = |e: &LsmEngine, model: &BTreeMap<Vec<u8>, usize>, ctx: &str| {
            let exact = |s: &[u8], t: Option<&[u8]>| -> u64 {
                let t = t.map_or(Bound::Unbounded, Bound::Excluded);
                model
                    .range::<[u8], _>((Bound::Included(s), t))
                    .map(|(k, v)| (k.len() + v) as u64)
                    .sum()
            };
            for _ in 0..50 {
                let a = rng.below(40_000);
                let b = a + rng.below(40_000 - a);
                let (s, t) = (k(a), (rng.below(5) != 0).then(|| k(b)));
                let want = exact(&s, t.as_deref());
                let got = e.approx_bytes(&s, t.as_deref()).unwrap().unwrap();
                if want > 200_000 {
                    let r = got as f64 / want as f64;
                    assert!((0.5..2.0).contains(&r), "{ctx}: {got} against {want}");
                }
            }
            let r = e.approx_bytes(b"", None).unwrap().unwrap() as f64 / exact(b"", None) as f64;
            assert!((0.7..1.5).contains(&r), "{ctx}: the whole {r}");
            assert_eq!(e.approx_bytes(b"z", None).unwrap(), Some(0), "{ctx}");
        };
        // In no order, one by one: the memtable's map.
        for _ in 0..10_000 {
            let (key, v) = (k(rng.below(40_000)), value(&rng));
            model.insert(key.clone(), v.len());
            e.apply(&[(key, Some(v))]).unwrap();
        }
        assert!(e.mem.points.len() > 2 * APPROX_POINTS, "not in the map");
        check(&e, &model, "in the map");
        // Saved: a run.
        e.prepare().unwrap();
        e.saver()(fs, dir, &dir.join("m-1"), "0-1-1").unwrap();
        // The run written, not yet taken in: the entries set apart counted.
        check(&e, &model, "saved, set apart");
        e.apply(&[]).unwrap();
        while let Some(j) = e.job() {
            if let Some(d) = j(&room).unwrap() {
                e.install(d).unwrap();
            }
        }
        assert!(!e.files().is_empty(), "no run written");
        assert!(e.mems().all(Memtable::is_empty), "entries left in memory");
        check(&e, &model, "saved");
        // Ascending past the last key: the tail, spilled.
        for i in 40_000..60_000u64 {
            let v = value(&rng);
            model.insert(k(i), v.len());
            e.apply(&[(k(i), Some(v))]).unwrap();
            while let Some(j) = e.spill() {
                let d = j(&room).unwrap().expect("a spill");
                e.install(d).unwrap();
            }
        }
        check(&e, &model, "loaded");
    }

    /// The block cache keeps within its bytes, finds what it holds, and
    /// gives a block used since the hand passed a second chance.
    #[test]
    fn the_block_cache_keeps_within_its_bytes() {
        let c = BlockCache::new(false);
        c.capacity
            .store(SHARDS * 10_000, std::sync::atomic::Ordering::Relaxed);
        let block = |n: usize| {
            let mut data = Vec::new();
            put_bytes(&mut data, &vec![b'k'; n]);
            data.push(1);
            Arc::new(Decoded::new(data).unwrap())
        };
        // One run's blocks: the shards they fall in each keep within
        // 10 000 bytes.
        for i in 0..2000u32 {
            c.put((1, i), block(900));
            if i % 3 == 0 {
                // Used: kept over the others as the hand passes.
                assert!(c.get((1, i)).is_some());
            }
        }
        for s in &c.shards {
            let s = s.read().unwrap();
            assert!(s.bytes <= 10_000, "a shard holds {}", s.bytes);
            assert_eq!(s.map.as_ref().map_or(0, |m| m.len()), s.slots.len());
            for (i, slot) in s.slots.iter().enumerate() {
                assert_eq!(s.map.as_ref().unwrap()[&slot.key], i);
            }
        }
        let held = (0..2000u32).filter(|&i| c.get((1, i)).is_some()).count();
        assert!(held > 100 && held < 200, "{held} held");
        let d = c.get((1, 1999)).expect("the last put is held");
        assert_eq!(d.key(0), &[b'k'; 900][..]);
        assert_eq!(d.value(0), None);
    }

    /// The filter: no false negatives, about 1 % false positives.
    #[test]
    fn the_filter_has_no_false_negatives_and_few_false_positives() {
        let keys: Vec<Vec<u8>> = (0..10_000u64)
            .map(|i| format!("key {i}").into_bytes())
            .collect();
        let hashes: Vec<u64> = keys.iter().map(|k| hash64(k)).collect();
        let b = Bloom::with_hashes(&hashes);
        assert!(hashes.iter().all(|&h| b.may(h)));
        let fp = (0..10_000u64)
            .filter(|i| b.may(hash64(format!("other {i}").as_bytes())))
            .count();
        assert!(fp < 300, "{fp} false positives in 10,000");
    }

    /// A run's damaged block or index is refused, not read wrong.
    #[test]
    fn a_damaged_run_is_refused() {
        let p = SimPlatform::new(5);
        let fs = p.fs();
        let dir = Path::new("/lsm");
        fs.create_dir_all(dir).unwrap();
        let mut w = RunWriter::new(fs, dir, "r").unwrap();
        for i in 0..2000 {
            w.add(&key(i), &Some(format!("value {i}").into_bytes()))
                .unwrap();
        }
        let r = w.finish(Ranges::default()).unwrap().unwrap();
        assert!(r.index.len() > 2);
        assert_eq!(
            r.lookup(&key(1500), hash64(&key(1500))).unwrap(),
            Some(Some(b"value 1500".to_vec()))
        );
        let f = fs.open(&dir.join("r"), OpenMode::ReadWrite).unwrap();
        f.write_at(b"\xff", r.index[1].offset + 7).unwrap();
        let at = r.index[1].first.clone();
        assert!(r.lookup(&at, hash64(&at)).is_err());
        let size = f.size().unwrap();
        f.write_at(b"\xff", size - FOOTER as u64 - 6).unwrap();
        assert!(Run::open(fs, dir, "r").is_err());
    }

    /// A key's prefix ends at its first `00 00`.
    #[test]
    fn prefixes_end_at_the_terminator() {
        assert_eq!(prefix(b"ab\0\0\x07\0\0"), b"ab\0\0");
        assert_eq!(prefix(b"a\0\xffb\0\0x"), b"a\0\xffb\0\0");
        assert_eq!(prefix(b"abc"), b"abc");
    }

    #[test]
    fn ranges_added_at_once_are_as_added_one_by_one() {
        let rng = nucleus_platform::SplitMix64::new(5);
        let key = |rng: &nucleus_platform::SplitMix64| vec![b'a' + rng.below(26) as u8];
        for _ in 0..500 {
            let mut one = Ranges::default();
            for _ in 0..rng.below(6) {
                let (s, e) = (key(&rng), key(&rng));
                one.add(&s, &e);
            }
            let mut all = one.clone();
            // Unsorted, overlapping, touching and empty ones among them.
            let new: Vec<(Vec<u8>, Vec<u8>)> =
                (0..rng.below(8)).map(|_| (key(&rng), key(&rng))).collect();
            for (s, e) in &new {
                one.add(s, e);
            }
            all.add_all(&new);
            assert_eq!(all, one, "{new:?}");
        }
    }

    #[test]
    fn ranges_join_and_cover() {
        let mut r = Ranges::default();
        r.add(b"c", b"e");
        r.add(b"a", b"b");
        r.add(b"d", b"g");
        r.add(b"b", b"c");
        assert_eq!(r.0, vec![(b"a".to_vec(), b"g".to_vec())]);
        r.add(b"x", b"z");
        assert!(
            r.covers(b"a")
                && r.covers(b"f")
                && !r.covers(b"g")
                && r.covers(b"y")
                && !r.covers(b"z")
        );
    }
}
