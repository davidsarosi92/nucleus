// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The rows running transactions hold by a locking read (`SELECT … FOR
//! UPDATE` and its weaker forms, PLAN.md §M30 A5).
//!
//! A claim is a note in memory, a row's key and who holds it how
//! strongly, one table of them a database (a branch: [`KvTxn::instance`]).
//! It makes nobody wait and decides nothing about a commit: a row read
//! `FOR UPDATE` is a premise of its transaction's commit
//! ([`KvTxn::premise`]), validated there as ever.  What the claims are
//! for is asking *before* that whether another transaction is at a row:
//! `SKIP LOCKED` passes such a row over, `NOWAIT` fails at once.  So a
//! claim lost or never made — past [`MOST`] bytes, a server restarted —
//! costs a `40001` at worst, never a row given to two transactions that
//! both commit.
//!
//! - **Strengths** conflict as PostgreSQL's row-level locks do
//!   ([`Strength::conflicts`]).
//! - **A claim ends with its transaction**, after its commit is seen by
//!   the snapshots that follow: whoever finds the row free again finds it
//!   changed too, if it was.  A session lost or a statement cancelled
//!   drops its [`Claims`], and so releases them.  A rollback to a
//!   savepoint releases what was claimed since it.
//! - A plain `UPDATE` or `DELETE` claims nothing.
//!
//! [`KvTxn::instance`]: nucleus_kv::KvTxn::instance
//! [`KvTxn::premise`]: nucleus_kv::KvTxn::premise

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

/// The most bytes a database's claims take, all transactions' together.
pub const MOST: usize = if cfg!(test) { 1 << 16 } else { 64 << 20 };

/// What a claim takes besides its key: the map's entry, the holder's log.
const EACH: usize = 128;

/// How strongly a locking read holds its rows, the weakest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Strength {
    /// `FOR KEY SHARE`.
    KeyShare,
    /// `FOR SHARE`.
    Share,
    /// `FOR NO KEY UPDATE`.
    NoKeyUpdate,
    /// `FOR UPDATE`.
    Update,
}

impl Strength {
    /// Whether two transactions cannot hold a row so at once (PostgreSQL's
    /// table of row-level lock conflicts).
    pub fn conflicts(self, other: Strength) -> bool {
        use Strength::*;
        match self.min(other) {
            KeyShare => self.max(other) == Update,
            Share => self.max(other) >= NoKeyUpdate,
            NoKeyUpdate | Update => true,
        }
    }

    /// As SQL writes it.
    pub fn sql(self) -> &'static str {
        match self {
            Strength::KeyShare => "FOR KEY SHARE",
            Strength::Share => "FOR SHARE",
            Strength::NoKeyUpdate => "FOR NO KEY UPDATE",
            Strength::Update => "FOR UPDATE",
        }
    }
}

/// What a claim came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claimed {
    /// The transaction's, by this call.
    New,
    /// The transaction's already, as strongly.
    Held,
    /// Another transaction holds the row in a way that conflicts.
    Taken,
    /// No room for another claim ([`MOST`]).
    Full,
}

/// A row's holders: one, nearly always.
#[derive(Debug)]
struct Holders {
    first: (u64, Strength),
    more: Vec<(u64, Strength)>,
}

impl Holders {
    fn iter(&self) -> impl Iterator<Item = &(u64, Strength)> {
        std::iter::once(&self.first).chain(&self.more)
    }

    fn of(&mut self, id: u64) -> Option<&mut Strength> {
        std::iter::once(&mut self.first)
            .chain(&mut self.more)
            .find(|h| h.0 == id)
            .map(|h| &mut h.1)
    }
}

/// A database's claims.
#[derive(Debug, Default)]
struct Rows {
    map: HashMap<Arc<[u8]>, Holders, crate::fasthash::FastBuild>,
    bytes: usize,
}

type Space = Mutex<Rows>;

fn lock(s: &Space) -> MutexGuard<'_, Rows> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

/// The space of the database `instance`, while anyone claims in it.
fn space(instance: u64) -> Arc<Space> {
    static ALL: OnceLock<Mutex<HashMap<u64, Weak<Space>>>> = OnceLock::new();
    let mut all = ALL
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(s) = all.get(&instance).and_then(Weak::upgrade) {
        return s;
    }
    all.retain(|_, w| w.strong_count() > 0);
    let s = Arc::new(Space::default());
    all.insert(instance, Arc::downgrade(&s));
    s
}

/// A transaction's claims, released when dropped.
#[derive(Debug, Default)]
pub struct Claims {
    /// Who, once it claimed; its database's claims.
    space: Option<(u64, Arc<Space>)>,
    /// Each claim made, with the strength it had before (`None`: none).
    log: Vec<(Arc<[u8]>, Option<Strength>)>,
    /// The log's length at each savepoint.
    marks: Vec<usize>,
}

thread_local! {
    static LENT: RefCell<Option<Claims>> = const { RefCell::new(None) };
}

