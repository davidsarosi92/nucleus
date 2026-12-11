// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A copy-on-write B+tree over the buffer pool.
//!
//! Keys and values are byte strings; keys compare bytewise (PLAN.md,
//! principle 2 — callers encode their keys so that bytewise order is the
//! order they want).  Keys are at most [`MAX_KEY`] bytes; values of any
//! size, large ones in overflow pages.
//!
//! **Copy-on-write.**  A node is changed in place only if its page was
//! allocated since the last commit; otherwise it is copied to a new page and
//! the old one freed, and the parent's pointer changes — up to a new root.
//! So the tree as of the last commit stays intact on disk while this one is
//! built beside it: committing the pager with the new root in a meta slot is
//! an atomic checkpoint.  The pager enforces the rule, so a mistake here
//! fails loudly instead of corrupting the committed tree.
//!
//! **Balance.**  An overfull node splits by bytes.  A non-root node that
//! falls under [`MIN_FILL`] bytes is merged with a sibling, or, if the two
//! do not fit in one page, the pair is split evenly.  An internal root with
//! one child is replaced by the child.  [`BTree::check`] verifies all of it.
//!
//! **Concurrency.**  `&self` methods read, `&mut self` methods write; wrap
//! the tree in a `RwLock` to share it.  There are no sibling links (they do
//! not survive copy-on-write); cursors keep their path instead.

use std::collections::BTreeSet;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use crate::buffer::{BufferPool, PageRef, READ_AHEAD};
use crate::error::{Error, Result};
use crate::node::{
    Internal, LEAF, Leaf, MAX_INLINE_CELL, MAX_KEY, MIN_FILL, Node, OVERFLOW, OVERFLOW_CAPACITY,
    SLOT, Val, ValRef, View, balance_point, cell_size, decode_overflow, encode_leaf,
    encode_overflow, internal_cell_size, key_prefix, leaf_cell_size, leaf_size,
};
use crate::page::{PAYLOAD_SIZE, Page, PageId};

/// Values this long or longer are compressed when that saves enough
/// (PLAN.md §M14.20 V5).  Not shorter ones: a row of a few hundred bytes
/// saves little, and every read of it would decompress it (a TPC-H scan
/// spent a third of its time so).
pub const COMPRESS_MIN: usize = 1024;

/// The bytes of each page [`BTree::seek_group`] reads before searching
/// any: the header, the prefix and the slots of a node of up to ~165
/// keys (more of a bigger one wait for their search).
const GROUP_TOUCH: usize = 1024;

/// The keys a caller of [`BTree::seek_group`] gives at once, at most:
/// eight overlapped descents gained most (16 and 32 no more).
pub const GROUP: usize = 8;

/// An entry [`BTree::seek_group`] found.
#[derive(Clone, Debug, Default)]
pub struct Found {
    /// Its key.
    pub key: Vec<u8>,
    /// Its value.
    pub value: Vec<u8>,
    /// Whether there is one in the leaf its key's descent ended in.
    pub at: bool,
}

/// A key range `[lo, hi)`; `None` is unbounded.
pub type KeyRange = (Option<Vec<u8>>, Option<Vec<u8>>);

/// Whether `key` is in one of `ranges`.
fn within(ranges: &[KeyRange], key: &[u8]) -> bool {
    ranges
        .iter()
        .any(|(s, e)| s.as_deref().is_none_or(|s| s <= key) && e.as_deref().is_none_or(|e| key < e))
}

/// Whether `[lo, hi)` (`None` unbounded) meets one of `ranges`.
fn overlaps(ranges: &[KeyRange], lo: Option<&[u8]>, hi: Option<&[u8]>) -> bool {
    ranges.iter().any(|(s, e)| {
        let below_end = match (lo, e.as_deref()) {
            (Some(lo), Some(e)) => lo < e,
            _ => true,
        };
        let above_start = match (hi, s.as_deref()) {
            (Some(hi), Some(s)) => s < hi,
            _ => true,
        };
        below_end && above_start
    })
}

/// `ranges` sorted, and those that overlap or touch made one.
pub fn merge_ranges(mut ranges: Vec<KeyRange>) -> Vec<KeyRange> {
    ranges.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out: Vec<KeyRange> = Vec::with_capacity(ranges.len());
    for (lo, hi) in ranges {
        if let Some(last) = out.last_mut() {
            // It starts within (or right at the end of) the last one.
            let within = match (&last.1, &lo) {
                (None, _) => true,
                (Some(_), None) => true,
                (Some(end), Some(start)) => start <= end,
            };
            if within {
                last.1 = match (last.1.take(), hi) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
                continue;
            }
        }
        out.push((lo, hi));
    }
    out
}

/// A B+tree rooted at a page.
#[derive(Debug)]
pub struct BTree {
    pool: Arc<BufferPool>,
    root: PageId,
    /// The branch it is (PLAN.md §M14.13): its frees mean what the
    /// branch's space says ([`Pager::release`](crate::Pager::release)).
    branch: u32,
    /// Threads a sorted batch's leaves may be prepared on
    /// ([`BTree::set_workers`]).
    workers: usize,
}

/// The result of changing a subtree: its (possibly new) root page and its
/// encoded size, or two pages and the separator between them.
enum Out {
    One(PageId, usize),
    Two(PageId, Vec<u8>, PageId),
}

/// What [`BTree::check`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeCheck {
    /// Levels, leaves included.
    pub depth: usize,
    /// Entries.
    pub entries: u64,
    /// Every page the tree uses: nodes and overflow pages.
    pub pages: BTreeSet<u64>,
}

/// An entry of a leaf a sorted batch rewrites, as a [`LeafFilter`] sees
/// it.
#[derive(Clone, Copy, Debug)]
pub struct LeafEntry<'a> {
    /// The key.
    pub key: &'a [u8],
    /// The value, when the cell holds it as it is (not compressed, not in
    /// overflow pages — so a short one).
    pub inline: Option<&'a [u8]>,
}

/// Drops entries of the leaves a sorted batch rewrites
/// ([`BTree::apply_sorted_filtered`]) — a compaction filter: the leaf is
/// written anyway, so what the layer above knows to be garbage goes with
/// no read or write of its own.  It sees one leaf at a time, after the
/// batch went in, on whichever thread prepares the leaf: a pure function
/// of what it is given.
pub trait LeafFilter: Sync {
    /// Marks in `drop` (all false on entry) the `entries` to go.
    fn drops(&self, entries: &[LeafEntry], drop: &mut [bool]);
    /// [`drops`](Self::drops) where older entries of the same keys may lie
    /// elsewhere — an LSM tree's runs merged above its last level
    /// (§M14.28 L4d): an entry that is garbage only because nothing older
    /// is left (a key's last tombstone) stays.  Nothing dropped unless the
    /// filter says.
    fn drops_above(&self, _entries: &[LeafEntry], _drop: &mut [bool]) {}
}

/// A leaf a rekeying looks through: its page and separators.
struct RekeyLeaf {
    id: PageId,
    lo: Option<Vec<u8>>,
    hi: Option<Vec<u8>>,
}

/// A leaf's entries a rekeying patches in place: each its index and new
/// tail.
type Patches<'t> = Vec<(usize, &'t [u8])>;

/// Leaves a rekeying's worker looks through at least.
const REKEY_RUN: usize = 64;

/// The most nodes of a level [`BTree::approx_bytes`] reads; a wider level
/// is thinned evenly to these.
const APPROX_LEVEL: usize = 1024;

/// The most leaves [`BTree::approx_bytes`] reads for their bytes.
const APPROX_LEAVES: usize = 64;

