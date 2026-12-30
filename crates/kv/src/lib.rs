// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The KV contract — the interface every layer above the core is written
//! against (PLAN.md principle 1), and that the distributed implementation
//! (§F3) will also implement.
//!
//! - [`Kv`] starts transactions; [`KvTxn`] reads and writes inside one.
//! - Keys and values are byte strings; keys are ordered bytewise.  Encode
//!   keys so that bytewise order is the order you need (principle 2).
//! - Every transaction reads a consistent snapshot ([`KvTxn::read_ts`]) and
//!   commits atomically.  A commit can fail with [`Error::Conflict`], which
//!   is **retryable**: run the whole transaction again ([`transact`] does).
//! - Reads take `&self`, so a scan may be open while the same transaction
//!   does point reads; writes take `&mut self`.
//!
//! [`Database`] is the local implementation, over `nucleus-txn`.

use std::ops::Bound;

/// A range of keys: from, to (both may be unbounded).
pub type KeyRange = (Bound<Vec<u8>>, Bound<Vec<u8>>);
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use nucleus_platform::Platform;
use nucleus_platform::real::RealPlatform;
use nucleus_storage::StoreOptions;

mod over;
mod sealed_scratch;

pub use nucleus_platform::SyncPolicy;
/// The key an encrypted database is sealed under ([`Options::encryption_key`]).
pub use nucleus_storage::KeyProblem;
pub use nucleus_storage::PageCipher;
pub use nucleus_storage::Rekey;
/// LZ4-block compression (a backup's parts are compressed with it).
pub use nucleus_storage::lz;
/// Finding bytes in a database's files ([`Kv::find_bytes`]'s search, for tools
/// and tests that want where).
pub use nucleus_storage::scan;
/// Pages a background step of sealing again under a new key takes
/// (PLAN.md §M14.30 K3f).
pub use nucleus_storage::store::RESEAL_BATCH;
pub use nucleus_storage::upgrade::UpgradeOptions;
pub use nucleus_txn::mvcc::unescape_onto;
pub use nucleus_txn::{
    Chunk, Fill, Isolation, Timestamp, WRITTEN_KEYS, WriteWatch, WrittenKeys, stream_key,
};
pub use over::{Changes, Over};

/// Errors of the KV contract.
#[derive(Debug)]
pub enum Error {
    /// A concurrent transaction committed a conflicting change first.
    /// Retryable.
    Conflict {
        /// A key involved.
        key: Vec<u8>,
    },
    /// The requested snapshot is no longer available.
    SnapshotTooOld,
    /// A write in a read-only transaction.
    ReadOnly,
    /// A key longer than the implementation accepts.
    KeyTooLarge(usize),
    /// A commit whose outcome is unknown: it waited for replicas when the
    /// server stopped taking writes.
    OutcomeUnknown,
    /// Anything else from the implementation (I/O, corruption, …).  Not
    /// retryable; the database may need reopening.
    Storage(Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
    /// What is wrong with the key the database was opened with, if that is
    /// why it did not open ([`Options::encryption_key`]).
    pub fn key_problem(&self) -> Option<KeyProblem> {
        let mut next: Option<&(dyn std::error::Error + 'static)> = Some(self);
        while let Some(e) = next {
            if let Some(nucleus_storage::Error::Key(problem, _)) = e.downcast_ref() {
                return Some(*problem);
            }
            next = e.source();
        }
        None
    }

    /// Whether running the transaction again may succeed.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Error::Conflict { .. })
    }

    /// Whether the disk (or a quota on it) is full.  A transaction that
    /// fails so is not committed; the database goes on, and takes writes
    /// again once there is room (gh #81).
    pub fn is_no_space(&self) -> bool {
        use std::io::ErrorKind::{QuotaExceeded, StorageFull};
        let mut next: Option<&(dyn std::error::Error + 'static)> = Some(self);
        while let Some(e) = next {
            if let Some(io) = e.downcast_ref::<std::io::Error>() {
                return matches!(io.kind(), StorageFull | QuotaExceeded);
            }
            next = e.source();
        }
        false
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Conflict { key } => {
                write!(f, "conflict with a concurrent transaction (key {key:?})")
            }
            Error::SnapshotTooOld => f.write_str("snapshot too old"),
            Error::ReadOnly => f.write_str("write in a read-only transaction"),
            Error::KeyTooLarge(n) => write!(f, "key of {n} bytes is too large"),
            Error::OutcomeUnknown => f.write_str(
                "the commit waited for its replicas when this server stopped taking writes: whether it survives is unknown",
            ),
            Error::Storage(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Storage(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}

impl From<nucleus_txn::Error> for Error {
    fn from(e: nucleus_txn::Error) -> Self {
        match e {
            nucleus_txn::Error::Conflict { key } => Error::Conflict { key },
            nucleus_txn::Error::SnapshotTooOld => Error::SnapshotTooOld,
            nucleus_txn::Error::ReadOnly => Error::ReadOnly,
            nucleus_txn::Error::KeyTooLarge(n) => Error::KeyTooLarge(n),
            nucleus_txn::Error::OutcomeUnknown => Error::OutcomeUnknown,
            e => Error::Storage(Box::new(e)),
        }
    }
}

/// The result type of the KV contract.
pub type Result<T> = std::result::Result<T, Error>;

/// The main branch's name (PLAN.md §M14.13).
pub const MAIN_BRANCH: &str = nucleus_txn::MAIN_NAME;

pub use nucleus_storage::valid_branch_name;

/// A branch of a database ([`Kv::branches`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    /// Its name.
    pub name: String,
    /// The branch it was made from (`None`: the main one).
    pub parent: Option<String>,
}

fn no_branches(name: &str) -> Error {
    Error::Storage(format!("no branch \"{name}\": this database has no branches").into())
}

/// How to start a transaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TxnOptions {
    /// Isolation level.
    pub isolation: Isolation,
    /// Refuse writes (lets implementations skip commit work).
    pub read_only: bool,
    /// Read the snapshot at this timestamp instead of the latest (implies
    /// read-only).  Fails with [`Error::SnapshotTooOld`] if it is gone.
    pub at: Option<Timestamp>,
}

impl TxnOptions {
    /// A read-only transaction on the latest snapshot.
    pub fn read_only() -> Self {
        Self {
            read_only: true,
            ..Self::default()
        }
    }

    /// A serializable read-write transaction.
    pub fn serializable() -> Self {
        Self {
            isolation: Isolation::Serializable,
            ..Self::default()
        }
    }
}

/// An iterator over `(key, value)` pairs.
pub type KvIter<'a> = Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + 'a>;

/// A scan read a chunk of entries at a time ([`KvTxn::scan_chunks`]).
pub trait KvChunks {
    /// Replaces `out`'s entries with the next ones — about
    /// [`CHUNK_ENTRIES`], fewer once they take [`CHUNK_BYTES`] (the
    /// first [`FIRST_CHUNK`], each next twice the last); false at the
    /// end.
    fn next_chunk(&mut self, out: &mut Chunk) -> Result<bool>;

    /// [`next_chunk`](Self::next_chunk) of at most `entries` entries whose
    /// keys `want` takes (`None`: any), the others passed over by their keys
    /// where the scan can — their values not read — and counted in
    /// `skipped`; once `most` are passed over the chunk ends, empty
    /// perhaps, with more to come (true).  By default the usual chunk,
    /// every entry in it.
    fn next_chunk_where(
        &mut self,
        out: &mut Chunk,
        entries: usize,
        want: Option<&dyn Fn(&[u8]) -> bool>,
        skipped: &mut usize,
        most: usize,
    ) -> Result<bool> {
        let _ = (entries, want, skipped, most);
        self.next_chunk(out)
    }

    /// Moves forward to the first entry at or after `key` — the entries
    /// before it not read, where the scan can seek (`false`: it cannot,
    /// and reads on).  The chunk asked for next starts there.
    fn seek(&mut self, key: &[u8]) -> Result<bool> {
        let _ = key;
        Ok(false)
    }

    /// From here on only how many entries there are is wanted (a
    /// `count(*)`): where the scan can, entries come with empty keys and
    /// values — keys not decoded, values not read (a long one not
    /// decompressed, its overflow pages not visited).  By default they
    /// come whole, as before.
    fn count_only(&mut self) {}

    /// Keys may come escaped from here on, as the store keeps them — not
    /// decoded where the scan can ([`Chunk::escaped`],
    /// [`unescape_onto`]): for a reader that seldom needs them.  By
    /// default they come decoded, as before.
    fn escaped_keys(&mut self) {}

    /// The next entries — up to `entries` — handed to `each` where the
    /// store keeps them, none copied, the keys escaped
    /// ([`escaped_keys`](Self::escaped_keys)); `each` returns false to
    /// stop before an entry, which comes next.  `None`: not here (by
    /// default) — the chunks read on; `Some(0)`: nothing given, the
    /// chunks tell why.  `each` reads nothing else from the store.
    fn visit(
        &mut self,
        entries: usize,
        each: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Option<usize>> {
        let _ = (entries, each);
        Ok(None)
    }
}

/// Entries a chunk holds at most.
pub const CHUNK_ENTRIES: usize = 1024;

/// The keys a [`KvTxn::get_many`] is worth giving at once (the B+tree's
/// group of overlapped descents, [`nucleus_storage::btree::GROUP`]).
pub const GET_MANY: usize = nucleus_storage::btree::GROUP;
/// A scan's first chunk's entries (and the first after a seek): a query
/// that wants a few rows — a `LIMIT`, YCSB's short scans — reads a few,
/// not a whole chunk; each chunk after holds twice the last, up to
/// [`CHUNK_ENTRIES`] (§M14.28 L5: 50 rows of 108 bytes from a key in
/// 60 µs, 18 µs once this was so).
pub const FIRST_CHUNK: usize = 64;

/// The entries of a scan's chunks: [`FIRST_CHUNK`] first, doubling up to
/// [`CHUNK_ENTRIES`].
#[derive(Clone, Copy)]
struct Growing(usize);

impl Growing {
    fn new() -> Self {
        Self(FIRST_CHUNK)
    }

    /// The next chunk's entries.
    fn next(&mut self) -> usize {
        let n = self.0;
        self.0 = (n * 2).min(CHUNK_ENTRIES);
        n
    }
}
/// The bytes after which a chunk ends early.
pub const CHUNK_BYTES: usize = 1 << 18;

/// Chunks over a scan's iterator: what a transaction that has no chunked
/// scan of its own gives.
struct IterChunks<'a>(KvIter<'a>, Growing);

/// A scan's iterator read as chunks ([`KvTxn::scan_chunks`]'s default).
pub fn chunks_of<'a>(entries: KvIter<'a>) -> Box<dyn KvChunks + 'a> {
    Box::new(IterChunks(entries, Growing::new()))
}

impl KvChunks for IterChunks<'_> {
    fn next_chunk(&mut self, out: &mut Chunk) -> Result<bool> {
        out.clear();
        let n = self.1.next();
        while out.len() < n && out.bytes() < CHUNK_BYTES {
            let Some(e) = self.0.next() else { break };
            let (k, v) = e?;
            out.push(&k, &v);
        }
        Ok(!out.is_empty())
    }
}

/// An engine scan's chunks.
struct ScanChunks<'a>(nucleus_txn::Scan<'a>, Growing);

impl KvChunks for ScanChunks<'_> {
    fn next_chunk(&mut self, out: &mut Chunk) -> Result<bool> {
        Ok(self.0.next_chunk(out, self.1.next(), CHUNK_BYTES)?)
    }

    fn next_chunk_where(
        &mut self,
        out: &mut Chunk,
        entries: usize,
        want: Option<&dyn Fn(&[u8]) -> bool>,
        skipped: &mut usize,
        most: usize,
    ) -> Result<bool> {
        Ok(self.0.next_chunk_where(
            out,
            entries.clamp(1, CHUNK_ENTRIES),
            CHUNK_BYTES,
            want,
            skipped,
            most,
        )?)
    }

    fn seek(&mut self, key: &[u8]) -> Result<bool> {
        self.0.seek(key);
        self.1 = Growing::new();
        Ok(true)
    }

    fn count_only(&mut self) {
        self.0.count_only();
    }

    fn escaped_keys(&mut self) {
        self.0.escaped_keys();
    }

    fn visit(
        &mut self,
        entries: usize,
        each: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Option<usize>> {
        Ok(self.0.visit(entries, each)?)
    }
}