/// Runs `f`, a statement, with `claims` its transaction's; they come back
/// however it ends.
pub fn lend<R>(claims: &mut Claims, f: impl FnOnce() -> R) -> R {
    struct Back<'a>(&'a mut Claims, Option<Claims>);
    impl Drop for Back<'_> {
        fn drop(&mut self) {
            let lent = LENT.with(|l| std::mem::replace(&mut *l.borrow_mut(), self.1.take()));
            *self.0 = lent.unwrap_or_default();
        }
    }
    let own = std::mem::take(claims);
    let before = LENT.with(|l| l.borrow_mut().replace(own));
    let _back = Back(claims, before);
    f()
}

/// `f` of the running statement's claims; `None` where none are lent (a
/// write of the server's own).
pub fn current<R>(f: impl FnOnce(&mut Claims) -> R) -> Option<R> {
    LENT.with(|l| l.borrow_mut().as_mut().map(f))
}

impl Claims {
    /// Claims the row `key` of the database `instance`.
    pub fn claim(&mut self, instance: u64, key: &[u8], how: Strength) -> Claimed {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let (id, space) = self
            .space
            .get_or_insert_with(|| (NEXT.fetch_add(1, Ordering::Relaxed), space(instance)));
        let id = *id;
        let mut rows = lock(space);
        let rows = &mut *rows;
        if let Some((k, _)) = rows.map.get_key_value(key) {
            let k = k.clone();
            let holders = rows.map.get_mut(key).expect("just found");
            if holders
                .iter()
                .any(|(other, s)| *other != id && s.conflicts(how))
            {
                return Claimed::Taken;
            }
            match holders.of(id) {
                Some(s) if *s >= how => return Claimed::Held,
                Some(s) => {
                    let before = std::mem::replace(s, how);
                    self.log.push((k, Some(before)));
                }
                None => {
                    if rows.bytes + EACH > MOST {
                        return Claimed::Full;
                    }
                    holders.more.push((id, how));
                    rows.bytes += EACH;
                    self.log.push((k, None));
                }
            }
            return Claimed::New;
        }
        if rows.bytes + EACH + key.len() > MOST {
            return Claimed::Full;
        }
        let k: Arc<[u8]> = key.into();
        rows.bytes += EACH + key.len();
        rows.map.insert(
            k.clone(),
            Holders {
                first: (id, how),
                more: Vec::new(),
            },
        );
        self.log.push((k, None));
        Claimed::New
    }

    /// The rows others hold in the same database, at most.
    pub fn of_others(&self, instance: u64) -> usize {
        match &self.space {
            Some((_, s)) => lock(s).map.len().saturating_sub(self.log.len()),
            None => lock(&space(instance)).map.len(),
        }
    }

    /// How many claims were made: where [`undo_since`](Self::undo_since)
    /// goes back to.
    pub fn made(&self) -> usize {
        self.log.len()
    }

    /// Releases the claims made since `mark`, the last first.
    pub fn undo_since(&mut self, mark: usize) {
        self.release_from(mark, None);
    }

    /// Releases the claims made since `mark` but those of the rows `keep`.
    pub fn keep_since(&mut self, mark: usize, keep: &HashSet<Vec<u8>>) {
        self.release_from(mark, Some(keep));
    }

    fn release_from(&mut self, mark: usize, keep: Option<&HashSet<Vec<u8>>>) {
        if self.log.len() <= mark {
            return;
        }
        let Some((id, space)) = &self.space else {
            return;
        };
        let mut rows = lock(space);
        let rows = &mut *rows;
        let mut kept = Vec::new();
        for (key, before) in self.log.drain(mark..).rev() {
            if keep.is_some_and(|k| k.contains(&*key)) {
                kept.push((key, before));
                continue;
            }
            let Some(holders) = rows.map.get_mut(&key) else {
                continue;
            };
            if let Some(before) = before {
                if let Some(s) = holders.of(*id) {
                    *s = before;
                }
                continue;
            }
            if holders.first.0 == *id {
                match holders.more.pop() {
                    Some(other) => holders.first = other,
                    None => {
                        rows.bytes -= EACH + key.len();
                        rows.map.remove(&key);
                        continue;
                    }
                }
            } else {
                holders.more.retain(|h| h.0 != *id);
            }
            rows.bytes -= EACH;
        }
        self.log.extend(kept.into_iter().rev());
        if rows.map.is_empty() {
            // (A burst's room is given back.)
            rows.map.shrink_to(1024);
        }
    }

    /// How many savepoints there are.
    pub fn depth(&self) -> usize {
        self.marks.len()
    }

    /// A savepoint begins.
    pub fn savepoint(&mut self) {
        self.marks.push(self.log.len());
    }

    /// Back to the savepoint `at` (from the outermost, 0), which stays.
    pub fn rollback_to(&mut self, at: usize) {
        if let Some(&mark) = self.marks.get(at) {
            self.undo_since(mark);
            self.marks.truncate(at + 1);
        }
    }

    /// The savepoint `at` and those inside it are gone, their claims the
    /// transaction's.
    pub fn release(&mut self, at: usize) {
        self.marks.truncate(at);
    }
}