/// The key ends [`BTree::rekey`] rewrites: pairs of an old end and the
/// new one, all of one length.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tails {
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Tails {
    /// The pairs (`old`, `new`), each pair's ends of one length, every
    /// pair's the same; the first pair of an old end counts.
    pub fn new(pairs: Vec<(Vec<u8>, Vec<u8>)>) -> Self {
        debug_assert!(
            pairs
                .iter()
                .all(|(o, n)| o.len() == n.len() && o.len() == pairs[0].0.len())
        );
        let mut pairs = pairs;
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs.dedup_by(|a, b| a.0 == b.0);
        Self { pairs }
    }

    /// The pairs.
    pub fn pairs(&self) -> &[(Vec<u8>, Vec<u8>)] {
        &self.pairs
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Their ends' length (0 for none).
    pub fn len(&self) -> usize {
        self.pairs.first().map_or(0, |p| p.0.len())
    }

    /// The new end of `key`, if it ends with an old one.
    pub fn new_end(&self, key: &[u8]) -> Option<&[u8]> {
        let n = self.pairs.first()?.0.len();
        let end = key.get(key.len().checked_sub(n)?..)?;
        self.pairs
            .binary_search_by(|(o, _)| o.as_slice().cmp(end))
            .ok()
            .map(|i| self.pairs[i].1.as_slice())
    }
}

impl BTree {
    /// Creates an empty tree.
    pub fn create(pool: Arc<BufferPool>) -> Result<Self> {
        let root = {
            let r = pool.create(crate::node::LEAF)?;
            Node::Leaf(Leaf::default()).encode(&mut *r.write()?);
            r.id()
        };
        Ok(Self {
            pool,
            root,
            branch: 0,
            workers: 1,
        })
    }

    /// Opens the tree rooted at `root`.
    pub fn open(pool: Arc<BufferPool>, root: PageId) -> Self {
        Self {
            pool,
            root,
            branch: 0,
            workers: 1,
        }
    }

    /// Makes it branch `branch`'s tree (PLAN.md §M14.13; 0, the default:
    /// the main branch's).
    pub fn set_branch(&mut self, branch: u32) {
        self.branch = branch;
    }

    /// The branch it is.
    pub fn branch(&self) -> u32 {
        self.branch
    }

    /// Lets a large sorted batch ([`apply_sorted`](Self::apply_sorted))
    /// prepare its leaves on up to `n` threads (1, the default: on the
    /// caller's).  The tree it makes is the same, page for page.
    pub fn set_workers(&mut self, n: usize) {
        self.workers = n.max(1);
    }

    /// The tree as threads see it that read its pages while this one
    /// writes others (a batch's workers): the same pages, the same pool.
    fn reader(&self) -> BTree {
        BTree {
            pool: Arc::clone(&self.pool),
            root: self.root,
            branch: self.branch,
            workers: 1,
        }
    }

    /// The root page.  Changes as the tree is modified.
    pub fn root(&self) -> PageId {
        self.root
    }

    /// The buffer pool.
    pub fn pool(&self) -> &Arc<BufferPool> {
        &self.pool
    }

    fn load(&self, id: PageId) -> Result<Node> {
        let r = self.pool.fetch(id)?;
        let page = r.read();
        Node::decode(&page).map_err(|reason| Error::Corrupt { page: id, reason })
    }

    /// Writes `node` as the new version of page `id`: in place if allowed,
    /// else into a new page (freeing `id`).  Returns where it went.
    fn store(&self, id: PageId, node: &Node) -> Result<PageId> {
        if self.pool.is_writable(id) {
            let r = self.pool.fetch(id)?;
            node.encode(&mut *r.write()?);
            return Ok(id);
        }
        let new = self.store_new(node)?;
        self.pool.free_in(id, self.branch)?;
        Ok(new)
    }

    fn store_new(&self, node: &Node) -> Result<PageId> {
        let r = self.pool.create(node.page_type())?;
        node.encode(&mut *r.write()?);
        Ok(r.id())
    }

    fn finish(&self, id: PageId, node: Node) -> Result<Out> {
        let size = node.size();
        if size <= PAYLOAD_SIZE {
            return Ok(Out::One(self.store(id, &node)?, size));
        }
        let (left, sep, right) = node.split();
        let l = self.store(id, &left)?;
        let r = self.store_new(&right)?;
        Ok(Out::Two(l, sep, r))
    }

    // ---------------------------------------------------------------- values

    /// [`make_val`](Self::make_val) of a value handed over: a small one
    /// becomes the cell's as it is, not copied.
    fn make_val_owned(&self, key: &[u8], value: Vec<u8>) -> Result<Val> {
        if value.len() >= COMPRESS_MIN {
            return self.make_val(key, &value);
        }
        let val = Val::Inline(value);
        if leaf_cell_size(key, &val) - SLOT <= MAX_INLINE_CELL {
            return Ok(val);
        }
        let Val::Inline(value) = val else {
            unreachable!("made inline above")
        };
        self.make_val(key, &value)
    }

    fn make_val(&self, key: &[u8], value: &[u8]) -> Result<Val> {
        // Compressed when that saves an eighth or more.
        let mut block = Vec::new();
        if value.len() >= COMPRESS_MIN {
            crate::lz::compress(value, &mut block);
        }
        let packed = !block.is_empty() && block.len() + 4 <= value.len() - value.len() / 8;
        let val = if packed {
            Val::Packed {
                raw: value.len() as u32,
                block,
            }
        } else {
            Val::Inline(value.to_vec())
        };
        if leaf_cell_size(key, &val) - SLOT <= MAX_INLINE_CELL {
            return Ok(val);
        }
        let (stored, raw) = match val {
            Val::Packed { block, .. } => (block, Some(value.len() as u64)),
            _ => (value.to_vec(), None),
        };
        let mut next = PageId(0);
        for chunk in stored.chunks(OVERFLOW_CAPACITY).rev() {
            let r = self.pool.create(OVERFLOW)?;
            encode_overflow(&mut *r.write()?, next, chunk);
            next = r.id();
        }
        Ok(Val::Overflow {
            first: next,
            len: stored.len() as u64,
            raw,
        })
    }

    /// Appends the value `v` holds to `out`: decompressed, its overflow
    /// chain read.  `page`: the leaf, for errors.
    fn read_ref(&self, page: PageId, v: ValRef, out: &mut Vec<u8>) -> Result<()> {
        let damaged = || Error::Corrupt {
            page,
            reason: "a compressed value does not decompress",
        };
        match v {
            ValRef::Inline(b) => out.extend_from_slice(b),
            ValRef::Packed { raw, block } => {
                crate::lz::decompress(block, raw as usize, out).ok_or_else(damaged)?;
            }
            ValRef::Overflow {
                first,
                len,
                raw: None,
            } => self.read_overflow(first, len, out)?,
            ValRef::Overflow {
                first,
                len,
                raw: Some(raw),
            } => {
                let mut block = Vec::new();
                self.read_overflow(first, len, &mut block)?;
                crate::lz::decompress(&block, raw as usize, out).ok_or_else(damaged)?;
            }
        }
        Ok(())
    }

    /// The pages of an overflow chain, checked against its length.
    fn overflow_pages(&self, first: PageId, len: u64) -> Result<Vec<(PageId, Vec<u8>)>> {
        let mut out = Vec::new();
        let mut id = first;
        let mut total = 0u64;
        while id != PageId(0) {
            let r = self.pool.fetch(id)?;
            let page = r.read();
            let (next, data) =
                decode_overflow(&page).map_err(|reason| Error::Corrupt { page: id, reason })?;
            total += data.len() as u64;
            if total > len || out.len() as u64 > len / OVERFLOW_CAPACITY as u64 + 1 {
                return Err(Error::Corrupt {
                    page: id,
                    reason: "overflow chain longer than its value",
                });
            }
            out.push((id, data.to_vec()));
            id = next;
        }
        if total != len {
            return Err(Error::Corrupt {
                page: first,
                reason: "overflow chain shorter than its value",
            });
        }
        Ok(out)
    }

    /// Appends the value in the overflow chain at `first` to `out`.
    fn read_overflow(&self, first: PageId, len: u64, out: &mut Vec<u8>) -> Result<()> {
        out.reserve(len as usize);
        for (_, data) in self.overflow_pages(first, len)? {
            out.extend_from_slice(&data);
        }
        Ok(())
    }

    fn free_val(&self, val: &Val) -> Result<()> {
        if let Val::Overflow { first, len, .. } = val {
            for (id, _) in self.overflow_pages(*first, *len)? {
                self.pool.free_in(id, self.branch)?;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ read

    /// The value of `key`, if present (each page on the way read in
    /// place).
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut id = self.root;
        loop {
            let r = self.pool.fetch(id)?;
            let page = r.read();
            let corrupt = |reason| Error::Corrupt { page: id, reason };
            let v = View::new(&page).map_err(corrupt)?;
            if !v.is_leaf() {
                id = v
                    .child(v.child_index(key).map_err(corrupt)?)
                    .map_err(corrupt)?;
                continue;
            }
            let i = v.search(key, false).map_err(corrupt)?;
            if i < v.len() && v.key(i).map_err(corrupt)?.is(key) {
                let val = v.value(i).map_err(corrupt)?;
                let mut out = Vec::new();
                if let ValRef::Overflow { first, len, raw } = val {
                    drop(page);
                    self.read_ref(id, ValRef::Overflow { first, len, raw }, &mut out)?;
                } else {
                    self.read_ref(id, val, &mut out)?;
                }
                return Ok(Some(out));
            }
            return Ok(None);
        }
    }

    /// For each of `keys` (a few, in any order), the first entry at or
    /// after it, into `found[j]` (its buffers reused): its key and value,
    /// and `at` false where that entry is not in the leaf the key's
    /// descent ends in (past its last entry: a caller seeks that key
    /// alone).  The descents go a level at a time — each level's pages
    /// fetched, and their first lines (header, prefix, slots) read, for
    /// the whole group before any is searched — so that the misses of
    /// pages not in the cache overlap rather than follow one another
    /// (group prefetching: Chen, Ailamaki, Gibbons and Mowry, ICDE 2004;
    /// AMAC, Kocberber et al., VLDB 2015): a lookup a group of eight in
    /// a 2-million-row tree ~780 → ~570 ns.
    pub fn seek_group(&self, keys: &[&[u8]], found: &mut Vec<Found>) -> Result<()> {
        // No keys: no descent ever reaches a leaf (the loop below ends at
        // the leaves).
        if keys.is_empty() {
            return Ok(());
        }
        found.resize_with(keys.len().max(found.len()), Found::default);
        let mut ids: Vec<PageId> = vec![self.root; keys.len()];
        let mut overflow = Vec::new();
        // Each level's pages once: sorted keys share their upper nodes (the
        // root is every key's), so a page is fetched, latched and read
        // once for the keys next to each other on it (issue #10).
        let (mut uniq, mut slot): (Vec<PageId>, Vec<usize>) = (Vec::new(), Vec::new());
        loop {
            uniq.clear();
            slot.clear();
            for &id in &ids {
                if uniq.last() != Some(&id) {
                    uniq.push(id);
                }
                slot.push(uniq.len() - 1);
            }
            let refs = uniq
                .iter()
                .map(|&id| self.pool.fetch(id))
                .collect::<Result<Vec<_>>>()?;
            let pages: Vec<_> = refs.iter().map(|r| r.read()).collect();
            let mut touch = 0u8;
            for page in &pages {
                let p = page.payload();
                let mut at = 0;
                while at < GROUP_TOUCH.min(p.len()) {
                    touch ^= p[at];
                    at += 64;
                }
            }
            std::hint::black_box(touch);
            let views = pages
                .iter()
                .zip(&uniq)
                .map(|(page, &id)| {
                    View::new(page).map_err(|reason| Error::Corrupt { page: id, reason })
                })
                .collect::<Result<Vec<_>>>()?;
            let mut leaves = 0;
            for j in 0..ids.len() {
                let id = ids[j];
                let corrupt = |reason| Error::Corrupt { page: id, reason };
                let v = &views[slot[j]];
                if !v.is_leaf() {
                    ids[j] = v
                        .child(v.child_index(keys[j]).map_err(corrupt)?)
                        .map_err(corrupt)?;
                    continue;
                }
                leaves += 1;
                let i = v.search(keys[j], false).map_err(corrupt)?;
                let f = &mut found[j];
                f.at = i < v.len();
                if !f.at {
                    continue;
                }
                f.key.clear();
                v.key(i).map_err(corrupt)?.append_to(&mut f.key);
                f.value.clear();
                match v.value(i).map_err(corrupt)? {
                    ValRef::Overflow { first, len, raw } => overflow.push((j, id, first, len, raw)),
                    other => self.read_ref(id, other, &mut f.value)?,
                }
            }
            if leaves > 0 {
                if leaves < ids.len() {
                    return Err(Error::Corrupt {
                        page: self.root,
                        reason: "leaves at different depths",
                    });
                }
                drop(views);
                drop(pages);
                drop(refs);
                for (j, id, first, len, raw) in overflow {
                    self.read_ref(
                        id,
                        ValRef::Overflow { first, len, raw },
                        &mut found[j].value,
                    )?;
                }
                return Ok(());
            }
        }
    }

    /// The first entry at or after `key`, into `found` (its buffers
    /// reused): `found.at` false where the leaf the key's descent ends in
    /// has none past it (a caller then reads a range).  A cursor's descent
    /// without its path — nothing allocated, where a range's cursor, its
    /// end and its buffers were most of a read by key's allocations
    /// (PLAN.md, the perf phase's reads by key, step 2).
    pub fn seek_one(&self, key: &[u8], found: &mut Found) -> Result<()> {
        let mut id = self.root;
        loop {
            let corrupt = |reason| Error::Corrupt { page: id, reason };
            // An internal node from this thread's copy, if it has one.
            let step = |page: &Page| -> Result<Option<PageId>> {
                let v = View::new(page).map_err(corrupt)?;
                if v.is_leaf() {
                    return Ok(None);
                }
                Ok(Some(
                    v.child(v.child_index(key).map_err(corrupt)?)
                        .map_err(corrupt)?,
                ))
            };
            if let Some(Some(child)) = self.pool.read_copy(id, step).transpose()? {
                id = child;
                continue;
            }
            let r = self.pool.fetch(id)?;
            let page = r.read();
            let v = View::new(&page).map_err(corrupt)?;
            if !v.is_leaf() {
                let child = v
                    .child(v.child_index(key).map_err(corrupt)?)
                    .map_err(corrupt)?;
                if id == self.root {
                    self.pool.remember(&r, &page);
                }
                id = child;
                continue;
            }
            let i = v.search(key, false).map_err(corrupt)?;
            found.at = i < v.len();
            if !found.at {
                return Ok(());
            }
            found.key.clear();
            v.key(i).map_err(corrupt)?.append_to(&mut found.key);
            found.value.clear();
            return match v.value(i).map_err(corrupt)? {
                ValRef::Overflow { first, len, raw } => {
                    drop(page);
                    self.read_ref(id, ValRef::Overflow { first, len, raw }, &mut found.value)
                }
                other => self.read_ref(id, other, &mut found.value),
            };
        }
    }

    /// The entries from the first at or after `key` on, each handed to
    /// `each` — its key (read into `buf`), its value where it lies in its
    /// cell as stored (`None` where not: compressed, or in overflow pages)
    /// — until `each` says stop (false): true then; false where the leaf
    /// `key`'s descent ends in ran out first (a caller then reads a
    /// range).  A short range read as [`seek_one`](Self::seek_one) reads
    /// a key: a descent without a cursor, nothing allocated once `buf`
    /// has grown (gh #20: an index nested loop's lookup is a range of one
    /// or two entries).  `each` runs with the leaf latched: it reads
    /// nothing else from the tree.
    pub fn seek_few(
        &self,
        key: &[u8],
        buf: &mut Vec<u8>,
        each: &mut dyn FnMut(&[u8], Option<&[u8]>) -> Result<bool>,
    ) -> Result<bool> {
        let mut id = self.root;
        loop {
            let corrupt = |reason| Error::Corrupt { page: id, reason };
            let step = |page: &Page| -> Result<Option<PageId>> {
                let v = View::new(page).map_err(corrupt)?;
                if v.is_leaf() {
                    return Ok(None);
                }
                Ok(Some(
                    v.child(v.child_index(key).map_err(corrupt)?)
                        .map_err(corrupt)?,
                ))
            };
            if let Some(Some(child)) = self.pool.read_copy(id, step).transpose()? {
                id = child;
                continue;
            }
            let r = self.pool.fetch(id)?;
            let page = r.read();
            let v = View::new(&page).map_err(corrupt)?;
            if !v.is_leaf() {
                let child = v
                    .child(v.child_index(key).map_err(corrupt)?)
                    .map_err(corrupt)?;
                if id == self.root {
                    self.pool.remember(&r, &page);
                }
                id = child;
                continue;
            }
            for i in v.search(key, false).map_err(corrupt)?..v.len() {
                buf.clear();
                v.key(i).map_err(corrupt)?.append_to(buf);
                let value = match v.value(i).map_err(corrupt)? {
                    ValRef::Inline(b) => Some(b),
                    _ => None,
                };
                if !each(buf, value)? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
    }

    /// Up to `parts - 1` keys inside `(start, end)` (`end` `None`: no
    /// upper bound) that cut the range into parts of about as many leaves
    /// each — none smaller than `min_leaves` leaves; ascending.  Read from
    /// the internal nodes over the range, down to the level above the
    /// leaves (or to where a level spans more than 4096 nodes), so it
    /// costs a few pages.  What parallel scans split their work by.
    pub fn split_keys(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        parts: usize,
        min_leaves: usize,
    ) -> Result<Vec<Vec<u8>>> {
        let inside = |k: &[u8]| k > start && end.is_none_or(|e| k < e);
        let mut level = vec![self.root];
        let mut keys: Vec<Vec<u8>> = Vec::new();
        loop {
            let mut next = Vec::new();
            let mut found = Vec::new();
            let mut leaves = false;
            for &id in &level {
                let r = self.pool.fetch(id)?;
                let page = r.read();
                let corrupt = |reason| Error::Corrupt { page: id, reason };
                let v = View::new(&page).map_err(corrupt)?;
                if v.is_leaf() {
                    leaves = true;
                    break;
                }
                // Child i holds the keys in [key(i - 1), key(i)): from
                // the child holding `start` (found by binary search) to
                // the last that begins before `end`.
                for i in v.child_index(start).map_err(corrupt)?..=v.len() {
                    let lo = if i == 0 {
                        None
                    } else {
                        Some(v.key(i - 1).map_err(corrupt)?.to_vec())
                    };
                    if let (Some(l), Some(e)) = (&lo, end)
                        && l.as_slice() >= e
                    {
                        break;
                    }
                    next.push(v.child(i).map_err(corrupt)?);
                    if let Some(l) = lo
                        && inside(&l)
                    {
                        found.push(l);
                    }
                }
            }
            if leaves {
                break; // `keys` are the separators of the leaves
            }
            keys = found;
            if next.len() > 4096 {
                break;
            }
            level = next;
        }
        // Here each key starts a leaf (or a subtree of several).
        let parts = parts.min((keys.len() + 1) / min_leaves.max(1)).max(1);
        Ok((1..parts)
            .map(|j| keys[j * keys.len() / parts].clone())
            .collect())
    }

    /// About how many bytes the entries with keys in `[start, end)` (`end`
    /// `None`: no bound) take — keys and stored values, an overflowing
    /// value's chain included.  The leaves over the range counted from the
    /// internal nodes (a level past [`APPROX_LEVEL`] nodes thinned evenly,
    /// the count scaled back), and up to [`APPROX_LEAVES`] of them read
    /// for their bytes in the range: "pages × fill" for a range's periodic
    /// size check (PLAN.md §M18 S3), at most about a hundred pages read,
    /// never every leaf.  An estimate — exact over a range of a few dozen
    /// leaves; noisier where a few large values (overflow pages) hold most
    /// of the bytes, since a leaf sampled holds few of them.
    pub fn approx_bytes(&self, start: &[u8], end: Option<&[u8]>) -> Result<u64> {
        if end.is_some_and(|e| e <= start) {
            return Ok(0);
        }
        let mut level = vec![self.root];
        let mut scale = 1.0f64;
        loop {
            if level.len() > APPROX_LEVEL {
                scale *= level.len() as f64 / APPROX_LEVEL as f64;
                level = (0..APPROX_LEVEL)
                    .map(|j| level[j * level.len() / APPROX_LEVEL])
                    .collect();
            }
            let mut next = Vec::new();
            for &id in &level {
                let r = self.pool.fetch(id)?;
                let page = r.read();
                let corrupt = |reason| Error::Corrupt { page: id, reason };
                let v = View::new(&page).map_err(corrupt)?;
                if v.is_leaf() {
                    // Every node of a level is at one depth: all leaves.
                    return self.leaves_bytes(&level, scale, start, end);
                }
                for i in v.child_index(start).map_err(corrupt)?..=v.len() {
                    if i > 0
                        && let Some(e) = end
                        && v.key(i - 1).map_err(corrupt)?.order(e).is_ge()
                    {
                        break;
                    }
                    next.push(v.child(i).map_err(corrupt)?);
                }
            }
            level = next;
        }
    }

    /// [`approx_bytes`](Self::approx_bytes)' last step: `leaves` (standing
    /// for `scale` times as many) sampled.
    fn leaves_bytes(
        &self,
        leaves: &[PageId],
        scale: f64,
        start: &[u8],
        end: Option<&[u8]>,
    ) -> Result<u64> {
        let n = leaves.len();
        let picks = n.min(APPROX_LEAVES);
        let mut bytes = 0u64;
        for j in 0..picks {
            let id = leaves[j * n / picks];
            let r = self.pool.fetch(id)?;
            let page = r.read();
            let corrupt = |reason| Error::Corrupt { page: id, reason };
            let v = View::new(&page).map_err(corrupt)?;
            for i in 0..v.len() {
                let k = v.key(i).map_err(corrupt)?;
                if k.order(start).is_lt() {
                    continue;
                }
                if end.is_some_and(|e| k.order(e).is_ge()) {
                    break;
                }
                let stored = match v.value(i).map_err(corrupt)? {
                    ValRef::Inline(b) => b.len() as u64,
                    ValRef::Packed { block, .. } => block.len() as u64,
                    ValRef::Overflow { len, .. } => len,
                };
                bytes += k.len() as u64 + stored;
            }
        }
        if picks == 0 {
            return Ok(0);
        }
        Ok((bytes as f64 * n as f64 / picks as f64 * scale) as u64)
    }

    /// A cursor, positioned before the first entry.
    pub fn cursor(&self) -> Result<Cursor<'_>> {
        let mut c = self.unplaced();
        c.seek(&[])?;
        Ok(c)
    }

    /// A cursor not yet in a leaf: every use seeks first.
    fn unplaced(&self) -> Cursor<'_> {
        Cursor {
            tree: self,
            path: Vec::new(),
            leaf: None,
            leaf_len: 0,
            pos: 0,
            run: 0,
        }
    }

    /// The entries with keys in `(start, end)`, in ascending order.
    pub fn range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Range<'_>> {
        let mut cursor = self.unplaced();
        match start {
            Bound::Unbounded => cursor.seek(&[])?,
            Bound::Included(k) => cursor.seek(k)?,
            Bound::Excluded(k) => cursor.seek_after(k)?,
        }
        Ok(Range {
            cursor,
            end: end.map(<[u8]>::to_vec),
            reverse: false,
            done: false,
            stash: Vec::new(),
        })
    }

    /// The entries with keys in `(start, end)`, in descending order.
    pub fn range_rev(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Range<'_>> {
        let mut cursor = self.unplaced();
        match end {
            Bound::Unbounded => cursor.seek_end()?,
            Bound::Included(k) => cursor.seek_after(k)?,
            Bound::Excluded(k) => cursor.seek(k)?,
        }
        Ok(Range {
            cursor,
            end: start.map(<[u8]>::to_vec),
            reverse: true,
            done: false,
            stash: Vec::new(),
        })
    }

    // ----------------------------------------------------------------- write

    /// Sets `key` to `value`, replacing any old value.
    pub fn insert(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if key.len() > MAX_KEY {
            return Err(Error::KeyTooLarge(key.len()));
        }
        let val = self.make_val(key, value)?;
        let out = self.insert_at(self.root, key, val)?;
        self.set_root(out)
    }

    fn set_root(&mut self, out: Out) -> Result<()> {
        match out {
            Out::One(id, _) => self.root = id,
            Out::Two(l, sep, r) => {
                let root = Node::Internal(Internal {
                    keys: vec![sep],
                    children: vec![l, r],
                });
                self.root = self.store_new(&root)?;
            }
        }
        // An internal root with one child is replaced by the child.
        loop {
            match self.load(self.root)? {
                Node::Internal(n) if n.keys.is_empty() => {
                    let old = self.root;
                    self.root = n.children[0];
                    self.pool.free_in(old, self.branch)?;
                }
                _ => return Ok(()),
            }
        }
    }

    fn insert_at(&mut self, id: PageId, key: &[u8], val: Val) -> Result<Out> {
        match self.load(id)? {
            Node::Leaf(mut leaf) => {
                match leaf.search(key) {
                    Ok(i) => {
                        let old = std::mem::replace(&mut leaf.entries[i].1, val);
                        self.free_val(&old)?;
                    }
                    Err(i) => leaf.entries.insert(i, (key.to_vec(), val)),
                }
                self.finish(id, Node::Leaf(leaf))
            }
            Node::Internal(mut node) => {
                let i = node.child_index(key);
                let out = self.insert_at(node.children[i], key, val)?;
                if self.absorb(&mut node, i, out)? {
                    self.finish(id, Node::Internal(node))
                } else {
                    Ok(Out::One(id, node.size()))
                }
            }
        }
    }

    /// Sets each key to its value, as [`insert`](Self::insert) one at a
    /// time would — but `entries` sorted by key and without repeats, each
    /// node is read and written once for all the keys that reach it, and
    /// full leaves are packed to about 7/8 (a run of new keys at the end of
    /// the tree fills pages instead of leaving them half empty).
    pub fn insert_sorted(&mut self, entries: &[(Vec<u8>, Vec<u8>)]) -> Result<()> {
        let ops: Vec<(Vec<u8>, Option<Vec<u8>>)> = entries
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect();
        self.apply_sorted(&ops)
    }

    /// Sets (`Some`) and removes (`None`) keys — `ops` sorted by key and
    /// without repeats — as one at a time would, each node read and written
    /// once for all the keys that reach it.
    pub fn apply_sorted(&mut self, ops: &[(Vec<u8>, Option<Vec<u8>>)]) -> Result<()> {
        self.apply_sorted_with(ops, None)
    }

    /// [`apply_sorted`](Self::apply_sorted), `filter` dropping entries of
    /// the leaves the batch rewrites ([`LeafFilter`]).
    pub fn apply_sorted_filtered(
        &mut self,
        ops: &[(Vec<u8>, Option<Vec<u8>>)],
        filter: &dyn LeafFilter,
    ) -> Result<()> {
        self.apply_sorted_with(ops, Some(filter))
    }

    /// [`apply_sorted`](Self::apply_sorted) (`filter` as
    /// [`apply_sorted_filtered`](Self::apply_sorted_filtered)'s) of ops
    /// handed over: their keys and values become the cells' — moved, not
    /// copied (a commit's or a vacuum's batch, built to be written: a
    /// copy of each and its freeing were a fifth of a vacuum, issue #4).
    pub fn apply_sorted_owned(
        &mut self,
        ops: Vec<(Vec<u8>, Option<Vec<u8>>)>,
        filter: Option<&dyn LeafFilter>,
    ) -> Result<()> {
        if let Some((k, _)) = ops.iter().find(|(k, _)| k.len() > MAX_KEY) {
            return Err(Error::KeyTooLarge(k.len()));
        }
        debug_assert!(ops.windows(2).all(|w| w[0].0 < w[1].0));
        if ops.is_empty() {
            return Ok(());
        }
        let vals = ops
            .into_iter()
            .map(|(k, v)| {
                let v = v.map(|v| self.make_val_owned(&k, v)).transpose()?;
                Ok((k, v))
            })
            .collect::<Result<Vec<_>>>()?;
        self.apply_vals(vals, filter)
    }

    fn apply_sorted_with(
        &mut self,
        ops: &[(Vec<u8>, Option<Vec<u8>>)],
        filter: Option<&dyn LeafFilter>,
    ) -> Result<()> {
        if let Some((k, _)) = ops.iter().find(|(k, _)| k.len() > MAX_KEY) {
            return Err(Error::KeyTooLarge(k.len()));
        }
        debug_assert!(ops.windows(2).all(|w| w[0].0 < w[1].0));
        if ops.is_empty() {
            return Ok(());
        }
        let vals = ops
            .iter()
            .map(|(k, v)| {
                Ok((
                    k.clone(),
                    v.as_ref().map(|v| self.make_val(k, v)).transpose()?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        self.apply_vals(vals, filter)
    }

    /// The sorted ops, their values made, into the tree.
    fn apply_vals(
        &mut self,
        vals: Vec<(Vec<u8>, Option<Val>)>,
        filter: Option<&dyn LeafFilter>,
    ) -> Result<()> {
        // A batch reaching many leaves: workers prepare them (merged,
        // filtered, encoded into pages of their own) a window ahead of
        // this thread, which installs each as its walk reaches it — the
        // pages freed and taken in the order one thread takes them.
        let jobs = if self.workers > 1 && vals.len() >= PARALLEL_LEAVES {
            let mut jobs = Vec::new();
            self.leaf_jobs(self.root, &vals, 0, &mut jobs)?;
            if jobs.len() < PARALLEL_LEAVES {
                jobs.clear();
            }
            jobs
        } else {
            Vec::new()
        };
        let ahead = self.workers * AHEAD_PER_WORKER;
        let shared = Shared::new(jobs.len(), ahead);
        // What the workers read through: the same pages, none of which
        // this thread changes before it installs the leaf they are for.
        let reader = self.reader();
        let workers = self.workers.min(jobs.len());
        let mut pieces = std::thread::scope(|sc| {
            if workers > 0 {
                PARALLEL_BATCHES.with(|n| n.set(n.get() + 1));
            }
            for _ in 0..workers {
                sc.spawn(|| shared.work(&reader, &jobs, &vals, filter));
            }
            // Stops the workers however the walk ends (an error, a panic).
            let _stop = Stop(&shared);
            let mut prep = Prep {
                jobs: &jobs,
                shared: &shared,
                next: 0,
                filter,
            };
            self.insert_sorted_at(self.root, &vals, 0, &mut prep)
        })?;
        // Over one page: new roots, a level at a time.
        while pieces.len() > 1 {
            let mut keys = Vec::with_capacity(pieces.len() - 1);
            let mut children = Vec::with_capacity(pieces.len());
            for (i, (sep, page, _)) in pieces.into_iter().enumerate() {
                if i > 0 {
                    keys.push(sep);
                }
                children.push(page);
            }
            pieces = Vec::new();
            for (sep, node) in fit(Node::Internal(Internal { keys, children })) {
                let size = node.size();
                pieces.push((sep, self.store_new(&node)?, size));
            }
        }
        self.root = pieces[0].1;
        // An internal root left with one child is replaced by the child.
        loop {
            match self.load(self.root)? {
                Node::Internal(n) if n.keys.is_empty() => {
                    let old = self.root;
                    self.root = n.children[0];
                    self.pool.free_in(old, self.branch)?;
                }
                _ => return Ok(()),
            }
        }
    }

    /// The pages a subtree became after `entries` (from `at` in the batch)
    /// went in: each with the separator before it (empty for the first)
    /// and its size.
    fn insert_sorted_at(
        &mut self,
        id: PageId,
        entries: &[(Vec<u8>, Option<Val>)],
        at: usize,
        prep: &mut Prep,
    ) -> Result<Vec<(Vec<u8>, PageId, usize)>> {
        // A leaf prepared on a worker: installed.
        if let Some(p) = prep.take(id, at..at + entries.len())? {
            return self.install_leaf(id, p);
        }
        // A leaf is merged as its page holds it, nothing decoded.
        let old = {
            let r = self.pool.fetch(id)?;
            let page = r.read();
            let v = View::new(&page).map_err(|reason| Error::Corrupt { page: id, reason })?;
            v.is_leaf().then(|| page.clone())
        };
        if let Some(old) = old {
            return self.merge_leaf(id, &old, entries, prep.filter);
        }
        match self.load(id)? {
            Node::Leaf(_) => Err(Error::Corrupt {
                page: id,
                reason: "a leaf read as an internal node",
            }),
            Node::Internal(node) => {
                let mut from = at;
                let mut groups = child_groups(&node, entries)
                    .into_iter()
                    .map(|(i, g)| {
                        let start = from;
                        from += g.len();
                        (i, g, start)
                    })
                    .peekable();
                let mut keys = Vec::with_capacity(node.keys.len());
                let mut children = Vec::with_capacity(node.children.len());
                // Children removals (or smaller values) left under the
                // minimum fill.
                let mut small = Vec::with_capacity(node.children.len());
                for (c, &child) in node.children.iter().enumerate() {
                    if c > 0 {
                        keys.push(node.keys[c - 1].clone());
                    }
                    if groups.peek().is_some_and(|(i, _, _)| *i == c) {
                        let (_, g, start) = groups.next().expect("peeked");
                        for (k, (sep, page, size)) in self
                            .insert_sorted_at(child, g, start, prep)?
                            .into_iter()
                            .enumerate()
                        {
                            if k > 0 {
                                keys.push(sep);
                            }
                            children.push(page);
                            small.push(size < MIN_FILL);
                        }
                    } else {
                        children.push(child);
                        small.push(false);
                    }
                }
                let mut node = Internal { keys, children };
                self.normalize(&mut node, small)?;
                let pieces = pack_internal(node);
                self.store_pieces(id, pieces)
            }
        }
    }

    /// The pages leaf `id` (its page `old`, copied out: the first piece
    /// may be written over it) became after `entries` (sorted; `None`
    /// removes) went in — its cells and the new ones merged by reference,
    /// cut into pieces as [`pack_leaf`] cuts, and encoded straight into
    /// the pages.
    fn merge_leaf(
        &self,
        id: PageId,
        old: &Page,
        entries: &[(Vec<u8>, Option<Val>)],
        filter: Option<&dyn LeafFilter>,
    ) -> Result<Vec<(Vec<u8>, PageId, usize)>> {
        let v = View::new(old).map_err(|reason| Error::Corrupt { page: id, reason })?;
        let (arena, ends) = old_keys(id, &v)?;
        let (mut merged, mut freed) = self.merge_cells(id, &v, &arena, &ends, entries)?;
        self.filter_cells(&mut merged, &mut freed, filter)?;
        for page in freed {
            self.pool.free_in(page, self.branch)?;
        }
        let mut out = Vec::new();
        for (p, range) in pack_cells(&merged).into_iter().enumerate() {
            let cells = &merged[range];
            let page = self.leaf_page(id, p, |page| encode_leaf(page, cells))?;
            let sep = if p == 0 {
                Vec::new()
            } else {
                cells[0].0.to_vec()
            };
            out.push((sep, page, cells_size(cells)));
        }
        Ok(out)
    }

    /// Leaf `id`'s cells (`v`, its old keys whole in `arena` up to `ends`)
    /// and `entries` merged by reference, and the overflow pages of the
    /// values replaced or removed (to free).
    #[allow(clippy::type_complexity)]
    fn merge_cells<'a>(
        &self,
        id: PageId,
        v: &View<'a>,
        arena: &'a [u8],
        ends: &[usize],
        entries: &'a [(Vec<u8>, Option<Val>)],
    ) -> Result<(Vec<(&'a [u8], ValRef<'a>)>, Vec<PageId>)> {
        let corrupt = |reason| Error::Corrupt { page: id, reason };
        let n = ends.len();
        let old_key = |i: usize| &arena[if i == 0 { 0 } else { ends[i - 1] }..ends[i]];
        let mut merged: Vec<(&[u8], ValRef)> = Vec::with_capacity(n + entries.len());
        let mut freed = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < n || j < entries.len() {
            let take_new = if i == n {
                true
            } else if j == entries.len() {
                false
            } else {
                match old_key(i).cmp(&entries[j].0) {
                    std::cmp::Ordering::Less => false,
                    std::cmp::Ordering::Greater => true,
                    std::cmp::Ordering::Equal => {
                        // Replaced (or removed): its overflow pages go.
                        if let ValRef::Overflow { first, len, .. } = v.value(i).map_err(corrupt)? {
                            for (page, _) in self.overflow_pages(first, len)? {
                                freed.push(page);
                            }
                        }
                        i += 1;
                        true
                    }
                }
            };
            if take_new {
                if let Some(val) = &entries[j].1 {
                    merged.push((&entries[j].0, val.as_ref()));
                }
                j += 1;
            } else {
                merged.push((old_key(i), v.value(i).map_err(corrupt)?));
                i += 1;
            }
        }
        Ok((merged, freed))
    }

    /// The cells `filter` drops taken out of `merged` (a leaf's), their
    /// overflow pages added to `freed`.
    fn filter_cells(
        &self,
        merged: &mut Vec<(&[u8], ValRef)>,
        freed: &mut Vec<PageId>,
        filter: Option<&dyn LeafFilter>,
    ) -> Result<()> {
        let Some(filter) = filter else {
            return Ok(());
        };
        let entries: Vec<LeafEntry> = merged
            .iter()
            .map(|(key, v)| LeafEntry {
                key,
                inline: match v {
                    ValRef::Inline(b) => Some(b),
                    _ => None,
                },
            })
            .collect();
        let mut drop = vec![false; entries.len()];
        filter.drops(&entries, &mut drop);
        if !drop.contains(&true) {
            return Ok(());
        }
        for (&(_, v), _) in merged.iter().zip(&drop).filter(|(_, d)| **d) {
            if let ValRef::Overflow { first, len, .. } = v {
                for (page, _) in self.overflow_pages(first, len)? {
                    freed.push(page);
                }
            }
        }
        let mut i = 0;
        merged.retain(|_| {
            i += 1;
            !drop[i - 1]
        });
        Ok(())
    }

    /// The page piece `p` of leaf `id` goes to — the first over `id` when
    /// it is writable, else (and the rest) a new one, `id` freed — written
    /// by `write`.
    fn leaf_page(&self, id: PageId, p: usize, write: impl FnOnce(&mut Page)) -> Result<PageId> {
        if p == 0 && self.pool.is_writable(id) {
            let r = self.pool.fetch(id)?;
            write(&mut *r.write()?);
            return Ok(id);
        }
        let r = self.pool.create(LEAF)?;
        write(&mut *r.write()?);
        if p == 0 {
            self.pool.free_in(id, self.branch)?;
        }
        Ok(r.id())
    }

    /// [`merge_leaf`](Self::merge_leaf)'s work that only reads, for a
    /// worker: the pieces encoded into pages of their own, the overflow
    /// pages to free.
    fn prepare_leaf(
        &self,
        id: PageId,
        entries: &[(Vec<u8>, Option<Val>)],
        filter: Option<&dyn LeafFilter>,
    ) -> Result<Prepared> {
        let old = {
            let r = self.pool.fetch(id)?;
            let page = r.read();
            page.clone()
        };
        let v = View::new(&old).map_err(|reason| Error::Corrupt { page: id, reason })?;
        if !v.is_leaf() {
            return Err(Error::Corrupt {
                page: id,
                reason: "a leaf read as an internal node",
            });
        }
        let (arena, ends) = old_keys(id, &v)?;
        let (mut merged, mut freed) = self.merge_cells(id, &v, &arena, &ends, entries)?;
        self.filter_cells(&mut merged, &mut freed, filter)?;
        let pieces = pack_cells(&merged)
            .into_iter()
            .enumerate()
            .map(|(p, range)| {
                let cells = &merged[range];
                let mut page = Page::new(LEAF);
                encode_leaf(&mut page, cells);
                let sep = if p == 0 {
                    Vec::new()
                } else {
                    cells[0].0.to_vec()
                };
                (sep, page, cells_size(cells))
            })
            .collect();
        Ok(Prepared { freed, pieces })
    }

    /// Writes a prepared leaf as [`merge_leaf`](Self::merge_leaf) would:
    /// the same pages freed and taken, in the same order.
    fn install_leaf(&self, id: PageId, p: Prepared) -> Result<Vec<(Vec<u8>, PageId, usize)>> {
        for page in p.freed {
            self.pool.free_in(page, self.branch)?;
        }
        let mut out = Vec::with_capacity(p.pieces.len());
        for (i, (sep, mut page, size)) in p.pieces.into_iter().enumerate() {
            // The prepared page goes into the frame as it is (no copy);
            // its header is the pool's to stamp when written back.
            let at = self.leaf_page(id, i, |w| std::mem::swap(w, &mut page))?;
            out.push((sep, at, size));
        }
        Ok(out)
    }

    /// The leaves under `id` that sorted `entries` (from `at` in the batch)
    /// reach, in order, each with its run of the batch — grouped as
    /// [`insert_sorted_at`](Self::insert_sorted_at) groups them.
    fn leaf_jobs(
        &self,
        id: PageId,
        entries: &[(Vec<u8>, Option<Val>)],
        at: usize,
        out: &mut Vec<Job>,
    ) -> Result<()> {
        // An internal node read where its page is, not decoded (its keys
        // each made a vector: a fifth of a commit of 100 000 deletes, for
        // a walk the insert repeats): each child's run found by its
        // separators, then the children walked, the page let go.
        let groups = {
            let r = self.pool.fetch(id)?;
            let page = r.read();
            let corrupt = |reason| Error::Corrupt { page: id, reason };
            let v = View::new(&page).map_err(corrupt)?;
            if v.is_leaf() {
                out.push(Job {
                    id,
                    run: at..at + entries.len(),
                });
                return Ok(());
            }
            let n = v.len();
            let mut groups = Vec::new();
            let mut start = 0;
            while start < entries.len() {
                // Child `i` holds the keys below separator `i`.
                let i = v.child_index(&entries[start].0).map_err(corrupt)?;
                let end = if i < n {
                    let sep = v.key(i).map_err(corrupt)?;
                    start
                        + entries[start..]
                            .partition_point(|(k, _)| sep.order(k) == std::cmp::Ordering::Greater)
                } else {
                    entries.len()
                };
                groups.push((v.child(i).map_err(corrupt)?, start..end));
                start = end;
            }
            groups
        };
        for (child, run) in groups {
            self.leaf_jobs(child, &entries[run.clone()], at + run.start, out)?;
        }
        Ok(())
    }

    /// Merges or evens out the children of `node` under the minimum fill
    /// (`small` marks them) until each is full enough or `node` has one
    /// child.  Several neighbours may be small at once after a batch of
    /// removals, so a merge is checked again; two internal children merged
    /// have their own children evened out (a small grandchild may meet
    /// others at the seam).
    fn normalize(&mut self, node: &mut Internal, mut small: Vec<bool>) -> Result<()> {
        let mut i = 0;
        while i < node.children.len() {
            if !small[i] || node.children.len() == 1 {
                i += 1;
                continue;
            }
            let a = if i + 1 < node.children.len() {
                i
            } else {
                i - 1
            };
            let b = a + 1;
            // Each node's keys are in order (`Node::decode` checks); at
            // the seam they must be too, or the parent's separator lied.
            let disorder = || Error::Corrupt {
                page: node.children[b],
                reason: "keys out of order across siblings",
            };
            let combined = match (self.load(node.children[a])?, self.load(node.children[b])?) {
                (Node::Leaf(mut x), Node::Leaf(y)) => {
                    if let (Some(l), Some(f)) = (x.entries.last(), y.entries.first())
                        && l.0 >= f.0
                    {
                        return Err(disorder());
                    }
                    x.entries.extend(y.entries);
                    Node::Leaf(x)
                }
                (Node::Internal(mut x), Node::Internal(y)) => {
                    let sep = &node.keys[a];
                    if x.keys.last().is_some_and(|l| l >= sep)
                        || y.keys.first().is_some_and(|f| f <= sep)
                    {
                        return Err(disorder());
                    }
                    x.keys.push(node.keys[a].clone());
                    x.keys.extend(y.keys);
                    x.children.extend(y.children);
                    let grand = x
                        .children
                        .iter()
                        .map(|&c| Ok(self.load(c)?.size() < MIN_FILL))
                        .collect::<Result<Vec<bool>>>()?;
                    if grand.iter().any(|&g| g) {
                        self.normalize(&mut x, grand)?;
                    }
                    Node::Internal(x)
                }
                _ => {
                    return Err(Error::Corrupt {
                        page: node.children[a],
                        reason: "siblings of different kinds",
                    });
                }
            };
            let size = combined.size();
            if size <= PAYLOAD_SIZE {
                node.children[a] = self.store(node.children[a], &combined)?;
                self.pool.free_in(node.children[b], self.branch)?;
                node.keys.remove(a);
                node.children.remove(b);
                small.remove(b);
                small[a] = size < MIN_FILL;
                i = a;
            } else {
                // Leaves in pieces as a batch packs them: two leaves whose
                // keys shared a long prefix each may share a short one
                // together, so even halves could each outgrow a page.
                let mut pieces = match combined {
                    Node::Leaf(leaf) => pack_entries(leaf.entries),
                    internal => fit(internal),
                }
                .into_iter();
                let (_, l) = pieces.next().expect("a piece");
                let (sep, r) = pieces.next().expect("two pieces");
                node.children[a] = self.store(node.children[a], &l)?;
                node.children[b] = self.store(node.children[b], &r)?;
                node.keys[a] = sep;
                small[a] = false;
                small[b] = false;
                let mut at = b;
                for (sep, n) in pieces {
                    at += 1;
                    node.children.insert(at, self.store_new(&n)?);
                    node.keys.insert(at - 1, sep);
                    small.insert(at, false);
                }
                i = at + 1;
            }
        }
        Ok(())
    }

    /// Stores a node's pieces: the first as the new version of `id`, the
    /// rest in new pages.
    fn store_pieces(
        &self,
        id: PageId,
        pieces: Vec<(Vec<u8>, Node)>,
    ) -> Result<Vec<(Vec<u8>, PageId, usize)>> {
        let mut out = Vec::with_capacity(pieces.len());
        for (i, (sep, node)) in pieces.into_iter().enumerate() {
            let size = node.size();
            let page = if i == 0 {
                self.store(id, &node)?
            } else {
                self.store_new(&node)?
            };
            out.push((sep, page, size));
        }
        Ok(out)
    }

    /// Applies a child's result to its parent `node`, rebalancing an
    /// underfull child.  Returns whether `node` changed.
    fn absorb(&mut self, node: &mut Internal, i: usize, out: Out) -> Result<bool> {
        match out {
            Out::One(c, size) => {
                let changed = node.children[i] != c;
                node.children[i] = c;
                if size < MIN_FILL && node.children.len() > 1 {
                    self.rebalance(node, i)?;
                    return Ok(true);
                }
                Ok(changed)
            }
            Out::Two(l, sep, r) => {
                node.children[i] = l;
                node.keys.insert(i, sep);
                node.children.insert(i + 1, r);
                Ok(true)
            }
        }
    }

    /// Merges child `i` of `node` with a sibling, or cuts the pair into
    /// pieces that each fit a page if they do not fit in one — as
    /// [`Self::normalize`] does: two leaves whose keys each shared a long
    /// prefix may share a short one together, and even halves of them
    /// could each outgrow a page.
    fn rebalance(&mut self, node: &mut Internal, i: usize) -> Result<()> {
        let mut small = vec![false; node.children.len()];
        small[i] = true;
        self.normalize(node, small)
    }

    /// Rewrites the keys in `[start, end)` that end with one of `tails`'
    /// old ends to end with its new one, in place where the key keeps its
    /// order among its leaf's keys and within its separators: the leaf's
    /// page written over (or, shared with a checkpoint, copied to a new
    /// one and its parents' pointers changed) — no entry taken out and put
    /// back, no value read.  The keys it could not rewrite so — a new key
    /// past the key after it, a tail reaching into the leaf's prefix —
    /// come back, each with its new key, for the caller to move.  What a
    /// vacuum makes a committed intent's versions with (issue #4).
    pub fn rekey(
        &mut self,
        start: &[u8],
        end: Option<&[u8]>,
        tails: &Tails,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        if tails.is_empty() || end.is_some_and(|e| e <= start) {
            return Ok(Vec::new());
        }
        // The leaves in the range, in order, each with its separators: a
        // walk of the internal nodes alone (the tree's height known, a
        // leaf is not read to be told one).
        let mut height = 0;
        let mut id = self.root;
        loop {
            let r = self.pool.fetch(id)?;
            let page = r.read();
            let v = View::new(&page).map_err(|reason| Error::Corrupt { page: id, reason })?;
            if v.is_leaf() {
                break;
            }
            id = v
                .child(0)
                .map_err(|reason| Error::Corrupt { page: id, reason })?;
            height += 1;
        }
        let mut leaves = Vec::new();
        self.rekey_leaves(self.root, height, start, end, (None, None), &mut leaves)?;
        // Each leaf looked through — on the workers, in runs, where there
        // are many: what is patched in place and what comes back to move.
        // Only read: the writes, each a few of the pager's locks (taken by
        // threads at once, waited on more than worked), after, on one.
        let scan = |run: &[RekeyLeaf]| -> Result<(Vec<Patches<'_>>, Vec<(Vec<u8>, Vec<u8>)>)> {
            let mut back = Vec::new();
            let mut patches = Vec::with_capacity(run.len());
            for leaf in run {
                patches.push(self.rekey_scan(leaf, start, end, tails, &mut back)?);
            }
            Ok((patches, back))
        };
        let workers = self.workers.min(leaves.len() / REKEY_RUN).max(1);
        let (patches, back) = if workers == 1 {
            scan(&leaves)?
        } else {
            let per = leaves.len().div_ceil(workers);
            let runs: Vec<Result<_>> = std::thread::scope(|sc| {
                let handles: Vec<_> = leaves
                    .chunks(per)
                    .map(|run| sc.spawn(|| scan(run)))
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join().unwrap_or(Err(Error::Corrupt {
                            page: self.root,
                            reason: "a rekeying worker panicked",
                        }))
                    })
                    .collect()
            });
            let (mut patches, mut back) = (Vec::with_capacity(leaves.len()), Vec::new());
            for run in runs {
                let (p, b) = run?;
                patches.extend(p);
                back.extend(b);
            }
            (patches, back)
        };
        // Written: the leaves, and the nodes above any moved, by the same
        // walk.
        let mut next = 0;
        if let Some(moved) =
            self.rekey_write(self.root, height, start, end, &leaves, &patches, &mut next)?
        {
            self.root = moved;
        }
        debug_assert_eq!(next, leaves.len());
        Ok(back)
    }

    /// The children of internal node `v` (page `id`, keys within `bounds`)
    /// holding keys of `[start, end)`: each its index, page and separators.
    fn rekey_children(
        v: &View<'_>,
        id: PageId,
        start: &[u8],
        end: Option<&[u8]>,
        bounds: (Option<&[u8]>, Option<&[u8]>),
    ) -> Result<Vec<(usize, PageId, Option<Vec<u8>>, Option<Vec<u8>>)>> {
        let corrupt = |reason| Error::Corrupt { page: id, reason };
        let first = v.child_index(start).map_err(corrupt)?;
        let last = match end {
            Some(e) => v.child_index(e).map_err(corrupt)?,
            None => v.len(),
        };
        let mut children = Vec::with_capacity(last + 1 - first);
        for c in first..=last {
            let lo = if c == 0 {
                bounds.0.map(<[u8]>::to_vec)
            } else {
                Some(v.key(c - 1).map_err(corrupt)?.to_vec())
            };
            let hi = if c == v.len() {
                bounds.1.map(<[u8]>::to_vec)
            } else {
                Some(v.key(c).map_err(corrupt)?.to_vec())
            };
            children.push((c, v.child(c).map_err(corrupt)?, lo, hi));
        }
        Ok(children)
    }

    /// The leaves under page `id`, `height` levels above them, holding
    /// keys of `[start, end)`, onto `out` in order.
    fn rekey_leaves(
        &self,
        id: PageId,
        height: usize,
        start: &[u8],
        end: Option<&[u8]>,
        bounds: (Option<&[u8]>, Option<&[u8]>),
        out: &mut Vec<RekeyLeaf>,
    ) -> Result<()> {
        if height == 0 {
            out.push(RekeyLeaf {
                id,
                lo: bounds.0.map(<[u8]>::to_vec),
                hi: bounds.1.map(<[u8]>::to_vec),
            });
            return Ok(());
        }
        let children = {
            let r = self.pool.fetch(id)?;
            let page = r.read();
            let v = View::new(&page).map_err(|reason| Error::Corrupt { page: id, reason })?;
            if v.is_leaf() {
                return Err(Error::Corrupt {
                    page: id,
                    reason: "a leaf above the leaves",
                });
            }
            Self::rekey_children(&v, id, start, end, bounds)?
        };
        for (_, child, lo, hi) in children {
            let b = (lo.as_deref(), hi.as_deref());
            self.rekey_leaves(child, height - 1, start, end, b, out)?;
        }
        Ok(())
    }

    /// Leaf `leaf`'s entries in `[start, end)` that end with an old tail:
    /// those patched in place (entry index, new tail), the rest onto
    /// `back` with their new keys.
    fn rekey_scan<'t>(
        &self,
        leaf: &RekeyLeaf,
        start: &[u8],
        end: Option<&[u8]>,
        tails: &'t Tails,
        back: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Patches<'t>> {
        let id = leaf.id;
        let corrupt = |reason| Error::Corrupt { page: id, reason };
        let (lo, hi) = (leaf.lo.as_deref(), leaf.hi.as_deref());
        let r = self.pool.fetch(id)?;
        let page = r.read();
        let v = View::new(&page).map_err(corrupt)?;
        if !v.is_leaf() {
            return Err(corrupt("an internal node among the leaves"));
        }
        let from = v.search(start, false).map_err(corrupt)?;
        let to = match end {
            Some(e) => v.search(e, false).map_err(corrupt)?,
            None => v.len(),
        };
        let plen = v.prefix_len();
        let tlen = tails.len();
        // A leaf of an older format (before version 4's slots) is not
        // written in place.
        let current = page.payload()[0] >= 5;
        // The key before, rewritten (unless `!rewritten`: as it is, in the
        // leaf); two buffers swapped, kept for every key.
        let (mut prev, mut rewritten) = (Vec::with_capacity(64), false);
        let mut new = Vec::with_capacity(64);
        let mut patches = Vec::new();
        for i in from..to {
            let key = v.key(i).map_err(corrupt)?;
            // A key's tail looked up in its rest: no copy of a key whose
            // tail is no old end.
            let rest = key.rest;
            let Some(at) = rest.len().checked_sub(tlen) else {
                // A tail reaching into the prefix: moved, if one.
                let mut full = Vec::new();
                key.append_to(&mut full);
                if let Some(t) = tails.new_end(&full) {
                    let mut to = full.clone();
                    let at = to.len() - t.len();
                    to[at..].copy_from_slice(t);
                    back.push((full, to));
                }
                rewritten = false;
                continue;
            };
            let Some(tail) = tails.new_end(&rest[at..]) else {
                rewritten = false;
                continue;
            };
            new.clear();
            key.append_to(&mut new);
            let at = new.len() - tail.len();
            new[at..].copy_from_slice(tail);
            let above = match (rewritten, i) {
                (true, _) => new > prev,
                (false, 0) => lo.is_none_or(|lo| new.as_slice() >= lo),
                (false, _) => v.key(i - 1).map_err(corrupt)?.order(&new).is_lt(),
            };
            let below = if i + 1 < v.len() {
                v.key(i + 1).map_err(corrupt)?.order(&new).is_gt()
            } else {
                hi.is_none_or(|hi| new.as_slice() < hi)
            };
            // Strictly past the prefix: the prefix stays all the first
            // and last keys share.
            if above && below && at > plen && current {
                patches.push((i, tail));
                std::mem::swap(&mut prev, &mut new);
                rewritten = true;
            } else {
                let mut old = Vec::new();
                key.append_to(&mut old);
                back.push((old, new.clone()));
                rewritten = false;
            }
        }
        Ok(patches)
    }

    /// [`rekey`](Self::rekey)'s writes under page `id`, `height` levels
    /// above the leaves: each leaf's patches (`leaves[*next..]` and
    /// `patches`, in the order [`rekey_leaves`](Self::rekey_leaves) gave
    /// them), a moved page's new id in its parent.  Where the page went,
    /// if it moved.
    #[allow(clippy::too_many_arguments)]
    fn rekey_write(
        &self,
        id: PageId,
        height: usize,
        start: &[u8],
        end: Option<&[u8]>,
        leaves: &[RekeyLeaf],
        patches: &[Patches<'_>],
        next: &mut usize,
    ) -> Result<Option<PageId>> {
        let corrupt = |reason| Error::Corrupt { page: id, reason };
        if height == 0 {
            let i = *next;
            *next += 1;
            if leaves.get(i).is_none_or(|l| l.id != id) {
                return Err(corrupt("a leaf the rekeying did not look through"));
            }
            if patches[i].is_empty() {
                return Ok(None);
            }
            return self.rekey_page(id, true, |page| {
                for &(e, tail) in &patches[i] {
                    if !crate::node::patch_key_tail(page, e, tail).map_err(corrupt)? {
                        return Err(corrupt("a key's tail past its rest"));
                    }
                }
                Ok(())
            });
        }
        // The bounds matter not here: the same children as the walk that
        // listed the leaves.
        let children = {
            let r = self.pool.fetch(id)?;
            let page = r.read();
            let v = View::new(&page).map_err(corrupt)?;
            Self::rekey_children(&v, id, start, end, (None, None))?
        };
        let mut moved = Vec::new();
        for (c, child, _, _) in children {
            if let Some(to) =
                self.rekey_write(child, height - 1, start, end, leaves, patches, next)?
            {
                moved.push((c, to));
            }
        }
        if moved.is_empty() {
            return Ok(None);
        }
        self.rekey_page(id, false, |page| {
            for &(c, to) in &moved {
                crate::node::set_child(page, c, to).map_err(corrupt)?;
            }
            Ok(())
        })
    }

    /// Page `id` changed by `patch`: in place where it is writable, else a
    /// copy, `id` freed — the copy's id then.
    fn rekey_page(
        &self,
        id: PageId,
        leaf: bool,
        patch: impl FnOnce(&mut Page) -> Result<()>,
    ) -> Result<Option<PageId>> {
        if self.pool.is_writable(id) {
            let r = self.pool.fetch(id)?;
            patch(&mut *r.write()?)?;
            return Ok(None);
        }
        let mut copy = {
            let r = self.pool.fetch(id)?;
            let page = r.read();
            page.clone()
        };
        patch(&mut copy)?;
        let r = self
            .pool
            .create(if leaf { LEAF } else { crate::node::INTERNAL })?;
        let to = r.id();
        r.write()?.payload_mut().copy_from_slice(copy.payload());
        drop(r);
        self.pool.free_in(id, self.branch)?;
        Ok(Some(to))
    }

    /// Removes `key`; returns whether it was present.
    pub fn remove(&mut self, key: &[u8]) -> Result<bool> {
        match self.remove_at(self.root, key)? {
            None => Ok(false),
            Some(out) => {
                self.set_root(out)?;
                Ok(true)
            }
        }
    }

    fn remove_at(&mut self, id: PageId, key: &[u8]) -> Result<Option<Out>> {
        match self.load(id)? {
            Node::Leaf(mut leaf) => {
                let Ok(i) = leaf.search(key) else {
                    return Ok(None);
                };
                let (_, val) = leaf.entries.remove(i);
                self.free_val(&val)?;
                Ok(Some(self.finish(id, Node::Leaf(leaf))?))
            }
            Node::Internal(mut node) => {
                let i = node.child_index(key);
                let Some(out) = self.remove_at(node.children[i], key)? else {
                    return Ok(None);
                };
                if self.absorb(&mut node, i, out)? {
                    Ok(Some(self.finish(id, Node::Internal(node))?))
                } else {
                    Ok(Some(Out::One(id, node.size())))
                }
            }
        }
    }

    // --------------------------------------------------------------- erasure

    /// Erasure (PLAN.md §M14.24 R2b, issue #25): every separator in
    /// `ranges` that is not the first key of the subtree after it — a key
    /// removed since a split made it a separator, its bytes (a row's
    /// primary key, an index entry's) kept in the internal node however
    /// its versions were purged — made that first key, one the tree
    /// holds; the nodes on the way written anew (split where a longer key
    /// no longer fits), their old pages freed for a scrub to zero.  How
    /// many were renewed.
    pub fn renew_separators(&mut self, ranges: &[KeyRange]) -> Result<u64> {
        let ranges = merge_ranges(ranges.to_vec());
        let mut renewed = 0;
        if ranges.is_empty() {
            return Ok(0);
        }
        let (out, _) = self.renew_at(self.root, (None, None), &ranges, &mut renewed)?;
        if renewed > 0 {
            self.set_root(out)?;
        }
        Ok(renewed)
    }

    /// [`renew_separators`](Self::renew_separators) under page `id`, whose
    /// keys are in `span` (`[lo, hi)`, `None` unbounded): where the node
    /// went, and the first key under it.  A leaf is read in place, not
    /// decoded: only its first key is wanted.
    fn renew_at(
        &mut self,
        id: PageId,
        span: (Option<&[u8]>, Option<&[u8]>),
        ranges: &[KeyRange],
        renewed: &mut u64,
    ) -> Result<(Out, Option<Vec<u8>>)> {
        {
            let r = self.pool.fetch(id)?;
            let page = r.read();
            let corrupt = |reason| Error::Corrupt { page: id, reason };
            let v = View::new(&page).map_err(corrupt)?;
            if v.is_leaf() {
                let first = if v.is_empty() {
                    None
                } else {
                    let mut k = Vec::new();
                    v.key(0).map_err(corrupt)?.append_to(&mut k);
                    Some(k)
                };
                return Ok((Out::One(id, 0), first));
            }
        }
        let Node::Internal(mut node) = self.load(id)? else {
            unreachable!("an internal node, read above")
        };
        let before = *renewed;
        // The children first, from the last (a child split in two does not
        // move the ones still to do), each child's first key kept: what
        // the separator before it is checked against.
        let mut firsts: Vec<Option<Option<Vec<u8>>>> = vec![None; node.children.len()];
        for i in (0..node.children.len()).rev() {
            let lo = if i == 0 {
                span.0.map(<[u8]>::to_vec)
            } else {
                Some(node.keys[i - 1].clone())
            };
            let hi = match node.keys.get(i) {
                Some(k) => Some(k.clone()),
                None => span.1.map(<[u8]>::to_vec),
            };
            if !overlaps(ranges, lo.as_deref(), hi.as_deref()) {
                continue;
            }
            let (out, first) = self.renew_at(
                node.children[i],
                (lo.as_deref(), hi.as_deref()),
                ranges,
                renewed,
            )?;
            match out {
                Out::One(c, _) => {
                    node.children[i] = c;
                    firsts[i] = Some(first);
                }
                Out::Two(l, sep, r) => {
                    node.children[i] = l;
                    node.keys.insert(i, sep);
                    node.children.insert(i + 1, r);
                    // The separator moved up is one the child renewed
                    // (or out of the ranges): nothing to check it against.
                    firsts.insert(i + 1, None);
                    firsts[i] = Some(first);
                }
            }
        }
        // Then its own: separator `i` is before child `i + 1`, whose span
        // begins at it — so one in the ranges had its child walked above.
        for i in 0..node.keys.len() {
            if !within(ranges, &node.keys[i]) {
                continue;
            }
            // (A subtree is empty only as the root: removals merge a
            // child left small.)
            let Some(Some(new)) = firsts[i + 1].take() else {
                continue;
            };
            if new != node.keys[i] {
                node.keys[i] = new;
                *renewed += 1;
            }
        }
        let first = match firsts[0].take() {
            Some(f) => f,
            None => self.first_key(node.children[0])?,
        };
        // Nothing renewed here or below: no child moved either.
        if *renewed == before {
            return Ok((Out::One(id, 0), first));
        }
        Ok((self.finish(id, Node::Internal(node))?, first))
    }

    /// The first key under page `id`, if any — the nodes on the way read
    /// in place.
    fn first_key(&self, mut id: PageId) -> Result<Option<Vec<u8>>> {
        loop {
            let r = self.pool.fetch(id)?;
            let page = r.read();
            let corrupt = |reason| Error::Corrupt { page: id, reason };
            let v = View::new(&page).map_err(corrupt)?;
            if v.is_leaf() {
                if v.is_empty() {
                    return Ok(None);
                }
                let mut k = Vec::new();
                v.key(0).map_err(corrupt)?.append_to(&mut k);
                return Ok(Some(k));
            }
            id = v.child(0).map_err(corrupt)?;
        }
    }

    /// Frees every page of the tree (it must not be used afterwards).
    pub fn destroy(self) -> Result<()> {
        self.release_younger(None)
    }

    /// Frees every page of the tree born after commit `origin` (all of
    /// them with `None`); it must not be used afterwards.  A subtree whose
    /// root was born then or before is skipped whole — a copy-on-write
    /// tree never points to a younger page — so dropping a branch costs
    /// what the branch changed (PLAN.md §M14.13).
    pub fn release_younger(&self, origin: Option<u64>) -> Result<()> {
        let mut stack = vec![self.root];
        while let Some(id) = stack.pop() {
            if let Some(o) = origin
                && self.pool.birth(id)? <= o
            {
                continue;
            }
            match self.load(id)? {
                Node::Internal(n) => stack.extend(n.children),
                Node::Leaf(leaf) => {
                    for (_, v) in &leaf.entries {
                        self.free_val(v)?;
                    }
                }
            }
            self.pool.free_in(id, self.branch)?;
        }
        Ok(())
    }

    /// Where this tree and `base` may hold different entries (PLAN.md
    /// §M14.18 O3, an incremental backup's): key ranges `[lo, hi)`
    /// (`None`: unbounded), ascending and apart; outside them both reach
    /// the same pages at the same bounds, so hold the same entries.
    ///
    /// This tree's subtrees whose root was born by `origin` (base's
    /// branch point, when both trees were one) are not walked — a
    /// copy-on-write tree never points to a younger page — but taken as
    /// shared only where base reaches the same page between the same
    /// separators: base's walk checks each, so the answer holds for any
    /// two trees of the pool, and costs what changed (and the pages read
    /// to learn their births: a changed leaf's siblings).  ZFS's and
    /// btrfs's send compare two snapshots' trees the same way.
    pub fn diff_ranges(&self, base: &BTree, origin: u64) -> Result<Vec<KeyRange>> {
        let mut shared: std::collections::HashMap<u64, KeyRange> = Default::default();
        let mut ranges: Vec<KeyRange> = Vec::new();
        let children = |n: Internal, lo: Option<Vec<u8>>, hi: Option<Vec<u8>>| {
            let last = n.keys.len();
            n.children
                .into_iter()
                .enumerate()
                .map(|(i, c)| {
                    let clo = if i == 0 {
                        lo.clone()
                    } else {
                        Some(n.keys[i - 1].clone())
                    };
                    let chi = if i == last {
                        hi.clone()
                    } else {
                        Some(n.keys[i].clone())
                    };
                    (c, clo, chi)
                })
                .collect::<Vec<_>>()
        };
        let mut stack = vec![(self.root, None, None)];
        while let Some((id, lo, hi)) = stack.pop() {
            if self.pool.birth(id)? <= origin {
                shared.insert(id.0, (lo, hi));
                continue;
            }
            match self.load(id)? {
                Node::Leaf(_) => ranges.push((lo, hi)),
                Node::Internal(n) => stack.extend(children(n, lo, hi)),
            }
        }
        let mut stack = vec![(base.root, None, None)];
        while let Some((id, lo, hi)) = stack.pop() {
            match shared.get(&id.0) {
                Some(b) if b.0 == lo && b.1 == hi => continue,
                // Shared, between other separators: both places differ.
                Some(b) => {
                    ranges.push(b.clone());
                    ranges.push((lo, hi));
                    continue;
                }
                None => {}
            }
            match base.load(id)? {
                Node::Leaf(_) => ranges.push((lo, hi)),
                Node::Internal(n) => stack.extend(children(n, lo, hi)),
            }
        }
        Ok(merge_ranges(ranges))
    }

    // ----------------------------------------------------------------- check

    /// Verifies the tree's invariants: keys strictly ascending and within
    /// their separators, every leaf at the same depth, every node fitting
    /// its page and (except the root) at least [`MIN_FILL`] full, overflow
    /// chains matching their lengths, no page used twice.
    pub fn check(&self) -> Result<TreeCheck> {
        let mut out = TreeCheck::default();
        let mut leaf_depth = None;
        self.check_node(self.root, None, None, 1, true, &mut leaf_depth, &mut out)?;
        out.depth = leaf_depth.unwrap_or(1);
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn check_node(
        &self,
        id: PageId,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
        depth: usize,
        is_root: bool,
        leaf_depth: &mut Option<usize>,
        out: &mut TreeCheck,
    ) -> Result<()> {
        let bad = |reason| Err(Error::Corrupt { page: id, reason });
        if !out.pages.insert(id.0) {
            return bad("page used twice in the tree");
        }
        let node = self.load(id)?;
        let size = node.size();
        if size > PAYLOAD_SIZE {
            return bad("node larger than a page");
        }
        if !is_root && size < MIN_FILL {
            return bad("node under the minimum fill");
        }
        let keys: Vec<&[u8]> = match &node {
            Node::Leaf(l) => l.entries.iter().map(|(k, _)| k.as_slice()).collect(),
            Node::Internal(n) => n.keys.iter().map(Vec::as_slice).collect(),
        };
        if keys.windows(2).any(|w| w[0] >= w[1]) {
            return bad("keys not strictly ascending");
        }
        if keys
            .iter()
            .any(|k| lo.is_some_and(|lo| *k < lo) || hi.is_some_and(|hi| *k >= hi))
        {
            return bad("key outside its separators");
        }
        match &node {
            Node::Leaf(leaf) => {
                if *leaf_depth.get_or_insert(depth) != depth {
                    return bad("leaves at different depths");
                }
                out.entries += leaf.entries.len() as u64;
                for (_, v) in &leaf.entries {
                    if let Val::Overflow { first, len, .. } = v {
                        for (page, _) in self.overflow_pages(*first, *len)? {
                            if !out.pages.insert(page.0) {
                                return Err(Error::Corrupt {
                                    page,
                                    reason: "overflow page used twice",
                                });
                            }
                        }
                    }
                }
            }
            Node::Internal(n) => {
                if n.children.len() != n.keys.len() + 1 || (is_root && n.keys.is_empty()) {
                    return bad("internal node with the wrong number of children");
                }
                for (i, child) in n.children.iter().enumerate() {
                    let clo = if i == 0 {
                        lo
                    } else {
                        Some(n.keys[i - 1].as_slice())
                    };
                    let chi = if i == n.keys.len() {
                        hi
                    } else {
                        Some(n.keys[i].as_slice())
                    };
                    self.check_node(*child, clo, chi, depth + 1, false, leaf_depth, out)?;
                }
            }
        }
        Ok(())
    }
}

/// A position between two entries of a tree; moves both ways.
pub struct Cursor<'t> {
    tree: &'t BTree,
    /// The internal pages above the current leaf: each with the child we
    /// are in and its number of children.
    path: Vec<(PageId, usize, usize)>,
    /// The current leaf, pinned, read in place.
    leaf: Option<PageRef<'t>>,
    leaf_len: usize,
    /// The cursor sits before entry `pos` of the leaf.
    pos: usize,
    /// Leaves moved to one after another since the last seek: the
    /// read-ahead's window grows with them (1, 2, 4 … [`READ_AHEAD`]
    /// leaves), so an index lookup's few entries across a leaf's end read
    /// one page and a scan soon reads many — Linux's read-ahead ramps up
    /// the same way.
    run: u32,
}

impl std::fmt::Debug for Cursor<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cursor")
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

impl<'t> Cursor<'t> {
    /// Descends from `id` to a leaf, taking at each internal node the child
    /// `pick` chooses (pages read in place); `at` then places the cursor in
    /// the leaf.
    fn descend(
        &mut self,
        mut id: PageId,
        pick: impl Fn(&View) -> std::result::Result<usize, &'static str>,
        at: impl Fn(&View) -> std::result::Result<usize, &'static str>,
    ) -> Result<()> {
        loop {
            let corrupt = |reason| Error::Corrupt { page: id, reason };
            // An internal node from this thread's copy, if it has one.
            let step = |page: &Page| -> Result<Option<(usize, PageId, usize)>> {
                let v = View::new(page).map_err(corrupt)?;
                if v.is_leaf() {
                    return Ok(None);
                }
                let i = pick(&v).map_err(corrupt)?;
                Ok(Some((i, v.child(i).map_err(corrupt)?, v.len() + 1)))
            };
            if let Some(Some((i, child, n))) = self.tree.pool.read_copy(id, step).transpose()? {
                self.path.push((id, i, n));
                id = child;
                continue;
            }
            let r = self.tree.pool.fetch(id)?;
            let page = r.read();
            let v = View::new(&page).map_err(corrupt)?;
            if v.is_leaf() {
                self.leaf_len = v.len();
                self.pos = at(&v).map_err(corrupt)?;
                drop(page);
                self.leaf = Some(r);
                return Ok(());
            }
            let i = pick(&v).map_err(corrupt)?;
            let child = v.child(i).map_err(corrupt)?;
            if self.path.is_empty() {
                self.tree.pool.remember(&r, &page);
            }
            self.path.push((id, i, v.len() + 1));
            id = child;
        }
    }

    /// Moves before the first entry `>= key`.
    pub fn seek(&mut self, key: &[u8]) -> Result<()> {
        self.path.clear();
        self.run = 0;
        self.descend(
            self.tree.root,
            |v| v.child_index(key),
            |v| v.search(key, false),
        )
    }

    /// [`seek`](Self::seek), without a descent when `key` falls inside
    /// the current leaf (after its first key, at or before its last): for
    /// seeks to keys near one another, most stay in the leaf they are in.
    pub fn seek_near(&mut self, key: &[u8]) -> Result<()> {
        if let Some(r) = &self.leaf
            && self.leaf_len > 0
        {
            let page = r.read();
            let corrupt = |reason| Error::Corrupt {
                page: r.id(),
                reason,
            };
            let v = View::new(&page).map_err(corrupt)?;
            if v.key(0).map_err(corrupt)?.order(key).is_lt()
                && !v
                    .key(self.leaf_len - 1)
                    .map_err(corrupt)?
                    .order(key)
                    .is_lt()
            {
                self.pos = v.search(key, false).map_err(corrupt)?;
                return Ok(());
            }
        }
        self.seek(key)
    }

    /// Moves before the first entry `> key`.
    pub fn seek_after(&mut self, key: &[u8]) -> Result<()> {
        self.path.clear();
        self.run = 0;
        self.descend(
            self.tree.root,
            |v| v.child_index(key),
            |v| v.search(key, true),
        )
    }

    /// Moves after the last entry.
    pub fn seek_end(&mut self) -> Result<()> {
        self.path.clear();
        self.run = 0;
        self.descend(self.tree.root, |v| Ok(v.len()), |v| Ok(v.len()))
    }

    /// Entry `i` of the current leaf.
    fn entry(&self, i: usize) -> Result<(Vec<u8>, Vec<u8>)> {
        let (mut key, mut val) = (Vec::new(), Vec::new());
        self.entry_into(i, &mut key, &mut val)?;
        Ok((key, val))
    }

    /// Entry `i` of the current leaf, into `key` and `val` (replacing what
    /// they held, their buffers reused).
    fn entry_into(&self, i: usize, key: &mut Vec<u8>, val: &mut Vec<u8>) -> Result<()> {
        self.key_into(i, key)?;
        self.value_into(i, val)
    }

    /// Entry `i`'s key into `key`.
    fn key_into(&self, i: usize, key: &mut Vec<u8>) -> Result<()> {
        let r = self.leaf.as_ref().expect("a cursor is always in a leaf");
        let page = r.read();
        let corrupt = |reason| Error::Corrupt {
            page: r.id(),
            reason,
        };
        let v = View::new(&page).map_err(corrupt)?;
        key.clear();
        v.key(i).map_err(corrupt)?.append_to(key);
        Ok(())
    }

    /// Entry `i`'s value into `val`.
    fn value_into(&self, i: usize, val: &mut Vec<u8>) -> Result<()> {
        let r = self.leaf.as_ref().expect("a cursor is always in a leaf");
        let page = r.read();
        let corrupt = |reason| Error::Corrupt {
            page: r.id(),
            reason,
        };
        let v = View::new(&page).map_err(corrupt)?;
        val.clear();
        let id = r.id();
        match v.value(i).map_err(corrupt)? {
            ValRef::Overflow { first, len, raw } => {
                drop(page);
                self.tree
                    .read_ref(id, ValRef::Overflow { first, len, raw }, val)?;
            }
            other => self.tree.read_ref(id, other, val)?,
        }
        Ok(())
    }

    /// Child `i` of internal page `id`.
    fn child(&self, id: PageId, i: usize) -> Result<PageId> {
        let r = self.tree.pool.fetch(id)?;
        let page = r.read();
        let corrupt = |reason| Error::Corrupt { page: id, reason };
        View::new(&page).and_then(|v| v.child(i)).map_err(corrupt)
    }

    /// The entry after the cursor, moving past it.
    pub fn next_entry(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let (mut key, mut val) = (Vec::new(), Vec::new());
        Ok(self.next_into(&mut key, &mut val)?.then_some((key, val)))
    }

    /// [`next_entry`](Self::next_entry) into `key` and `val` (their buffers
    /// reused); false at the end.
    pub fn next_into(&mut self, key: &mut Vec<u8>, val: &mut Vec<u8>) -> Result<bool> {
        self.next_within(key, val, &|_| true)
    }

    /// [`next_into`](Self::next_into), the value read only when `keep` holds
    /// for the key: false at the end and at a key `keep` refuses (its value
    /// — perhaps long, compressed, in overflow pages — left unread).
    pub fn next_within(
        &mut self,
        key: &mut Vec<u8>,
        val: &mut Vec<u8>,
        keep: &dyn Fn(&[u8]) -> bool,
    ) -> Result<bool> {
        if !self.next_key_within(key, keep)? {
            return Ok(false);
        }
        self.value_into(self.pos - 1, val)?;
        Ok(true)
    }

    /// The value of the entry [`next_key_within`](Self::next_key_within)
    /// gave last, into `val`: decompressed, its overflow chain read.
    pub fn last_value_into(&self, val: &mut Vec<u8>) -> Result<()> {
        self.value_into(self.pos - 1, val)
    }

    /// The value of the entry [`next_key_within`](Self::next_key_within)
    /// gave last into `val` when it is stored in its cell, uncompressed,
    /// at most `max` bytes long (true); else false, `val` as it was — a
    /// value compressed or in overflow pages is longer, and not read.
    pub fn last_small_value_into(&self, val: &mut Vec<u8>, max: usize) -> Result<bool> {
        let r = self.leaf.as_ref().expect("a cursor is always in a leaf");
        let page = r.read();
        let corrupt = |reason| Error::Corrupt {
            page: r.id(),
            reason,
        };
        let v = View::new(&page).map_err(corrupt)?;
        match v.value(self.pos - 1).map_err(corrupt)? {
            ValRef::Inline(b) if b.len() <= max => {
                val.clear();
                val.extend_from_slice(b);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// [`next_within`](Self::next_within) without the value: the next
    /// entry's key — its value, compressed or in overflow pages, not read
    /// until [`last_value_into`](Self::last_value_into) asks.
    #[inline]
    pub fn next_key_within(
        &mut self,
        key: &mut Vec<u8>,
        keep: &dyn Fn(&[u8]) -> bool,
    ) -> Result<bool> {
        loop {
            if self.pos < self.leaf_len {
                self.key_into(self.pos, key)?;
                if !keep(key) {
                    return Ok(false);
                }
                self.pos += 1;
                return Ok(true);
            }
            if !self.next_leaf()? {
                return Ok(false);
            }
        }
    }

    /// To the next leaf, at its first entry; false past the last.  Up to
    /// the first ancestor with a child to the right, then down its
    /// leftmost path.  The next leaf, if not cached, is read with the
    /// parent's next leaves after it (a read-ahead, its window growing with
    /// the run of leaves).
    fn next_leaf(&mut self) -> Result<bool> {
        let window = 1usize << self.run.min(READ_AHEAD.trailing_zeros());
        self.run = self.run.saturating_add(1);
        let mut parent = window > 1;
        loop {
            let Some((id, i, n)) = self.path.pop() else {
                return Ok(false);
            };
            if i + 1 < n {
                let child = if parent {
                    self.next_children(id, i + 1, n.min(i + 1 + window))?
                } else {
                    self.child(id, i + 1)?
                };
                self.path.push((id, i + 1, n));
                // A leaf a scan moves on to is read whole first
                // ([`View::touch`]) — not the first after a seek: an index
                // lookup's few entries across a leaf's end read a line or
                // two of it.
                let whole = window > 1;
                self.descend(
                    child,
                    |_| Ok(0),
                    |v| {
                        if whole {
                            v.touch();
                        }
                        Ok(0)
                    },
                )?;
                return Ok(true);
            }
            parent = false;
        }
    }

    /// The entries from the cursor to its leaf's end — the next leaf's
    /// when this one is used up — under one look at the page: each one's
    /// key (into `key`), the key before it (`prev`: the two buffers
    /// swapped, no key copied; empty before the first) and, when its value
    /// is in the cell and at most `max` bytes long, that value, given to
    /// `each`.  It stops before an entry `keep` refuses (false: nothing
    /// follows) or `each` declines (that entry stays the next, `prev` as
    /// it was).  What a scan that counts reads (PLAN.md §M14.33 R3b): an
    /// entry at a time, the page was latched and its header read three
    /// times an entry.
    pub fn leaf_entries(
        &mut self,
        key: &mut Vec<u8>,
        prev: &mut Vec<u8>,
        max: usize,
        keep: &dyn Fn(&[u8]) -> bool,
        each: &mut dyn FnMut(&[u8], &[u8], Option<&[u8]>) -> Result<bool>,
    ) -> Result<bool> {
        if self.pos >= self.leaf_len && !self.next_leaf()? {
            return Ok(false);
        }
        let r = self.leaf.as_ref().expect("a cursor is always in a leaf");
        let page = r.read();
        let corrupt = |reason| Error::Corrupt {
            page: r.id(),
            reason,
        };
        let v = View::new(&page).map_err(corrupt)?;
        let mut pos = self.pos;
        let mut more = true;
        while pos < self.leaf_len {
            std::mem::swap(key, prev);
            key.clear();
            v.key(pos).map_err(corrupt)?.append_to(key);
            if !keep(key) {
                std::mem::swap(key, prev);
                more = false;
                break;
            }
            let small = match v.value(pos).map_err(corrupt)? {
                ValRef::Inline(b) if b.len() <= max => Some(b),
                _ => None,
            };
            if !each(prev, key, small)? {
                std::mem::swap(key, prev);
                break;
            }
            pos += 1;
        }
        drop(page);
        self.pos = pos;
        Ok(more)
    }

    /// Child `i` of the leaves' parent `id`; when it is not cached, it and
    /// the children after it before `n` are read ahead together.
    fn next_children(&self, id: PageId, i: usize, n: usize) -> Result<PageId> {
        let r = self.tree.pool.fetch(id)?;
        let page = r.read();
        let corrupt = |reason| Error::Corrupt { page: id, reason };
        let v = View::new(&page).map_err(corrupt)?;
        let child = v.child(i).map_err(corrupt)?;
        if !self.tree.pool.contains(child) {
            let ids = (i..n)
                .map(|j| v.child(j).map_err(corrupt))
                .collect::<Result<Vec<_>>>()?;
            drop(page);
            self.tree.pool.read_ahead(&ids);
        }
        Ok(child)
    }

    /// The entry before the cursor, moving before it.
    pub fn prev_entry(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        loop {
            if self.pos > 0 {
                self.pos -= 1;
                return self.entry(self.pos).map(Some);
            }
            loop {
                let Some((id, i, n)) = self.path.pop() else {
                    return Ok(None);
                };
                if i > 0 {
                    let child = self.child(id, i - 1)?;
                    self.path.push((id, i - 1, n));
                    self.descend(child, |v| Ok(v.len()), |v| Ok(v.len()))?;
                    break;
                }
            }
        }
    }
}

/// An iterator over a key range (see [`BTree::range`]).
pub struct Range<'t> {
    cursor: Cursor<'t>,
    /// Ascending: the upper bound; descending: the lower bound.
    end: Bound<Vec<u8>>,
    reverse: bool,
    done: bool,
    /// Descending: the value of the entry `next_key_into` gave last.
    stash: Vec<u8>,
}

impl std::fmt::Debug for Range<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Range")
            .field("reverse", &self.reverse)
            .finish_non_exhaustive()
    }
}

impl Range<'_> {
    /// The next entry into `key` and `val` (their buffers reused): what
    /// [`Iterator::next`] gives without allocating; false at the end.
    pub fn next_into(&mut self, key: &mut Vec<u8>, val: &mut Vec<u8>) -> Result<bool> {
        if self.done {
            return Ok(false);
        }
        let more = if self.reverse {
            match self.cursor.prev_entry() {
                Ok(Some((k, v))) => {
                    (*key, *val) = (k, v);
                    Ok(true)
                }
                Ok(None) => Ok(false),
                Err(e) => Err(e),
            }
        } else {
            // The end checked on the key, before its value is read.
            let end = &self.end;
            self.cursor.next_within(key, val, &|k| match end {
                Bound::Unbounded => true,
                Bound::Included(e) => k <= &e[..],
                Bound::Excluded(e) => k < &e[..],
            })
        };
        match more {
            Ok(true) => {}
            Ok(false) => {
                self.done = true;
                return Ok(false);
            }
            Err(e) => {
                self.done = true;
                return Err(e);
            }
        }
        if self.inside(key) {
            Ok(true)
        } else {
            self.done = true;
            Ok(false)
        }
    }

    /// The next entry's key into `key`, its value not read: then
    /// [`value_into`](Self::value_into) reads it where it is wanted —
    /// skipping an entry costs its key, not its value's decompression.
    /// False at the end.
    pub fn next_key_into(&mut self, key: &mut Vec<u8>) -> Result<bool> {
        if self.reverse {
            let mut val = std::mem::take(&mut self.stash);
            let more = self.next_into(key, &mut val)?;
            self.stash = val;
            return Ok(more);
        }
        if self.done {
            return Ok(false);
        }
        let end = &self.end;
        let more = self.cursor.next_key_within(key, &|k| match end {
            Bound::Unbounded => true,
            Bound::Included(e) => k <= &e[..],
            Bound::Excluded(e) => k < &e[..],
        });
        match more {
            Ok(true) => Ok(true),
            Ok(false) => {
                self.done = true;
                Ok(false)
            }
            Err(e) => {
                self.done = true;
                Err(e)
            }
        }
    }

    /// The value of the entry [`next_key_into`](Self::next_key_into) gave
    /// last, into `val`.
    pub fn value_into(&mut self, val: &mut Vec<u8>) -> Result<()> {
        if self.reverse {
            val.clear();
            val.extend_from_slice(&self.stash);
            return Ok(());
        }
        self.cursor.last_value_into(val)
    }

    /// The value of the entry [`next_key_into`](Self::next_key_into) gave
    /// last into `val` when it is at most `max` bytes long (true); else
    /// false — read only where it is short and stored as it is, so a
    /// scan that asks only whether a value is a short marker (a
    /// tombstone) does not decompress the long ones.
    pub fn small_value_into(&mut self, val: &mut Vec<u8>, max: usize) -> Result<bool> {
        if self.reverse {
            if self.stash.len() > max {
                return Ok(false);
            }
            val.clear();
            val.extend_from_slice(&self.stash);
            return Ok(true);
        }
        self.cursor.last_small_value_into(val, max)
    }

    /// [`Cursor::leaf_entries`] within the range: false once it is done;
    /// `None` for a descending range (an entry at a time there).
    pub fn leaf_entries(
        &mut self,
        key: &mut Vec<u8>,
        prev: &mut Vec<u8>,
        max: usize,
        each: &mut dyn FnMut(&[u8], &[u8], Option<&[u8]>) -> Result<bool>,
    ) -> Result<Option<bool>> {
        if self.reverse {
            return Ok(None);
        }
        if self.done {
            return Ok(Some(false));
        }
        let end = &self.end;
        let more = self.cursor.leaf_entries(
            key,
            prev,
            max,
            &|k| match end {
                Bound::Unbounded => true,
                Bound::Included(e) => k <= &e[..],
                Bound::Excluded(e) => k < &e[..],
            },
            each,
        );
        match more {
            Ok(more) => {
                self.done |= !more;
                Ok(Some(more))
            }
            Err(e) => {
                self.done = true;
                Err(e)
            }
        }
    }

    fn inside(&self, k: &[u8]) -> bool {
        match (&self.end, self.reverse) {
            (Bound::Unbounded, _) => true,
            (Bound::Included(e), false) => k <= &e[..],
            (Bound::Excluded(e), false) => k < &e[..],
            (Bound::Included(e), true) => k >= &e[..],
            (Bound::Excluded(e), true) => k > &e[..],
        }
    }
}

impl Iterator for Range<'_> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let item = if self.reverse {
            self.cursor.prev_entry()
        } else {
            let (mut k, mut v) = (Vec::new(), Vec::new());
            let end = &self.end;
            self.cursor
                .next_within(&mut k, &mut v, &|key| match end {
                    Bound::Unbounded => true,
                    Bound::Included(e) => key <= &e[..],
                    Bound::Excluded(e) => key < &e[..],
                })
                .map(|more| more.then_some((k, v)))
        };
        let (k, v) = match item {
            Ok(Some(kv)) => kv,
            Ok(None) => {
                self.done = true;
                return None;
            }
            Err(e) => {
                self.done = true;
                return Some(Err(e));
            }
        };
        if self.inside(&k) {
            Some(Ok((k, v)))
        } else {
            self.done = true;
            None
        }
    }
}
/// A node in pieces that each fit a page (even splits): each with the
/// separator before it (empty for the first).
fn fit(node: Node) -> Vec<(Vec<u8>, Node)> {
    let mut out = vec![(Vec::new(), node)];
    while let Some(i) = out.iter().position(|(_, n)| n.size() > PAYLOAD_SIZE) {
        let (sep, n) = out.remove(i);
        let (l, mid, r) = n.split();
        out.insert(i, (mid, r));
        out.insert(i, (sep, l));
    }
    out
}

