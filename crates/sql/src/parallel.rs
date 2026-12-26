// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Running a statement's work on several threads (PLAN.md §M14.20 V4):
//! what a worker thread needs of the statement — the transaction's reads,
//! shared ([`nucleus_kv::KvTxn::shared`]), and the statement's ambient
//! state (who runs it, its time and clock, its budget).

use std::ops::Bound;
use std::sync::Arc;

use nucleus_kv::{KvChunks, KvIter, KvRead, KvTxn, Timestamp};

use crate::access::Who;
use crate::budget::Budget;

/// A transaction's shared reads as a transaction a worker evaluates with:
/// reads as the transaction's, writes refused (a worker only reads); its
/// database's [`KvTxn::instance`] beside them, for the caches kept by
/// database (an index method's graphs: a lateral item's searches run on
/// the workers).
pub struct SharedTxn<'a>(pub &'a dyn KvRead, pub u64);

fn read_only() -> nucleus_kv::Error {
    nucleus_kv::Error::ReadOnly
}

impl KvTxn for SharedTxn<'_> {
    fn read_ts(&self) -> Timestamp {
        self.0.read_ts()
    }

    fn sync(&self) -> Option<&(dyn KvTxn + Sync)> {
        Some(self)
    }

    fn get(&self, key: &[u8]) -> nucleus_kv::Result<Option<Vec<u8>>> {
        self.0.get(key)
    }

    fn get_many(&self, keys: &[&[u8]], out: &mut Vec<Option<Vec<u8>>>) -> nucleus_kv::Result<()> {
        self.0.get_many(keys, out)
    }

    fn scan_many(
        &self,
        spans: &[(&[u8], &[u8])],
        out: &mut Vec<Vec<(Vec<u8>, Vec<u8>)>>,
    ) -> nucleus_kv::Result<()> {
        self.0.scan_many(spans, out)
    }

    fn scan_few(
        &self,
        start: &[u8],
        end: &[u8],
        max: usize,
        out: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> nucleus_kv::Result<bool> {
        self.0.scan_few(start, end, max, out)
    }

    fn scan<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> nucleus_kv::Result<KvIter<'a>> {
        self.0.scan(start, end)
    }

    fn first(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> nucleus_kv::Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.0.first(start, end)
    }

    fn get_validated(&self, key: &[u8]) -> nucleus_kv::Result<Option<Vec<u8>>> {
        self.0.get_validated(key)
    }

    fn scan_validated<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> nucleus_kv::Result<KvIter<'a>> {
        self.0.scan_validated(start, end)
    }

    fn scan_chunks<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> nucleus_kv::Result<Box<dyn KvChunks + 'a>> {
        self.0.scan_chunks(start, end)
    }

    fn scan_chunks_validated<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> nucleus_kv::Result<Box<dyn KvChunks + 'a>> {
        self.0.scan_chunks_validated(start, end)
    }

    fn put(&mut self, _: &[u8], _: &[u8]) -> nucleus_kv::Result<()> {
        Err(read_only())
    }

    fn delete(&mut self, _: &[u8]) -> nucleus_kv::Result<()> {
        Err(read_only())
    }

    fn commit(self: Box<Self>) -> nucleus_kv::Result<Timestamp> {
        Err(read_only())
    }

    fn rollback(self: Box<Self>) {}

    fn shared(&self) -> Option<&dyn KvRead> {
        Some(self.0)
    }

    fn instance(&self) -> u64 {
        self.1
    }

    fn reads_snapshot(&self) -> bool {
        self.0.reads_snapshot()
    }
}

/// The statement's thread-local state, carried to a worker.
#[derive(Clone)]
pub struct Ambient {
    who: Option<Arc<Who>>,
    now: Option<(i64, Arc<dyn nucleus_kv::Kv>, i64)>,
    budget: Option<Budget>,
    models: Option<Arc<std::sync::Mutex<crate::budget::ModelCost>>>,
}

impl Ambient {
    /// The current thread's.
    pub fn capture() -> Self {
        Ambient {
            who: crate::access::current_who(),
            now: crate::datetime::current_times(),
            budget: crate::budget::current(),
            models: crate::budget::models_shared(),
        }
    }

    /// Runs `f` with it in place on this thread; returns what `f` returned
    /// and the rows it read (to be counted by the statement's thread,
    /// [`crate::budget::add_scanned`]).  Its calls to models are charged
    /// to the statement as they happen.
    pub fn run<T>(&self, f: impl FnOnce() -> T) -> (T, u64) {
        let with_now = |f: &mut dyn FnMut() -> (T, u64)| match &self.now {
            Some((ts, kv, st)) => crate::datetime::with_times(*ts, kv, *st, f),
            None => f(),
        };
        let mut f = Some(f);
        let mut inner = || {
            let f = f.take().expect("run once");
            let f = || crate::budget::as_worker(f);
            match &self.budget {
                Some(b) => {
                    crate::budget::with_budget_sharing(b.clone(), self.models.clone(), || {
                        let out = f();
                        (out, crate::budget::scanned())
                    })
                }
                None => (f(), 0),
            }
        };
        match &self.who {
            Some(w) => crate::access::with_who(w, || with_now(&mut inner)),
            None => with_now(&mut inner),
        }
    }
}
