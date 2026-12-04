//! The ranges of one branch on this node, as they are (PLAN.md §M18):
//! their descriptors in memory, loaded from their records, changed by
//! splits and merges — each a transaction over the records, made in
//! memory once it committed — and the range servers' check of a request.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use nucleus_kv::{Error, Kv, KvTxn, Result, TxnOptions, prefix_end};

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
}

/// A request's range, refused: the range holding its key now.
#[derive(Debug)]
pub struct Mismatch(pub Arc<Descriptor>);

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
        })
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

    /// Splits the range holding `at` there: the left keeps its id, the
    /// right takes a new one, both a generation on.  `sticky`: set by hand.
    /// The two ranges; `None` when `at` already starts a range.
    pub fn split(
        &self,
        at: &[u8],
        sticky: bool,
    ) -> Result<Option<(Arc<Descriptor>, Arc<Descriptor>)>> {
        let _one = lock(&self.changing);
        let old = self.holding(at);
        if old.start.as_slice() == at {
            if sticky && !old.sticky {
                let d = Descriptor {
                    sticky: true,
                    ..(*old).clone()
                };
                self.write(&[], &[&d])?;
                let mut m = self.map.write().unwrap_or_else(|e| e.into_inner());
                m.insert(Arc::new(d));
            }
            return Ok(None);
        }
        let mut t = self.kv.begin(TxnOptions::default())?;
        let id = next_id(t.as_mut())?;
        let left = Descriptor {
            id: old.id,
            start: old.start.clone(),
            end: Some(at.to_vec()),
            generation: old.generation + 1,
            sticky: old.sticky,
        };
        let right = Descriptor {
            id,
            start: at.to_vec(),
            end: old.end.clone(),
            generation: old.generation + 1,
            sticky,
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
    /// generation past both.  `None`: it is the last range, or the next
    /// one was split there by hand and `force` is not set.
    pub fn merge(&self, key: &[u8], force: bool) -> Result<Option<Arc<Descriptor>>> {
        let _one = lock(&self.changing);
        let left = self.holding(key);
        let Some(end) = left.end.clone() else {
            return Ok(None);
        };
        let right = self.holding(&end);
        if right.sticky && !force {
            return Ok(None);
        }
        let merged = Descriptor {
            id: left.id,
            start: left.start.clone(),
            end: right.end.clone(),
            generation: left.generation.max(right.generation) + 1,
            sticky: left.sticky,
        };
        let mut t = self.kv.begin(TxnOptions::default())?;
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
