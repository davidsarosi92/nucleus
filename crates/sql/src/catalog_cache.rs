// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A session's catalog cache (§M14.20 W8): what a statement derives from
//! the catalog — a table's definition, a database setting, an object's
//! ACL and owner, a role's effective roles — kept for the session's next
//! statements while no commit writes the catalog.
//!
//! The KV store watches the catalog's key ranges ([`Kv::watch`]); a
//! transaction answers whether it reads them as the snapshot the cache was
//! filled at does ([`KvTxn::watched_as_at`]).  When it does not — a commit
//! changed the catalog since, or this transaction did — the cache is
//! filled again at the transaction's snapshot if that is current, and else
//! (an older snapshot, a transaction with its own catalog writes, a
//! serializable one that writes) passed by: the catalog is read as before.
//!
//! The session lends its cache to the thread running its statement
//! ([`with`]); work on other threads reads the catalog itself.  Every
//! transaction a statement uses is the session's database's.

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;

use nucleus_kv::{Kv, KvTxn, Timestamp};

use crate::error::Result;

/// The catalog's key ranges, `[start, end)`: every catalog key but the
/// counters (ids `00 02`, hidden row ids `00 03`, sequences' values `00
/// 1F`) and the audit log (`00 12`, `00 13`), which ordinary writes change.
pub(crate) static WATCHED: [(&[u8], &[u8]); 7] = [
    (&[0x00, 0x00], &[0x00, 0x02]),
    (&[0x00, 0x04], &[0x00, 0x12]),
    // Secrets (`00 14`), models (`00 15`).
    (&[0x00, 0x14], &[0x00, 0x16]),
    // Property graphs (`00 1D`): a plan of `GRAPH_TABLE` is made of one.
    // Sequences' definitions (`00 1E`; not their values, `00 1F`).
    (&[0x00, 0x1D], &[0x00, 0x1F]),
    // Foreign servers, user mappings and tables (`00 29`).
    (&[0x00, 0x29], &[0x00, 0x2A]),
    // Schemas (`00 2B`).
    (&[0x00, 0x2B], &[0x00, 0x2C]),
    // Views (`00 2C`), domains (`00 2D`), composite types (`00 2E`),
    // routines (`00 2F`), triggers (`00 30`), triggers of definitions
    // (`00 31`), schedules (`00 32`; not what they are at, `00 33`, nor
    // their runs, `00 34`).
    (&[0x00, 0x2C], &[0x00, 0x33]),
];

/// Asks `kv` to watch the catalog.
pub(crate) fn watch(kv: &dyn Kv) {
    for (start, end) in WATCHED {
        kv.watch(start, end);
    }
}

/// What a cached entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Part {
    /// A table's definition (`Option<Table>`).
    Table,
    /// A schema (`Option<Schema>`).
    Schema,
    /// A view (`Option<View>`).
    View,
    /// A type of the database's (`Option<UserType>`).
    Type,
    /// A composite type (`Option<Arc<Composite>>`).
    Composite,
    /// The routines of a name (`Arc<Vec<Arc<Routine>>>`).
    Routines,
    /// A table's triggers (`Option<Arc<OnTable>>`), by its name.
    Triggers,
    /// The triggers of definitions (`Arc<Vec<Arc<EventTrigger>>>`).
    EventTriggers,
    /// A routine's body read (`Arc<Body>`), by its name, number, the path
    /// and whom it runs as.
    Body,
    /// A piece of SQL of a routine's body (`Arc<Piece>`), by the body's
    /// name here and its number.
    Piece,
    /// A model's definition (`Option<Model>`).
    Model,
    /// A sequence's definition (`Option<Arc<Sequence>>`).
    Sequence,
    /// Whether the session may call a sequence's functions (`bool`), by
    /// the sequence's name and the privileges asked.
    SequenceUse,
    /// A database setting's value.
    Setting,
    /// An object's ACL (of a kind of object).
    Acl(crate::privileges::Kind),
    /// An object's owner.
    Owner(crate::privileges::Kind),
    /// The roles whose privileges an identity has.
    Roles,
    /// A query's plan, by its text ([`statement_text`]).
    Plan,
    /// An `INSERT`, `UPDATE` or `DELETE` bound, by its text
    /// (`crate::dml::KeptWrite`).
    Write,
    /// A statement's parameter types and result columns, by its text.
    Describe,
    /// What a table's writer binds of its definition, by the table's
    /// name (`crate::dml::Writer`).
    Writer,
    /// What a front end derives from the catalog, by its name
    /// ([`crate::session::Session::catalog_memo`]).
    Module,
}

