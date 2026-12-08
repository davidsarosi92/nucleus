// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The log decoded into commits (PLAN.md §M17.5 R1, D25): what a replica
//! applies.
//!
//! The store's log holds key batches in commit order, each with a `meta`.
//! A commit's batch carries its timestamp — one past the last — and every
//! other batch (a large transaction's spilled intents, a savepoint's
//! undoing of them, the vacuum's rewrites and deletes, a fresh range's
//! mark) the last commit's: a batch whose meta passes every meta before it
//! is a commit, at that timestamp, and only a commit changes what a
//! snapshot sees.
//!
//! A commit's writes are its versions at its timestamp — and, for a
//! transaction that spilled, its intents, logged in batches before the
//! commit and gathered here by transaction id until its status record
//! (`00 02 | id → ts`) comes with the commit (PostgreSQL's reorder
//! buffer).  An intent deleted before then (a savepoint rolled back, the
//! transaction aborted) is dropped; a transaction that ends without a
//! status leaves intents the vacuum may sweep with no delete logged (and
//! one cut short by a crash, intents nobody deletes): [`LogReader`] drops
//! them once past a point of the log where the transaction no longer ran
//! ([`Decoder::forget_except`]).  A version deleted is the vacuum's (a delete is a tombstone
//! version): passed over.  A commit's time, with a retention by time, is
//! its commit-time record.
//!
//! The intents held are bounded ([`Decoder::spill_to`], PostgreSQL's
//! `logical_decoding_work_mem`): past the limit, the largest
//! transaction's go to its spill space as a sorted run, and its commit's
//! writes are its own merged with its runs ([`Commit::into_writes`], an
//! external sort's merge), never whole in memory.
//!
//! Not in the log, and so not decoded: what a transaction writes into a
//! fresh range without the WAL (D16; turned off while a replica follows),
//! and branches (§M14.13).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Weak};
use std::time::Duration;

use nucleus_storage::{Lsn, Store, decode_logged};

use crate::engine::{Inner, Timestamp};
use crate::error::{Error, Result};
use crate::mvcc::{STATUS, decode_key, decode_time, decode_value, intent_of, is_reserved};

/// A user key's write: its value, `None` a delete.
pub type Write = (Vec<u8>, Option<Vec<u8>>);

/// A commit as the log holds it.
#[derive(Debug)]
pub struct Commit {
    /// Its timestamp.
    pub ts: Timestamp,
    /// Its time (µs since the Unix epoch), with a retention by time.
    pub time: Option<u64>,
    /// What it wrote, by user key, ascending, each key once — unless its
    /// intents were spilled ([`spilled`](Self::spilled)).
    pub writes: Vec<Write>,
    /// What it wrote when its intents were spilled: read with
    /// [`into_writes`](Self::into_writes).
    pub spilled: Option<Merge>,
}

impl Commit {
    /// What it wrote, by user key, ascending, each key once, read back
    /// from spill space as it goes when its intents were spilled.
    pub fn into_writes(self) -> Writes {
        match self.spilled {
            Some(m) => Writes::Merged(m),
            None => Writes::Memory(self.writes.into_iter()),
        }
    }

    /// Its writes gathered into [`writes`](Self::writes) (a test's, or a
    /// caller's that holds the whole commit anyway).
    pub fn gather(&mut self) -> Result<()> {
        if let Some(m) = self.spilled.take() {
            self.writes = m.collect::<Result<_>>()?;
        }
        Ok(())
    }
}

/// Where a decoder puts the intents it holds past its memory
/// ([`Decoder::spill_to`]): space written and read by offset, one per
/// transaction, gone when dropped (a database's scratch files —
/// sealed when it is encrypted — on a server).
pub trait SpillSpace: Send {
    /// Writes `data` at `offset`.
    fn write_at(&mut self, offset: u64, data: &[u8]) -> std::io::Result<()>;
    /// Fills `buf` from `offset`.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()>;
}

/// Makes a [`SpillSpace`].
pub type MakeSpace = Box<dyn FnMut() -> std::io::Result<Box<dyn SpillSpace>> + Send>;

/// Spill space in memory (tests).
#[derive(Debug, Default)]
pub struct MemorySpace(Vec<u8>);