/// An internal node a sorted batch grew, in pieces that each fit a page:
/// packed to about 7/8 as [`pack_cells`] packs leaves (a sorted build's
/// appends would leave [`fit`]'s even halves half full for good), a small
/// last piece evened out with the one before.  Each piece has a key (two
/// children) at least; each with the separator before it (empty for the
/// first).
fn pack_internal(node: Internal) -> Vec<(Vec<u8>, Node)> {
    if node.size() <= PAYLOAD_SIZE {
        return vec![(Vec::new(), Node::Internal(node))];
    }
    let target = PAYLOAD_SIZE * 7 / 8;
    let empty = || Internal {
        keys: Vec::new(),
        children: Vec::new(),
    };
    let base = empty().size();
    let Internal { keys, children } = node;
    let mut children = children.into_iter();
    let mut out: Vec<(Vec<u8>, Internal)> = Vec::new();
    let mut sep = Vec::new();
    let mut cur = empty();
    cur.children.extend(children.next());
    let mut size = base;
    for (k, c) in keys.into_iter().zip(children) {
        let cell = internal_cell_size(&k);
        if size + cell > target && !cur.keys.is_empty() {
            out.push((
                std::mem::replace(&mut sep, k),
                std::mem::replace(&mut cur, empty()),
            ));
            cur.children.push(c);
            size = base;
        } else {
            cur.keys.push(k);
            cur.children.push(c);
            size += cell;
        }
    }
    out.push((sep, cur));
    let mut pieces: Vec<(Vec<u8>, Node)> = Vec::with_capacity(out.len() + 1);
    if out.len() > 1 && out.last().is_some_and(|(_, n)| n.size() < MIN_FILL) {
        let (last_sep, last) = out.pop().expect("two");
        let (prev_sep, mut prev) = out.pop().expect("two");
        prev.keys.push(last_sep);
        prev.keys.extend(last.keys);
        prev.children.extend(last.children);
        let mut even = fit(Node::Internal(prev));
        even[0].0 = prev_sep;
        pieces.extend(out.into_iter().map(|(s, n)| (s, Node::Internal(n))));
        pieces.extend(even);
    } else {
        pieces.extend(out.into_iter().map(|(s, n)| (s, Node::Internal(n))));
    }
    pieces
}

