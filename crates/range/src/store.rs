//! The ranges of one branch on this node, as they are (PLAN.md §M18):
//! their descriptors in memory, loaded from their records, changed by
//! splits and merges — each a transaction over the records, made in
//! memory once it committed — and the range servers' check of a request.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use nucleus_kv::{Error, KeyLayout, Kv, KvTxn, Result, TxnOptions, prefix_end};

use crate::desc::{self, Descriptor};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn storage(msg: impl Into<String>) -> Error {
    Error::Storage(msg.into().into())
}

/// The ranges as they are, keyed by end key ([`desc::end_order`]).
#[derive(Default)]
struct Map {
    by_end: BTreeMap<Vec<u8>, Arc<Descriptor>>,
    by_id: BTreeMap<u64, Arc<Descriptor>>,
}

impl Map {
    fn insert(&mut self, d: Arc<Descriptor>) {
        self.by_id.insert(d.id, Arc::clone(&d));
        self.by_end.insert(d.order(), d);
    }

    fn remove(&mut self, d: &Descriptor) {
        self.by_id.remove(&d.id);
        self.by_end.remove(&d.order());
    }

    fn holding(&self, key: &[u8]) -> Option<&Arc<Descriptor>> {
        self.by_end
            .range((Bound::Excluded(desc::key_order(key)), Bound::Unbounded))
            .next()
            .map(|(_, d)| d)
    }
}

/// The ranges of one branch.
pub struct RangeStore {
    kv: Arc<dyn Kv>,
    map: RwLock<Map>,
    /// Splits and merges one at a time.
    changing: Mutex<()>,
    /// Splits and merges made since it opened.
    made: [AtomicU64; 2],
    /// Where a range may end, as the layer above says (none: anywhere).
    layout: RwLock<Option<Arc<dyn KeyLayout>>>,
}

/// A request's range, refused: the range holding its key now.
#[derive(Debug)]
pub struct Mismatch(pub Arc<Descriptor>);

/// When ranges split and merge by size (PLAN.md §M18 S3): a range past
/// `split` bytes is split; one below `merge` is merged with the next when
/// the two hold under `merged` — the gap between them (hysteresis) keeps a
/// merged range from splitting again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sizes {
    /// A range past these bytes is split.
    pub split: u64,
    /// A range below these bytes is merged with the next ...
    pub merge: u64,
    /// ... when the two hold fewer than these.
    pub merged: u64,
}

impl Sizes {
    /// 256 MiB, 64 MiB, 128 MiB (TiKV's region size since 8.4; CockroachDB's
    /// are 512 and 128): revisited by §M19's snapshot measurements.
    pub const DEFAULT: Self = Self::split_past(256 << 20);

    /// Splits past `split` bytes; merges below a quarter of it into under
    /// half of it.
    pub const fn split_past(split: u64) -> Self {
        Self {
            split,
            merge: split / 4,
            merged: split / 2,
        }
    }
}

impl Default for Sizes {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// What a pass of [`RangeStore::balance`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Balanced {
    /// Ranges split.
    pub splits: u64,
    /// Ranges merged into the one before.
    pub merges: u64,
}

impl std::ops::AddAssign for Balanced {
    fn add_assign(&mut self, o: Self) {
        self.splits += o.splits;
        self.merges += o.merges;
    }
}

/// The most boundaries a size split weighs ([`RangeStore::split_key`]);
/// more are thinned evenly.
const SPLIT_CANDIDATES: usize = 64;

impl RangeStore {
    /// The ranges of `kv`'s branch, read from their records — the first
    /// one written when there are none (a database that never had any),
    /// kept in memory alone on a replica, which writes nothing.
    pub fn open(kv: Arc<dyn Kv>) -> Result<Self> {
        let mut map = Map::default();
        let mut t = kv.begin(TxnOptions::default())?;
        for r in t.scan(
            Bound::Included(desc::META),
            prefix_end(desc::META)
                .as_deref()
                .map_or(Bound::Unbounded, Bound::Excluded),
        )? {
            let (k, v) = r?;
            let d = Descriptor::decode(&v).map_err(storage)?;
            if k != d.meta_key() {
                return Err(storage("a range's record is not under its end key"));
            }
            map.insert(Arc::new(d));
        }
        if map.by_end.is_empty() {
            let first = Descriptor::whole(1, 1);
            if !kv.is_replica() {
                t.put(desc::NEXT_ID_KEY, &2u64.to_be_bytes())?;
                t.put(&first.meta_key(), &first.encode())?;
                t.commit()?;
            }
            map.insert(Arc::new(first));
        } else {
            t.rollback();
        }
        check_cover(&map)?;
        Ok(Self {
            kv,
            map: RwLock::new(map),
            changing: Mutex::new(()),
            made: [AtomicU64::new(0), AtomicU64::new(0)],
            layout: RwLock::new(None),
        })
    }