/// An entry kept by a statement's text ([`crate::by_text`]).
type ByText = crate::by_text::ByText<String, Box<dyn Any + Send>>;

/// A session's cache.
#[derive(Default)]
pub struct CatalogCache {
    /// The snapshot its entries were read at.
    at: Option<Timestamp>,
    /// The snapshot of the database's home ([`crate::databases`]) they
    /// were read at, if it has one.
    home_at: Option<Timestamp>,
    /// What was read of the catalog, by part and name (a map a part, so
    /// a name is looked up as it is borrowed: no key built a lookup).
    entries: HashMap<Part, HashMap<String, Box<dyn Any + Send>>>,
    /// Plans, writes bound and descriptions, by their statements' texts.
    plans: ByText,
    writes: ByText,
    descriptions: ByText,
}

impl CatalogCache {
    /// The entries by text `part` is kept in, if it is kept by text.
    fn by_text(&mut self, part: Part) -> Option<&mut ByText> {
        match part {
            Part::Plan => Some(&mut self.plans),
            Part::Write => Some(&mut self.writes),
            Part::Describe => Some(&mut self.descriptions),
            _ => None,
        }
    }

    fn get(&mut self, part: Part, name: &str) -> Option<&(dyn Any + Send)> {
        match part {
            Part::Plan => self.plans.get(name),
            Part::Write => self.writes.get(name),
            Part::Describe => self.descriptions.get(name),
            _ => self.entries.get(&part).and_then(|e| e.get(name)),
        }
        .map(|b| &**b)
    }

    /// Whether an entry for `part` of `name` may be kept: always, but by
    /// text only once the text came again.
    fn admits(&mut self, part: Part, name: &str) -> bool {
        self.by_text(part).is_none_or(|t| t.admits(name))
    }

    fn keep(&mut self, part: Part, name: &str, v: Box<dyn Any + Send>) {
        match self.by_text(part) {
            Some(t) => t.keep(name.to_string(), v),
            None => {
                self.entries
                    .entry(part)
                    .or_default()
                    .insert(name.to_string(), v);
            }
        }
    }

    /// Keeps the entries only while `home`'s catalog is as when they were
    /// read: what a role may do comes from there too.
    pub(crate) fn at_home(&mut self, home: &dyn Kv) {
        let Ok(txn) = home.begin(nucleus_kv::TxnOptions::read_only()) else {
            self.home_at = None;
            return self.clear();
        };
        if self.home_at.is_some_and(|at| txn.watched_as_at(at)) {
            return;
        }
        self.clear();
        self.home_at = Some(txn.read_ts()).filter(|&now| txn.watched_as_at(now));
    }

    /// Drops every entry: the catalog read is not current.
    fn clear(&mut self) {
        self.entries.clear();
        self.plans.clear();
        self.writes.clear();
        self.descriptions.clear();
    }
}