/// The encoded size of a leaf of `cells`.
fn cells_size(cells: &[(&[u8], ValRef)]) -> usize {
    let bytes = cells.iter().map(|(k, v)| cell_size(k, *v)).sum();
    let prefix = match (cells.first(), cells.last()) {
        (Some((a, _)), Some((b, _))) => key_prefix(a, b, cells.len()),
        _ => 0,
    };
    leaf_size(bytes, cells.len(), prefix)
}

/// A leaf's entries in the pieces [`pack_cells`] cuts, each with the
/// separator before it (empty for the first).
fn pack_entries(mut entries: Vec<(Vec<u8>, Val)>) -> Vec<(Vec<u8>, Node)> {
    let ranges = {
        let cells: Vec<(&[u8], ValRef)> = entries
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_ref()))
            .collect();
        pack_cells(&cells)
    };
    let mut pieces = Vec::with_capacity(ranges.len());
    for r in ranges.iter().rev() {
        let piece = entries.split_off(r.start);
        let sep = if r.start == 0 {
            Vec::new()
        } else {
            piece[0].0.clone()
        };
        pieces.push((sep, Node::Leaf(Leaf { entries: piece })));
    }
    pieces.reverse();
    pieces
}

/// [`pack_leaf`] of cells by reference: the ranges of `cells` each piece
/// holds — the same pieces.
fn pack_cells(cells: &[(&[u8], ValRef)]) -> Vec<std::ops::Range<usize>> {
    if cells_size(cells) <= PAYLOAD_SIZE {
        return std::iter::once(0..cells.len()).collect();
    }
    let target = PAYLOAD_SIZE * 7 / 8;
    let mut pieces: Vec<std::ops::Range<usize>> = std::iter::once(0..0).collect();
    let mut bytes = 0;
    let mut size = leaf_size(0, 0, 0);
    for (i, (k, v)) in cells.iter().enumerate() {
        let cell = cell_size(k, *v);
        let piece = pieces.last().expect("one").clone();
        let grown = if piece.is_empty() {
            leaf_size(cell, 1, 0)
        } else {
            leaf_size(
                bytes + cell,
                piece.len() + 1,
                key_prefix(cells[piece.start].0, k, piece.len() + 1),
            )
        };
        if grown > target && !piece.is_empty() {
            pieces.push(i..i);
            bytes = 0;
            size = leaf_size(cell, 1, 0);
        } else {
            size = grown;
        }
        bytes += cell;
        pieces.last_mut().expect("one").end = i + 1;
    }
    // A small last piece: evened out with the one before (as `fit` splits
    // a leaf: by bytes, until each piece fits).
    if pieces.len() > 1 && size < MIN_FILL {
        let last = pieces.pop().expect("two");
        let prev = pieces.pop().expect("two");
        fit_cells(cells, prev.start..last.end, &mut pieces);
    }
    pieces
}