/// A database that runs transactions.
pub trait Kv: Send + Sync {
    /// Starts a transaction.
    fn begin(&self, opts: TxnOptions) -> Result<Box<dyn KvTxn>>;

    /// Starts a transaction whose commit does not wait for synchronous
    /// replicas: for records of the server's own (PLAN.md §M17.5 R3,
    /// `nucleus_txn::Engine::begin_local`).  The default: there are none.
    fn begin_local(&self) -> Result<Box<dyn KvTxn>> {
        self.begin(TxnOptions::default())
    }

    /// Whether this database is a replica, whose transactions only read
    /// (PLAN.md §M17.5): what writes on its own (expiry, policies, jobs)
    /// does not run there.
    fn is_replica(&self) -> bool {
        false
    }

    /// Wall-clock time as the implementation keeps it — the local one's
    /// platform clock; a distributed one answers from its hybrid logical
    /// clock.  Layers above read the time only here (principle 4), so a
    /// simulation's `now()` is the simulated clock.
    fn wall_clock(&self) -> SystemTime;

    /// Monotonic time since an arbitrary origin, for measuring how long
    /// something took (`EXPLAIN ANALYZE`, statement statistics): the
    /// platform's, so a simulation measures simulated time.
    fn elapsed(&self) -> Duration;

    /// Waits before retrying a transaction for the `attempt`-th time (from
    /// 1): until the commits it may have lost to are visible, then
    /// exponentially longer each time, with jitter, so retries that
    /// collided once spread out.  Through the implementation's platform, so
    /// a simulation does not wait in real time.
    fn back_off(&self, attempt: u32);

    /// Waits `d`: on the platform's clock, so a simulation passes the time
    /// without waiting for it (by default, the host's sleep).
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }

    /// Fills `buf` with unpredictable bytes (`gen_random_uuid()`): the
    /// platform's (the operating system's generator; a simulation's seed).
    fn random_bytes(&self, buf: &mut [u8]);

    /// The transactions prepared here ([`KvTxn::prepare`]) that nobody had
    /// ended when the database was opened, to be decided.
    fn in_doubt(&self) -> Vec<[u8; 16]> {
        Vec::new()
    }

    /// Ends the transaction in doubt `id`, durably: commits it if
    /// `committed` (`fill` as its [`KvTxn::append`]s were given it), rolls
    /// it back if not.
    fn decide(&self, id: [u8; 16], committed: bool, fill: Fill) -> Result<()> {
        let _ = (id, committed, fill);
        Ok(())
    }

    /// Returns once every commit so far is durable, one that returned
    /// before it was ([`Prepared::commit`]) too.
    fn sync_commits(&self) -> Result<()> {
        Ok(())
    }

    /// How many threads a statement's work can usefully be split across
    /// (parallel scans, §M14.20); 1 by default.
    fn parallelism(&self) -> usize {
        1
    }

    /// Which open database this is, unique in the process — what state a
    /// layer above keeps in memory for one database is keyed by (an HNSW
    /// index's upkeep, §M14.12 V4b); 0 (the default): not told apart.
    /// A transaction's [`KvTxn::instance`] is its database's.
    fn instance(&self) -> u64 {
        0
    }

    /// The [`instance`](Self::instance) of the whole database this is a
    /// branch of: its main branch's, the same through every branch's
    /// handle.  The default: its own (no branches).
    fn database_instance(&self) -> u64 {
        self.instance()
    }

    /// A turn for a schema change among the processes that write this
    /// store (a cluster's servers), held until dropped: two schema changes
    /// at once never both commit, so they had better not run at once.  A
    /// courtesy, not a lock — waited for a bounded time, and what runs
    /// without it is still right (it conflicts, and is tried again).  By
    /// default none: a store one process writes needs none.  `go_on` is
    /// asked while it waits: `false` ends the wait (the statement is
    /// cancelled).
    fn schema_turn(&self, go_on: &mut dyn FnMut() -> bool) -> Option<Box<dyn std::any::Any>> {
        let _ = go_on;
        None
    }

    /// Scratch space for work too large for memory — a sort's runs, a hash
    /// join's partitions: a file of this process's alone, gone when
    /// dropped (and when the database next opens, after a crash).  The
    /// default keeps it in memory, for an implementation without files.
    fn scratch(&self) -> Result<Box<dyn Scratch>> {
        Ok(Box::new(MemoryScratch::default()))
    }

    /// Whether what it writes to disk, scratch files included, is
    /// encrypted.
    fn sealed(&self) -> bool {
        false
    }

    /// Maintenance: removes the versions no snapshot can see, and makes
    /// committed large transactions' intents versions; how many entries it
    /// removed.  The default has nothing to do.
    fn vacuum(&self) -> Result<u64> {
        Ok(0)
    }

    /// Writes what the log holds to the data files and lets go of the log
    /// before it, as far as nothing else holds it (a replica).  The
    /// default has no log of its own.
    fn checkpoint(&self) -> Result<()> {
        Ok(())
    }

    /// [`vacuum`](Kv::vacuum) over the keys from `start` to `end`
    /// (exclusive) alone, leaving keys a running large transaction holds:
    /// for a range used as a queue (keys put, then deleted), whose scans
    /// would otherwise step over the deleted keys until the whole vacuum
    /// runs.  How many entries it removed.  The default: `0` (nothing to
    /// remove).
    fn vacuum_range(&self, start: &[u8], end: &[u8]) -> Result<u64> {
        let _ = (start, end);
        Ok(0)
    }

    /// The snapshot of `time`: that of the last commit at or before it
    /// (PLAN.md §M14.14), to begin a transaction at
    /// ([`TxnOptions::at`]) — the newest for a time past the last commit.
    /// [`Error::SnapshotTooOld`] when no commit at or before it is known
    /// (no retention by time, or past it).  The default: none known.
    fn snapshot_at(&self, time: SystemTime) -> Result<Timestamp> {
        let _ = time;
        Err(Error::SnapshotTooOld)
    }

    /// The time commit `ts` was made, if it is known (a retention by time
    /// set, and not past it).  The default: none known.
    fn commit_time(&self, ts: Timestamp) -> Result<Option<SystemTime>> {
        let _ = ts;
        Ok(None)
    }

    /// How far back a time reaches: the oldest snapshot readable whose
    /// time is known, and that time.  The default: none.
    fn reach(&self) -> Result<Option<(Timestamp, SystemTime)>> {
        Ok(None)
    }

    /// The retention by time ([`Options::history_time`]).  The default:
    /// none (zero).
    fn history_time(&self) -> Duration {
        Duration::ZERO
    }

    /// Whether snapshots stay readable after commits past them
    /// ([`Options::history`], [`Options::history_time`]).  The default: yes.
    fn keeps_history(&self) -> bool {
        true
    }

    /// The newest snapshot: that of the last commit.  The default: none
    /// known.
    fn newest(&self) -> Option<Timestamp> {
        None
    }

    /// [`vacuum`](Kv::vacuum) as a background task: in small batches,
    /// `go_on` asked between them — `false` stops it there, and the next
    /// call goes on from it.  The default: `vacuum`.
    fn vacuum_background(&self, go_on: &mut dyn FnMut() -> bool) -> Result<u64> {
        let _ = go_on;
        self.vacuum()
    }

    /// How many transactions have begun so far (unchanged over a while,
    /// with none [`running`](Kv::running): the database was idle).  The
    /// default: 0.
    fn activity(&self) -> u64 {
        0
    }

    /// How many transactions are running.  The default: 0.
    fn running(&self) -> usize {
        0
    }

    /// This handle's branch of the database (PLAN.md §M14.13): its name
    /// ([`MAIN_BRANCH`] the main one).  The default: the main one.
    fn branch_name(&self) -> String {
        MAIN_BRANCH.to_owned()
    }

    /// Every branch: name and the parent's name, the main one first.  The
    /// default: the main one alone.
    fn branches(&self) -> Result<Vec<Branch>> {
        Ok(vec![Branch {
            name: MAIN_BRANCH.to_owned(),
            parent: None,
        }])
    }

    /// The database's branch `name`, to read and write as a database of
    /// its own.  The default: none but the main one.
    fn branch(&self, name: &str) -> Result<Arc<dyn Kv>> {
        Err(no_branches(name))
    }

    /// Makes branch `name` of this one as it is now: a copy in constant
    /// time and space, writes on either side invisible to the other.
    /// The default: not supported.
    fn create_branch(&self, name: &str) -> Result<Arc<dyn Kv>> {
        Err(no_branches(name))
    }

    /// [`create_branch`](Kv::create_branch) as this one was at snapshot
    /// `at` (one the history kept still reaches: else
    /// [`Error::SnapshotTooOld`]); costs a pass over its entries.  The
    /// default: not supported.
    fn create_branch_at(&self, name: &str, at: Timestamp) -> Result<Arc<dyn Kv>> {
        let _ = at;
        Err(no_branches(name))
    }

    /// Drops branch `name` (not the main one, nor one with branches of its
    /// own); its handles fail from then on.  The default: not supported.
    fn drop_branch(&self, name: &str) -> Result<()> {
        Err(no_branches(name))
    }

    /// Makes branch `name` (one without branches) its parent as it is
    /// now; its old handles fail.  The default: not supported.
    fn reset_branch(&self, name: &str) -> Result<Arc<dyn Kv>> {
        Err(no_branches(name))
    }

    /// The keys whose newest values may differ between this branch and
    /// branch `base` (PLAN.md §M14.18 O3, an incremental backup's): ranges
    /// of them, ascending and apart, found from what the two branches do
    /// not share — what changed since base was made, and little more.
    /// `None` when it cannot tell (compare all then); the default.
    fn changed_since(&self, base: &str) -> Result<Option<Vec<KeyRange>>> {
        let _ = base;
        Ok(None)
    }

    /// Whether [`vacuum`](Kv::vacuum) has intents to make versions (reads
    /// resolve them meanwhile, for a little more).  The default: no.
    fn vacuum_wanted(&self) -> bool {
        false
    }

    /// Whether [`vacuum_garbage`](Kv::vacuum_garbage) has key groups to
    /// sweep: enough deletes committed there since their last sweep.  The
    /// default: no.
    fn garbage_due(&self) -> bool {
        false
    }

    /// Sweeps the key groups (a table's rows and its indexes' entries)
    /// where enough deletes were committed since their last sweep — a
    /// thousand, and a fifth of what that sweep left —, `go_on` asked
    /// between batches: the versions no snapshot sees removed there, as
    /// [`vacuum_range`](Kv::vacuum_range) does.  What it removed.  The
    /// default: nothing.
    fn vacuum_garbage(&self, go_on: &mut dyn FnMut() -> bool) -> Result<u64> {
        let _ = go_on;
        Ok(0)
    }

    /// Whether the database's files are sealed under a key
    /// ([`Options::encryption_key`]).  The default: no.
    fn encrypted(&self) -> bool {
        false
    }

    /// Makes `key` the key the database's files are sealed under (PLAN.md
    /// §M14.30 K3f), the database open and in use: everything written
    /// from now on is sealed under it, and what the old key sealed is
    /// sealed again in the background ([`reseal_background`]) — until
    /// then the database needs both keys to open
    /// ([`Options::previous_encryption_key`]).  The default: an error
    /// (no files of its own to seal).
    ///
    /// [`reseal_background`]: Kv::reseal_background
    fn rekey(&self, key: PageCipher) -> Result<()> {
        let _ = key;
        Err(Error::Storage(
            "this database has no encrypted files to give a new key".into(),
        ))
    }

    /// Where sealing again under a new key stands ([`Rekey::Idle`]: none
    /// runs — the old key no longer needed).  The default: idle.
    fn rekey_state(&self) -> Rekey {
        Rekey::Idle
    }

    /// Seals again under the new key what the old one sealed, as a
    /// background task: [`RESEAL_BATCH`] pages at a time, `go_on` asked
    /// between batches — `false` stops it there, and the next call goes
    /// on from it.  Where it stands after.  The default: idle.
    fn reseal_background(&self, go_on: &mut dyn FnMut() -> bool) -> Result<Rekey> {
        let _ = go_on;
        Ok(Rekey::Idle)
    }

    /// Mirrors writes until the returned guard is dropped (PLAN.md
    /// §M14.28 L3b): a transaction's write of a key under one of `pairs`'
    /// source prefixes writes the same under its destination prefix too,
    /// unchecked for conflicts there — so a copy of the source made into
    /// the destination meanwhile, by transactions writing it directly
    /// (whose writes are checked), ends equal to it.  Writes made before
    /// are not mirrored: the caller makes their transactions fail.  The
    /// default: refused.
    fn mirror(&self, pairs: &[(Vec<u8>, Vec<u8>)]) -> Result<Box<dyn std::any::Any + Send + Sync>> {
        let _ = pairs;
        Err(Error::Storage("this store does not mirror writes".into()))
    }

    /// Watches the keys from `start` to `end` (exclusive) for
    /// [`KvTxn::watched_as_at`]: what a caller derives from them (a
    /// catalog) may be kept across transactions while none commits a
    /// write there.  The default watches nothing (and every transaction
    /// answers `false`).
    fn watch(&self, start: &[u8], end: &[u8]) {
        let _ = (start, end);
    }

    /// The last number of the stream whose head is `head`
    /// ([`KvTxn::append`]) visible, once it is past `after` or `timeout`
    /// has passed (then whatever it is): what a consumer waits on.  The
    /// default: streams are not supported.
    fn wait_appended(&self, head: &[u8], after: u64, timeout: Duration) -> Result<u64> {
        let _ = (head, after, timeout);
        Err(Error::Storage("this store has no streams".into()))
    }

    /// Watches the key ranges `ranges` for commits that write them
    /// (`nucleus_txn::Engine::watch_writes`; PLAN.md §M16.6): what a live
    /// query re-runs on.  `None` (the default) from a store that cannot.
    fn watch_writes(&self, ranges: Vec<(Vec<u8>, Vec<u8>)>) -> Option<WriteWatch> {
        let _ = ranges;
        None
    }

    /// [`watch_writes`](Self::watch_writes), keeping the keys each commit
    /// writes within `keys` (`nucleus_txn::Engine::watch_writes_keyed`;
    /// PLAN.md §M16.6 S4): what a live query over one table applies
    /// instead of running whole.
    fn watch_writes_keyed(
        &self,
        ranges: Vec<(Vec<u8>, Vec<u8>)>,
        keys: (Vec<u8>, Vec<u8>),
        ignored: (Vec<u8>, Vec<u8>),
    ) -> Option<WriteWatch> {
        let _ = (ranges, keys, ignored);
        None
    }

    /// How many [`watch_writes`](Self::watch_writes) watches live.
    fn write_watches(&self) -> usize {
        0
    }

    /// Erasure (PLAN.md §M14.24 R2): once no snapshot older than now
    /// runs (waiting up to `wait`), every version of the keys in `ranges`
    /// (each `[start, end)`) no snapshot can see removed, past any history
    /// kept, and what the files then hold no longer — free pages, the
    /// log's dropped segments — overwritten with zeros.  `None` from an
    /// implementation with no files of its own (the default: nothing kept
    /// that it could remove).
    fn scrub(&self, ranges: &[(Vec<u8>, Vec<u8>)], wait: Duration) -> Result<Option<Scrub>> {
        let _ = (ranges, wait);
        Ok(None)
    }

    /// The file system its files are on, for files written beside them
    /// — a backup's (PLAN.md §M14.24 R6).  `None` (the default) from an
    /// implementation with no files of its own.
    fn files(&self) -> Option<&dyn nucleus_platform::FileSystem> {
        None
    }

    /// Where in its files any of `needles` (four bytes or more) is: one
    /// place per file offset, or per page of the data file, its leaves
    /// decoded ([`nucleus_storage::scan`]).  `None` from an
    /// implementation with no files of its own (the default).
    fn find_bytes(&self, needles: &[Vec<u8>]) -> Result<Option<u64>> {
        let _ = needles;
        Ok(None)
    }

    /// The ranges its keyspace is cut into, in key order (PLAN.md §M18);
    /// `None` (the default): it is not cut into ranges.
    fn ranges(&self) -> Result<Option<Vec<RangeInfo>>> {
        Ok(None)
    }

    /// Makes a range start at `at`, kept from merges (`ALTER TABLE …
    /// SPLIT AT`): whether a range was split there (`false`: one started
    /// there, now kept).  The default: an error, the store not being cut
    /// into ranges.
    fn split_range(&self, at: &[u8]) -> Result<bool> {
        let _ = at;
        Err(no_ranges())
    }

    /// Lets merges take the start of the range beginning at `at` again
    /// (`UNSPLIT AT`): whether one began there kept.  The default: an
    /// error, the store not being cut into ranges.
    fn unsplit_range(&self, at: &[u8]) -> Result<bool> {
        let _ = at;
        Err(no_ranges())
    }
}