    /// Where a range may end from now on: splits round down to a unit's
    /// start, merges keep the layout's forced boundaries.
    pub fn set_layout(&self, layout: Arc<dyn KeyLayout>) {
        *self.layout.write().unwrap_or_else(|e| e.into_inner()) = Some(layout);
    }

    pub(crate) fn layout(&self) -> Option<Arc<dyn KeyLayout>> {
        self.layout
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Whether its database is a replica, which writes no records.
    pub fn is_replica(&self) -> bool {
        self.kv.is_replica()
    }

    /// The splits and the merges made since it opened.
    pub fn made(&self) -> (u64, u64) {
        (
            self.made[0].load(Ordering::Relaxed),
            self.made[1].load(Ordering::Relaxed),
        )
    }

    /// The range holding `key` (the meta lookup's answer, on one node).
    pub fn holding(&self, key: &[u8]) -> Arc<Descriptor> {
        let m = self.map.read().unwrap_or_else(|e| e.into_inner());
        Arc::clone(m.holding(key).expect("the ranges cover every key"))
    }

    /// Every range, in key order.
    pub fn ranges(&self) -> Vec<Arc<Descriptor>> {
        let m = self.map.read().unwrap_or_else(|e| e.into_inner());
        m.by_end.values().cloned().collect()
    }

    /// A range server's check: range `id` at `generation` still is (its
    /// keys unchanged); else the range now holding `key`.
    pub fn serve(&self, id: u64, generation: u64, key: &[u8]) -> std::result::Result<(), Mismatch> {
        let m = self.map.read().unwrap_or_else(|e| e.into_inner());
        match m.by_id.get(&id) {
            Some(d) if d.generation == generation => Ok(()),
            _ => Err(Mismatch(Arc::clone(
                m.holding(key).expect("the ranges cover every key"),
            ))),
        }
    }

    /// Splits the range holding `at` there — at the start of the unit
    /// holding `at`, with a layout — the left keeping its id, the right
    /// taking a new one, both a generation on.  `sticky`: set by hand.
    /// The two ranges; `None` when a range starts there already (made
    /// sticky if asked).
    pub fn split(
        &self,
        at: &[u8],
        sticky: bool,
    ) -> Result<Option<(Arc<Descriptor>, Arc<Descriptor>)>> {
        self.cut(at, sticky, false)
    }

    /// Makes a range start at `at` that no merge takes away (a route's
    /// boundary): a split there, or the range starting there marked.
    pub fn split_forced(&self, at: &[u8]) -> Result<()> {
        self.cut(at, false, true).map(drop)
    }

    fn cut(
        &self,
        at: &[u8],
        sticky: bool,
        forced: bool,
    ) -> Result<Option<(Arc<Descriptor>, Arc<Descriptor>)>> {
        let _one = lock(&self.changing);
        let mut t = self.kv.begin(TxnOptions::default())?;
        let rounded;
        let at = match self.layout() {
            Some(l) if !forced => {
                rounded = l.unit_start(t.as_ref(), at)?;
                rounded.as_slice()
            }
            _ => at,
        };
        if at.is_empty() || at.starts_with(desc::PREFIX) {
            t.rollback();
            return Ok(None);
        }
        let old = self.holding(at);
        if old.start.as_slice() == at {
            t.rollback();
            if (sticky && !old.sticky) || (forced && !old.forced) {
                let d = Descriptor {
                    sticky: old.sticky || sticky,
                    forced: old.forced || forced,
                    ..(*old).clone()
                };
                self.write(&[], &[&d])?;
                let mut m = self.map.write().unwrap_or_else(|e| e.into_inner());
                m.insert(Arc::new(d));
            }
            return Ok(None);
        }
        let id = next_id(t.as_mut())?;
        let left = Descriptor {
            id: old.id,
            start: old.start.clone(),
            end: Some(at.to_vec()),
            generation: old.generation + 1,
            sticky: old.sticky,
            forced: old.forced,
        };
        let right = Descriptor {
            id,
            start: at.to_vec(),
            end: old.end.clone(),
            generation: old.generation + 1,
            sticky,
            forced,
        };
        t.put(&left.meta_key(), &left.encode())?;
        // The right's record replaces the old one (the same end key).
        t.put(&right.meta_key(), &right.encode())?;
        t.commit()?;
        let (left, right) = (Arc::new(left), Arc::new(right));
        let mut m = self.map.write().unwrap_or_else(|e| e.into_inner());
        m.remove(&old);
        m.insert(Arc::clone(&left));
        m.insert(Arc::clone(&right));
        self.made[0].fetch_add(1, Ordering::Relaxed);
        Ok(Some((left, right)))
    }

    /// Merges the range holding `key` with the one after it — the left
    /// consumes the right (CockroachDB's merge), keeping its id, a
    /// generation past both.  `None`: it is the last range, the next one's
    /// start is forced (a route's, or the layout's), or it was split there
    /// by hand and `force` is not set.
    pub fn merge(&self, key: &[u8], force: bool) -> Result<Option<Arc<Descriptor>>> {
        let _one = lock(&self.changing);
        let left = self.holding(key);
        let Some(end) = left.end.clone() else {
            return Ok(None);
        };
        let right = self.holding(&end);
        if right.forced || (right.sticky && !force) {
            return Ok(None);
        }
        let mut t = self.kv.begin(TxnOptions::default())?;
        if let Some(l) = self.layout()
            && l.boundaries(t.as_ref(), &left.start, right.end.as_deref())?
                .iter()
                .any(|(k, forced)| *forced && *k == right.start)
        {
            t.rollback();
            return Ok(None);
        }
        let merged = Descriptor {
            id: left.id,
            start: left.start.clone(),
            end: right.end.clone(),
            generation: left.generation.max(right.generation) + 1,
            sticky: left.sticky,
            forced: left.forced,
        };
        t.delete(&left.meta_key())?;
        t.put(&merged.meta_key(), &merged.encode())?;
        t.commit()?;
        let merged = Arc::new(merged);
        let mut m = self.map.write().unwrap_or_else(|e| e.into_inner());
        m.remove(&left);
        m.remove(&right);
        m.insert(Arc::clone(&merged));
        self.made[1].fetch_add(1, Ordering::Relaxed);
        Ok(Some(merged))
    }

    /// Lets merges take the start of the range beginning at `at` again:
    /// whether one began there, sticky.
    pub fn unsplit(&self, at: &[u8]) -> Result<bool> {
        let _one = lock(&self.changing);
        let d = self.holding(at);
        if d.start.as_slice() != at || !d.sticky {
            return Ok(false);
        }
        let d = Descriptor {
            sticky: false,
            ..(*d).clone()
        };
        self.write(&[], &[&d])?;
        let mut m = self.map.write().unwrap_or_else(|e| e.into_inner());
        m.insert(Arc::new(d));
        Ok(true)
    }

    /// About how many bytes range `d` holds, as stored
    /// ([`KvTxn::approx_bytes`]); `None`: the store cannot tell.
    pub fn size(&self, d: &Descriptor) -> Result<Option<u64>> {
        let t = self.kv.begin(TxnOptions::read_only())?;
        t.approx_bytes(&d.start, d.end.as_deref())
    }

    /// One pass of the periodic size check (PLAN.md §M18 S3; TiKV's split
    /// checker and PD's merges, FoundationDB's data distributor): each
    /// range past `sizes.split` split once ([`split_key`](Self::split_key)
    /// says where), then from the first range on, one below `sizes.merge`
    /// merged with the next while the two hold under `sizes.merged` —
    /// across a table's start too (small tables share a range), never
    /// across a forced or sticky one.  Sizes are estimates read from the
    /// store's indexes; nothing is counted on a commit.  A replica's
    /// ranges are its primary's to change: nothing.
    pub fn balance(&self, sizes: Sizes) -> Result<Balanced> {
        let mut done = Balanced::default();
        if self.is_replica() {
            return Ok(done);
        }
        for d in self.ranges() {
            if let Some(n) = self.size(&d)?
                && n > sizes.split
                && let Some(at) = self.split_key(&d)?
                && self.split(&at, false)?.is_some()
            {
                done.splits += 1;
            }
        }
        let mut at = Vec::new();
        loop {
            let left = self.holding(&at);
            let Some(end) = left.end.clone() else {
                break;
            };
            let right = self.holding(&end);
            let small = !right.forced
                && !right.sticky
                && match (self.size(&left)?, self.size(&right)?) {
                    (Some(l), Some(r)) => l < sizes.merge && l + r < sizes.merged,
                    _ => false,
                };
            if small && self.merge(&left.start, false)?.is_some() {
                done.merges += 1;
                // The merged range may take its next neighbour too.
                at.clone_from(&left.start);
                continue;
            }
            at = end;
        }
        Ok(done)
    }

    /// Where range `d` splits by size: tables first — at the boundary of
    /// the layer above (a table's start) that balances it best, any with
    /// bytes on both sides, so a large table comes apart from the small
    /// ones beside it (CockroachDB's and Spanner's splits keep tables
    /// apart; here small tables may share a range, merged) — else, within
    /// one table, about its middle by bytes (the store's
    /// [`KvTxn::split_points_fine`]), which [`split`](Self::split) rounds
    /// down to a unit's start.  `None`: nowhere (a range of one leaf).
    pub fn split_key(&self, d: &Descriptor) -> Result<Option<Vec<u8>>> {
        let t = self.kv.begin(TxnOptions::read_only())?;
        let end = d.end.as_deref();
        if let Some(l) = self.layout() {
            let mut cuts: Vec<Vec<u8>> = l
                .boundaries(t.as_ref(), &d.start, end)?
                .into_iter()
                .map(|(k, _)| k)
                .filter(|k| *k > d.start && end.is_none_or(|e| k.as_slice() < e))
                .collect();
            if cuts.len() > SPLIT_CANDIDATES {
                let n = cuts.len();
                cuts = (0..SPLIT_CANDIDATES)
                    .map(|j| std::mem::take(&mut cuts[j * n / SPLIT_CANDIDATES]))
                    .collect();
            }
            // The bytes left of each cut, from the pieces between them.
            let mut left = Vec::with_capacity(cuts.len());
            let mut sum = 0u64;
            let mut from = d.start.as_slice();
            for c in &cuts {
                sum += t.approx_bytes(from, Some(c))?.unwrap_or(0);
                left.push(sum);
                from = c;
            }
            let total = sum + t.approx_bytes(from, end)?.unwrap_or(0);
            let best = cuts
                .iter()
                .zip(&left)
                .map(|(c, &l)| (l.min(total - l), c))
                .max_by_key(|(smaller, _)| *smaller);
            if let Some((smaller, c)) = best
                && smaller > 0
            {
                return Ok(Some(c.clone()));
            }
        }
        Ok(t.split_points_fine(&d.start, end, 2)?.into_iter().next())
    }

    fn write(&self, delete: &[&Descriptor], put: &[&Descriptor]) -> Result<()> {
        let mut t = self.kv.begin(TxnOptions::default())?;
        for d in delete {
            t.delete(&d.meta_key())?;
        }
        for d in put {
            t.put(&d.meta_key(), &d.encode())?;
        }
        t.commit()?;
        Ok(())
    }

    /// The ranges as their records hold them, checked against memory:
    /// what a test reads after each change.
    pub fn check(&self) -> Result<()> {
        let fresh = Self::open(Arc::clone(&self.kv))?;
        let ours = self.ranges();
        let theirs = fresh.ranges();
        if ours != theirs {
            return Err(storage(format!(
                "the ranges in memory differ from their records: {ours:?} against {theirs:?}"
            )));
        }
        // None starts inside a unit.
        if let Some(l) = self.layout() {
            let t = self.kv.begin(TxnOptions::read_only())?;
            for d in &ours[1..] {
                if d.forced {
                    continue;
                }
                let s = l.unit_start(t.as_ref(), &d.start)?;
                if s != d.start {
                    return Err(storage(format!(
                        "range {} starts inside a unit: at {:?}, the unit at {s:?}",
                        d.id, d.start
                    )));
                }
            }
        }
        Ok(())
    }
}

fn next_id(t: &mut dyn KvTxn) -> Result<u64> {
    let id = match t.get(desc::NEXT_ID_KEY)? {
        Some(v) => u64::from_be_bytes(
            v.as_slice()
                .try_into()
                .map_err(|_| storage("the next range id is unreadable"))?,
        ),
        None => 2,
    };
    t.put(desc::NEXT_ID_KEY, &(id + 1).to_be_bytes())?;
    Ok(id)
}

/// The ranges cover every key once: the first starts at the empty key,
/// each next where the one before ends, the last has no end.
fn check_cover(m: &Map) -> Result<()> {
    let mut at: Option<Vec<u8>> = Some(Vec::new());
    for d in m.by_end.values() {
        if at.as_deref() != Some(d.start.as_slice()) {
            return Err(storage(format!(
                "the ranges do not cover the keys: one starts at {:?} after one ending at {at:?}",
                d.start
            )));
        }
        if d.end.as_deref().is_some_and(|e| e <= d.start.as_slice()) {
            return Err(storage(format!("an empty range: {d:?}")));
        }
        at.clone_from(&d.end);
    }
    if at.is_some() {
        return Err(storage("the last range has an end"));
    }
    Ok(())
}