/// `range` of `cells` in pieces that each fit a page, split as
/// [`Node::split`] splits a leaf, appended to `out` in order.
fn fit_cells(
    cells: &[(&[u8], ValRef)],
    range: std::ops::Range<usize>,
    out: &mut Vec<std::ops::Range<usize>>,
) {
    if cells_size(&cells[range.clone()]) <= PAYLOAD_SIZE {
        out.push(range);
        return;
    }
    let sizes: Vec<usize> = cells[range.clone()]
        .iter()
        .map(|(k, v)| cell_size(k, *v))
        .collect();
    let k = range.start + balance_point(&sizes, 1, sizes.len() - 1);
    fit_cells(cells, range.start..k, out);
    fit_cells(cells, k..range.end, out);
}

/// The keys of leaf `v` (page `id`) whole, one after another, and where
/// each ends.
fn old_keys(id: PageId, v: &View) -> Result<(Vec<u8>, Vec<usize>)> {
    let mut arena = Vec::new();
    let mut ends = Vec::with_capacity(v.len());
    for i in 0..v.len() {
        v.key(i)
            .map_err(|reason| Error::Corrupt { page: id, reason })?
            .append_to(&mut arena);
        ends.push(arena.len());
    }
    Ok((arena, ends))
}

/// Sorted `entries` by the child of `node` they go to: each child's index
/// and its run of them.
#[allow(clippy::type_complexity)]
fn child_groups<'e>(
    node: &Internal,
    entries: &'e [(Vec<u8>, Option<Val>)],
) -> Vec<(usize, &'e [(Vec<u8>, Option<Val>)])> {
    let mut groups = Vec::new();
    let mut start = 0;
    while start < entries.len() {
        // Child `i` holds the keys below separator `i`: its run ends at the
        // first entry not below it (a search per child, not per entry).
        let i = node.child_index(&entries[start].0);
        let end = match node.keys.get(i) {
            Some(sep) => {
                start + entries[start..].partition_point(|(k, _)| k.as_slice() < sep.as_slice())
            }
            None => entries.len(),
        };
        groups.push((i, &entries[start..end]));
        start = end;
    }
    groups
}