/// A range of a store cut into ranges ([`Kv::ranges`], PLAN.md §M18).
#[derive(Clone, Debug, PartialEq)]
pub struct RangeInfo {
    /// Its id.
    pub id: u64,
    /// Its first key.
    pub start: Vec<u8>,
    /// The key after its last (`None`: none).
    pub end: Option<Vec<u8>>,
    /// Raised by each split and merge of it.
    pub generation: u64,
    /// Its start was set by hand (`SPLIT AT`).
    pub sticky: bool,
    /// Its start is a boundary no merge takes away (a route's).
    pub forced: bool,
    /// About how many bytes it holds ([`KvTxn::approx_bytes`]); `None`:
    /// the store cannot tell.
    pub bytes: Option<u64>,
    /// The requests a second its server counted, at the last check.
    pub load: Option<f64>,
}

/// How the layer above lays out its keys, for a store cut into ranges
/// (PLAN.md §M18 S2; principle 12: the SQL layer registers its forms):
/// where a range may end.
pub trait KeyLayout: Send + Sync {
    /// The start of the *unit* holding `key` — keys kept in one range,
    /// as a row's long values' chunks or a column segment's columns —
    /// read in `txn`: a range may start there and not inside.  `key`
    /// itself when it is no unit's inside.
    fn unit_start(&self, txn: &dyn KvTxn, key: &[u8]) -> Result<Vec<u8>>;

    /// The keys after `start` and before `end` (`None`: none) where a
    /// range should end — the starts of what the layer above keeps
    /// apart, as tables — each with whether no merge may take it away
    /// (a partition's), in key order.
    fn boundaries(
        &self,
        txn: &dyn KvTxn,
        start: &[u8],
        end: Option<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, bool)>>;
}

fn no_ranges() -> Error {
    Error::Storage(
        "this database is not cut into ranges (a server started with --ranges is)".into(),
    )
}

/// What [`Kv::scrub`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scrub {
    /// Whether it ran: `false` when a snapshot older than the call was
    /// still running after the wait (nothing was removed).
    pub complete: bool,
    /// Versions removed.
    pub versions: u64,
    /// Free pages zeroed.
    pub pages: u64,
    /// Bytes of the log's dropped segments zeroed.
    pub wal_bytes: u64,
}

/// Scratch space ([`Kv::scratch`]): bytes written and read back by offset.
pub trait Scratch: Send {
    /// Writes `data` at `offset`.
    fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<()>;
    /// Fills `buf` from `offset` (all of it, or an error).
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
}

/// Scratch space in memory: [`Kv::scratch`]'s default.
#[derive(Debug, Default)]
pub struct MemoryScratch(Vec<u8>);

impl Scratch for MemoryScratch {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        let end = offset as usize + data.len();
        if self.0.len() < end {
            self.0.resize(end, 0);
        }
        self.0[offset as usize..end].copy_from_slice(data);
        Ok(())
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let src = self
            .0
            .get(offset as usize..offset as usize + buf.len())
            .ok_or_else(|| Error::Storage("read past the end of scratch space".into()))?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

/// A scratch file in the database's directory (`scratch/<n>`), removed
/// when dropped.
struct FileScratch {
    file: Box<dyn nucleus_platform::File>,
    path: PathBuf,
    platform: Arc<dyn Platform>,
}

impl Scratch for FileScratch {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        self.file
            .write_all_at(data, offset)
            .map_err(|e| Error::Storage(Box::new(e)))
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.file
            .read_exact_at(buf, offset)
            .map_err(|e| Error::Storage(Box::new(e)))
    }
}

impl Drop for FileScratch {
    fn drop(&mut self) {
        let _ = self.platform.fs().remove_file(&self.path);
    }
}

/// A transaction's reads, shared by several threads at once
/// ([`KvTxn::shared`]): the same snapshot, the transaction's own writes
/// included, each method as [`KvTxn`]'s.
pub trait KvRead: Sync {
    /// [`KvTxn::read_ts`].
    fn read_ts(&self) -> Timestamp;
    /// [`KvTxn::get`].
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
    /// [`KvTxn::reads_snapshot`].  The default: no.
    fn reads_snapshot(&self) -> bool {
        false
    }
    /// [`KvTxn::get_many`].  By default a [`get`](Self::get) each.
    fn get_many(&self, keys: &[&[u8]], out: &mut Vec<Option<Vec<u8>>>) -> Result<()> {
        out.clear();
        for k in keys {
            out.push(self.get(k)?);
        }
        Ok(())
    }
    /// [`KvTxn::scan_few`].  By default false.
    fn scan_few(
        &self,
        start: &[u8],
        end: &[u8],
        max: usize,
        out: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<bool> {
        let _ = (start, end, max);
        out.clear();
        Ok(false)
    }
    /// [`KvTxn::scan_many`].  By default a [`scan`](Self::scan) each.
    fn scan_many(
        &self,
        spans: &[(&[u8], &[u8])],
        out: &mut Vec<Vec<(Vec<u8>, Vec<u8>)>>,
    ) -> Result<()> {
        out.clear();
        for (a, b) in spans {
            out.push(
                self.scan(Bound::Included(a), Bound::Excluded(b))?
                    .collect::<Result<_>>()?,
            );
        }
        Ok(())
    }
    /// [`KvTxn::scan`].
    fn scan<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>>;
    /// [`KvTxn::get_validated`].
    fn get_validated(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
    /// [`KvTxn::scan_validated`].
    fn scan_validated<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>>;
    /// [`KvTxn::first`] — without the read-ahead, and remembering nothing
    /// the threads sharing the reads would contend for (a lookup's
    /// segment, asked once a row on each worker: PLAN.md §M14.20 W6).  By
    /// default the scan's first.
    fn first(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.scan(start, end)?.next().transpose()
    }
    /// [`KvTxn::scan_chunks`].
    fn scan_chunks<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>>;
    /// [`KvTxn::scan_chunks_validated`].
    fn scan_chunks_validated<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>>;
}

/// A transaction behind a lock, its reads shared by other threads while
/// its owner writes between them (a load parsing beside its stores:
/// PLAN.md §M14.20 W3b).  Each read takes the lock — a scan is read whole
/// under it —, so a read sees the transaction as it is between two of the
/// owner's writes, as a read on the owner's thread would.
pub struct Locked<'t>(std::sync::Mutex<&'t mut dyn KvTxn>);

impl<'t> Locked<'t> {
    /// `txn`, locked.
    pub fn new(txn: &'t mut dyn KvTxn) -> Self {
        Self(std::sync::Mutex::new(txn))
    }

    /// The transaction, held until the guard drops (the owner's writes).
    pub fn lock(&self) -> std::sync::MutexGuard<'_, &'t mut dyn KvTxn> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl KvRead for Locked<'_> {
    fn read_ts(&self) -> Timestamp {
        self.lock().read_ts()
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.lock().get(key)
    }

    fn get_many(&self, keys: &[&[u8]], out: &mut Vec<Option<Vec<u8>>>) -> Result<()> {
        self.lock().get_many(keys, out)
    }