impl SpillSpace for MemorySpace {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        let end = offset as usize + data.len();
        if self.0.len() < end {
            self.0.resize(end, 0);
        }
        self.0[offset as usize..end].copy_from_slice(data);
        Ok(())
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let src = self
            .0
            .get(offset as usize..offset as usize + buf.len())
            .ok_or_else(|| std::io::Error::other("read past the end of spill space"))?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

/// An intent held: its write, or — once the transaction has runs — its
/// deletion, which hides the key in the runs before.
#[derive(Debug)]
enum Entry {
    Write(Option<Vec<u8>>),
    Gone,
}

fn entry_bytes(k: &[u8], e: &Entry) -> usize {
    k.len()
        + match e {
            Entry::Write(Some(v)) => v.len(),
            _ => 0,
        }
}

/// A transaction's intents: in memory, and in sorted runs written before.
#[derive(Default)]
struct Pending {
    mem: BTreeMap<Vec<u8>, Entry>,
    /// The bytes of `mem`.
    bytes: usize,
    space: Option<Box<dyn SpillSpace>>,
    /// Its runs in `space`, oldest first: `[start, end)`.
    runs: Vec<(u64, u64)>,
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending")
            .field("keys", &self.mem.len())
            .field("bytes", &self.bytes)
            .field("runs", &self.runs.len())
            .finish()
    }
}

/// How much of a run is read at once.
const RUN_BLOCK: usize = 64 << 10;

/// A run's entry: `u32` key length, key, `u8` 0 gone, 1 a delete, 2 a
/// value (then `u32` length and value).
fn put_entry(out: &mut Vec<u8>, k: &[u8], e: &Entry) {
    out.extend_from_slice(&(k.len() as u32).to_le_bytes());
    out.extend_from_slice(k);
    match e {
        Entry::Gone => out.push(0),
        Entry::Write(None) => out.push(1),
        Entry::Write(Some(v)) => {
            out.push(2);
            out.extend_from_slice(&(v.len() as u32).to_le_bytes());
            out.extend_from_slice(v);
        }
    }
}

impl Pending {
    /// Writes `mem` as a run after its others (none when it held only
    /// deletions hiding nothing).
    fn spill(&mut self, make: &mut MakeSpace) -> Result<()> {
        let first = self.runs.is_empty();
        let mut space = match self.space.take() {
            Some(s) => s,
            None => make().map_err(io)?,
        };
        let start = self.runs.last().map_or(0, |r| r.1);
        let mut at = start;
        let mut buf = Vec::with_capacity(RUN_BLOCK);
        for (k, e) in std::mem::take(&mut self.mem) {
            // Gone in the first run hides nothing.
            if first && matches!(e, Entry::Gone) {
                continue;
            }
            put_entry(&mut buf, &k, &e);
            if buf.len() >= RUN_BLOCK {
                space.write_at(at, &buf).map_err(io)?;
                at += buf.len() as u64;
                buf.clear();
            }
        }
        if !buf.is_empty() {
            space.write_at(at, &buf).map_err(io)?;
            at += buf.len() as u64;
        }
        self.bytes = 0;
        if at > start {
            self.runs.push((start, at));
        }
        self.space = Some(space);
        Ok(())
    }
}

fn io(e: std::io::Error) -> Error {
    Error::Storage(nucleus_storage::Error::Io(e))
}

/// A run being read back.
struct RunReader {
    /// Its space's index in [`Merge::spaces`].
    space: usize,
    pos: u64,
    end: u64,
    buf: Vec<u8>,
    at: usize,
}

impl RunReader {
    /// `n` bytes from the run, read in when not in `buf`.
    fn take(&mut self, spaces: &[Box<dyn SpillSpace>], n: usize) -> Result<&[u8]> {
        if self.buf.len() - self.at < n {
            self.buf.drain(..self.at);
            self.at = 0;
            let want = (n - self.buf.len())
                .max(RUN_BLOCK)
                .min((self.end - self.pos) as usize);
            if self.buf.len() + want < n {
                return Err(corrupt("a decoder's run cut short"));
            }
            let have = self.buf.len();
            self.buf.resize(have + want, 0);
            spaces[self.space]
                .read_at(self.pos, &mut self.buf[have..])
                .map_err(io)?;
            self.pos += want as u64;
        }
        let s = &self.buf[self.at..self.at + n];
        self.at += n;
        Ok(s)
    }