/// A leaf a batch reaches: its page, its run of the batch.
struct Job {
    id: PageId,
    run: std::ops::Range<usize>,
}

/// A leaf merged on a worker ([`BTree::prepare_leaf`]), to install.
struct Prepared {
    freed: Vec<PageId>,
    pieces: Vec<(Vec<u8>, Page, usize)>,
}

/// A sorted batch's walk over the tree: the leaves prepared for it, taken
/// in order as the walk reaches them.
struct Prep<'b> {
    /// Every leaf the batch reaches, in order (none: every leaf merged by
    /// the walk itself).
    jobs: &'b [Job],
    shared: &'b Shared,
    /// The next job to take.
    next: usize,
    /// What drops entries of the leaves rewritten.
    filter: Option<&'b dyn LeafFilter>,
}

impl Prep<'_> {
    /// Leaf `id`'s preparation for the batch's run `run` — the next job's,
    /// waited for —; `None` when it is not the next job (merged where it
    /// is, then).
    fn take(&mut self, id: PageId, run: std::ops::Range<usize>) -> Result<Option<Prepared>> {
        match self.jobs.get(self.next) {
            Some(job) if job.id == id && job.run == run => {
                self.next += 1;
                self.shared.take(self.next - 1, id).map(Some)
            }
            _ => Ok(None),
        }
    }
}