    fn scan_many(
        &self,
        spans: &[(&[u8], &[u8])],
        out: &mut Vec<Vec<(Vec<u8>, Vec<u8>)>>,
    ) -> Result<()> {
        self.lock().scan_many(spans, out)
    }

    fn scan_few(
        &self,
        start: &[u8],
        end: &[u8],
        max: usize,
        out: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<bool> {
        self.lock().scan_few(start, end, max, out)
    }

    fn scan<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let all: Vec<_> = self.lock().scan(start, end)?.collect();
        Ok(Box::new(all.into_iter()))
    }

    fn first(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.lock().first(start, end)
    }

    fn get_validated(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.lock().get_validated(key)
    }

    fn scan_validated<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let all: Vec<_> = self.lock().scan_validated(start, end)?.collect();
        Ok(Box::new(all.into_iter()))
    }

    fn scan_chunks<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>> {
        Ok(Box::new(IterChunks(self.scan(start, end)?, Growing::new())))
    }

    fn scan_chunks_validated<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>> {
        Ok(Box::new(IterChunks(
            self.scan_validated(start, end)?,
            Growing::new(),
        )))
    }
}

/// A transaction prepared ([`KvTxn::prepare`]).  Dropped, it is rolled back.
pub trait Prepared: Send {
    /// Commits it; returns the commit timestamp.  It may return before the
    /// commit is durable: lost by a crash, the transaction is prepared
    /// still, and found so ([`Kv::in_doubt`]).
    fn commit(self: Box<Self>) -> Result<Timestamp>;

    /// Leaves it prepared until the database is opened again: whether the
    /// transaction committed elsewhere is not known.
    fn leave(self: Box<Self>);
}

/// A transaction.  Dropping it without committing rolls it back.
pub trait KvTxn: Send {
    /// The snapshot this transaction reads.
    fn read_ts(&self) -> Timestamp;

    /// The value of `key`, if any (including this transaction's writes).
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;

    /// [`get`](Self::get) for each of `keys` — a few, [`GET_MANY`] at
    /// most at a time worth it — their values into `out` in their order:
    /// a store may seek them together, their descents' cache misses
    /// overlapped.  By default a `get` each.
    fn get_many(&self, keys: &[&[u8]], out: &mut Vec<Option<Vec<u8>>>) -> Result<()> {
        out.clear();
        for k in keys {
            out.push(self.get(k)?);
        }
        Ok(())
    }

    /// The pairs with keys in `(start, end)`, ascending.
    fn scan<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>>;

    /// The pairs with keys in `(start, end)`, descending (gh #44: a
    /// backward index scan's) — `None` where this store cannot read them
    /// so (the caller reads forward and reverses).  By default `None`.
    fn scan_rev<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Option<KvIter<'a>>> {
        let _ = (start, end);
        Ok(None)
    }

    /// The pairs of `[start, end)` into `out` (emptied first), `max` at
    /// most, read at once where this store can, cheaper than a
    /// [`scan`](Self::scan): true where that is all of them.  False where
    /// not: `out` holds the first of them — perhaps none — and the caller
    /// scans on past the last (gh #20: an index nested loop's lookup
    /// reads a range of one or two entries).  By default false, none
    /// read.
    fn scan_few(
        &self,
        start: &[u8],
        end: &[u8],
        max: usize,
        out: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<bool> {
        let _ = (start, end, max);
        out.clear();
        Ok(false)
    }

    /// The pairs of each of `spans` (`[start, end)`), ascending, into
    /// `out` in the spans' order: a store may read them together (a
    /// cluster's ranges each asked once, PLAN.md §M22 — a lookup join's
    /// key prefixes).  By default a [`scan`](Self::scan) each.
    fn scan_many(
        &self,
        spans: &[(&[u8], &[u8])],
        out: &mut Vec<Vec<(Vec<u8>, Vec<u8>)>>,
    ) -> Result<()> {
        out.clear();
        for (a, b) in spans {
            out.push(
                self.scan(Bound::Included(a), Bound::Excluded(b))?
                    .collect::<Result<_>>()?,
            );
        }
        Ok(())
    }

    /// [`get`](Self::get), and the commit fails with a conflict if a commit
    /// after this transaction's snapshot wrote `key` — at any isolation
    /// level.  For decisions that must still hold at commit (a foreign key's
    /// referenced row exists) without making the whole transaction
    /// serializable.
    fn get_validated(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;

    /// Makes `key`, which this transaction read, a premise of its commit,
    /// as [`get_validated`](Self::get_validated) does — or, where
    /// [`tells_changes`](Self::tells_changes), says `false` of a key a
    /// commit after its snapshot wrote already, which is no premise then.
    fn premise(&self, key: &[u8]) -> Result<bool> {
        self.get_validated(key)?;
        Ok(true)
    }

    /// Whether [`premise`](Self::premise) tells a key already changed, and
    /// every transaction of the store runs in this process — what passing
    /// over the rows others hold needs (`SKIP LOCKED`, PLAN.md §M30 A5).
    /// The default: no.
    fn tells_changes(&self) -> bool {
        false
    }

    /// [`scan`](Self::scan), validated as [`get_validated`](Self::get_validated)
    /// over the part of the range consumed.
    fn scan_validated<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>>;

    /// Validates `[start, end)` as a [`scan_validated`](Self::scan_validated)
    /// read to its end would: the commit fails with a conflict if a commit
    /// after this transaction's snapshot wrote inside it — for what is made
    /// from a whole range (an index built from a table's rows).  By default
    /// the range is read; a transaction that can, notes it unread.
    fn validate_range(&self, start: &[u8], end: &[u8]) -> Result<()> {
        for r in self.scan_validated(Bound::Included(start), Bound::Excluded(end))? {
            r?;
        }
        Ok(())
    }

    /// [`scan`](Self::scan) a chunk of entries at a time, packed into one
    /// buffer the caller reuses — nothing allocated per entry: what large
    /// reads use.
    fn scan_chunks<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>> {
        Ok(Box::new(IterChunks(self.scan(start, end)?, Growing::new())))
    }

    /// [`scan_chunks`](Self::scan_chunks), validated as
    /// [`scan_validated`](Self::scan_validated).
    fn scan_chunks_validated<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>> {
        Ok(Box::new(IterChunks(
            self.scan_validated(start, end)?,
            Growing::new(),
        )))
    }

    /// The transaction's reads for other threads to share while it is
    /// borrowed (parallel scans, §M14.20); `None` (the default) when it
    /// cannot share them.
    fn shared(&self) -> Option<&dyn KvRead> {
        None
    }

    /// The transaction itself, for [`Over`] to hold writes over while it
    /// is read (a routine called by a statement that runs, PLAN.md §M30
    /// A8); `None` (the default): it cannot be lent so.
    fn sync(&self) -> Option<&(dyn KvTxn + Sync)> {
        None
    }

    /// Its database's [`Kv::instance`].
    fn instance(&self) -> u64 {
        0
    }

    /// Said before it writes what releases before 0.5.0 would miss and go
    /// on without (a trigger, a view, …: `compat::SQL_OBJECTS`): the
    /// database is raised to the level they refuse, durably and before the
    /// commit; a cluster whose level is not there refuses.
    fn sql_objects(&self) -> Result<()> {
        Ok(())
    }

    /// The first entry of the range `[start, end)` (bounds as [`scan`]'s),
    /// for a reader that wants just it: by default the scan's first; an
    /// implementation may skip the read-ahead a scan does, and may answer
    /// a look inside a range it found empty before from what the
    /// transaction wrote since (the engine's transactions do: a load's
    /// "anything at or after this key?", asked once a row, reads the store
    /// once).
    ///
    /// [`scan`]: KvTxn::scan
    fn first(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.scan(start, end)?.next().transpose()
    }

    /// Up to `parts - 1` keys inside `[start, end)` (`end` `None`: no
    /// bound) that cut it into parts of about equal size, ascending — where
    /// a parallel scan splits its range; none (the default) when the
    /// implementation cannot tell, or the range is small.
    fn split_points(&self, start: &[u8], end: Option<&[u8]>, parts: usize) -> Result<Vec<Vec<u8>>> {
        let _ = (start, end, parts);
        Ok(Vec::new())
    }

    /// About how many bytes the store holds for the keys in `[start, end)`
    /// (`end` `None`: no bound) — every version kept, as stored — read
    /// cheaply from its indexes (a few dozen pages), for a range's periodic
    /// size check (PLAN.md §M18 S3); `None` (the default) when the
    /// implementation cannot tell.  This transaction's own writes are not
    /// counted.
    fn approx_bytes(&self, start: &[u8], end: Option<&[u8]>) -> Result<Option<u64>> {
        let _ = (start, end);
        Ok(None)
    }

    /// [`split_points`](Self::split_points) with parts as small as a few
    /// of the store's pages: for a scan each of whose rows costs far more
    /// than reading it (a lookup each).  By default `split_points`'.
    fn split_points_fine(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        parts: usize,
    ) -> Result<Vec<Vec<u8>>> {
        self.split_points(start, end, parts)
    }

    /// Sets `key` to `value`.
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()>;

    /// Appends an entry to the stream whose head is the key `head` and
    /// whose entries are keyed under `entries` (PLAN.md §M16.5, D23): its
    /// key the commit gives — [`stream_key`]`(entries, n)`, `n` the next
    /// number, dense from 1 in commit order — and its value `value` once
    /// `fill` has written the number and the commit's time (nanoseconds,
    /// never before the entry before's) into it; the head holds the last
    /// number and its time (8 bytes each, big-endian).  Appends conflict
    /// with nothing and are not read back before the commit.  The
    /// default: streams are not supported.
    fn append(&mut self, head: &[u8], entries: &[u8], value: &[u8], fill: Fill) -> Result<()> {
        let _ = (head, entries, value, fill);
        Err(Error::Storage("this store has no streams".into()))
    }

    /// Waits until a snapshot of this transaction's database sees commit
    /// `ts`, or `timeout`: whether it does (a replica's reader waiting for
    /// a commit made on its primary, PLAN.md §M17.5).  Its own snapshot
    /// does not move.  The default: it cannot wait.
    fn wait_commit(&self, ts: u64, timeout: Duration) -> Result<bool> {
        let _ = (ts, timeout);
        Err(Error::Storage("this store cannot wait for a commit".into()))
    }

    /// [`Kv::wait_appended`] on this transaction's database: its snapshot
    /// does not move, so what it finds is for a transaction begun after.
    fn wait_appended(&self, head: &[u8], after: u64, timeout: Duration) -> Result<u64> {
        let _ = (head, after, timeout);
        Err(Error::Storage("this store has no streams".into()))
    }

    /// Deletes `key` (no error if absent).
    fn delete(&mut self, key: &[u8]) -> Result<()>;

    /// Sets `key` to `value` unless it has a value (`false`, nothing
    /// written): [`get`](Self::get), then [`put`](Self::put), by default; an
    /// implementation may tell both from one look at the key.
    fn put_new(&mut self, key: &[u8], value: &[u8]) -> Result<bool> {
        if self.get(key)?.is_some() {
            return Ok(false);
        }
        self.put(key, value)?;
        Ok(true)
    }

    /// [`put_new`](Self::put_new) of each pair in order, up to the first
    /// whose key has a value — its place returned (`None`: all stored),
    /// the pairs before it stored.  By default a `put_new` each; a store
    /// whose reads go over a network looks at all the keys at once (a
    /// cluster, PLAN.md §M22: an insert's rows each a round otherwise).
    fn put_new_many(&mut self, pairs: &[(&[u8], &[u8])]) -> Result<Option<usize>> {
        for (i, (k, v)) in pairs.iter().enumerate() {
            if !self.put_new(k, v)? {
                return Ok(Some(i));
            }
        }
        Ok(None)
    }

    /// Declares the keys in `[start, end)` fresh: none has a version yet,
    /// no other transaction writes one before this one ends, and none
    /// reads them before it commits (a new index's keys, a table made in
    /// this transaction).  An implementation may skip, for them, what
    /// guards against other transactions — locally the conflict checks,
    /// and the WAL (PLAN.md D16) —; the default ignores the declaration.
    /// The caller answers for it.
    fn fresh(&mut self, start: &[u8], end: &[u8]) {
        let _ = (start, end);
    }

    /// Says it deleted every key in `[start, end)` (`None`: to the end) —
    /// a table dropped or emptied whole: once it commits, the deleted
    /// rows' sweep ([`Kv::vacuum_garbage`]) need not wait for a thousand
    /// of them there (it reads only what they left).  A hint; the
    /// default ignores it.
    fn emptied(&mut self, start: &[u8], end: Option<&[u8]>) {
        let _ = (start, end);
    }

    /// The engine beside the default one that holds keys in `[start,
    /// end)`, if one does (PLAN.md §M14.28 L3): its name (`lsm`).  The
    /// default: none.
    fn engine_of(&self, start: &[u8], end: &[u8]) -> Result<Option<String>> {
        let _ = (start, end);
        Ok(None)
    }

    /// Gives the keys in `[start, end)` to a new engine named `kind`
    /// (`lsm`), durable at once whatever becomes of this transaction;
    /// false, nothing done, when the range is not free — a key there has
    /// a version, or another engine's range meets it.  The default: an
    /// error, the implementation keeping every key in one engine.
    fn add_engine(&mut self, start: &[u8], end: &[u8], kind: &str) -> Result<bool> {
        let _ = (start, end);
        Err(Error::Storage(
            format!("no engine \"{kind}\" here: this store keeps every key in one").into(),
        ))
    }

    /// Whether every read of this transaction is a function of its
    /// snapshot ([`read_ts`](Self::read_ts), in its database's
    /// [`instance`](Self::instance)) alone: it wrote nothing, and its
    /// reads need not be recorded — what a layer above derives from them
    /// may be kept for any such transaction at the same snapshot.  The
    /// default: no.
    fn reads_snapshot(&self) -> bool {
        false
    }

    /// Whether this transaction has written nothing yet, its commit
    /// changing nothing.  The default: no (not known).
    fn wrote_nothing(&self) -> bool {
        false
    }

    /// Whether [`scan_chunks_where`](Self::scan_chunks_where) may narrow
    /// here (worth a fragment's making).  The default: no.
    fn takes_fragments(&self) -> bool {
        false
    }

    /// [`scan_chunks`](Self::scan_chunks) (or `_validated`, as
    /// `validated` says) with `fragment`, the layer above's, run where the
    /// entries are kept (a cluster's ranges, PLAN.md §M22 Q1): some
    /// entries passed over, others' values changed, as it says.  Every
    /// entry the fragment would keep comes, and the layer above checks
    /// every entry it reads, so it may be run in part or not at all.
    /// `None`: not here (the caller scans).  The default: `None`.
    fn scan_chunks_where<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        validated: bool,
        fragment: &[u8],
    ) -> Result<Option<Box<dyn KvChunks + 'a>>> {
        let _ = (start, end, validated, fragment);
        Ok(None)
    }

    /// The entries of `[start, end)` aggregated by `fragment` where they
    /// are kept (a cluster's ranges, PLAN.md §M22 Q2): what the layer
    /// above's fragment makes of each page of them, which it combines.
    /// Unlike [`scan_chunks_where`](Self::scan_chunks_where) this decides:
    /// `None` when the store cannot run it all — not here, or this
    /// transaction's own writes in the span, which a range does not see.
    /// The default: `None`.
    fn scan_aggregated<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        fragment: &[u8],
    ) -> Result<Option<KvIter<'a>>> {
        let _ = (start, end, fragment);
        Ok(None)
    }

    /// Whether this transaction reads the [watched](Kv::watch) keys as a
    /// snapshot at `at` read them — so what was derived from them there
    /// holds here: no commit between the two snapshots wrote one, nor did
    /// this transaction, and its reads need not be recorded (not a
    /// serializable transaction that writes).  The default: no.
    fn watched_as_at(&self, at: Timestamp) -> bool {
        let _ = at;
        false
    }

    /// Commits atomically; returns the commit timestamp.  On error nothing
    /// was written.
    fn commit(self: Box<Self>) -> Result<Timestamp>;

    /// [`commit`](Self::commit), returning before it is durable where the
    /// store can (gh #35: a cluster node's applied commands, durable in
    /// its Raft log): a crash may lose it, never a commit before it
    /// without it; [`Database::sync_log`] makes it durable.  By default a
    /// commit.
    fn commit_unsynced(self: Box<Self>) -> Result<Timestamp> {
        self.commit()
    }

    /// Discards the transaction's writes.
    fn rollback(self: Box<Self>);

    /// `next`, a transaction of the same store, in this one's place: this
    /// one, to be ended (a procedure's `COMMIT`: what holds this one by
    /// reference goes on in the next).  The default: an error, a wrapper of
    /// another transaction not being replaced.
    fn replace(&mut self, next: Box<dyn KvTxn>) -> Result<Box<dyn KvTxn>> {
        drop(next);
        Err(Error::Storage(
            "this transaction cannot end within a statement".into(),
        ))
    }

    /// The first half of a commit in several databases (PLAN.md §M30 A14):
    /// every check of a commit made and everything it needs durable, under
    /// `id`, nobody seeing it yet ([`Prepared`]).  On an error nothing is
    /// left of the transaction.  By default a store cannot.
    fn prepare(self: Box<Self>, id: [u8; 16]) -> Result<Box<dyn Prepared>> {
        let _ = id;
        Err(Error::Storage(
            "this store cannot commit together with another".into(),
        ))
    }

    /// It as what it is, for [`replace`](Self::replace).
    fn into_any(self: Box<Self>) -> Option<Box<dyn std::any::Any>> {
        None
    }

    /// Sets a savepoint (SQL's `SAVEPOINT`): a rollback to it takes back
    /// every write after it; nested, the innermost first.
    fn savepoint(&mut self) -> Result<()> {
        Err(Error::Storage("savepoints are not supported here".into()))
    }

    /// Forgets the innermost savepoint, its writes kept.
    fn release_savepoint(&mut self) {}

    /// Takes back every write after the innermost savepoint, which stays.
    fn rollback_to_savepoint(&mut self) -> Result<()> {
        Err(Error::Storage("savepoints are not supported here".into()))
    }
}

