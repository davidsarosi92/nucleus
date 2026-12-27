// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What each database of a server does, as metrics labeled `database`
//! (PLAN.md §M30 A11): `nucleus_database_…`, beside the process's own,
//! which stay whole.  Only for a server that can have several: a cluster's
//! and a program's one is what the process's metrics tell of.
//!
//! What is counted is kept by the database's instance, so that it follows
//! one that is renamed, and is let go as it closes.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::Duration;

use nucleus_kv::Kv;
use nucleus_platform::metrics::{Histogram, Snapshot};

use crate::metrics::{BACKUP_FAILING, BACKUP_LAST};

const TIME: &str = "nucleus_database_statement_duration_seconds";

/// One database's counts.
pub(crate) struct Counts {
    reads: AtomicU64,
    writes: AtomicU64,
    errors: AtomicU64,
    opened: AtomicU64,
    time: Histogram,
}

impl Default for Counts {
    fn default() -> Self {
        Counts {
            reads: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            opened: AtomicU64::new(0),
            time: Histogram::new(TIME, ""),
        }
    }
}

impl Counts {
    /// A statement's run.
    pub(crate) fn statement(&self, read: bool, ok: bool, elapsed: Duration) {
        let n = if read { &self.reads } else { &self.writes };
        n.fetch_add(1, Ordering::Relaxed);
        self.time.observe(elapsed);
        if !ok {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A session admitted.
    pub(crate) fn opened(&self) {
        self.opened.fetch_add(1, Ordering::Relaxed);
    }
}

fn all() -> &'static RwLock<BTreeMap<u64, Arc<Counts>>> {
    static ALL: OnceLock<RwLock<BTreeMap<u64, Arc<Counts>>>> = OnceLock::new();
    ALL.get_or_init(|| {
        nucleus_kv::on_close(forget);
        RwLock::default()
    })
}

/// The counts of the database of `kv`, a branch's too.
pub(crate) fn of(kv: &dyn Kv) -> Arc<Counts> {
    let instance = kv.database_instance();
    if let Some(c) = all()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&instance)
    {
        return Arc::clone(c);
    }
    let mut all = all().write().unwrap_or_else(|e| e.into_inner());
    Arc::clone(all.entry(instance).or_default())
}

/// How a database's last backup went.
#[derive(Clone, Copy, Default)]
struct Backup {
    failing: bool,
    /// When the last one was made (Unix seconds; 0: none known).
    last: u64,
}

/// By the server's home and the database's number.
type Backups = BTreeMap<(u64, u64), Backup>;

fn backups() -> MutexGuard<'static, Backups> {
    static BACKUPS: Mutex<Backups> = Mutex::new(BTreeMap::new());
    BACKUPS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Changes what is known of the backups, and what the process's metrics
/// say of all: failing while any database's does, and as old as the oldest.
fn change_backups(f: impl FnOnce(&mut Backups)) {
    let mut b = backups();
    f(&mut b);
    BACKUP_FAILING.set(b.values().any(|b| b.failing).into());
    BACKUP_LAST.set(b.values().map(|b| b.last).min().unwrap_or(0) as i64);
}

fn place(kv: &Arc<dyn Kv>) -> (u64, u64) {
    let home = crate::databases::home_of(kv.instance());
    (
        home.map_or_else(|| kv.database_instance(), |h| h.database_instance()),
        crate::databases::number(kv.instance()),
    )
}

/// A backup of `kv`'s database ended at `now` (Unix seconds).
pub(crate) fn backed_up(kv: &Arc<dyn Kv>, ok: bool, now: u64) {
    let at = place(kv);
    change_backups(|b| {
        let b = b.entry(at).or_default();
        b.failing = !ok;
        if ok {
            b.last = now;
        }
    });
}

/// Database `id` of `home`'s server could not be backed up: it is not open.
pub(crate) fn not_backed_up(home: &Arc<dyn Kv>, id: u64) {
    let at = (home.database_instance(), id);
    change_backups(|b| b.entry(at).or_default().failing = true);
}

/// The last backup of `kv`'s database in the schedule's repository was made
/// at `at` (Unix seconds): what a server knows as it starts.
pub fn found_backup(kv: &Arc<dyn Kv>, at: u64) {
    let of = place(kv);
    change_backups(|b| b.entry(of).or_default().last = at);
}

/// Database `id` of `home`'s server is dropped: its backups are no trouble
/// any more.
pub(crate) fn dropped(home: &Arc<dyn Kv>, id: u64) {
    let at = (home.database_instance(), id);
    change_backups(|b| {
        b.remove(&at);
    });
}

fn forget(instance: u64) {
    let gone = all()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&instance);
    drop(gone);
    if backups().keys().any(|k| k.0 == instance) {
        change_backups(|b| b.retain(|k, _| k.0 != instance));
    }
}

static SHOWN: AtomicBool = AtomicBool::new(true);

/// Whether there are such metrics: they name every database of the server
/// to whoever reads them.
pub fn show(on: bool) {
    SHOWN.store(on, Ordering::Release);
}

/// Adds them to a snapshot.
pub(crate) fn collect(s: &mut Snapshot) {
    if !SHOWN.load(Ordering::Acquire) {
        return;
    }
    // (One that cannot be read now is told of by the next.)
    let known = crate::databases::open_now().unwrap_or_default();
    if known.is_empty() {
        return;
    }
    let sizes = nucleus_kv::open_sizes();
    let sessions = crate::sessions::by_database();
    let backups = backups().clone();
    for d in known {
        let label: &[(&str, &str)] = &[("database", &d.name)];
        let c = all()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&d.instance)
            .cloned()
            .unwrap_or_default();
        for (kind, n) in [("read", &c.reads), ("write", &c.writes)] {
            s.counter(
                "nucleus_database_statements_total",
                "Statements run, by the database of their session and kind: read or write.",
                &[("database", &d.name), ("kind", kind)],
                n.load(Ordering::Relaxed),
            );
        }
        s.counter(
            "nucleus_database_statement_errors_total",
            "Statements that ended in an error, by the database of their session.",
            label,
            c.errors.load(Ordering::Relaxed),
        );
        s.add(
            TIME,
            "How long statements took, by the database of their session (waits for a resource \
             budget left out).",
            label,
            c.time.value(),
        );
        s.counter(
            "nucleus_database_sessions_opened_total",
            "Sessions opened (logins admitted), by database.",
            label,
            c.opened.load(Ordering::Relaxed),
        );
        s.gauge(
            "nucleus_database_sessions",
            "Sessions open now, by database.",
            label,
            sessions.get(&d.instance).copied().unwrap_or(0) as f64,
        );
        if let Some(z) = sizes.iter().find(|z| z.instance == d.instance) {
            s.gauge(
                "nucleus_database_data_file_bytes",
                "The data file's size, by database (every branch's pages).",
                label,
                z.data as f64,
            );
            s.gauge(
                "nucleus_database_data_file_free_bytes",
                "Free pages in the data file, by database, reused before it grows.",
                label,
                z.free as f64,
            );
        }
        if let Some(b) = backups.get(&(d.home, d.id)) {
            s.gauge(
                "nucleus_database_backup_failing",
                "1 if the database's last backup failed, 0 once one is made.",
                label,
                f64::from(u8::from(b.failing)),
            );
            s.gauge(
                "nucleus_database_backup_last_success_timestamp_seconds",
                "When the database's last backup was made (Unix time), 0 if none.",
                label,
                b.last as f64,
            );
        }
    }
}