/// The workers' and the walk's meeting point.  Jobs are claimed in order
/// by a counter and each one's result left in its own slot, so neither
/// side takes a shared lock per leaf; a condition variable is waited on
/// only by a worker too far ahead of the walk, or by the walk when the
/// leaf it needs is not ready.
struct Shared {
    /// The next job to claim.
    claimed: AtomicUsize,
    /// Jobs below this may be prepared.
    limit: AtomicUsize,
    /// The walk is over (workers stop), or a worker panicked.
    stop: AtomicBool,
    failed: AtomicBool,
    /// Each job's result, once prepared.
    slots: Vec<Mutex<Option<Result<Prepared>>>>,
    /// Who is waiting: workers for room, the walk for a leaf.
    waiting_workers: AtomicUsize,
    walk_waits: AtomicBool,
    wait: Mutex<()>,
    room: Condvar,
    ready: Condvar,
    /// How many jobs past the one the walk takes may be prepared.
    ahead: usize,
}

impl Shared {
    fn new(jobs: usize, ahead: usize) -> Self {
        Shared {
            claimed: AtomicUsize::new(0),
            limit: AtomicUsize::new(ahead.min(jobs)),
            stop: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            slots: (0..jobs).map(|_| Mutex::new(None)).collect(),
            waiting_workers: AtomicUsize::new(0),
            walk_waits: AtomicBool::new(false),
            wait: Mutex::new(()),
            room: Condvar::new(),
            ready: Condvar::new(),
            ahead,
        }
    }

    fn wait_lock(&self) -> MutexGuard<'_, ()> {
        self.wait.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A worker: claims the next job, waits for room ahead of the walk,
    /// prepares it.
    fn work(
        &self,
        tree: &BTree,
        jobs: &[Job],
        batch: &[(Vec<u8>, Option<Val>)],
        filter: Option<&dyn LeafFilter>,
    ) {
        /// Tells the walk when a worker panics, so it does not wait for
        /// a leaf that will not come.
        struct Panicking<'a>(&'a Shared);
        impl Drop for Panicking<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    self.0.failed.store(true, Ordering::SeqCst);
                    let _w = self.0.wait_lock();
                    self.0.ready.notify_all();
                }
            }
        }
        let _guard = Panicking(self);
        loop {
            let j = self.claimed.fetch_add(1, Ordering::Relaxed);
            if j >= jobs.len() {
                return;
            }
            if j >= self.limit.load(Ordering::SeqCst) {
                let mut w = self.wait_lock();
                self.waiting_workers.fetch_add(1, Ordering::SeqCst);
                while j >= self.limit.load(Ordering::SeqCst) && !self.stop.load(Ordering::SeqCst) {
                    w = self.room.wait(w).unwrap_or_else(|e| e.into_inner());
                }
                self.waiting_workers.fetch_sub(1, Ordering::SeqCst);
            }
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            let job = &jobs[j];
            let r = tree.prepare_leaf(job.id, &batch[job.run.clone()], filter);
            *self.slots[j].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
            // Either the walk sees the result, or this sees it waiting.
            fence(Ordering::SeqCst);
            if self.walk_waits.load(Ordering::SeqCst) {
                let _w = self.wait_lock();
                self.ready.notify_all();
            }
        }
    }

    /// Job `j`'s preparation (of leaf `id`), waited for; room made ahead.
    fn take(&self, j: usize, id: PageId) -> Result<Prepared> {
        let n = self.slots.len();
        // Room ahead in steps, not a wake-up per leaf.
        let limit = self.limit.load(Ordering::SeqCst);
        if j + self.ahead / 2 >= limit && limit < n {
            self.limit
                .store((j + 1 + self.ahead).min(n), Ordering::SeqCst);
            if self.waiting_workers.load(Ordering::SeqCst) > 0 {
                let _w = self.wait_lock();
                self.room.notify_all();
            }
        }
        let slot = |s: &Self| s.slots[j].lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(r) = slot(self) {
            return r;
        }
        let mut w = self.wait_lock();
        self.walk_waits.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let r = loop {
            if let Some(r) = slot(self) {
                break r;
            }
            if self.failed.load(Ordering::SeqCst) {
                break Err(Error::Corrupt {
                    page: id,
                    reason: "a worker preparing leaves failed",
                });
            }
            w = self.ready.wait(w).unwrap_or_else(|e| e.into_inner());
        };
        self.walk_waits.store(false, Ordering::SeqCst);
        drop(w);
        r
    }
}