/// The keys starting with `prefix`, as scan bounds' upper end: the smallest
/// key greater than every key with that prefix (`None` if there is none —
/// the prefix is all `FF` bytes, so scan to the end).
pub fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < 0xFF {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

/// Runs `f` in a transaction and commits, retrying from the start on
/// retryable errors (up to 100 times), with [`Kv::back_off`] between
/// attempts.
pub fn transact<T>(
    kv: &dyn Kv,
    opts: TxnOptions,
    mut f: impl FnMut(&mut dyn KvTxn) -> Result<T>,
) -> Result<T> {
    let mut attempt: u32 = 0;
    loop {
        let mut txn = kv.begin(opts)?;
        let result = f(txn.as_mut()).and_then(|v| txn.commit().map(|_| v));
        match result {
            Err(e) if e.is_retryable() && attempt < 100 => {
                attempt += 1;
                kv.back_off(attempt);
            }
            other => return other,
        }
    }
}

/// Tuning for a [`Database`].
#[derive(Clone, Debug)]
pub struct Options {
    /// Page cache size in bytes (rounded down to 8 KiB pages; at least 16),
    /// allocated as pages are first cached.
    pub cache_bytes: usize,
    /// Checkpoint once the WAL holds this many bytes.
    pub checkpoint_wal_bytes: u64,
    /// WAL segment size in bytes.
    pub wal_segment_bytes: u64,
    /// Old versions kept, in commits, beyond what running transactions need.
    pub history: u64,
    /// Old versions kept for this long, so the snapshot of any time that
    /// far back stays readable ([`Kv::snapshot_at`]; each commit's time is
    /// recorded while it is set; PLAN.md §M14.14).  Zero: not by time.
    pub history_time: Duration,
    /// A transaction's writes kept in memory, in bytes; past it they spill
    /// into the store, so a transaction of any size runs in bounded memory.
    pub txn_memory_bytes: usize,
    /// How far [`Database::open`]'s syncs go: ordered writes (the default)
    /// or the drive's cache flushed too ([`SyncPolicy`], PLAN.md D17).
    /// [`Database::open_on`] takes its platform's.
    pub sync: SyncPolicy,
    /// Bulk writes into ranges a transaction declared fresh (a new index's
    /// keys) skip the WAL, made durable by a checkpoint at the commit
    /// (PLAN.md D16; the default).  Off, every write is logged.
    pub wal_minimal: bool,
    /// Replicas may follow the database (PLAN.md §M17.5): every write
    /// logged, the log held for them ([`nucleus_txn::EngineOptions::replication`]).
    pub replication: bool,
    /// The key the data file's pages (PLAN.md §M14.30 K2b) and the WAL's
    /// records (K2c) are sealed under: a new database is created
    /// encrypted, an existing one must have been made under it; its
    /// scratch files are sealed too, each under a key of its own (K2d).
    /// `None` (the default): in the clear.
    pub encryption_key: Option<PageCipher>,
    /// The key before `encryption_key`, while what it sealed is sealed
    /// again under it (PLAN.md §M14.30 K3f, [`Kv::rekey`]): a database
    /// whose files name it needs it, and one still under it is given
    /// `encryption_key` as it opens.  `None` (the default): none.
    pub previous_encryption_key: Option<PageCipher>,
    /// How a database below this build's level is upgraded as it opens
    /// (PLAN.md §M29 U2): backed up, then raised — by default — or held.
    pub upgrade: UpgradeOptions,
}

impl Options {
    /// The defaults for a database in memory ([`Database::open_in_memory`]):
    /// its WAL is memory too, so checkpoints come sooner and segments are
    /// smaller.  The page cache stays as large as a file's: a page it
    /// misses is copied from the memory files and decoded again (a 32 MiB
    /// cache made a million-row scan twice as slow).
    pub fn in_memory() -> Self {
        Self {
            checkpoint_wal_bytes: 16 << 20,
            wal_segment_bytes: 1 << 20,
            ..Self::default()
        }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            // 128 MiB, or 16 MiB in a 32-bit address space.
            cache_bytes: if cfg!(target_pointer_width = "64") {
                128 << 20
            } else {
                16 << 20
            },
            // 1 GiB (PostgreSQL's `max_wal_size`), or 64 MiB on 32-bit
            // targets: more WAL between checkpoints, fewer of them.
            checkpoint_wal_bytes: if cfg!(target_pointer_width = "64") {
                1 << 30
            } else {
                64 << 20
            },
            wal_segment_bytes: 16 << 20,
            history: 0,
            history_time: Duration::ZERO,
            txn_memory_bytes: 64 << 20,
            sync: SyncPolicy::default(),
            wal_minimal: true,
            replication: false,
            encryption_key: None,
            previous_encryption_key: None,
            upgrade: UpgradeOptions::default(),
        }
    }
}

/// The local, embedded implementation of [`Kv`]: one directory on disk.
/// Cloning gives another handle to the same database.
#[derive(Clone)]
pub struct Database {
    engine: nucleus_txn::Engine,
    platform: Arc<dyn Platform>,
    /// Where scratch files go (`<dir>/scratch`), and how many were made.
    scratch_dir: PathBuf,
    scratch_made: Arc<AtomicU64>,
    /// The key its pages and logs are sealed under (PLAN.md §M14.30
    /// K2b–K2c): its scratch files are sealed too (K2d), and the search
    /// for erased bytes opens what it reads (K2e).
    page_key: Option<PageCipher>,
    /// [`Kv::instance`]: one per open and branch (its clones share it).
    instance: u64,
    /// The instances of the branches' handles, by branch id: the same
    /// branch is the same instance, whoever opens it.  Dropped with the
    /// last handle, it lets go what layers above keep for each
    /// ([`on_close`]).
    instances: Arc<Instances>,
    /// Its metrics' collector, read while a handle is open (PLAN.md
    /// §M14.18).
    _metrics: Arc<(nucleus_platform::metrics::Collector, Listed)>,
}

static OPENED: AtomicU64 = AtomicU64::new(0);

/// A database's instances, its main one's and its branches'.
struct Instances(std::sync::Mutex<std::collections::BTreeMap<u32, u64>>);

