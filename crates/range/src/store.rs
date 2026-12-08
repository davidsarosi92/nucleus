// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The ranges of one branch on this node, as they are (PLAN.md §M18):
//! their descriptors in memory, loaded from their records, changed by
//! splits and merges — each a transaction over the records, made in
//! memory once it committed — and the range servers' check of a request.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Instant;

use nucleus_kv::{Error, KeyLayout, Kv, KvTxn, Result, TxnOptions, prefix_end};

use crate::desc::{self, Descriptor};
use crate::load::{Load, LoadRules, Verdict};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn storage(msg: impl Into<String>) -> Error {
    Error::Storage(msg.into().into())
}

/// The ranges as they are, keyed by end key ([`desc::end_order`]); by id
/// each with its load, counted afresh from each change.
#[derive(Default)]
struct Map {
    by_end: BTreeMap<Vec<u8>, Arc<Descriptor>>,
    by_id: BTreeMap<u64, (Arc<Descriptor>, Arc<Load>)>,
}

impl Map {
    fn insert(&mut self, d: Arc<Descriptor>) {
        self.by_id
            .insert(d.id, (Arc::clone(&d), Arc::new(Load::default())));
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

/// The ranges as of one change, for routing without a lock (PLAN.md §M18
/// S5): in key order, each with its load; `epoch` the change's.
pub(crate) struct View {
    pub(crate) epoch: u64,
    ranges: Vec<(Arc<Descriptor>, Arc<Load>)>,
    /// The ranges' ends but the last's, one after another in one buffer
    /// (the `i`th at `at[i]..at[i + 1]`).
    ends: Vec<u8>,
    at: Vec<u32>,
    /// What every end begins with, and each end's next eight bytes past
    /// it as a big-endian word (zeros past its end): searched first,
    /// branch-free; a word's order is its end's where the words differ.
    common: Vec<u8>,
    words: Vec<u64>,
}

/// Up to eight bytes of `b` from `from` as a big-endian word, zeros past
/// its end.
fn word(b: &[u8], from: usize) -> u64 {
    let mut w = [0u8; 8];
    if from < b.len() {
        let n = (b.len() - from).min(8);
        w[..n].copy_from_slice(&b[from..from + n]);
    }
    u64::from_be_bytes(w)
}

impl View {
    fn of(m: &Map, epoch: u64) -> Self {
        let ranges: Vec<(Arc<Descriptor>, Arc<Load>)> = m
            .by_end
            .values()
            .map(|d| (Arc::clone(d), Arc::clone(&m.by_id[&d.id].1)))
            .collect();
        let (mut ends, mut at) = (Vec::new(), vec![0u32]);
        let mut common: Option<&[u8]> = None;
        for (d, _) in &ranges {
            if let Some(e) = &d.end {
                ends.extend_from_slice(e);
                at.push(u32::try_from(ends.len()).unwrap_or(u32::MAX));
                common = Some(match common {
                    None => e,
                    Some(c) => &c[..c.iter().zip(e).take_while(|(a, b)| a == b).count()],
                });
            }
        }
        let common = common.unwrap_or_default().to_vec();
        let words = ranges
            .iter()
            .filter_map(|(d, _)| d.end.as_deref())
            .map(|e| word(e, common.len()))
            .collect();
        Self {
            epoch,
            ranges,
            ends,
            at,
            common,
            words,
        }
    }

    fn end(&self, i: usize) -> &[u8] {
        &self.ends[self.at[i] as usize..self.at[i + 1] as usize]
    }

    /// The range holding `key`, and its load: the first whose end is
    /// past it (the last has none).
    pub(crate) fn holding(&self, key: &[u8]) -> &(Arc<Descriptor>, Arc<Load>) {
        &self.ranges[self.index(key)]
    }

    /// [`holding`](Self::holding)'s place among the ranges.
    pub(crate) fn index(&self, key: &[u8]) -> usize {
        let n = self.words.len();
        let c = self.common.len();
        if key.len() < c || key[..c] != self.common[..] {
            // Below or above every end at once.
            return if key < self.common.as_slice() { 0 } else { n };
        }
        // The first end whose word is not below the key's (branch-free
        // halving), then past those of the same word whose ends are not
        // past the key.
        if n == 0 {
            return 0;
        }
        let kw = word(key, c);
        let (mut base, mut size) = (0usize, n);
        while size > 1 {
            let half = size / 2;
            let mid = base + half;
            base = if self.words[mid] < kw { mid } else { base };
            size -= half;
        }
        let mut i = base + usize::from(self.words[base] < kw);
        while i < n && self.words[i] == kw && self.end(i) <= key {
            i += 1;
        }
        i
    }

    /// Range `i` and its load, if there is one.
    pub(crate) fn range(&self, i: usize) -> Option<&(Arc<Descriptor>, Arc<Load>)> {
        self.ranges.get(i)
    }

    /// Whether range `i` holds `key`, by the view's own ends (no
    /// descriptor's keys followed).
    pub(crate) fn holds(&self, i: usize, key: &[u8]) -> bool {
        let n = self.words.len();
        i <= n && (i == 0 || self.end(i - 1) <= key) && (i == n || key < self.end(i))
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
    /// Ranges a load split made, kept from merges until then (in memory:
    /// a restart lets them merge).
    held: Mutex<BTreeMap<u64, Instant>>,
    /// Raised by every change of the ranges, once its [`View`] is out:
    /// a router whose view is of this epoch knows every range it names is
    /// as it was — each one's generation unchanged — from one load of a
    /// word no request writes.
    epoch: AtomicU64,
    view: RwLock<Arc<View>>,
    /// Unique in the process: the key of a thread's views.
    id: u64,
}

static STORES: AtomicU64 = AtomicU64::new(0);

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
    /// Ranges split, by size or by load.
    pub splits: u64,
    /// Of them, by load.
    pub load_splits: u64,
    /// Hot ranges a load split would not spread (one direction, requests
    /// crossing every cut, one key holding the load) ...
    pub refused: u64,
    /// ... and why, the last of them.
    pub refusal: Option<&'static str>,
    /// Ranges merged into the one before.
    pub merges: u64,
}

impl Balanced {
    /// Whether it changed the ranges.
    pub fn changed(&self) -> bool {
        self.splits + self.merges > 0
    }
}

impl std::ops::AddAssign for Balanced {
    fn add_assign(&mut self, o: Self) {
        self.splits += o.splits;
        self.load_splits += o.load_splits;
        self.refused += o.refused;
        self.refusal = o.refusal.or(self.refusal);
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
        let view = RwLock::new(Arc::new(View::of(&map, 1)));
        Ok(Self {
            kv,
            epoch: AtomicU64::new(1),
            view,
            map: RwLock::new(map),
            changing: Mutex::new(()),
            made: [AtomicU64::new(0), AtomicU64::new(0)],
            layout: RwLock::new(None),
            held: Mutex::new(BTreeMap::new()),
            id: STORES.fetch_add(1, Ordering::Relaxed),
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

    /// The ranges changed (`m` held for writing): their view out, then the
    /// epoch raised.
    fn publish(&self, m: &Map) {
        let epoch = self.epoch.load(Ordering::Relaxed) + 1;
        *self.view.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(View::of(m, epoch));
        self.epoch.store(epoch, Ordering::Release);
    }

    /// The epoch of the ranges now ([`View`]).
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Unique among the stores of the process.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// The ranges now, for a router.
    pub(crate) fn view(&self) -> Arc<View> {
        Arc::clone(&self.view.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// [`serve`](Self::serve) or [`serve_scan`](Self::serve_scan), as a
    /// router with a stale view asks it.
    pub(crate) fn serve_as(
        &self,
        d: &Descriptor,
        key: &[u8],
        span: Option<Option<&[u8]>>,
    ) -> std::result::Result<(), Mismatch> {
        self.serve_request(d.id, d.generation, key, span)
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
    /// keys unchanged) — the request counted in its load; else the range
    /// now holding `key`.
    pub fn serve(&self, id: u64, generation: u64, key: &[u8]) -> std::result::Result<(), Mismatch> {
        self.serve_request(id, generation, key, None)
    }

    /// [`serve`](Self::serve) for a scan from `key` to `end` (`None`: on
    /// past the range's end), which a load split weighs as crossing the
    /// cuts inside it.
    pub fn serve_scan(
        &self,
        id: u64,
        generation: u64,
        key: &[u8],
        end: Option<&[u8]>,
    ) -> std::result::Result<(), Mismatch> {
        self.serve_request(id, generation, key, Some(end))
    }

    fn serve_request(
        &self,
        id: u64,
        generation: u64,
        key: &[u8],
        span: Option<Option<&[u8]>>,
    ) -> std::result::Result<(), Mismatch> {
        let m = self.map.read().unwrap_or_else(|e| e.into_inner());
        match m.by_id.get(&id) {
            Some((d, load)) if d.generation == generation => {
                load.note(key, span);
                Ok(())
            }
            _ => Err(Mismatch(Arc::clone(
                m.holding(key).expect("the ranges cover every key"),
            ))),
        }
    }

    /// Range `id`'s requests a second at the last pass of the check
    /// (`None`: no such range).
    pub fn load(&self, id: u64) -> Option<f64> {
        let m = self.map.read().unwrap_or_else(|e| e.into_inner());
        m.by_id.get(&id).map(|(_, l)| l.rate())
    }

    fn load_of(&self, id: u64) -> Option<Arc<Load>> {
        let m = self.map.read().unwrap_or_else(|e| e.into_inner());
        m.by_id.get(&id).map(|(_, l)| Arc::clone(l))
    }

    /// Ranges `ids`, just made, counted from `now` ([`Load::begin`]).
    fn begun(&self, ids: &[u64], now: Instant, hot: bool) {
        for &id in ids {
            if let Some(l) = self.load_of(id) {
                l.begin(now, hot);
            }
        }
    }

    fn is_held(&self, id: u64, now: Instant) -> bool {
        let mut h = lock(&self.held);
        match h.get(&id) {
            Some(&until) if until > now => true,
            Some(_) => {
                h.remove(&id);
                false
            }
            None => false,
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
                self.publish(&m);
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
        self.publish(&m);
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
        self.publish(&m);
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
        self.publish(&m);
        Ok(true)
    }

    /// About how many bytes range `d` holds, as stored
    /// ([`KvTxn::approx_bytes`]); `None`: the store cannot tell.
    pub fn size(&self, d: &Descriptor) -> Result<Option<u64>> {
        let t = self.kv.begin(TxnOptions::read_only())?;
        t.approx_bytes(&d.start, d.end.as_deref())
    }

    /// One pass of the periodic check (PLAN.md §M18 S3, S4; TiKV's split
    /// checker and PD's merges, FoundationDB's data distributor): each
    /// range's load taken — one hot two passes in a row split where its
    /// sample says, in up to `load.parts` parts, which are kept from
    /// merges for `load.hold` — else one past `sizes.split` split once by
    /// size ([`split_key`](Self::split_key) says where); then from the
    /// first range on, one below `sizes.merge` merged with the next while
    /// the two hold under `sizes.merged` and serve under half the load
    /// threshold — across a table's start too (small tables share a
    /// range), never across a forced or sticky one.  Sizes are estimates
    /// read from the store's indexes, loads requests its servers counted;
    /// nothing is added to a commit.  A replica's ranges are its
    /// primary's to change: nothing.
    pub fn balance(&self, sizes: Sizes, load: LoadRules) -> Result<Balanced> {
        self.balance_at(sizes, load, Instant::now())
    }

    /// [`balance`](Self::balance) as at `now` (a test's clock): the load
    /// rates are the requests counted since the last pass over the time
    /// between them.
    pub fn balance_at(&self, sizes: Sizes, load: LoadRules, now: Instant) -> Result<Balanced> {
        let mut done = Balanced::default();
        if self.is_replica() {
            return Ok(done);
        }
        for d in self.ranges() {
            // Load first (PLAN.md §M18 S4): every range's rate is taken
            // each pass, a hot one's split where its sample says.
            if let Some(l) = self.load_of(d.id) {
                match l.pass(now, &load, &d.start) {
                    Verdict::Split(cuts) => {
                        let mut made = false;
                        for c in cuts {
                            if let Some((left, right)) = self.split(&c, false)? {
                                self.begun(&[left.id, right.id], now, true);
                                let until = now + load.hold;
                                let mut h = lock(&self.held);
                                h.insert(left.id, until);
                                h.insert(right.id, until);
                                done.splits += 1;
                                done.load_splits += 1;
                                made = true;
                            }
                        }
                        if made {
                            continue;
                        }
                    }
                    Verdict::Refused(why) => {
                        done.refused += 1;
                        done.refusal = Some(why);
                    }
                    Verdict::Cool | Verdict::Warm => {}
                }
            }
            if let Some(n) = self.size(&d)?
                && n > sizes.split
                && let Some(at) = self.split_key(&d)?
                && let Some((left, right)) = self.split(&at, false)?
            {
                self.begun(&[left.id, right.id], now, false);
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
            // Cool enough together: under half the load threshold (the
            // merged range is not split by load again at once).
            let cool = !load.on()
                || self.load(left.id).unwrap_or(0.0) + self.load(right.id).unwrap_or(0.0)
                    < load.per_second / 2.0;
            let small = !right.forced
                && !right.sticky
                && cool
                && !self.is_held(left.id, now)
                && !self.is_held(right.id, now)
                && match (self.size(&left)?, self.size(&right)?) {
                    (Some(l), Some(r)) => l < sizes.merge && l + r < sizes.merged,
                    _ => false,
                };
            if small && let Some(m) = self.merge(&left.start, false)? {
                self.begun(&[m.id], now, false);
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

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_kv::{Database, Options};
    use nucleus_platform::{Rng, SplitMix64};

    /// The view's search against a walk over the ranges: ends sharing
    /// long prefixes, of every length, keys on them and between.
    #[test]
    fn the_views_search_is_a_walks() {
        let rng = SplitMix64::new(5);
        for round in 0..300 {
            let kv: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::default()).unwrap());
            let s = RangeStore::open(kv).unwrap();
            let alphabet = [b'a', b'b', 0u8, 0xff];
            let draw = || -> Vec<u8> {
                let mut k = if round % 2 == 0 {
                    b"prefix-common/".to_vec()
                } else {
                    Vec::new()
                };
                for _ in 0..rng.below(12) {
                    k.push(alphabet[rng.below(4) as usize]);
                }
                k
            };
            for _ in 0..rng.below(40) {
                let k = draw();
                if !k.is_empty() && !k.starts_with(desc::PREFIX) {
                    s.split(&k, false).unwrap();
                }
            }
            let v = s.view();
            for _ in 0..300 {
                let k = draw();
                let want = s.holding(&k);
                assert_eq!(v.holding(&k).0.id, want.id, "{k:?}");
                let i = v.index(&k);
                assert!(v.holds(i, &k));
                assert!(i == 0 || !v.holds(i - 1, &k));
                assert!(!v.holds(i + 1, &k));
                assert!(want.contains(&k));
            }
        }
    }

    /// The router's steps timed apart over 1000 ranges: the view's search
    /// and a request counted (PLAN.md §M18 S5).  Run by hand.
    #[test]
    #[ignore = "a measurement: run by hand"]
    fn route_steps_cost() {
        let kv: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::default()).unwrap());
        let s = RangeStore::open(kv).unwrap();
        let key = |n: u64| format!("user{n:012}").into_bytes();
        for i in 1..1000u64 {
            s.split(&key(i * 1000), false).unwrap();
        }
        let v = s.view();
        let rng = SplitMix64::new(1);
        let keys: Vec<Vec<u8>> = (0..1_000_000).map(|_| key(rng.below(1_000_000))).collect();
        for _ in 0..3 {
            let t = Instant::now();
            let mut sum = 0u64;
            for k in &keys {
                sum += v.holding(k).0.id;
            }
            let search = t.elapsed();
            let t = Instant::now();
            for k in &keys {
                v.holding(k).1.note(k, None);
            }
            let both = t.elapsed();
            let t = Instant::now();
            for k in &keys {
                std::hint::black_box(s.epoch());
                std::hint::black_box(k);
            }
            let epoch = t.elapsed();
            eprintln!(
                "per request: search {:.1} ns, search + count {:.1} ns, epoch {:.1} ns ({sum})",
                search.as_nanos() as f64 / 1e6,
                both.as_nanos() as f64 / 1e6,
                epoch.as_nanos() as f64 / 1e6
            );
        }
    }
}