/// Stops the workers when dropped.
struct Stop<'a>(&'a Shared);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::SeqCst);
        let _w = self.0.wait_lock();
        self.0.room.notify_all();
    }
}

thread_local! {
    /// Batches applied on this thread whose leaves were prepared on
    /// workers ([`parallel_batches`]).
    static PARALLEL_BATCHES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many sorted batches applied on this thread had their leaves
/// prepared on workers — for tests that the parallel path ran.
pub fn parallel_batches() -> u64 {
    PARALLEL_BATCHES.with(std::cell::Cell::get)
}

/// Leaves at least this many, or the batch is applied on one thread.
const PARALLEL_LEAVES: usize = 64;
/// Leaves a worker may prepare ahead of the walk (so many pages held).
const AHEAD_PER_WORKER: usize = 128;

/// A leaf's entries in pieces of about 7/8 of a page each (the last at
/// least [`MIN_FILL`]): each with its first key as the separator before it
/// (empty for the first).  Decoded entries: the reference [`pack_cells`]
/// is checked against.
#[cfg(test)]
fn pack_leaf(entries: Vec<(Vec<u8>, Val)>) -> Vec<(Vec<u8>, Node)> {
    let leaf = Leaf { entries };
    if leaf.size() <= PAYLOAD_SIZE {
        return vec![(Vec::new(), Node::Leaf(leaf))];
    }
    let target = PAYLOAD_SIZE * 7 / 8;
    let mut pieces: Vec<Vec<(Vec<u8>, Val)>> = vec![Vec::new()];
    // The piece being filled: its cells' bytes, and its size as stored —
    // its keys' shared prefix stored once.
    let mut cells = 0;
    let mut size = leaf_size(0, 0, 0);
    for (k, v) in leaf.entries {
        let cell = leaf_cell_size(&k, &v);
        let piece = pieces.last().expect("one");
        let grown = match piece.first() {
            None => leaf_size(cell, 1, 0),
            Some((first, _)) => leaf_size(
                cells + cell,
                piece.len() + 1,
                key_prefix(first, &k, piece.len() + 1),
            ),
        };
        if grown > target && !piece.is_empty() {
            pieces.push(Vec::new());
            cells = 0;
            size = leaf_size(cell, 1, 0);
        } else {
            size = grown;
        }
        cells += cell;
        pieces.last_mut().expect("one").push((k, v));
    }
    // A small last piece: evened out with the one before.
    if pieces.len() > 1 && size < MIN_FILL {
        let last = pieces.pop().expect("two");
        let mut prev = pieces.pop().expect("two");
        prev.extend(last);
        for (_, n) in fit(Node::Leaf(Leaf { entries: prev })) {
            if let Node::Leaf(l) = n {
                pieces.push(l.entries);
            }
        }
    }
    pieces
        .into_iter()
        .enumerate()
        .map(|(i, entries)| {
            let sep = if i == 0 {
                Vec::new()
            } else {
                entries[0].0.clone()
            };
            (sep, Node::Leaf(Leaf { entries }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The separators under `id` within `ranges` that are not the first
    /// key of the subtree after them.
    fn dead_keys(tree: &BTree, id: PageId, ranges: &[KeyRange], out: &mut Vec<Vec<u8>>) {
        let Node::Internal(n) = tree.load(id).unwrap() else {
            return;
        };
        for (i, k) in n.keys.iter().enumerate() {
            if within(ranges, k) && tree.first_key(n.children[i + 1]).unwrap().as_ref() != Some(k) {
                out.push(k.clone());
            }
        }
        for &c in &n.children {
            dead_keys(tree, c, ranges, out);
        }
    }

    fn dead_separators(tree: &BTree, id: PageId, ranges: &[KeyRange]) -> usize {
        let mut out = Vec::new();
        dead_keys(tree, id, ranges, &mut out);
        out.len()
    }

    /// Renewed separators longer than those they replace: the internal
    /// nodes holding them split, up to a new root, and the tree still
    /// holds what it held.
    #[test]
    fn renewed_separators_split_the_nodes_they_outgrow() {
        use nucleus_platform::Platform;
        let p = nucleus_platform::sim::SimPlatform::new(4);
        p.fs().create_dir_all(std::path::Path::new("/db")).unwrap();
        let pager = Arc::new(
            crate::pager::Pager::create(p.fs(), std::path::Path::new("/db/data")).unwrap(),
        );
        let mut tree = BTree::create(Arc::new(BufferPool::new(pager, 1 << 14))).unwrap();
        // Short keys, each followed by a long one, in no order: many
        // leaves begin with a short key, so many separators are short.
        let mut model = std::collections::BTreeMap::new();
        for n in 0..30_000u64 {
            let i = n * 7919 % 30_000;
            let short = format!("k{i:07}").into_bytes();
            let mut long = short.clone();
            long.extend_from_slice(&[b'z'; 400]);
            for k in [short, long] {
                tree.insert(&k, b"v").unwrap();
                model.insert(k, b"v".to_vec());
            }
        }
        let shorts: Vec<Vec<u8>> = model.keys().filter(|k| k.len() == 8).cloned().collect();
        for k in shorts {
            assert!(tree.remove(&k).unwrap());
            model.remove(&k);
        }
        let all: Vec<KeyRange> = vec![(None, None)];
        let dead = dead_separators(&tree, tree.root, &all);
        let (depth, pages) = {
            let c = tree.check().unwrap();
            (c.depth, c.pages.len())
        };
        assert_eq!(tree.renew_separators(&all).unwrap(), dead as u64);
        assert_eq!(dead_separators(&tree, tree.root, &all), 0);
        let c = tree.check().unwrap();
        assert!(
            c.pages.len() > pages && c.depth >= depth,
            "dead {dead}: pages {pages} -> {}, depth {depth} -> {}",
            c.pages.len(),
            c.depth
        );
        let held: Vec<Vec<u8>> = tree
            .range(Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .map(|e| e.unwrap().0)
            .collect();
        assert_eq!(held, model.keys().cloned().collect::<Vec<_>>());
    }

    /// Issue #25: keys a split made separators, removed, stay in the
    /// internal nodes until renewed — within the ranges asked, each then
    /// the first key of the subtree after it (some longer than the one it
    /// replaced, so nodes split); the tree checks out and holds what it
    /// held, and outside the ranges nothing changed.
    #[test]
    fn renewed_separators_are_keys_the_tree_holds() {
        use nucleus_platform::Platform;
        let p = nucleus_platform::sim::SimPlatform::new(3);
        p.fs().create_dir_all(std::path::Path::new("/db")).unwrap();
        let pager = Arc::new(
            crate::pager::Pager::create(p.fs(), std::path::Path::new("/db/data")).unwrap(),
        );
        let mut tree = BTree::create(Arc::new(BufferPool::new(pager, 1 << 14))).unwrap();
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let mut model = std::collections::BTreeMap::new();
        for i in 0..20_000u64 {
            let mut k = format!(
                "{}{:06}",
                if i % 2 == 0 { 'a' } else { 'b' },
                i * 7919 % 20_000
            )
            .into_bytes();
            let tail = if next(4) == 0 { 150 } else { next(4) };
            k.extend((0..tail).map(|_| b'a' + next(26) as u8));
            let v = vec![next(256) as u8; 1 + next(60) as usize];
            tree.insert(&k, &v).unwrap();
            model.insert(k, v);
        }
        let keys: Vec<Vec<u8>> = model.keys().cloned().collect();
        for k in keys {
            if next(10) < 4 {
                assert!(tree.remove(&k).unwrap());
                model.remove(&k);
            }
        }
        let a: Vec<KeyRange> = vec![(Some(b"a".to_vec()), Some(b"b".to_vec()))];
        let b: Vec<KeyRange> = vec![(Some(b"b".to_vec()), None)];
        let (dead_a, dead_b) = (
            dead_separators(&tree, tree.root, &a),
            dead_separators(&tree, tree.root, &b),
        );
        assert!(dead_a > 10 && dead_b > 10, "{dead_a} {dead_b}");
        // The search for erased bytes finds a removed key in a separator,
        // whole, though the node keeps the keys' common prefix apart.
        let mut dead = Vec::new();
        dead_keys(&tree, tree.root, &a, &mut dead);
        tree.pool().sync().unwrap();
        let found = crate::scan::find(p.fs(), std::path::Path::new("/db"), &dead).unwrap();
        let named: BTreeSet<usize> = found.iter().map(|f| f.needle).collect();
        assert_eq!(named.len(), dead.len());
        let height = tree.check().unwrap().depth;
        assert_eq!(tree.renew_separators(&a).unwrap(), dead_a as u64);
        assert_eq!(dead_separators(&tree, tree.root, &a), 0);
        assert_eq!(dead_separators(&tree, tree.root, &b), dead_b);
        tree.check().unwrap();
        assert!(tree.check().unwrap().depth >= height);
        // Again: nothing left to renew.
        assert_eq!(tree.renew_separators(&a).unwrap(), 0);
        assert_eq!(tree.renew_separators(&b).unwrap(), dead_b as u64);
        assert_eq!(dead_separators(&tree, tree.root, &[(None, None)]), 0);
        tree.check().unwrap();
        let held: Vec<(Vec<u8>, Vec<u8>)> = tree
            .range(Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        assert_eq!(
            held,
            model
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Vec<_>>()
        );
        for (k, v) in &model {
            assert_eq!(tree.get(k).unwrap().as_ref(), Some(v));
        }
        // One separator's key removed, the pages durable (copied on
        // write): that one renewed, every node on its way written anew.
        let one = {
            let Node::Internal(n) = tree.load(tree.root).unwrap() else {
                panic!("a tree of one leaf")
            };
            n.keys[n.keys.len() / 2].clone()
        };
        assert!(tree.remove(&one).unwrap());
        model.remove(&one);
        tree.pool().sync().unwrap();
        let root = tree.root;
        assert_eq!(tree.renew_separators(&[(None, None)]).unwrap(), 1);
        assert_ne!(tree.root, root);
        assert_eq!(dead_separators(&tree, tree.root, &[(None, None)]), 0);
        tree.check().unwrap();
        for (k, v) in &model {
            assert_eq!(tree.get(k).unwrap().as_ref(), Some(v));
        }
    }

    /// `pack_cells` cuts a leaf where `pack_leaf` (decoded entries) does,
    /// over leaves of every shape: short and long keys sharing prefixes or
    /// not, inline, compressed and overflow values, pieces left small.
    #[test]
    fn pack_cells_cuts_as_pack_leaf() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        for round in 0..2000 {
            let count = 1 + next(400) as usize;
            let shared = next(40) as usize;
            let mut keys: Vec<Vec<u8>> = (0..count)
                .map(|_| {
                    let mut k = vec![b'k'; shared];
                    let len = next(if round % 7 == 0 { 300 } else { 12 }) as usize;
                    k.extend((0..len).map(|_| next(256) as u8));
                    k
                })
                .collect();
            keys.sort();
            keys.dedup();
            let entries: Vec<(Vec<u8>, Val)> = keys
                .into_iter()
                .map(|k| {
                    let v = match next(10) {
                        0 => Val::Packed {
                            raw: 999,
                            block: vec![3; next(200) as usize],
                        },
                        1 => Val::Overflow {
                            first: PageId(7),
                            len: 50_000,
                            raw: (next(2) == 0).then_some(80_000),
                        },
                        _ => Val::Inline(vec![
                            1;
                            next(if round % 5 == 0 { 1500 } else { 60 }) as usize
                        ]),
                    };
                    (k, v)
                })
                .collect();
            let refs: Vec<(&[u8], ValRef)> = entries
                .iter()
                .map(|(k, v)| (k.as_slice(), v.as_ref()))
                .collect();
            let got: Vec<(Vec<u8>, Vec<(Vec<u8>, Val)>)> = pack_cells(&refs)
                .into_iter()
                .enumerate()
                .map(|(i, r)| {
                    let sep = if i == 0 {
                        Vec::new()
                    } else {
                        entries[r.start].0.clone()
                    };
                    (sep, entries[r].to_vec())
                })
                .collect();
            let want: Vec<(Vec<u8>, Vec<(Vec<u8>, Val)>)> = pack_leaf(entries.clone())
                .into_iter()
                .map(|(sep, n)| match n {
                    Node::Leaf(l) => (sep, l.entries),
                    Node::Internal(_) => unreachable!("leaves"),
                })
                .collect();
            assert_eq!(got, want, "round {round}");
            for (_, piece) in &got {
                let refs: Vec<(&[u8], ValRef)> = piece
                    .iter()
                    .map(|(k, v)| (k.as_slice(), v.as_ref()))
                    .collect();
                assert!(cells_size(&refs) <= PAYLOAD_SIZE, "round {round}");
                assert_eq!(
                    cells_size(&refs),
                    Node::Leaf(Leaf {
                        entries: piece.clone()
                    })
                    .size()
                );
            }
        }
    }

    /// `pack_internal` keeps every key and child in order (the separators
    /// between pieces are the keys that moved up), each piece fits a page
    /// with two children at least, and all but the last two are packed.
    #[test]
    fn pack_internal_packs_and_keeps_order() {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        for round in 0..500 {
            let count = 2 + next(if round % 3 == 0 { 2000 } else { 400 }) as usize;
            let mut keys: Vec<Vec<u8>> = (0..count)
                .map(|_| {
                    (0..4 + next(if round % 5 == 0 { 200 } else { 20 }))
                        .map(|_| next(256) as u8)
                        .collect()
                })
                .collect();
            keys.sort();
            keys.dedup();
            let children: Vec<PageId> = (0..=keys.len() as u64).map(PageId).collect();
            let node = Internal {
                keys: keys.clone(),
                children: children.clone(),
            };
            let pieces = pack_internal(node);
            let (mut got_keys, mut got_children) = (Vec::new(), Vec::new());
            for (i, (sep, n)) in pieces.iter().enumerate() {
                let Node::Internal(n) = n else {
                    unreachable!("internal")
                };
                assert!(n.size() <= PAYLOAD_SIZE, "round {round}");
                assert!(!n.keys.is_empty(), "round {round}");
                assert_eq!(n.children.len(), n.keys.len() + 1);
                assert_eq!(sep.is_empty(), i == 0, "round {round}");
                if i > 0 {
                    got_keys.push(sep.clone());
                }
                if i + 2 < pieces.len() {
                    assert!(n.size() > PAYLOAD_SIZE * 3 / 4, "round {round}");
                }
                got_keys.extend(n.keys.iter().cloned());
                got_children.extend(n.children.iter().copied());
            }
            assert_eq!(got_keys, keys, "round {round}");
            assert_eq!(got_children, children, "round {round}");
        }
    }
}