impl Drop for Instances {
    fn drop(&mut self) {
        let closed: Vec<u64> = self
            .0
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .copied()
            .collect();
        let hooks = CLOSE_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for instance in closed {
            for forget in &hooks {
                forget(instance);
            }
        }
    }
}

static CLOSE_HOOKS: std::sync::Mutex<Vec<fn(u64)>> = std::sync::Mutex::new(Vec::new());

/// `forget` is called with each [`Kv::instance`] of a database when it
/// closes — its last handle (its clones', its branches') dropped: what a
/// layer above keeps in memory for one open database, by its instance (an
/// HNSW index's graph, a sequence's reservation), let go then, not kept
/// for the process's life.  Registered once however often this is called
/// with it; `forget` must not drop a database's handle itself.
pub fn on_close(forget: fn(u64)) {
    let mut hooks = CLOSE_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
    if !hooks.iter().any(|f| std::ptr::fn_addr_eq(*f, forget)) {
        hooks.push(forget);
    }
}

/// How large an open database's data file is ([`open_sizes`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    /// The database's instance ([`Kv::database_instance`]).
    pub instance: u64,
    /// The file's bytes, every branch's pages.
    pub data: u64,
    /// Those of its free pages.
    pub free: u64,
}

fn open_engines()
-> std::sync::MutexGuard<'static, std::collections::BTreeMap<u64, nucleus_txn::Engine>> {
    static OPEN: std::sync::Mutex<std::collections::BTreeMap<u64, nucleus_txn::Engine>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    OPEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// The sizes of the databases open in this process.
pub fn open_sizes() -> Vec<Size> {
    open_engines()
        .iter()
        .map(|(&instance, e)| {
            let pager = e.store().pool().pager();
            let page = nucleus_storage::PAGE_SIZE as u64;
            Size {
                instance,
                data: pager.page_count() * page,
                free: pager.free_count() * page,
            }
        })
        .collect()
}

/// A database's place in that list, while a handle of it is open.
struct Listed(u64);

impl Listed {
    fn new(instance: u64, engine: nucleus_txn::Engine) -> Self {
        open_engines().insert(instance, engine);
        Listed(instance)
    }
}

impl Drop for Listed {
    fn drop(&mut self) {
        // (Dropped with the lock let go: it may be the last handle.)
        let gone = open_engines().remove(&self.0);
        drop(gone);
    }
}

/// Adds the storage and transaction layers' instruments to the process's
/// metrics registry (PLAN.md §M14.18); opening a database does too.
pub fn register_metrics() {
    nucleus_txn::metrics::register();
}

/// The lower layers' instruments registered, and a collector of what
/// `engine`'s store already counts — read at each snapshot, not counted
/// twice (PLAN.md §M14.18).
fn collect_metrics(engine: nucleus_txn::Engine) -> nucleus_platform::metrics::Collector {
    nucleus_txn::metrics::register();
    nucleus_platform::metrics::global().collector(move |s| {
        let store = engine.store();
        let pool = store.pool();
        let st = pool.stats();
        s.counter(
            "nucleus_cache_hits_total",
            "Page reads the page cache answered.",
            &[],
            st.hits,
        );
        s.counter(
            "nucleus_cache_misses_total",
            "Page reads that went to the data file.",
            &[],
            st.misses,
        );
        s.counter(
            "nucleus_cache_evictions_total",
            "Cache frames reused for another page.",
            &[],
            st.evictions,
        );
        s.counter(
            "nucleus_cache_writebacks_total",
            "Dirty pages written back to the data file.",
            &[],
            st.writebacks,
        );
        s.gauge(
            "nucleus_cache_pages",
            "Pages the page cache can hold.",
            &[],
            pool.capacity() as f64,
        );
        s.gauge(
            "nucleus_cache_pages_used",
            "Cache frames holding a page.",
            &[],
            pool.frames_made() as f64,
        );
        let pager = pool.pager();
        let (pages, free) = (pager.page_count(), pager.free_count());
        s.gauge(
            "nucleus_data_file_bytes",
            "The data file's size (every branch's pages).",
            &[],
            (pages * nucleus_storage::PAGE_SIZE as u64) as f64,
        );
        s.gauge(
            "nucleus_data_file_free_bytes",
            "Free pages in the data file, reused before it grows.",
            &[],
            (free * nucleus_storage::PAGE_SIZE as u64) as f64,
        );
        s.gauge(
            "nucleus_wal_since_checkpoint_bytes",
            "The write-ahead log written since the last checkpoint (main branch).",
            &[],
            store.wal_since_checkpoint() as f64,
        );
        s.gauge(
            "nucleus_transactions_running",
            "Transactions running now.",
            &[],
            engine.running() as f64,
        );
        s.greatest(
            "nucleus_oldest_transaction_seconds",
            "How long the oldest running transaction has run (0 when none runs).",
            &[],
            engine.oldest_running().map_or(0.0, |d| d.as_secs_f64()),
        );
        s.gauge(
            "nucleus_branches",
            "The database's branches, main included.",
            &[],
            engine.branches().len() as f64,
        );
    })
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("engine", &self.engine)
            .finish_non_exhaustive()
    }
}

/// The store's options from `opts`.
fn store_options(opts: &Options) -> StoreOptions {
    StoreOptions {
        cache_pages: (opts.cache_bytes / nucleus_storage::PAGE_SIZE).max(16),
        wal_segment_size: opts.wal_segment_bytes,
        page_key: opts.encryption_key.clone(),
        previous_page_key: opts.previous_encryption_key.clone(),
        compaction_bytes_per_sec: 0,
        // One budget: the block cache takes what the page cache's frames
        // leave of it (at least a quarter).
        lsm_cache_bytes: opts.cache_bytes.max(1 << 20),
        redo_bytes: redo_bytes(),
        // (The engine's own.)
        redo_filter: None,
        upgrade: opts.upgrade.clone(),
    }
}

/// The memory recovery gathers replayed writes in (`StoreOptions::
/// redo_bytes`): an eighth of the machine's — nothing else runs while a
/// database recovers —, at least the store's default.
fn redo_bytes() -> usize {
    let least = nucleus_storage::store::REDO_BYTES;
    if cfg!(target_pointer_width = "32") {
        return least;
    }
    nucleus_platform::real::physical_memory()
        .and_then(|m| usize::try_from(m / 8).ok())
        .map_or(least, |b| b.max(least))
}

/// Whether the database in directory `dir` is encrypted — its data file's
/// header says, no key needed —, `None` when there is none there (PLAN.md
/// §M14.30 K2e).
pub fn is_encrypted(dir: impl AsRef<Path>) -> Result<Option<bool>> {
    let platform = RealPlatform::new().map_err(|e| Error::Storage(Box::new(e)))?;
    let data = dir.as_ref().join("data");
    nucleus_storage::pager::file_cipher(platform.fs(), &data)
        .map(|c| c.map(|c| c != nucleus_storage::cipher::CIPHER_NONE))
        .map_err(|e| Error::Storage(Box::new(e)))
}

/// Encrypts the database in directory `dir` — in the clear, not open
/// anywhere — under `key` (PLAN.md §M14.30 K2e;
/// [`Store::encrypt`](nucleus_storage::Store::encrypt)): recovered and
/// scrubbed in the clear, its pages sealed into a copy renamed over its
/// data file, its logs started again sealed.  A crash leaves it in the
/// clear or encrypted; run again, it finishes.  The pages sealed.
pub fn encrypt(dir: impl AsRef<Path>, opts: &Options, key: &PageCipher) -> Result<u64> {
    let platform: Arc<dyn Platform> =
        Arc::new(RealPlatform::with_sync(opts.sync).map_err(|e| Error::Storage(Box::new(e)))?);
    nucleus_storage::Store::encrypt(platform, dir.as_ref(), &store_options(opts), key)
        .map_err(|e| Error::Storage(Box::new(e)))
}

/// [`Database::raise_level`] of the database in `store`.
fn raise_level(store: &nucleus_storage::Store, level: u32) -> Result<()> {
    use nucleus_storage::compat;
    if store.versions().level >= level {
        return Ok(());
    }
    let failed = |e: nucleus_storage::Error| Error::Storage(Box::new(e));
    let pager = store.pool().pager();
    pager
        .set_meta(compat::META_LEVEL, u64::from(level))
        .map_err(failed)?;
    pager
        .set_meta(compat::META_RAISED_BY, compat::this_release())
        .map_err(failed)?;
    store.checkpoint().map_err(failed)
}

impl Database {
    /// The database's level and the releases that raised it and last
    /// opened it (PLAN.md §M29): the formats it may be written in.
    pub fn versions(&self) -> nucleus_storage::compat::Versions {
        self.engine.store().versions()
    }

    /// Raises the database's level to `level`, durably, if it is below it:
    /// what is written from then on an older release does not read.
    pub fn raise_level(&self, level: u32) -> Result<()> {
        raise_level(self.engine.store(), level)
    }

    /// Whether `key` is the one the database's files are sealed under now
    /// — the newest it was given ([`Kv::rekey`]) —, `None` that they are in
    /// the clear.
    pub fn is_key(&self, key: Option<&PageCipher>) -> bool {
        self.engine.store().pool().pager().is_key(key)
    }

    /// The page cache: its pages in memory, and those asked for and read
    /// from the file since it was opened.
    pub fn cache_use(&self) -> nucleus_storage::buffer::Use {
        let pool = self.engine.store().pool();
        let s = pool.stats();
        nucleus_storage::buffer::Use {
            pages: pool.frames_made(),
            asked: s.hits + s.misses,
            missed: s.misses,
        }
    }

    /// Lets the page cache hold `pages` pages at most, giving back the
    /// memory past them: a server's databases share one memory (PLAN.md
    /// §M30 A11).
    pub fn limit_cache(&self, pages: usize) -> Result<()> {
        let pool = self.engine.store().pool();
        pool.set_limit(pages);
        if pool.frames_made() > pages {
            pool.trim().map_err(|e| Error::Storage(Box::new(e)))?;
        }
        Ok(())
    }

    /// Opens (or creates) the database in directory `path`.
    pub fn open(path: impl AsRef<Path>, opts: Options) -> Result<Self> {
        let platform =
            RealPlatform::with_sync(opts.sync).map_err(|e| Error::Storage(Box::new(e)))?;
        Self::open_on(Arc::new(platform), path.as_ref(), opts)
    }

    /// A new database in memory, gone with its last handle — the
    /// embedded editions' and the CLI's `:memory:` (`opts` usually
    /// [`Options::in_memory`]).
    pub fn open_in_memory(opts: Options) -> Result<Self> {
        let platform = nucleus_platform::memory::MemoryPlatform::new()
            .map_err(|e| Error::Storage(Box::new(e)))?;
        Self::open_on(Arc::new(platform), Path::new("/db"), opts)
    }

    /// Opens (or creates) the database in `path` on `platform` (the
    /// simulation, in tests).
    pub fn open_on(platform: Arc<dyn Platform>, path: &Path, opts: Options) -> Result<Self> {
        let page_key = opts.encryption_key.clone();
        let engine = nucleus_txn::Engine::open(
            platform.clone(),
            path,
            nucleus_txn::EngineOptions {
                store: store_options(&opts),
                checkpoint_wal_bytes: opts.checkpoint_wal_bytes,
                history: opts.history,
                history_time: u64::try_from(opts.history_time.as_micros()).unwrap_or(u64::MAX),
                txn_memory: opts.txn_memory_bytes,
                wal_minimal: opts.wal_minimal,
                replication: opts.replication,
            },
        )?;
        // Scratch files a crash left behind.
        let scratch_dir = path.join("scratch");
        let fs = platform.fs();
        if fs
            .exists(&scratch_dir)
            .map_err(|e| Error::Storage(Box::new(e)))?
        {
            for name in fs
                .list_dir(&scratch_dir)
                .map_err(|e| Error::Storage(Box::new(e)))?
            {
                let _ = fs.remove_file(&scratch_dir.join(name));
            }
        }
        let instance = OPENED.fetch_add(1, Ordering::Relaxed) + 1;
        let listed = Listed::new(instance, engine.clone());
        let metrics = Arc::new((collect_metrics(engine.clone()), listed));
        Ok(Self {
            engine,
            platform,
            scratch_dir,
            scratch_made: Arc::new(AtomicU64::new(0)),
            page_key,
            instance,
            instances: Arc::new(Instances(std::sync::Mutex::new(
                [(nucleus_storage::MAIN, instance)].into(),
            ))),
            _metrics: metrics,
        })
    }