    fn next(&mut self, spaces: &[Box<dyn SpillSpace>]) -> Result<Option<(Vec<u8>, Entry)>> {
        if self.at == self.buf.len() && self.pos == self.end {
            return Ok(None);
        }
        let len = |b: &[u8]| u32::from_le_bytes(b.try_into().expect("four bytes")) as usize;
        let n = len(self.take(spaces, 4)?);
        let k = self.take(spaces, n)?.to_vec();
        let e = match self.take(spaces, 1)?[0] {
            0 => Entry::Gone,
            1 => Entry::Write(None),
            2 => {
                let n = len(self.take(spaces, 4)?);
                Entry::Write(Some(self.take(spaces, n)?.to_vec()))
            }
            _ => return Err(corrupt("a decoder's run entry")),
        };
        Ok(Some((k, e)))
    }
}

/// A source of [`Merge`], in key order.
enum Source {
    Memory(std::collections::btree_map::IntoIter<Vec<u8>, Entry>),
    Run(RunReader),
}

/// A commit's writes when its transaction's intents were spilled: its own
/// writes, the intents in memory and the runs, merged in key order, the
/// first source holding a key deciding it (a k-way merge, as an external
/// sort's).
pub struct Merge {
    sources: Vec<Source>,
    spaces: Vec<Box<dyn SpillSpace>>,
    /// Each source's next key, smallest first, ties by source.
    heads: std::collections::BinaryHeap<std::cmp::Reverse<(Vec<u8>, usize)>>,
    /// The entries of `heads`, by source.
    entries: Vec<Option<Entry>>,
    started: bool,
}

impl std::fmt::Debug for Merge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Merge")
            .field("sources", &self.sources.len())
            .finish_non_exhaustive()
    }
}

impl Merge {
    fn advance(&mut self, i: usize) -> Result<()> {
        let next = match &mut self.sources[i] {
            Source::Memory(it) => it.next(),
            Source::Run(r) => r.next(&self.spaces)?,
        };
        if let Some((k, e)) = next {
            self.heads.push(std::cmp::Reverse((k, i)));
            self.entries[i] = Some(e);
        }
        Ok(())
    }

    fn next_write(&mut self) -> Result<Option<Write>> {
        if !self.started {
            self.started = true;
            for i in 0..self.sources.len() {
                self.advance(i)?;
            }
        }
        while let Some(std::cmp::Reverse((k, i))) = self.heads.pop() {
            let e = self.entries[i].take().expect("a head's entry");
            self.advance(i)?;
            while let Some(std::cmp::Reverse((k2, j))) = self.heads.peek()
                && *k2 == k
            {
                let j = *j;
                self.heads.pop();
                self.entries[j] = None;
                self.advance(j)?;
            }
            if let Entry::Write(v) = e {
                return Ok(Some((k, v)));
            }
        }
        Ok(None)
    }
}

impl Iterator for Merge {
    type Item = Result<Write>;
    fn next(&mut self) -> Option<Result<Write>> {
        self.next_write().transpose()
    }
}

/// A commit's writes, in key order ([`Commit::into_writes`]).
#[derive(Debug)]
pub enum Writes {
    /// Held in memory.
    Memory(std::vec::IntoIter<Write>),
    /// Merged from what was spilled.
    Merged(Merge),
}

impl Iterator for Writes {
    type Item = Result<Write>;
    fn next(&mut self) -> Option<Result<Write>> {
        match self {
            Writes::Memory(it) => it.next().map(Ok),
            Writes::Merged(m) => m.next(),
        }
    }
}

/// Turns the log's records, in order, into commits.
#[derive(Default)]
pub struct Decoder {
    /// The last commit's timestamp seen (or given: commits at or before
    /// it are already had, and passed over).
    last: u64,
    /// Commits at or before this one are not returned.
    after: u64,
    /// Spilled intents by transaction, until its commit.
    pending: HashMap<u64, Pending>,
    /// Their bytes in memory.
    pending_bytes: usize,
    /// The most bytes of intents held in memory, and where the rest go
    /// ([`Decoder::spill_to`]).
    spill: Option<(usize, MakeSpace)>,
    /// Where each such transaction's first intent is in the log: decoding
    /// again must start there to gather it ([`Decoder::restart`]).
    firsts: HashMap<u64, Lsn>,
}

