// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A connection's transaction, shared by what reads and writes through it:
//! the local transaction's (its reads one snapshot, its own writes seen),
//! or a read's own.
//!
//! Such a connection answers one statement at a time, its rows as they
//! come.  A statement that comes while another's rows are still being read
//! (a join of two of its tables) has the rest of them taken into memory
//! first.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nucleus_sql::ext::foreign::Remote;
use nucleus_sql::ext::{DataType, Error, Result, Row, Value};

use crate::link::Link;

/// The most memory the rows set aside take.
const ASIDE: usize = 256 << 20;
/// Rows taken at a time.
const BATCH: usize = 256;

struct State<L> {
    /// `None` once ended.
    link: Option<L>,
    /// The read whose rows the connection is giving.
    reading: Option<(u64, Arc<[DataType]>)>,
    /// The rows of reads before it, not yet taken; their bytes.
    aside: HashMap<u64, VecDeque<Row>>,
    bytes: usize,
    reads: u64,
}

/// See the module.
pub struct Shared<L> {
    state: Mutex<State<L>>,
    wrote: AtomicBool,
}

fn size(r: &Row) -> usize {
    r.iter()
        .map(|v| {
            size_of::<Value>()
                + match v {
                    Value::Text(s) | Value::Char(s) => s.len(),
                    Value::Bytea(b) | Value::Ext(_, b) => b.len(),
                    _ => 0,
                }
        })
        .sum()
}

fn ended() -> Error {
    Error::internal("the remote transaction has ended")
}

impl<L: Link> State<L> {
    /// The rows left are not wanted: the connection is kept if it can be
    /// made ready for the next statement.
    fn failed(&mut self) {
        self.reading = None;
        if self.link.as_mut().is_some_and(|l| l.abandon().is_err()) {
            self.link = None;
        }
    }

    /// The connection, free for a statement.
    fn free(&mut self) -> Result<&mut L> {
        let link = self.link.as_mut().ok_or_else(ended)?;
        if let Some((id, types)) = self.reading.take() {
            let rows = self.aside.entry(id).or_default();
            loop {
                match link.row(&types) {
                    Ok(Some(r)) => {
                        self.bytes += size(&r);
                        rows.push_back(r);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        self.failed();
                        return Err(e);
                    }
                }
                if self.bytes > ASIDE {
                    self.failed();
                    return Err(Error::program_limit(format!(
                        "the rest of a foreign table's rows, read beside another's of its \
                         server, takes more than {} MB of memory",
                        ASIDE >> 20
                    ))
                    .with_hint(
                        "Read them one after the other: a WITH … AS MATERIALIZED of each.",
                    ));
                }
            }
        }
        self.link.as_mut().ok_or_else(ended)
    }
}

impl<L: Link> Shared<L> {
    /// Of `link`, its transaction begun.
    pub fn new(link: L) -> Shared<L> {
        Shared {
            state: Mutex::new(State {
                link: Some(link),
                reading: None,
                aside: HashMap::new(),
                bytes: 0,
                reads: 0,
            }),
            wrote: AtomicBool::new(false),
        }
    }

    fn state(&self) -> MutexGuard<'_, State<L>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `f` on the connection, no rows on their way.
    pub fn with<T>(&self, f: impl FnOnce(&mut L) -> Result<T>) -> Result<T> {
        f(self.state().free()?)
    }

    /// Says that it writes.
    pub fn writes(&self) {
        self.wrote.store(true, Relaxed);
    }

    /// The rows of `sql`, of `types`; `own`: the transaction is the read's
    /// own, and ends with it.
    pub fn read(self: &Arc<Self>, sql: &str, types: &[DataType], own: bool) -> Result<Read<L>> {
        let types: Arc<[DataType]> = types.into();
        let id = {
            let mut s = self.state();
            s.free()?.query(sql)?;
            s.reads += 1;
            let id = s.reads;
            s.reading = Some((id, Arc::clone(&types)));
            id
        };
        Ok(Read {
            from: Arc::clone(self),
            id,
            types,
            batch: VecDeque::new(),
            own,
            done: false,
        })
    }
}

/// The rows of a read.
pub struct Read<L: Link> {
    from: Arc<Shared<L>>,
    id: u64,
    types: Arc<[DataType]>,
    batch: VecDeque<Row>,
    own: bool,
    done: bool,
}

impl<L: Link> Read<L> {
    /// More rows into the batch; `false`: there are none.
    fn more(&mut self) -> Result<bool> {
        let mut s = self.from.state();
        if s.reading.as_ref().is_none_or(|(id, _)| *id != self.id) {
            // Set aside, all of them.
            self.done = true;
            self.batch = s.aside.remove(&self.id).unwrap_or_default();
            let freed: usize = self.batch.iter().map(size).sum();
            s.bytes = s.bytes.saturating_sub(freed);
            return Ok(!self.batch.is_empty());
        }
        let link = s.link.as_mut().ok_or_else(ended)?;
        while self.batch.len() < BATCH {
            match link.row(&self.types) {
                Ok(Some(r)) => self.batch.push_back(r),
                Ok(None) => {
                    self.done = true;
                    s.reading = None;
                    break;
                }
                Err(e) => {
                    self.done = true;
                    s.failed();
                    return Err(e);
                }
            }
        }
        Ok(!self.batch.is_empty())
    }
}

impl<L: Link> Iterator for Read<L> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(r) = self.batch.pop_front() {
            return Some(Ok(r));
        }
        if self.done {
            return None;
        }
        match self.more() {
            Ok(_) => self.batch.pop_front().map(Ok),
            Err(e) => Some(Err(e)),
        }
    }
}

impl<L: Link> Drop for Read<L> {
    fn drop(&mut self) {
        let mut s = self.from.state();
        if let Some(rows) = s.aside.remove(&self.id) {
            let freed: usize = rows.iter().map(size).sum();
            s.bytes = s.bytes.saturating_sub(freed);
        }
        let reading = s.reading.as_ref().is_some_and(|(id, _)| *id == self.id);
        if self.own {
            // Its snapshot let go of; cut off, the server ends it.
            if let Some(mut l) = s.link.take()
                && !reading
            {
                let _ = l.commit();
            }
        } else if reading {
            s.failed();
        }
    }
}

/// [`Shared`] as the local transaction keeps it.
pub struct Kept<L>(pub Arc<Shared<L>>);

impl<L: Link + 'static> Remote for Kept<L> {
    fn handle(&self) -> Arc<dyn std::any::Any + Send + Sync> {
        self.0.clone()
    }

    fn wrote(&self) -> bool {
        self.0.wrote.load(Relaxed)
    }

    fn commit(&mut self) -> Result<()> {
        let mut s = self.0.state();
        if s.link.is_none() && !self.0.wrote.load(Relaxed) {
            // Lost with a read that failed: nothing there to keep.
            return Ok(());
        }
        let r = s.free().and_then(Link::commit);
        s.link = None;
        r
    }

    fn rollback(&mut self) {
        let mut s = self.0.state();
        // (With rows on their way the connection's end is the rollback.)
        if let Some(mut l) = s.link.take()
            && s.reading.is_none()
        {
            let _ = l.rollback();
        }
        s.reading = None;
    }

    fn savepoint(&mut self, name: &str) -> Result<()> {
        self.0.with(|l| l.savepoint(name))
    }

    fn rollback_to(&mut self, name: &str) -> Result<()> {
        self.0.with(|l| l.rollback_to(name))
    }

    fn release(&mut self, name: &str) -> Result<()> {
        self.0.with(|l| l.release_savepoint(name))
    }
}