    /// Branch `name`'s database (the main one's name, `main`, this one's
    /// main branch), sharing this one's files: a replica follows each
    /// branch of its primary's into it (PLAN.md §M17.5).
    pub fn branch_database(&self, name: &str) -> Result<Self> {
        Ok(self.on_branch(self.engine.branch(name)?))
    }

    /// Makes branch `name` of this one empty, its clock at `clock`
    /// ([`nucleus_txn::Engine::create_empty_branch`]): what a replica
    /// seeds a branch of its primary's into.
    pub fn create_empty_branch(&self, name: &str, clock: Timestamp) -> Result<Self> {
        Ok(self.on_branch(self.engine.create_empty_branch(name, clock)?))
    }

    /// `ReadOnly` on a replica.
    fn writable(&self) -> Result<()> {
        if self.engine.is_replica() {
            return Err(Error::ReadOnly);
        }
        Ok(())
    }

    /// A handle to `engine`'s branch, sharing this one's files.
    fn on_branch(&self, engine: nucleus_txn::Engine) -> Self {
        let id = engine.branch_info().id;
        let instance = *self
            .instances
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id)
            .or_insert_with(|| OPENED.fetch_add(1, Ordering::Relaxed) + 1);
        Self {
            engine,
            instance,
            ..self.clone()
        }
    }

    /// How many scratch files this handle (and its clones) made — for
    /// tests that work spilled out of memory.
    pub fn scratch_files_made(&self) -> u64 {
        self.scratch_made.load(Ordering::Relaxed)
    }

    /// Writes everything to the data file and trims the WAL.
    pub fn checkpoint(&self) -> Result<()> {
        Ok(self.engine.checkpoint()?)
    }

    /// Returns once every commit so far is durable — those committed
    /// unsynced ([`KvTxn::commit_unsynced`]) too: one sync for all.
    pub fn sync_log(&self) -> Result<()> {
        Ok(self.engine.sync_log()?)
    }

    /// Removes versions no snapshot can see; returns how many.
    pub fn vacuum(&self) -> Result<u64> {
        Ok(self.engine.vacuum()?)
    }

    /// The data file's pages and how many of them are free — its
    /// branches' together (they share the file).  A checkpoint settles
    /// the count: pages freed since become free at the next.
    pub fn pages(&self) -> (u64, u64) {
        let pager = self.engine.store().pool().pager();
        (pager.page_count(), pager.free_count())
    }

    /// The transaction engine under it: what replication reads the log
    /// of and applies commits through (PLAN.md §M17.5).
    pub fn engine(&self) -> &nucleus_txn::Engine {
        &self.engine
    }

    /// How many batches of the WAL opening the database replayed (0: it
    /// was closed with a checkpoint — or nothing was written since one).
    pub fn replayed(&self) -> u64 {
        self.engine.store().recovery().replayed
    }

    /// The newest committed snapshot.
    pub fn latest(&self) -> Timestamp {
        self.engine.visible()
    }

    /// Checkpoints and closes this handle.
    pub fn close(self) -> Result<()> {
        self.checkpoint()
    }
}

impl Kv for Database {
    fn is_replica(&self) -> bool {
        self.engine.is_replica()
    }

    fn branch_name(&self) -> String {
        self.engine.branch_info().name.clone()
    }

    fn branches(&self) -> Result<Vec<Branch>> {
        let all = self.engine.branches();
        let name = |id: u32| all.iter().find(|b| b.id == id).map(|b| b.name.clone());
        Ok(all
            .iter()
            .map(|b| Branch {
                name: b.name.clone(),
                parent: b.parent.and_then(name),
            })
            .collect())
    }

    fn branch(&self, name: &str) -> Result<Arc<dyn Kv>> {
        Ok(Arc::new(self.on_branch(self.engine.branch(name)?)))
    }

    // A replica's branches are its primary's (PLAN.md §M17.5): made,
    // dropped and reset there.
    fn create_branch(&self, name: &str) -> Result<Arc<dyn Kv>> {
        self.writable()?;
        Ok(Arc::new(self.on_branch(self.engine.create_branch(name)?)))
    }

    fn create_branch_at(&self, name: &str, at: Timestamp) -> Result<Arc<dyn Kv>> {
        self.writable()?;
        Ok(Arc::new(
            self.on_branch(self.engine.create_branch_at(name, at)?),
        ))
    }

    fn drop_branch(&self, name: &str) -> Result<()> {
        self.writable()?;
        Ok(self.engine.drop_branch(name)?)
    }

    fn reset_branch(&self, name: &str) -> Result<Arc<dyn Kv>> {
        self.writable()?;
        Ok(Arc::new(self.on_branch(self.engine.reset_branch(name)?)))
    }

    fn changed_since(&self, base: &str) -> Result<Option<Vec<KeyRange>>> {
        let base = self.engine.branch(base)?;
        Ok(self.engine.changed_since(&base)?)
    }

    fn begin(&self, opts: TxnOptions) -> Result<Box<dyn KvTxn>> {
        let txn = self.engine.begin_with(nucleus_txn::TxnOptions {
            isolation: opts.isolation,
            read_only: opts.read_only,
            at: opts.at,
        })?;
        Ok(Box::new(LocalTxn(txn, self.instance)))
    }

    fn begin_local(&self) -> Result<Box<dyn KvTxn>> {
        Ok(Box::new(LocalTxn(self.engine.begin_local(), self.instance)))
    }

    fn instance(&self) -> u64 {
        self.instance
    }

    fn database_instance(&self) -> u64 {
        self.instances
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&nucleus_storage::MAIN)
            .copied()
            .unwrap_or(self.instance)
    }

    fn wall_clock(&self) -> SystemTime {
        self.platform.clock().wall()
    }

    fn elapsed(&self) -> Duration {
        self.platform.clock().now()
    }

    fn sleep(&self, d: Duration) {
        self.platform.clock().sleep(d);
    }

    fn random_bytes(&self, buf: &mut [u8]) {
        self.platform.rng().fill_unpredictable(buf);
    }

    fn in_doubt(&self) -> Vec<[u8; 16]> {
        self.engine.in_doubt()
    }

    fn decide(&self, id: [u8; 16], committed: bool, fill: Fill) -> Result<()> {
        self.engine.decide(id, committed, fill)?;
        Ok(())
    }

    fn sync_commits(&self) -> Result<()> {
        self.sync_log()
    }

    fn files(&self) -> Option<&dyn nucleus_platform::FileSystem> {
        Some(self.platform.fs())
    }

    fn parallelism(&self) -> usize {
        self.platform.parallelism()
    }

    fn vacuum(&self) -> Result<u64> {
        Database::vacuum(self)
    }

    fn checkpoint(&self) -> Result<()> {
        Ok(self.engine.empty_log()?)
    }

    fn vacuum_range(&self, start: &[u8], end: &[u8]) -> Result<u64> {
        Ok(self.engine.vacuum_range(start, end)?)
    }

    fn snapshot_at(&self, time: SystemTime) -> Result<Timestamp> {
        Ok(self.engine.snapshot_at(time)?)
    }

    fn commit_time(&self, ts: Timestamp) -> Result<Option<SystemTime>> {
        Ok(self
            .engine
            .commit_time(ts)?
            .map(|us| SystemTime::UNIX_EPOCH + Duration::from_micros(us)))
    }

    fn reach(&self) -> Result<Option<(Timestamp, SystemTime)>> {
        Ok(self
            .engine
            .reach()?
            .map(|(ts, us)| (ts, SystemTime::UNIX_EPOCH + Duration::from_micros(us))))
    }

    fn history_time(&self) -> Duration {
        Duration::from_micros(self.engine.history_time())
    }

    fn keeps_history(&self) -> bool {
        self.engine.keeps_history()
    }

    fn newest(&self) -> Option<Timestamp> {
        Some(self.engine.visible())
    }

    fn vacuum_background(&self, go_on: &mut dyn FnMut() -> bool) -> Result<u64> {
        Ok(self
            .engine
            .vacuum_paced(nucleus_txn::BACKGROUND_CHUNK, go_on)?)
    }

    fn activity(&self) -> u64 {
        self.engine.activity()
    }

    fn running(&self) -> usize {
        self.engine.running()
    }

    fn vacuum_wanted(&self) -> bool {
        self.engine.intents_pending()
    }

    fn garbage_due(&self) -> bool {
        self.engine.garbage_due()
    }

    fn vacuum_garbage(&self, go_on: &mut dyn FnMut() -> bool) -> Result<u64> {
        Ok(self.engine.vacuum_garbage(go_on)?)
    }

    fn encrypted(&self) -> bool {
        !self.is_key(None)
    }

    fn rekey(&self, key: PageCipher) -> Result<()> {
        Ok(self
            .engine
            .store()
            .rekey(key)
            .map_err(nucleus_txn::Error::from)?)
    }

    fn rekey_state(&self) -> Rekey {
        self.engine.store().rekey_state()
    }

    fn reseal_background(&self, go_on: &mut dyn FnMut() -> bool) -> Result<Rekey> {
        Ok(self
            .engine
            .store()
            .reseal(RESEAL_BATCH, go_on)
            .map_err(nucleus_txn::Error::from)?)
    }

    fn mirror(&self, pairs: &[(Vec<u8>, Vec<u8>)]) -> Result<Box<dyn std::any::Any + Send + Sync>> {
        Ok(Box::new(self.engine.mirror(pairs.to_vec())?))
    }

    fn watch(&self, start: &[u8], end: &[u8]) {
        self.engine.watch(start, end);
    }

    fn wait_appended(&self, head: &[u8], after: u64, timeout: Duration) -> Result<u64> {
        Ok(self.engine.wait_appended(head, after, timeout)?)
    }

    fn watch_writes(&self, ranges: Vec<(Vec<u8>, Vec<u8>)>) -> Option<WriteWatch> {
        Some(self.engine.watch_writes(ranges))
    }

    fn watch_writes_keyed(
        &self,
        ranges: Vec<(Vec<u8>, Vec<u8>)>,
        keys: (Vec<u8>, Vec<u8>),
        ignored: (Vec<u8>, Vec<u8>),
    ) -> Option<WriteWatch> {
        Some(self.engine.watch_writes_keyed(ranges, keys, ignored))
    }

    fn write_watches(&self) -> usize {
        self.engine.write_watches()
    }

    fn scrub(&self, ranges: &[(Vec<u8>, Vec<u8>)], wait: Duration) -> Result<Option<Scrub>> {
        // Intents made versions, so none of the keys is left whole.
        if self.engine.intents_pending() {
            self.engine.vacuum()?;
        }
        let target = self.engine.visible();
        let clock = self.platform.clock();
        let started = clock.now();
        while self.engine.oldest_snapshot() < target {
            if clock.now().saturating_sub(started) >= wait {
                return Ok(Some(Scrub::default()));
            }
            clock.sleep(Duration::from_millis(2));
        }
        let mut versions = 0;
        for (start, end) in ranges {
            versions += self.engine.purge_range(start, end)?;
        }
        // The keys gone may be separators still (issue #25).
        self.engine.renew_separators(ranges)?;
        let done = self
            .engine
            .store()
            .scrub()
            .map_err(|e| Error::Storage(Box::new(e)))?;
        Ok(Some(Scrub {
            complete: true,
            versions,
            pages: done.pages,
            wal_bytes: done.wal_bytes,
        }))
    }

    fn find_bytes(&self, needles: &[Vec<u8>]) -> Result<Option<u64>> {
        // The data file's key as it is now — its generation, and the
        // previous key while pages are sealed again (PLAN.md §M14.30 K3f).
        let key = self.engine.store().pool().pager().cipher();
        let found = self
            .engine
            .store()
            .find_bytes(needles, key.as_deref().or(self.page_key.as_ref()))
            .map_err(|e| Error::Storage(Box::new(e)))?;
        Ok(Some(found.len() as u64))
    }

    fn sealed(&self) -> bool {
        self.page_key.is_some()
    }

    fn scratch(&self) -> Result<Box<dyn Scratch>> {
        let fs = self.platform.fs();
        fs.create_dir_all(&self.scratch_dir)
            .map_err(|e| Error::Storage(Box::new(e)))?;
        let n = self.scratch_made.fetch_add(1, Ordering::Relaxed);
        let mut id = [0u8; 8];
        self.platform.rng().fill_bytes(&mut id);
        let path = self
            .scratch_dir
            .join(format!("{n}-{:016x}", u64::from_le_bytes(id)));
        let file = fs
            .open(&path, nucleus_platform::OpenMode::CreateNew)
            .map_err(|e| Error::Storage(Box::new(e)))?;
        let file = Box::new(FileScratch {
            file,
            path,
            platform: Arc::clone(&self.platform),
        });
        if self.page_key.is_none() {
            return Ok(file);
        }
        let mut key = [0u8; 32];
        self.platform.rng().fill_unpredictable(&mut key);
        let sealed = sealed_scratch::SealedScratch::new(file, key);
        key.fill(0);
        std::hint::black_box(&key);
        Ok(Box::new(sealed))
    }

    /// The commits already past their conflict check made visible first
    /// ([`nucleus_txn::Engine::settle`]: the retry sees the one it lost
    /// to); then from 2 µs, doubling up to about 1 ms, plus up to as much
    /// again at random.
    fn back_off(&self, attempt: u32) {
        // (A failure here is the next attempt's to report.)
        let _ = self.engine.settle();
        let base = 1u64 << attempt.clamp(1, 10);
        let jitter = self.platform.rng().below(base);
        self.platform
            .clock()
            .sleep(Duration::from_micros(base + jitter));
    }
}