fn corrupt(reason: &'static str) -> Error {
    Error::Corrupt(reason)
}

impl std::fmt::Debug for Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decoder")
            .field("last", &self.last)
            .field("after", &self.after)
            .field("pending", &self.pending)
            .field("pending_bytes", &self.pending_bytes)
            .field("spill", &self.spill.as_ref().map(|s| s.0))
            .finish_non_exhaustive()
    }
}

impl Decoder {
    /// A decoder of the log from a record where no commit after `after`
    /// has begun to be logged: commits at or before `after` are passed
    /// over (a replica has them), the ones after it returned.
    pub fn new(after: Timestamp) -> Self {
        Self {
            last: after.0,
            after: after.0,
            ..Self::default()
        }
    }

    /// The last commit's timestamp the log has shown.
    pub fn last(&self) -> Timestamp {
        Timestamp(self.last)
    }

    /// Holds at most about `limit` bytes of intents in memory: past it,
    /// the largest transaction's are written to a space of its own,
    /// `make`'s, as a sorted run (PostgreSQL's reorder buffer spilling
    /// past `logical_decoding_work_mem`).  Without it, all are held.
    pub fn spill_to(&mut self, limit: usize, make: MakeSpace) {
        self.spill = Some((limit, make));
    }

    /// Runs written so far by the transactions held.
    pub fn runs(&self) -> usize {
        self.pending.values().map(|p| p.runs.len()).sum()
    }