impl Drop for Claims {
    fn drop(&mut self) {
        self.undo_since(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A database of the test's own.
    fn instance() -> u64 {
        static N: AtomicU64 = AtomicU64::new(1 << 60);
        N.fetch_add(1, Ordering::Relaxed)
    }

    #[test]
    fn strengths_conflict_as_postgresqls() {
        use Strength::*;
        let all = [KeyShare, Share, NoKeyUpdate, Update];
        let want = [
            [false, false, false, true],
            [false, false, true, true],
            [false, true, true, true],
            [true, true, true, true],
        ];
        for (i, a) in all.into_iter().enumerate() {
            for (j, b) in all.into_iter().enumerate() {
                assert_eq!(a.conflicts(b), want[i][j], "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn a_claim_is_held_until_its_transaction_ends() {
        let db = instance();
        let (mut a, mut b) = (Claims::default(), Claims::default());
        assert_eq!(a.claim(db, b"1", Strength::Update), Claimed::New);
        assert_eq!(a.claim(db, b"1", Strength::Share), Claimed::Held);
        assert_eq!(b.claim(db, b"1", Strength::KeyShare), Claimed::Taken);
        assert_eq!(b.claim(db, b"2", Strength::Update), Claimed::New);
        assert_eq!(b.of_others(db), 1);
        // Another database's rows are others.
        let mut c = Claims::default();
        assert_eq!(c.claim(instance(), b"1", Strength::Update), Claimed::New);
        drop(a);
        assert_eq!(b.claim(db, b"1", Strength::Update), Claimed::New);
    }

    #[test]
    fn shared_claims_and_an_upgrade() {
        let db = instance();
        let (mut a, mut b) = (Claims::default(), Claims::default());
        assert_eq!(a.claim(db, b"1", Strength::Share), Claimed::New);
        assert_eq!(b.claim(db, b"1", Strength::Share), Claimed::New);
        assert_eq!(a.claim(db, b"1", Strength::Update), Claimed::Taken);
        // The first holder goes: the other's claim stays.
        drop(a);
        let mut c = Claims::default();
        assert_eq!(c.claim(db, b"1", Strength::Update), Claimed::Taken);
        // An upgrade since a savepoint is undone with it.
        b.savepoint();
        assert_eq!(b.claim(db, b"1", Strength::Update), Claimed::New);
        assert_eq!(c.claim(db, b"1", Strength::Share), Claimed::Taken);
        b.rollback_to(0);
        assert_eq!(c.claim(db, b"1", Strength::Share), Claimed::New);
        drop(b);
        drop(c);
        let s = space(db);
        let rows = lock(&s);
        assert_eq!((rows.map.len(), rows.bytes), (0, 0));
    }

    #[test]
    fn savepoints_and_rows_not_kept() {
        let db = instance();
        let (mut a, mut b) = (Claims::default(), Claims::default());
        a.claim(db, b"1", Strength::Update);
        a.savepoint();
        a.claim(db, b"2", Strength::Update);
        a.savepoint();
        a.claim(db, b"3", Strength::Update);
        a.release(1);
        a.rollback_to(0);
        for (k, want) in [
            (b"1", Claimed::Taken),
            (b"2", Claimed::New),
            (b"3", Claimed::New),
        ] {
            assert_eq!(b.claim(db, k, Strength::Update), want);
        }
        let mark = b.made();
        b.claim(db, b"4", Strength::Update);
        b.claim(db, b"5", Strength::Update);
        b.keep_since(mark, &HashSet::from([b"5".to_vec()]));
        assert_eq!(a.claim(db, b"4", Strength::Update), Claimed::New);
        assert_eq!(a.claim(db, b"5", Strength::Update), Claimed::Taken);
    }

    #[test]
    fn memory_is_bounded_and_given_back() {
        let db = instance();
        let mut a = Claims::default();
        let mut n = 0u32;
        while a.claim(db, &n.to_be_bytes(), Strength::Update) == Claimed::New {
            n += 1;
            assert!(n < 1_000_000, "no bound");
        }
        assert_eq!(n as usize, MOST / (EACH + 4));
        let mut b = Claims::default();
        assert_eq!(b.claim(db, b"x", Strength::Update), Claimed::Full);
        // What is held is still told.
        assert_eq!(
            b.claim(db, &0u32.to_be_bytes(), Strength::Update),
            Claimed::Taken
        );
        drop(a);
        assert_eq!(b.claim(db, b"x", Strength::Update), Claimed::New);
    }

    #[test]
    #[cfg_attr(target_os = "wasi", ignore = "a panic there ends the process")]
    fn a_statement_that_panics_gives_its_claims_back() {
        let db = instance();
        let mut a = Claims::default();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            lend(&mut a, || {
                current(|c| c.claim(db, b"1", Strength::Update));
                panic!("in the statement");
            })
        }));
        assert!(r.is_err());
        assert!(current(|_| ()).is_none());
        assert_eq!(a.made(), 1);
        drop(a);
        assert_eq!(
            Claims::default().claim(db, b"1", Strength::Update),
            Claimed::New
        );
    }
}