struct LocalTxn(nucleus_txn::Transaction, u64);

/// The fewest leaves a part of a split range has: about 64 × 4 KiB, a few
/// thousand small rows — less is not worth a thread.
const SPLIT_MIN_LEAVES: usize = 64;

/// [`SPLIT_MIN_LEAVES`] of a scan whose rows each cost a lookup: two
/// leaves' rows — a few hundred lookups — are well worth a thread.
const SPLIT_FINE_MIN_LEAVES: usize = 2;

impl KvRead for LocalTxn {
    fn read_ts(&self) -> Timestamp {
        self.0.read_ts()
    }

    fn reads_snapshot(&self) -> bool {
        self.0.reads_snapshot()
    }

    fn first(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        Ok(self.0.first_shared(start, end)?)
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.0.get(key)?)
    }

    fn get_many(&self, keys: &[&[u8]], out: &mut Vec<Option<Vec<u8>>>) -> Result<()> {
        Ok(self.0.get_many(keys, out)?)
    }

    fn scan_few(
        &self,
        start: &[u8],
        end: &[u8],
        max: usize,
        out: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<bool> {
        Ok(self.0.scan_few(start, end, max, out)?)
    }

    fn scan<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        KvTxn::scan(self, start, end)
    }

    fn get_validated(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.0.get_validated(key)?)
    }

    fn scan_validated<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        KvTxn::scan_validated(self, start, end)
    }

    fn scan_chunks<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>> {
        KvTxn::scan_chunks(self, start, end)
    }

    fn scan_chunks_validated<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>> {
        KvTxn::scan_chunks_validated(self, start, end)
    }
}

struct LocalPrepared(nucleus_txn::Prepared);

impl Prepared for LocalPrepared {
    fn commit(self: Box<Self>) -> Result<Timestamp> {
        Ok(self.0.commit(true)?)
    }

    fn leave(self: Box<Self>) {
        self.0.leave();
    }
}

impl KvTxn for LocalTxn {
    fn read_ts(&self) -> Timestamp {
        self.0.read_ts()
    }

    fn wrote_nothing(&self) -> bool {
        self.0.wrote_nothing()
    }

    fn sync(&self) -> Option<&(dyn KvTxn + Sync)> {
        Some(self)
    }

    fn validate_range(&self, start: &[u8], end: &[u8]) -> Result<()> {
        self.0.validate_range(start, end);
        Ok(())
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.0.get(key)?)
    }

    fn get_many(&self, keys: &[&[u8]], out: &mut Vec<Option<Vec<u8>>>) -> Result<()> {
        Ok(self.0.get_many(keys, out)?)
    }

    fn scan_few(
        &self,
        start: &[u8],
        end: &[u8],
        max: usize,
        out: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<bool> {
        Ok(self.0.scan_few(start, end, max, out)?)
    }

    fn scan<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let scan = self.0.scan(start, end)?;
        Ok(Box::new(scan.map(|r| r.map_err(Error::from))))
    }

    fn scan_rev<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Option<KvIter<'a>>> {
        // Each next entry the last below the one before
        // (`Transaction::last_before`); should it stop being able to tell
        // part way, the rest read forward and reversed.
        let Some(first) = self.0.last_before(start, end)? else {
            return Ok(None);
        };
        let start: Bound<Vec<u8>> = start.map(<[u8]>::to_vec);
        let mut pending = Some(first);
        let mut below: Option<Vec<u8>> = None;
        let mut tail: Option<std::vec::IntoIter<(Vec<u8>, Vec<u8>)>> = None;
        let mut done = false;
        Ok(Some(Box::new(std::iter::from_fn(move || {
            if let Some(t) = &mut tail {
                return t.next().map(Ok);
            }
            if done {
                return None;
            }
            let start = start.as_ref().map(Vec::as_slice);
            let got = match pending.take() {
                Some(got) => got,
                None => {
                    let end = Bound::Excluded(below.as_deref().expect("a key before"));
                    match self.0.last_before(start, end) {
                        Ok(Some(got)) => got,
                        Ok(None) => {
                            let rest: std::result::Result<Vec<_>, _> = match self.0.scan(start, end)
                            {
                                Ok(s) => s.collect(),
                                Err(e) => {
                                    done = true;
                                    return Some(Err(e.into()));
                                }
                            };
                            match rest {
                                Ok(mut rest) => {
                                    rest.reverse();
                                    let mut it = rest.into_iter();
                                    let next = it.next();
                                    tail = Some(it);
                                    return next.map(Ok);
                                }
                                Err(e) => {
                                    done = true;
                                    return Some(Err(e.into()));
                                }
                            }
                        }
                        Err(e) => {
                            done = true;
                            return Some(Err(e.into()));
                        }
                    }
                }
            };
            match got {
                None => {
                    done = true;
                    None
                }
                Some((k, v)) => {
                    below = Some(k.clone());
                    Some(Ok((k, v)))
                }
            }
        }))))
    }

    fn first(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        Ok(self.0.first(start, end)?)
    }

    fn get_validated(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.0.get_validated(key)?)
    }

    fn premise(&self, key: &[u8]) -> Result<bool> {
        Ok(self.0.premise(key))
    }

    fn tells_changes(&self) -> bool {
        true
    }

    fn scan_validated<'a>(&'a self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let scan = self.0.scan_validated(start, end)?;
        Ok(Box::new(scan.map(|r| r.map_err(Error::from))))
    }

    fn scan_chunks<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>> {
        Ok(Box::new(ScanChunks(
            self.0.scan(start, end)?,
            Growing::new(),
        )))
    }

    fn scan_chunks_validated<'a>(
        &'a self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Box<dyn KvChunks + 'a>> {
        Ok(Box::new(ScanChunks(
            self.0.scan_validated(start, end)?,
            Growing::new(),
        )))
    }

    fn shared(&self) -> Option<&dyn KvRead> {
        Some(self)
    }

    fn instance(&self) -> u64 {
        self.1
    }

    fn sql_objects(&self) -> Result<()> {
        raise_level(self.0.store(), nucleus_storage::compat::SQL_OBJECTS.level)
    }

    fn split_points(&self, start: &[u8], end: Option<&[u8]>, parts: usize) -> Result<Vec<Vec<u8>>> {
        Ok(self.0.split_points(start, end, parts, SPLIT_MIN_LEAVES)?)
    }

    fn approx_bytes(&self, start: &[u8], end: Option<&[u8]>) -> Result<Option<u64>> {
        Ok(self.0.approx_bytes(start, end)?)
    }

    fn split_points_fine(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        parts: usize,
    ) -> Result<Vec<Vec<u8>>> {
        Ok(self
            .0
            .split_points(start, end, parts, SPLIT_FINE_MIN_LEAVES)?)
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        Ok(self.0.put(key, value)?)
    }

    fn append(&mut self, head: &[u8], entries: &[u8], value: &[u8], fill: Fill) -> Result<()> {
        Ok(self.0.append(head, entries, value, fill)?)
    }

    fn wait_appended(&self, head: &[u8], after: u64, timeout: Duration) -> Result<u64> {
        Ok(self.0.wait_appended(head, after, timeout)?)
    }

    fn wait_commit(&self, ts: u64, timeout: Duration) -> Result<bool> {
        Ok(self
            .0
            .wait_visible(nucleus_txn::Timestamp::from(ts), timeout))
    }

    fn delete(&mut self, key: &[u8]) -> Result<()> {
        Ok(self.0.delete(key)?)
    }

    fn fresh(&mut self, start: &[u8], end: &[u8]) {
        self.0.fresh(start, end);
    }

    fn emptied(&mut self, start: &[u8], end: Option<&[u8]>) {
        self.0.emptied(start, end);
    }

    fn engine_of(&self, start: &[u8], end: &[u8]) -> Result<Option<String>> {
        Ok(self.0.engine_of(start, end)?.map(|k| {
            match k {
                nucleus_txn::EngineKind::Lsm => "lsm",
                nucleus_txn::EngineKind::Map => "map",
            }
            .to_string()
        }))
    }

    fn add_engine(&mut self, start: &[u8], end: &[u8], kind: &str) -> Result<bool> {
        let kind = match kind {
            "lsm" => nucleus_txn::EngineKind::Lsm,
            other => {
                return Err(Error::Storage(format!("no engine \"{other}\"").into()));
            }
        };
        Ok(self.0.add_engine(start, end, kind)?)
    }

    fn watched_as_at(&self, at: Timestamp) -> bool {
        self.0.watched_as_at(at)
    }

    fn reads_snapshot(&self) -> bool {
        self.0.reads_snapshot()
    }

    fn put_new(&mut self, key: &[u8], value: &[u8]) -> Result<bool> {
        Ok(self.0.put_new(key, value)?)
    }

    fn replace(&mut self, next: Box<dyn KvTxn>) -> Result<Box<dyn KvTxn>> {
        let next = next
            .into_any()
            .and_then(|t| t.downcast::<LocalTxn>().ok())
            .ok_or_else(|| Error::Storage("a transaction of another store".into()))?;
        Ok(Box::new(std::mem::replace(self, *next)))
    }

    fn into_any(self: Box<Self>) -> Option<Box<dyn std::any::Any>> {
        Some(self)
    }

    fn prepare(self: Box<Self>, id: [u8; 16]) -> Result<Box<dyn Prepared>> {
        Ok(Box::new(LocalPrepared(self.0.prepare(id)?)))
    }

    fn commit(self: Box<Self>) -> Result<Timestamp> {
        Ok(self.0.commit()?)
    }

    fn commit_unsynced(self: Box<Self>) -> Result<Timestamp> {
        Ok(self.0.commit_lazy()?)
    }

    fn rollback(self: Box<Self>) {
        self.0.rollback();
    }

    fn savepoint(&mut self) -> Result<()> {
        Ok(self.0.savepoint()?)
    }

    fn release_savepoint(&mut self) {
        self.0.release_savepoint();
    }

    fn rollback_to_savepoint(&mut self) -> Result<()> {
        Ok(self.0.rollback_to_savepoint()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_ends() {
        assert_eq!(prefix_end(b"ab"), Some(b"ac".to_vec()));
        assert_eq!(prefix_end(b"a\xff"), Some(b"b".to_vec()));
        assert_eq!(prefix_end(b"\xff\xff"), None);
        assert_eq!(prefix_end(b""), None);
    }
}