    /// The bytes of spilled intents held in memory for transactions not
    /// yet committed.
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// Transactions with spilled intents held.
    pub fn pending(&self) -> impl Iterator<Item = u64> + '_ {
        self.pending.keys().copied()
    }

    /// Drops the intents of every transaction `running` does not name: a
    /// transaction that ended without committing, read up to a point of
    /// the log after which no commit of theirs can come (its owner took
    /// `running` before reading there).
    pub fn forget_except(&mut self, running: impl Fn(u64) -> bool) {
        let mut gone = 0;
        self.pending.retain(|id, p| {
            let keep = running(*id);
            if !keep {
                gone += p.bytes;
            }
            keep
        });
        self.firsts.retain(|id, _| self.pending.contains_key(id));
        self.pending_bytes -= gone;
    }

    /// Where decoding must start again to give the commits after the last
    /// one it gave, being at `at` in the log: there, or at the first
    /// intent of a transaction it holds (PostgreSQL's `restart_lsn`).
    pub fn restart(&self, at: Lsn) -> Lsn {
        self.firsts
            .values()
            .copied()
            .chain([at])
            .min()
            .unwrap_or(at)
    }

    /// One record of the log, at `lsn`: the commit it is, if it is one
    /// after the decoder's start.
    pub fn feed(&mut self, lsn: Lsn, payload: &[u8]) -> Result<Option<Commit>> {
        let logged = decode_logged(payload)?;
        if !logged.moves.is_empty() {
            return Err(corrupt(
                "a logged batch moves values, which no transaction does",
            ));
        }
        let commit = logged.meta > self.last;
        let ts = logged.meta;
        let mut writes: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        let mut committed = Vec::new();
        let mut time = None;
        let ops = logged
            .ops
            .into_iter()
            .chain(logged.deferred.into_iter().map(|(k, v)| (k, Some(v))));
        for (key, value) in ops {
            if is_reserved(&key) {
                if let (true, Some(v)) = (commit, &value) {
                    if let Some(id) = key.strip_prefix(&STATUS[..]) {
                        let id = u64::from_be_bytes(
                            id.try_into()
                                .map_err(|_| corrupt("a status record's key"))?,
                        );
                        let at = u64::from_be_bytes(
                            v.as_slice()
                                .try_into()
                                .map_err(|_| corrupt("a status record's value"))?,
                        );
                        if at != ts {
                            return Err(corrupt("a commit's status record names another commit"));
                        }
                        committed.push(id);
                    } else if let Some((at, us)) = decode_time(&key, v)
                        && at == ts
                    {
                        time = Some(us);
                    }
                }
                continue;
            }
            let Some((user, vts)) = decode_key(&key) else {
                return Err(corrupt("a key that is neither a version nor reserved"));
            };
            let stored = |v: &[u8]| {
                decode_value(v)
                    .map(|v| v.map(<[u8]>::to_vec))
                    .ok_or_else(|| corrupt("a malformed value"))
            };
            if let Some(id) = intent_of(vts) {
                self.firsts.entry(id).or_insert(lsn);
                let p = self.pending.entry(id).or_default();
                // A deleted intent hides the key in the runs before.
                let old = match &value {
                    Some(v) => p.mem.insert(user.clone(), Entry::Write(stored(v)?)),
                    None if p.runs.is_empty() => p.mem.remove(&user),
                    None => p.mem.insert(user.clone(), Entry::Gone),
                };
                if let Some(old) = old {
                    let n = entry_bytes(&user, &old);
                    p.bytes -= n;
                    self.pending_bytes -= n;
                }
                if let Some(e) = p.mem.get(&user) {
                    let n = entry_bytes(&user, e);
                    p.bytes += n;
                    self.pending_bytes += n;
                }
                if p.mem.is_empty() && p.runs.is_empty() {
                    self.pending.remove(&id);
                    self.firsts.remove(&id);
                }
            } else if let (true, true, Some(v)) = (commit, vts == ts, &value) {
                writes.insert(user, stored(v)?);
            }
            // A version deleted, or written at another time: the vacuum's.
        }
        self.bound()?;
        if !commit {
            return Ok(None);
        }
        self.last = ts;
        // Written again after it spilled, the commit's version is the
        // write (and the intent was deleted in the same batch): the
        // commit's own writes come first.
        let mut spilled = Vec::new();
        for id in committed {
            self.firsts.remove(&id);
            let Some(p) = self.pending.remove(&id) else {
                continue;
            };
            self.pending_bytes -= p.bytes;
            if p.runs.is_empty() {
                for (k, e) in p.mem {
                    if let Entry::Write(v) = e {
                        writes.entry(k).or_insert(v);
                    }
                }
            } else {
                spilled.push(p);
            }
        }
        if ts <= self.after {
            return Ok(None);
        }
        if spilled.is_empty() {
            return Ok(Some(Commit {
                ts: Timestamp(ts),
                time,
                writes: writes.into_iter().collect(),
                spilled: None,
            }));
        }
        let own = writes
            .into_iter()
            .map(|(k, v)| (k, Entry::Write(v)))
            .collect::<BTreeMap<_, _>>();
        let mut sources = vec![Source::Memory(own.into_iter())];
        let mut spaces = Vec::new();
        for p in spilled {
            sources.push(Source::Memory(p.mem.into_iter()));
            let space = spaces.len();
            // Newest run first: it decides a key it shares with older ones.
            for &(start, end) in p.runs.iter().rev() {
                sources.push(Source::Run(RunReader {
                    space,
                    pos: start,
                    end,
                    buf: Vec::new(),
                    at: 0,
                }));
            }
            spaces.push(p.space.expect("a transaction with runs has space"));
        }
        let entries = sources.iter().map(|_| None).collect();
        Ok(Some(Commit {
            ts: Timestamp(ts),
            time,
            writes: Vec::new(),
            spilled: Some(Merge {
                sources,
                spaces,
                heads: std::collections::BinaryHeap::new(),
                entries,
                started: false,
            }),
        }))
    }
}

impl Decoder {
    /// Past the limit, the largest transactions' intents go to runs until
    /// at most half the limit is held.
    fn bound(&mut self) -> Result<()> {
        let Some((limit, make)) = &mut self.spill else {
            return Ok(());
        };
        if self.pending_bytes <= *limit {
            return Ok(());
        }
        while self.pending_bytes > *limit / 2 {
            let Some(p) = self
                .pending
                .values_mut()
                .filter(|p| p.bytes > 0)
                .max_by_key(|p| p.bytes)
            else {
                break;
            };
            let n = p.bytes;
            p.spill(make)?;
            self.pending_bytes -= n;
        }
        Ok(())
    }
}