thread_local! {
    static CURRENT: RefCell<Option<CatalogCache>> = const { RefCell::new(None) };
    /// The text of the statement a session runs, for its plan's entry.
    static TEXT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Runs `f` (the statement `stmt`'s execution) with its text known to
/// [`statement_text`] — a query's or a write's: its plan is kept by it.
pub(crate) fn with_text<T>(
    stmt: &crate::ast::Statement,
    text: Option<&str>,
    f: impl FnOnce() -> T,
) -> T {
    let text = text.filter(|_| {
        use crate::ast::Statement::{Delete, Insert, Locking, Query, Update};
        matches!(
            stmt,
            Query(_) | Locking(_) | Insert { .. } | Update { .. } | Delete { .. }
        )
    });
    let before = TEXT.with(|t| t.replace(text.map(str::to_string)));
    let out = f();
    TEXT.with(|t| *t.borrow_mut() = before);
    out
}

thread_local! {
    static EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A number that is another once a statement on this thread may have
/// changed the catalog: what was read of it is asked for again.
pub(crate) fn epoch() -> u64 {
    EPOCH.with(std::cell::Cell::get)
}

/// A statement may have changed the catalog.
pub(crate) fn changed() {
    EPOCH.with(|e| e.set(e.get() + 1));
}

/// The text [`with_text`] gave, once (a statement run inside the first —
/// a function's — finds none).
pub(crate) fn statement_text() -> Option<String> {
    TEXT.with(|t| t.borrow_mut().take())
}

/// Whether an entry for `part` of `name` would be kept now (a text seen
/// before), noting it seen: to do what only a kept entry needs only then.
pub(crate) fn admits(part: Part, name: &str) -> bool {
    CURRENT.with(|c| {
        c.borrow_mut()
            .as_mut()
            .is_some_and(|cache| cache.admits(part, name))
    })
}

/// Runs `f` with `cache` lent to this thread; the cache back.
pub(crate) fn with<T>(cache: CatalogCache, f: impl FnOnce() -> T) -> (T, CatalogCache) {
    let before = CURRENT.with(|c| c.replace(Some(cache)));
    let out = f();
    let cache = CURRENT.with(|c| std::mem::replace(&mut *c.borrow_mut(), before));
    (out, cache.unwrap_or_default())
}

/// `part` of `name` as `txn` reads it: from the cache when it holds for
/// `txn`, else by `read` (kept, when `txn` reads the current catalog).
pub(crate) fn memo<T: Clone + Send + 'static>(
    txn: &dyn KvTxn,
    part: Part,
    name: &str,
    read: impl FnOnce() -> Result<T>,
) -> Result<T> {
    memo_fitting(txn, part, name, |_| true, read)
}

/// [`memo`], an entry kept only if it `fits` (else read again and kept
/// in its place): an entry by a statement's text holds the statement, to
/// be the same.
pub(crate) fn memo_fitting<T: Clone + Send + 'static>(
    txn: &dyn KvTxn,
    part: Part,
    name: &str,
    fits: impl Fn(&T) -> bool,
    read: impl FnOnce() -> Result<T>,
) -> Result<T> {
    // Usable: the entry (`Some(Some)`), or to be read and kept for the
    // snapshot the cache is at then (`Some(None)`, that snapshot).
    let usable = CURRENT.with(|c| {
        let mut c = c.borrow_mut();
        let cache = c.as_mut()?;
        if let Some(at) = cache.at.filter(|&at| txn.watched_as_at(at)) {
            return Some(
                match cache
                    .get(part, name)
                    .and_then(|v| v.downcast_ref::<T>())
                    .filter(|v| fits(v))
                {
                    Some(v) => Ok(v.clone()),
                    None => Err(at),
                },
            );
        }
        let now = txn.read_ts();
        if txn.watched_as_at(now) {
            cache.clear();
            cache.at = Some(now);
            return Some(Err(now));
        }
        None
    });
    match usable {
        Some(Ok(v)) => Ok(v),
        Some(Err(at)) => {
            // Read without the cache borrowed (reads may fill other
            // entries).
            let v = read()?;
            CURRENT.with(|c| {
                // Kept only for the snapshot it was read for: a read in a
                // newer transaction of its own meanwhile (the statement's
                // budget settings, read once a plan asks for them) may
                // have moved the cache on — to a snapshot that sees a
                // catalog commit `txn` does not, which the entry then
                // missed (gh #53: a kept plan without a partition made
                // since).
                if let Some(cache) = c.borrow_mut().as_mut()
                    && cache.at == Some(at)
                    && cache.admits(part, name)
                {
                    cache.keep(part, name, Box::new(v.clone()));
                }
            });
            Ok(v)
        }
        None => read(),
    }
}