/// The spilling transactions at one point of the log
/// (`Inner::spill_horizon`).
#[derive(Clone, Debug)]
pub(crate) struct Horizon {
    /// The log's end then.
    pub(crate) end: Lsn,
    /// The next transaction id to spill then.
    pub(crate) next: u64,
    /// Those spilling then.
    pub(crate) running: BTreeSet<u64>,
}

/// A commit read from the log, and where it ends there.
#[derive(Debug)]
pub struct Read {
    /// The commit.
    pub commit: Commit,
    /// The LSN after its record.
    pub end: Lsn,
    /// Where decoding must start again to give the commits after it
    /// ([`Decoder::restart`]): what a replica keeps with it.
    pub restart: Lsn,
}

/// The commits of a database's log as they come ([`crate::Engine::read_commits`]).
pub struct LogReader {
    store: Arc<Store>,
    engine: Weak<Inner>,
    decoder: Decoder,
    at: Lsn,
    /// Taken while the decoder held intents; applied once read past.
    horizon: Option<Horizon>,
}

impl std::fmt::Debug for LogReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogReader")
            .field("at", &self.at)
            .field("last", &self.decoder.last())
            .finish_non_exhaustive()
    }
}

impl LogReader {
    pub(crate) fn new(engine: &Arc<Inner>, from: Lsn, after: Timestamp) -> Self {
        Self {
            store: Arc::clone(&engine.store),
            engine: Arc::downgrade(engine),
            decoder: Decoder::new(after),
            at: from,
            horizon: None,
        }
    }

    /// Drops the intents of transactions ended without committing: those
    /// the decoder held when a horizon was taken, below its next id and
    /// not running then, once the reader is past its end (where any commit
    /// of theirs would be).  Otherwise they would be held — and the log
    /// with them, from their first intent — for ever.
    fn sweep(&mut self) {
        if let Some(h) = &self.horizon
            && self.at >= h.end
        {
            self.decoder
                .forget_except(|id| id >= h.next || h.running.contains(&id));
            self.horizon = None;
        }
        if self.horizon.is_none()
            && self.decoder.pending.keys().next().is_some()
            && let Some(engine) = self.engine.upgrade()
        {
            self.horizon = Some(engine.spill_horizon());
        }
    }

    /// Where it is in the log.
    pub fn at(&self) -> Lsn {
        self.at
    }

    /// Where reading must start again to give the commits after the last
    /// one given ([`Decoder::restart`]).
    pub fn restart(&self) -> Lsn {
        self.decoder.restart(self.at)
    }

    /// Bounds the intents it holds in memory ([`Decoder::spill_to`]).
    pub fn spill_to(&mut self, limit: usize, make: MakeSpace) {
        self.decoder.spill_to(limit, make);
    }

    /// The decoder ([`Decoder::forget_except`], its pending bytes).
    pub fn decoder(&mut self) -> &mut Decoder {
        &mut self.decoder
    }

    /// The next commits in the log, at most `max`, waiting up to `timeout`
    /// for the log to grow when none is there yet: none after it.
    pub fn next(&mut self, max: usize, timeout: Duration) -> Result<Vec<Read>> {
        self.sweep();
        let mut out = Vec::new();
        for waited in [false, true] {
            if waited {
                if !out.is_empty() {
                    break;
                }
                self.store.wait_log(self.at, timeout);
            }
            loop {
                let until = self.store.log_durable();
                if self.at >= until || out.len() >= max {
                    break;
                }
                let decoder = &mut self.decoder;
                let mut failed = None;
                let next = self.store.read_log(self.at, until, |lsn, end, payload| {
                    match decoder.feed(lsn, payload) {
                        Ok(Some(commit)) => {
                            let restart = decoder.restart(end);
                            out.push(Read {
                                commit,
                                end,
                                restart,
                            });
                        }
                        Ok(None) => {}
                        Err(e) => {
                            failed = Some(e);
                            return Ok(false);
                        }
                    }
                    Ok(out.len() < max)
                })?;
                if let Some(e) = failed {
                    return Err(e);
                }
                if next == self.at {
                    break;
                }
                self.at = next;
                self.sweep();
            }
        }
        Ok(out)
    }
}
