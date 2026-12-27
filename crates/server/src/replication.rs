// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Replication (PLAN.md §M17.5 R2, D25): read replicas over the nucleus
//! protocol.
//!
//! - **A primary** ([`Primary`]) serves replicas the commits its log holds,
//!   decoded (`nucleus_txn::decode`): a connection logged in as a
//!   superuser asks with `L` (`nucleus_wire::replication`), naming its
//!   **slot**.  A new replica is seeded — the snapshot of a commit, then
//!   the commits after it — and one that stopped starts again from where
//!   it was.  The slots, each with where its replica reads again from,
//!   are kept in `replication-slots` beside the database, so the log is
//!   held for them through restarts.
//! - **A replica** ([`Replica`]) is a database whose transactions only
//!   read (`Engine::set_replica`); its applier writes each commit of the
//!   primary at the primary's timestamp, with where it is in the
//!   primary's log (`00 25 00`) in the same commit — so a replica that
//!   stops, or crashes, starts again exactly after its last commit.
//! - **Failover** (R4): [`Replica::promote`] makes a replica the primary
//!   of a new **epoch**, kept in the database (`00 25 01`: each epoch and
//!   the last commit before it, its fork) and so replicated with it.  A
//!   replica names its epoch when it asks to follow: a primary of an
//!   older one steps down (it was replaced) and serves it nothing; one
//!   whose last commit is past the fork of the epoch after its own is
//!   told to be seeded again.  A replica keeps its own log for the other
//!   replicas of its primary (their slots come with each heartbeat), so
//!   that promoted it serves them from where they are (R4b; PostgreSQL's
//!   failover slots).

use std::collections::BTreeMap;
use std::io::{self, BufReader, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nucleus_kv::Database;
use nucleus_txn::decode::Read as Decoded;
use nucleus_txn::{RESTORED_SLOT, Timestamp, TxnOptions};
use nucleus_wire::replication::{self as wire, Message, Start};
use nucleus_wire::{frame, kind, put, read_frame};

/// The primary's slots, beside its database.
pub const SLOTS_FILE: &str = "replication-slots";

/// Where a replica is in its primary's log, kept in each commit it applies
/// (`00 25 00`): version 1, the restart LSN, the commit's timestamp (`u64`
/// little-endian each), the slot's name.
pub const POSITION_KEY: &[u8] = &[0x00, 0x25, 0x00];

/// The database's epochs (`00 25 01`): version 1, then for each epoch
/// after the first (0) its number and the last commit before it — where
/// its history forks from the epoch before (`u64` little-endian each).
/// Written by a promotion ([`Replica::promote`]), in the database, so
/// replicas have it.
pub const EPOCHS_KEY: &[u8] = &[0x00, 0x25, 0x01];

fn epochs_value(epochs: &[(u64, u64)]) -> Vec<u8> {
    let mut v = vec![1];
    for (e, fork) in epochs {
        v.extend_from_slice(&e.to_le_bytes());
        v.extend_from_slice(&fork.to_le_bytes());
    }
    v
}

fn read_epochs(v: &[u8]) -> Result<Vec<(u64, u64)>, String> {
    if v.first() != Some(&1) || !(v.len() - 1).is_multiple_of(16) {
        return Err("the database's epochs are unreadable".into());
    }
    Ok(v[1..]
        .chunks(16)
        .map(|c| {
            (
                u64::from_le_bytes(c[..8].try_into().unwrap_or_default()),
                u64::from_le_bytes(c[8..].try_into().unwrap_or_default()),
            )
        })
        .collect())
}

/// The epochs `txn` sees (none: the first, 0).
fn epochs_in(txn: &nucleus_txn::Transaction) -> Result<Vec<(u64, u64)>, String> {
    match txn.get(EPOCHS_KEY).map_err(|e| e.to_string())? {
        None => Ok(Vec::new()),
        Some(v) => read_epochs(&v),
    }
}

/// The database's identity (`00 25 02`): 8 random bytes, made when a
/// primary first serves replicas, copied to its replicas by their seed.
/// A replica of another database is refused (PostgreSQL's system
/// identifier).
pub const SYSTEM_KEY: &[u8] = &[0x00, 0x25, 0x02];

/// On a replica's branch, the id of the primary's branch it follows
/// (`u32`, little-endian): written with its seed, so a branch dropped and
/// made again there under its name is told apart (§M17.5).
pub const BRANCH_OF_KEY: &[u8] = &[0x00, 0x25, 0x03];

/// The primary's branch `db` follows, as its seed recorded it.
fn branch_of(db: &Database) -> Result<Option<u32>, String> {
    let t = db
        .engine()
        .begin_with(TxnOptions {
            read_only: true,
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
    Ok(t.get(BRANCH_OF_KEY)
        .map_err(|e| e.to_string())?
        .and_then(|v| Some(u32::from_le_bytes(v.as_slice().try_into().ok()?))))
}

/// A branch's replica, following on a stream of its own.
struct Follower {
    replica: Arc<Replica>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// The database's identity (0: none yet).
pub fn system_id(db: &Database) -> Result<u64, String> {
    let t = db
        .engine()
        .begin_with(TxnOptions {
            read_only: true,
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
    match t.get(SYSTEM_KEY).map_err(|e| e.to_string())? {
        None => Ok(0),
        Some(v) => v
            .as_slice()
            .try_into()
            .map(u64::from_le_bytes)
            .map_err(|_| "the database's identity is unreadable".to_string()),
    }
}

/// Makes the database's identity if it has none.
fn ensure_system_id(db: &Database) -> Result<u64, String> {
    let id = system_id(db)?;
    if id != 0 {
        return Ok(id);
    }
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(micros(SystemTime::now()).into());
    h.write_u32(std::process::id());
    let id = h.finish().max(1);
    let mut t = db.engine().begin();
    t.put(SYSTEM_KEY, &id.to_le_bytes())
        .map_err(|e| e.to_string())?;
    t.commit().map_err(|e| e.to_string())?;
    Ok(id)
}

/// The newest of `epochs`.
fn epoch_of(epochs: &[(u64, u64)]) -> u64 {
    epochs.last().map_or(0, |e| e.0)
}

/// The database's epochs, as its last commit has them.
pub fn epochs(db: &Database) -> Result<Vec<(u64, u64)>, String> {
    let t = db
        .engine()
        .begin_with(TxnOptions {
            read_only: true,
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
    epochs_in(&t)
}

/// Where the history of a replica of epoch `theirs` forks from `ours`:
/// the last commit before the first epoch after `theirs` (none: the same
/// history).
fn fork_after(ours: &[(u64, u64)], theirs: u64) -> Option<u64> {
    ours.iter()
        .find(|(e, _)| *e > theirs)
        .map(|(_, fork)| *fork)
}

/// A commit's writes go in parts of about this many bytes.
const PART_BYTES: usize = 4 << 20;
/// The intents a stream's decoder holds in memory by default.
const DECODE_MEMORY: usize = 64 << 20;

/// A database's scratch space as a decoder's spill space.
struct Space(Box<dyn nucleus_kv::Scratch>);

impl nucleus_txn::decode::SpillSpace for Space {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.0.write_at(offset, data).map_err(io::Error::other)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_at(offset, buf).map_err(io::Error::other)
    }
}
/// A seed's keys go in messages of about this many bytes.
const SEED_BYTES: usize = 1 << 20;
/// With no commit to send for this long, the primary says it is there.
const HEARTBEAT: Duration = Duration::from_secs(1);
/// Heartbeats sent after batches of commits and not answered yet, at most.
const WINDOW: usize = 4;
/// The slots' file is rewritten at most this often for acknowledgements
/// (at once when a slot is made or dropped).
const SAVE_EVERY: Duration = Duration::from_secs(1);

/// How long a peer of a replica's stream may be silent, by default
/// (PostgreSQL's `wal_sender_timeout` and `wal_receiver_timeout`).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// How often the slots' cap is looked at.
const CAP_EVERY: Duration = Duration::from_secs(1);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn micros(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

/// A slot's name: letters, digits and `_`, at most 63.
pub fn valid_slot(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// An `E` frame.
fn error_frame(code: &str, message: &str, hint: &str) -> Vec<u8> {
    let mut body = Vec::new();
    put::str(&mut body, code);
    put::str(&mut body, message);
    put::str(&mut body, hint);
    frame(b'E', &body)
}

/// A replica's slot on its primary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    /// Its name.
    pub name: String,
    /// The engine's id for its hold.
    pub id: u64,
    /// Where its replica reads the log again from.
    pub restart: u64,
    /// The last commit its replica applied (said so).
    pub applied: u64,
    /// Its replica's address while it is connected.
    pub peer: Option<String>,
    /// The last commit sent while connected.
    pub sent: u64,
    /// When its replica last said what it applied.
    pub acked_at: Option<SystemTime>,
    /// The newest database level its replica reads, as it last said
    /// (PLAN.md §M29 U4); 0: never said — a replica of a release before
    /// builds were said, which reads level 1.
    pub reads: u32,
    /// Its replica's release, as it last said (0: never said).
    pub release: u64,
}

impl Slot {
    /// Whether it holds the log: a slot made for a replica not seeded yet
    /// (its restart 0) holds none.
    pub fn holds(&self) -> bool {
        self.restart != 0 || self.applied != 0
    }
}

#[derive(Debug, Default)]
struct Slots {
    by_name: BTreeMap<String, Slot>,
    saved_at: Option<Instant>,
    dirty: bool,
    /// Slots dropped for holding more of the log than the cap
    /// ([`Primary::set_max_retained`]), with what they held: a connected
    /// one stays in `by_name` until its stream ends (unheld, unsaved).
    lost: BTreeMap<String, u64>,
    /// Per slot, its replica's lag measured (§M17.5 R7, PostgreSQL's
    /// LagTracker): the last commit here at each heartbeat sent, and
    /// when — the oldest its replica has not said it applied is how far
    /// behind it is in time.
    marks: BTreeMap<String, std::collections::VecDeque<(u64, Instant)>>,
    /// Per slot whose replica is being seeded, the bytes of keys and
    /// values sent, until it says that it has them all.
    seeding: BTreeMap<String, u64>,
}

/// The most of lag marks kept (per slot, on a replica): past it the
/// oldest, which the lag is read from, stays, the newest are not kept.
const MARKS: usize = 4096;

/// A primary's side of replication: its slots and the streams it serves.
pub struct Primary {
    db: Database,
    path: PathBuf,
    slots: Mutex<Slots>,
    /// How many replicas must have a commit before it is visible and
    /// answered ([`Primary::set_sync_replicas`]; 0: none).
    sync_replicas: std::sync::atomic::AtomicUsize,
    /// A replica of a newer epoch reached it (§M17.5 R4).
    stepped_down: std::sync::atomic::AtomicBool,
    /// The most of the log a slot may hold, in bytes (0: no cap, §M17.5
    /// R6).
    max_retained: std::sync::atomic::AtomicU64,
    /// Slots dropped for the cap since the server started.
    lost_total: std::sync::atomic::AtomicU64,
    /// How long a replica may stay silent, in ms ([`Primary::set_timeout`]).
    timeout_ms: std::sync::atomic::AtomicU64,
    /// The intents a stream's decoder holds in memory, in bytes
    /// ([`Primary::set_decode_memory`]).
    decode_memory: std::sync::atomic::AtomicUsize,
    /// The directory the slots' files are in.
    dir: PathBuf,
    /// A branch's: the main branch's primary, whose settings it takes.
    main: std::sync::Weak<Primary>,
    /// The main branch's: each other branch's primary, by its id there
    /// ([`Primary::for_branch`]).
    branches: Mutex<BTreeMap<u32, Arc<Primary>>>,
}

impl std::fmt::Debug for Primary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Primary")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Primary {
    /// The primary of `db` (opened for replication: `Options::replication`),
    /// in `dir`: its slots read back and the log held for each — and no
    /// longer as a whole, as it was through the restart.
    pub fn open(db: Database, dir: &Path) -> io::Result<Arc<Self>> {
        let p = Self::open_file(db, dir, dir.join(SLOTS_FILE), std::sync::Weak::new())?;
        // The slots' files of branches dropped meanwhile go.
        let live: Vec<u32> = p.db.engine().branches().iter().map(|b| b.id).collect();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if let Some(id) = name
                    .strip_prefix(SLOTS_FILE)
                    .and_then(|r| r.strip_prefix("-b"))
                    .and_then(|r| r.parse::<u32>().ok())
                    && !live.contains(&id)
                {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        Ok(p)
    }

    /// The primary of the branch `name` (the main one: this one), opened
    /// at the first ask (§M17.5: a replica follows each branch on a
    /// stream of its own, logged in to it); its slots in a file of its
    /// own, its settings this one's.
    pub fn for_branch(self: &Arc<Self>, name: &str) -> io::Result<Arc<Self>> {
        if name.is_empty() || name == nucleus_kv::MAIN_BRANCH || name == crate::DATABASE_NAME {
            return Ok(Arc::clone(self));
        }
        if let Some(main) = self.main.upgrade() {
            return main.for_branch(name);
        }
        let db = self
            .db
            .branch_database(name)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let id = db.engine().branch_info().id;
        let mut all = lock(&self.branches);
        // Those of branches dropped since go.
        let live: Vec<u32> = self.db.engine().branches().iter().map(|b| b.id).collect();
        all.retain(|id, _| live.contains(id));
        if let Some(p) = all.get(&id) {
            return Ok(Arc::clone(p));
        }
        let p = Self::open_file(
            db,
            &self.dir,
            self.dir.join(format!("{SLOTS_FILE}-b{id}")),
            Arc::downgrade(self),
        )?;
        let o = std::sync::atomic::Ordering::Acquire;
        p.set_timeout(self.timeout());
        p.set_decode_memory(self.decode_memory.load(o));
        p.max_retained.store(
            self.max_retained.load(o),
            std::sync::atomic::Ordering::Release,
        );
        p.set_sync_replicas(self.sync_replicas.load(o));
        all.insert(id, Arc::clone(&p));
        Ok(p)
    }

    /// Branch `b` of this one's, as the stream of slot `slot` tells of
    /// it: with its clock when it was made — this one's last commit then
    /// — when that is known (made since the server started) and its log
    /// is whole from its start, held there by a slot of the name (made
    /// now, at that commit): a replica whose copy is at that commit makes
    /// the branch of it and follows it from there (§M17.5).
    fn child_of(self: &Arc<Self>, slot: &str, b: &nucleus_txn::BranchInfo) -> wire::ChildOf {
        let made_at = (|| {
            let cp = self.for_branch(&b.name).ok()?;
            let engine = cp.db.engine();
            // (0: an empty database's; a slot at 0 holds nothing.)
            let c = engine.store().made_at().filter(|&c| c > 0)?;
            let mut slots = lock(&cp.slots);
            if slots.lost.contains_key(slot) {
                return None;
            }
            if !slots.by_name.contains_key(slot) {
                let id = slots.by_name.values().map(|s| s.id).max().unwrap_or(0) + 1;
                engine.hold_log(id, Some(0));
                if engine.log_start() > 0 {
                    engine.hold_log(id, None);
                    return None;
                }
                slots.by_name.insert(
                    slot.to_string(),
                    Slot {
                        name: slot.to_string(),
                        id,
                        restart: 0,
                        applied: c,
                        peer: None,
                        sent: c,
                        acked_at: None,
                        reads: 0,
                        release: 0,
                    },
                );
                cp.save(&mut slots).ok()?;
            }
            let s = &slots.by_name[slot];
            (s.restart == 0 && engine.log_start() == 0).then_some(c)
        })();
        wire::ChildOf {
            name: b.name.clone(),
            id: b.id,
            made_at,
        }
    }

    /// The other branches' primaries opened so far.
    fn branch_primaries(&self) -> Vec<Arc<Primary>> {
        lock(&self.branches).values().cloned().collect()
    }

    /// The database's branches but the main one, parents first, as a
    /// replica's stream tells of them.
    fn branch_list(&self) -> Vec<wire::BranchOf> {
        let all = self.db.engine().branches();
        let name = |id: u32| all.iter().find(|b| b.id == id).map(|b| b.name.clone());
        let mut out: Vec<_> = all
            .iter()
            .filter_map(|b| {
                Some(wire::BranchOf {
                    name: b.name.clone(),
                    parent: name(b.parent?)?,
                    id: b.id,
                })
            })
            .collect();
        // A branch's id is past its parent's: made after it.
        out.sort_by_key(|b| b.id);
        out
    }

    fn open_file(
        db: Database,
        dir: &Path,
        path: PathBuf,
        main: std::sync::Weak<Primary>,
    ) -> io::Result<Arc<Self>> {
        let mut slots = Slots::default();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                for (i, line) in text.lines().enumerate() {
                    let bad = || {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("{}: line {}: not a slot", path.display(), i + 1),
                        )
                    };
                    // name, restart, applied — and, once its replica
                    // said its build, the level it reads and its release.
                    let f: Vec<&str> = line.split(' ').collect();
                    let (name, restart, applied) = match f[..] {
                        [n, r, a] | [n, r, a, _, _] => (n, r, a),
                        _ => return Err(bad()),
                    };
                    let (reads, release) = match f[..] {
                        [_, _, _, l, r] => {
                            (l.parse().map_err(|_| bad())?, r.parse().map_err(|_| bad())?)
                        }
                        _ => (0, 0),
                    };
                    if !valid_slot(name) {
                        return Err(bad());
                    }
                    let restart = restart.parse().map_err(|_| bad())?;
                    let applied = applied.parse().map_err(|_| bad())?;
                    let id = slots.by_name.len() as u64 + 1;
                    slots.by_name.insert(
                        name.to_string(),
                        Slot {
                            name: name.to_string(),
                            id,
                            restart,
                            applied,
                            peer: None,
                            sent: applied,
                            acked_at: None,
                            reads,
                            release,
                        },
                    );
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let engine = db.engine();
        for s in slots.by_name.values() {
            engine.hold_log(s.id, Some(s.restart));
        }
        engine.hold_log(RESTORED_SLOT, None);
        if !engine.is_replica() {
            ensure_system_id(&db).map_err(io::Error::other)?;
        }
        let p = Arc::new(Self {
            db,
            path,
            slots: Mutex::new(slots),
            sync_replicas: std::sync::atomic::AtomicUsize::new(0),
            stepped_down: std::sync::atomic::AtomicBool::new(false),
            max_retained: std::sync::atomic::AtomicU64::new(0),
            lost_total: std::sync::atomic::AtomicU64::new(0),
            timeout_ms: std::sync::atomic::AtomicU64::new(DEFAULT_TIMEOUT.as_millis() as u64),
            decode_memory: std::sync::atomic::AtomicUsize::new(DECODE_MEMORY),
            dir: dir.to_path_buf(),
            main,
            branches: Mutex::new(BTreeMap::new()),
        });
        // The cap looked at every second, while the primary lives.
        let weak = Arc::downgrade(&p);
        let _ = std::thread::Builder::new()
            .name("replication slots".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(CAP_EVERY);
                    let Some(p) = weak.upgrade() else {
                        return;
                    };
                    p.enforce_cap();
                }
            });
        Ok(p)
    }

    /// The most of the log a slot may hold (`--max-slot-log`, PostgreSQL's
    /// `max_slot_wal_keep_size`; `None`: no cap, the default there too).
    /// A slot past it is dropped — its replica must be seeded again — so
    /// that a replica gone for good does not fill the disk.
    pub fn set_max_retained(&self, bytes: Option<u64>) {
        self.max_retained
            .store(bytes.unwrap_or(0), std::sync::atomic::Ordering::Release);
        self.enforce_cap();
        for p in self.branch_primaries() {
            p.set_max_retained(bytes);
        }
    }

    /// Drops the slots holding more of the log than the cap; their names.
    /// A connected replica's stream ends at its next round.
    pub fn enforce_cap(&self) -> Vec<String> {
        let cap = self.max_retained.load(std::sync::atomic::Ordering::Acquire);
        let engine = self.db.engine();
        // (A replica's copies of its primary's slots follow that primary's.)
        if cap == 0 || engine.is_replica() {
            return Vec::new();
        }
        let end = engine.log_span().1;
        let mut slots = lock(&self.slots);
        let over: Vec<(String, u64)> = slots
            .by_name
            .values()
            .filter(|s| s.holds() && !slots.lost.contains_key(&s.name))
            .map(|s| (s.name.clone(), end.saturating_sub(s.restart)))
            .filter(|&(_, held)| held > cap)
            .collect();
        for (name, held) in &over {
            let s = &slots.by_name[name];
            engine.hold_log(s.id, None);
            if s.peer.is_none() {
                slots.marks.remove(name);
                slots.by_name.remove(name);
            }
            slots.lost.insert(name.clone(), *held);
            self.lost_total
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            crate::log!(
                "nucleus: replication: slot {name} dropped: it held {held} bytes of the log, past the cap of {cap} (--max-slot-log); its replica must be seeded again"
            );
        }
        if !over.is_empty() {
            let _ = self.save(&mut slots);
        }
        over.into_iter().map(|(n, _)| n).collect()
    }

    /// The bytes of a large transaction's intents a stream's decoder
    /// holds in memory before writing them to scratch files (64 MiB, as
    /// PostgreSQL's `logical_decoding_work_mem`), for the streams that
    /// start after.
    pub fn set_decode_memory(&self, bytes: usize) {
        self.decode_memory
            .store(bytes, std::sync::atomic::Ordering::Release);
        for p in self.branch_primaries() {
            p.set_decode_memory(bytes);
        }
    }

    /// How long a replica's stream may be silent — no answer read, or a
    /// write not taken — before it is let go (§M17.5 R6c; PostgreSQL's
    /// `wal_sender_timeout`, 60 s by default as there).  Heartbeats go
    /// each second, so only a replica cut off, or applying one commit for
    /// longer, is silent that long.  For streams that start after.
    pub fn set_timeout(&self, t: Duration) {
        self.timeout_ms.store(
            u64::try_from(t.as_millis()).unwrap_or(u64::MAX).max(1),
            std::sync::atomic::Ordering::Release,
        );
        for p in self.branch_primaries() {
            p.set_timeout(t);
        }
    }

    /// How long a replica may be silent ([`Primary::set_timeout`]).
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Slots dropped for the cap since the server started.
    pub fn lost_total(&self) -> u64 {
        self.lost_total.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether slot `name` was dropped for the cap.
    fn is_lost(&self, name: &str) -> bool {
        lock(&self.slots).lost.contains_key(name)
    }

    /// Synchronous replication (§M17.5 R3): a commit is visible, and its
    /// client answered, once `k` replicas have applied it durably — any
    /// `k` of the slots (PostgreSQL's `ANY k`); 0 turns it off.  With
    /// fewer than `k` replicas, commits wait.
    pub fn set_sync_replicas(&self, k: usize) {
        self.sync_replicas
            .store(k, std::sync::atomic::Ordering::Release);
        // A replica's commits are its primary's: they wait for nobody (a
        // promotion turns it on, [`Replica::promote`]).  Not turned off
        // for a primary's writes stopped as a replica's, though — its
        // lease lapsed, or not yet granted after a promotion: its
        // commits once it holds it would be answered with no replica
        // holding them (CI, the cluster failover test).
        let engine = self.db.engine();
        if k == 0 || !engine.is_replica() {
            engine.require_replicas(k > 0);
        }
        self.note_replicated(&lock(&self.slots));
        for p in self.branch_primaries() {
            p.set_sync_replicas(k);
        }
    }

    /// Its replica promoted ([`Replica::promote`]): synchronous from now
    /// if asked to be — before it takes a write, and whatever its member
    /// does with its writes meanwhile — the slots it kept counted.
    fn promoted(&self) {
        let k = self
            .sync_replicas
            .load(std::sync::atomic::Ordering::Acquire);
        if k > 0 {
            self.db.engine().require_replicas(true);
        }
        self.note_replicated(&lock(&self.slots));
        for p in self.branch_primaries() {
            p.promoted();
        }
    }

    /// Whether a replica of a newer epoch made it step down.
    pub fn stepped_down(&self) -> bool {
        self.stepped_down.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The last commit `k` replicas have: what may be visible.
    fn note_replicated(&self, slots: &Slots) {
        let k = self
            .sync_replicas
            .load(std::sync::atomic::Ordering::Acquire);
        if k == 0 {
            return;
        }
        let mut applied: Vec<u64> = slots.by_name.values().map(|s| s.applied).collect();
        applied.sort_unstable_by(|a, b| b.cmp(a));
        if let Some(&ts) = applied.get(k - 1) {
            self.db.engine().set_replicated(Timestamp::from(ts));
        }
    }

    /// The replicas of `dir`'s slots that read less than `level` (as each
    /// last said; one that never said reads level 1): each slot's name,
    /// the level it reads and its release — read before the database is
    /// opened, so the primary holds its upgrade until they are upgraded
    /// (PLAN.md §M29 U4: replicas first, the primary last).
    pub fn replicas_below(dir: &Path, level: u32) -> Vec<(String, u32, u64)> {
        let Ok(text) = std::fs::read_to_string(dir.join(SLOTS_FILE)) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| {
                let f: Vec<&str> = line.split(' ').collect();
                let (reads, release) = match f[..] {
                    [_, _, _, l, r] => (l.parse().ok()?, r.parse().ok()?),
                    [_, _, _] => (1, 0),
                    _ => return None,
                };
                (reads < level).then(|| (f[0].to_string(), reads, release))
            })
            .collect()
    }

    /// Whether `dir` has slots (a database with them must be opened for
    /// replication, or its replicas lose their place).
    pub fn has_slots(dir: &Path) -> bool {
        std::fs::read_to_string(dir.join(SLOTS_FILE)).is_ok_and(|t| !t.trim().is_empty())
    }

    /// The slots now.
    pub fn slots(&self) -> Vec<Slot> {
        lock(&self.slots).by_name.values().cloned().collect()
    }

    /// Drops slot `name` (not while its replica is connected): the log is
    /// held for it no longer, nor on the branches (§M17.5).  Whether
    /// there was one.
    pub fn drop_slot(self: &Arc<Self>, name: &str) -> io::Result<bool> {
        let mut dropped = self.drop_slot_here(name)?;
        // The branches' slots of its name: its replica's of them.
        if self.main.upgrade().is_none() {
            for b in self.db.engine().branches() {
                if b.parent.is_some() {
                    dropped |= self.for_branch(&b.name)?.drop_slot_here(name)?;
                }
            }
        }
        Ok(dropped)
    }

    fn drop_slot_here(&self, name: &str) -> io::Result<bool> {
        let mut slots = lock(&self.slots);
        if slots.by_name.get(name).is_some_and(|s| s.peer.is_some()) {
            return Err(io::Error::other(format!(
                "slot {name} is in use by a connected replica"
            )));
        }
        let was_lost = slots.lost.remove(name).is_some();
        slots.marks.remove(name);
        let Some(s) = slots.by_name.remove(name) else {
            return Ok(was_lost);
        };
        self.db.engine().hold_log(s.id, None);
        self.save(&mut slots)
    }

    /// Writes the slots' file (a new file, renamed over the old).
    fn save(&self, slots: &mut Slots) -> io::Result<bool> {
        let mut text = String::new();
        for s in slots.by_name.values() {
            if slots.lost.contains_key(&s.name) {
                continue;
            }
            if s.reads > 0 {
                text.push_str(&format!(
                    "{} {} {} {} {}\n",
                    s.name, s.restart, s.applied, s.reads, s.release
                ));
            } else {
                text.push_str(&format!("{} {} {}\n", s.name, s.restart, s.applied));
            }
        }
        let tmp = self.path.with_extension("tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        if let Some(dir) = self.path.parent()
            && let Ok(d) = std::fs::File::open(dir)
        {
            let _ = d.sync_all();
        }
        slots.saved_at = Some(Instant::now());
        slots.dirty = false;
        Ok(true)
    }

    /// A replica's copy of its primary's other slots (§M17.5 R4b): each
    /// with where this database's own log holds what that replica lacks
    /// (`name`, restart, applied); slots not named are dropped.  Serving
    /// nothing while a replica, these are what its siblings resume from
    /// once it is promoted.
    pub fn mirror_slots(&self, mirrored: &[(String, u64, u64)]) {
        let engine = self.db.engine();
        let mut slots = lock(&self.slots);
        let mut changed = false;
        let gone: Vec<String> = slots
            .by_name
            .keys()
            .filter(|n| !mirrored.iter().any(|(m, _, _)| m == *n))
            .cloned()
            .collect();
        for name in gone {
            slots.marks.remove(&name);
            if let Some(s) = slots.by_name.remove(&name) {
                engine.hold_log(s.id, None);
                changed = true;
            }
        }
        for (name, restart, applied) in mirrored {
            if !valid_slot(name) {
                continue;
            }
            if let Some(s) = slots.by_name.get_mut(name) {
                if (s.restart, s.applied) != (*restart, *applied) {
                    s.restart = *restart;
                    s.applied = *applied;
                    s.sent = *applied;
                    changed = true;
                }
                continue;
            }
            let id = slots.by_name.values().map(|s| s.id).max().unwrap_or(0) + 1;
            slots.by_name.insert(
                name.clone(),
                Slot {
                    name: name.clone(),
                    id,
                    restart: *restart,
                    applied: *applied,
                    peer: None,
                    sent: *applied,
                    acked_at: None,
                    reads: 0,
                    release: 0,
                },
            );
            changed = true;
        }
        for s in slots.by_name.values() {
            engine.hold_log(s.id, Some(s.restart));
        }
        if changed {
            slots.dirty = true;
        }
        if slots.dirty && slots.saved_at.is_none_or(|t| t.elapsed() >= SAVE_EVERY) {
            let _ = self.save(&mut slots);
        }
    }

    /// A replica said what it applied: the log held from there.
    fn applied(&self, name: &str, restart: u64, ts: u64) {
        let mut slots = lock(&self.slots);
        if slots.lost.contains_key(name) {
            return;
        }
        if let Some(m) = slots.marks.get_mut(name) {
            while m.front().is_some_and(|&(t, _)| t <= ts) {
                m.pop_front();
            }
        }
        // (It says so of a seed once it is installed.)
        slots.seeding.remove(name);
        let Some(s) = slots.by_name.get_mut(name) else {
            return;
        };
        s.restart = restart;
        s.applied = ts;
        s.acked_at = Some(SystemTime::now());
        self.db.engine().hold_log(s.id, Some(restart));
        slots.dirty = true;
        self.note_replicated(&slots);
        if slots.saved_at.is_none_or(|t| t.elapsed() >= SAVE_EVERY) {
            let _ = self.save(&mut slots);
        }
    }

    /// The slot `name` for a replica at `peer` (made if new), or why not.
    /// The slot's id, and whether it is new.
    fn take_slot(&self, name: &str, peer: &str) -> Result<(u64, bool), (&'static str, String)> {
        let mut slots = lock(&self.slots);
        if let Some(s) = slots.by_name.get_mut(name) {
            if s.peer.is_some() {
                return Err(("55006", format!("slot {name} is in use by another replica")));
            }
            s.peer = Some(peer.to_string());
            return Ok((s.id, false));
        }
        let id = slots.by_name.values().map(|s| s.id).max().unwrap_or(0) + 1;
        slots.by_name.insert(
            name.to_string(),
            Slot {
                name: name.to_string(),
                id,
                // (Nothing held until it is seeded: 0, which no resume
                // reads from — see [`Slot::holds`].)
                restart: 0,
                applied: 0,
                peer: Some(peer.to_string()),
                sent: 0,
                acked_at: None,
                reads: 0,
                release: 0,
            },
        );
        Ok((id, true))
    }

    fn release(&self, name: &str) {
        let mut slots = lock(&self.slots);
        slots.seeding.remove(name);
        if slots.lost.contains_key(name) {
            slots.marks.remove(name);
            if let Some(s) = slots.by_name.remove(name) {
                self.db.engine().hold_log(s.id, None);
            }
        } else if let Some(s) = slots.by_name.get_mut(name) {
            s.peer = None;
        }
        if slots.dirty {
            let _ = self.save(&mut slots);
        }
    }

    /// Serves a replica on a connection that asked with `L` (`body`), in
    /// protocol `version`: until it goes, or the stream fails.
    pub fn serve<R, W>(
        self: &Arc<Self>,
        body: &[u8],
        version: u16,
        input: &mut BufReader<R>,
        out: &mut W,
        peer: Option<IpAddr>,
    ) -> io::Result<()>
    where
        R: Read,
        W: Write,
    {
        let (name, start) = match wire::read_start(body) {
            Ok(v) => v,
            Err(e) => {
                out.write_all(&error_frame("08P01", e.0, ""))?;
                return out.flush();
            }
        };
        if !valid_slot(&name) {
            out.write_all(&error_frame(
                "42602",
                &format!("{name:?} is not a slot's name"),
                "letters, digits and _, at most 63",
            ))?;
            return out.flush();
        }
        if self.db.engine().is_replica() {
            out.write_all(&error_frame(
                "55000",
                "this server is a replica (or a primary that stepped down): it serves no replicas",
                "follow its primary, or promote it",
            ))?;
            return out.flush();
        }
        // A replica that cannot read what this database is written in
        // is refused (PLAN.md §M29 U4): one of a release before builds
        // were said reads level 1.
        let build = wire::read_start_build(body).ok().flatten();
        let reads = build.map_or(1, |b| b.reads);
        let level = self.db.versions().level;
        if reads < level {
            out.write_all(&error_frame(
                "55000",
                &format!(
                    "the replica ({}) reads databases up to level {reads}; this one is at level \
                     {level}",
                    build.map_or_else(
                        || "a release before levels".to_string(),
                        |b| format!("nucleus {}", nucleus_storage::compat::unpack(b.release))
                    )
                ),
                "upgrade the replica to this primary's release (replicas first, the primary last)",
            ))?;
            return out.flush();
        }
        let peer = peer.map_or_else(|| "local".to_string(), |p| p.to_string());
        let (id, new) = match self.take_slot(&name, &peer) {
            Ok(v) => v,
            Err((code, message)) => {
                out.write_all(&error_frame(code, &message, ""))?;
                return out.flush();
            }
        };
        if let Some(b) = build {
            let mut slots = lock(&self.slots);
            if let Some(s) = slots.by_name.get_mut(&name)
                && (s.reads, s.release) != (b.reads, b.release)
            {
                (s.reads, s.release) = (b.reads, b.release);
                slots.dirty = true;
                let _ = self.save(&mut slots);
            }
        }
        let r = self.stream(&name, id, new, start, version, input, out);
        self.release(&name);
        r
    }

    /// This database's epochs, or an error frame sent.
    fn my_epochs<W: Write>(&self, out: &mut W) -> io::Result<Option<Vec<(u64, u64)>>> {
        match epochs(&self.db) {
            Ok(e) => Ok(Some(e)),
            Err(e) => {
                out.write_all(&error_frame("XX000", &e, ""))?;
                out.flush()?;
                Ok(None)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stream<R, W>(
        self: &Arc<Self>,
        name: &str,
        id: u64,
        new: bool,
        start: Start,
        version: u16,
        input: &mut BufReader<R>,
        out: &mut W,
    ) -> io::Result<()>
    where
        R: Read,
        W: Write,
    {
        let engine = self.db.engine();
        let Some(ours) = self.my_epochs(out)? else {
            return Ok(());
        };
        let failed = |out: &mut W, code: &str, message: String, hint: &str| {
            out.write_all(&error_frame(code, &message, hint))?;
            out.flush()
        };
        // The last commit the replica has or was sent.
        let mut last_sent: u64;
        let mut reader = match start {
            Start::Seed => {
                let (s, l) = match engine.replication_start(id) {
                    Ok(v) => v,
                    Err(e) => {
                        return failed(
                            out,
                            "55000",
                            format!("this database serves no replicas: {e}"),
                            "start the server with --replication",
                        );
                    }
                };
                {
                    let mut slots = lock(&self.slots);
                    // Seeded again: no longer lost.
                    slots.lost.remove(name);
                    slots.seeding.insert(name.to_string(), 0);
                    // Its place where it was until it says it has the
                    // seed (gh #48: taken for the seed's own as it began, a
                    // synchronous commit in the seed was answered while
                    // the only replica had nothing yet).
                    if let Some(slot) = slots.by_name.get_mut(name) {
                        slot.restart = l;
                        slot.sent = s.into();
                    }
                    self.save(&mut slots)?;
                }
                self.seed(name, s, l, epoch_of(&ours), version, out)?;
                last_sent = s.into();
                engine.read_commits(l, s)
            }
            Start::Resume {
                restart,
                after,
                epoch,
                system,
            } => {
                let ours_system = system_id(&self.db).unwrap_or(0);
                if system != ours_system {
                    return failed(
                        out,
                        "55000",
                        format!(
                            "the replica is of another database ({system:016x}, this one is {ours_system:016x})"
                        ),
                        "seed the replica from this primary",
                    );
                }
                if !self.db.engine().is_replicating() {
                    return failed(
                        out,
                        "55000",
                        "this database serves no replicas".into(),
                        "start the server with --replication",
                    );
                }
                if epoch > epoch_of(&ours) {
                    // Replaced: a replica of a newer primary came here.
                    // Writes taken now would be lost (PLAN.md §M17.5 R4).
                    engine.set_replica(true);
                    self.stepped_down
                        .store(true, std::sync::atomic::Ordering::Release);
                    if let Some(m) = self.main.upgrade() {
                        m.stepped_down
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                    crate::log!(
                        "nucleus: replication: a replica of epoch {epoch} came (slot {name}); this primary, of epoch {}, was replaced and takes no more writes",
                        epoch_of(&ours)
                    );
                    return failed(
                        out,
                        "55000",
                        format!(
                            "this primary is of epoch {}, older than the replica's {epoch}: it was replaced and steps down",
                            epoch_of(&ours)
                        ),
                        "follow the primary of the newer epoch",
                    );
                }
                if let Some(fork) = fork_after(&ours, epoch)
                    && after > fork
                {
                    return failed(
                        out,
                        "55000",
                        format!(
                            "the replica has commit {after}, {DIVERGED} {epoch}'s history forks from this primary's ({fork})"
                        ),
                        "seed the replica again",
                    );
                }
                // A replica of the primary this one was a replica of: its
                // restart point is in that server's log, and where it is
                // in this one's is the slot this one kept for it (R4b).
                let restart = if epoch < epoch_of(&ours) && !new {
                    lock(&self.slots)
                        .by_name
                        .get(name)
                        .map_or(restart, |s| s.restart)
                } else {
                    restart
                };
                if let Some(held) = lock(&self.slots).lost.get(name).copied() {
                    return failed(
                        out,
                        "55000",
                        format!(
                            "slot {name} was dropped: it held {held} bytes of the log, past the cap (--max-slot-log)"
                        ),
                        "seed the replica again",
                    );
                }
                if new {
                    // Its restart point is in another server's log.
                    return failed(
                        out,
                        "55000",
                        format!(
                            "slot {name} is new here: the log from where it reads again is gone"
                        ),
                        "seed the replica again",
                    );
                }
                if after > u64::from(engine.last_commit()) {
                    return failed(
                        out,
                        "55000",
                        format!(
                            "the replica has commit {after}, past this primary's last ({})",
                            u64::from(engine.last_commit())
                        ),
                        "seed the replica again",
                    );
                }
                engine.hold_log(id, Some(restart));
                if engine.log_start() > restart {
                    let kept = lock(&self.slots).by_name.get(name).map(|s| s.restart);
                    engine.hold_log(id, kept.filter(|&k| k >= engine.log_start()));
                    return failed(
                        out,
                        "55000",
                        format!("the log from where slot {name} reads again is gone"),
                        "seed the replica again",
                    );
                }
                {
                    let mut slots = lock(&self.slots);
                    if let Some(slot) = slots.by_name.get_mut(name) {
                        slot.restart = restart;
                        slot.applied = after;
                        slot.sent = after;
                    }
                    self.save(&mut slots)?;
                }
                last_sent = after;
                engine.read_commits(restart, Timestamp::from(after))
            }
        };
        // A huge transaction's intents past the decoder's memory go to the
        // database's scratch files (sealed when it is encrypted).
        let db = self.db.clone();
        reader.spill_to(
            self.decode_memory
                .load(std::sync::atomic::Ordering::Acquire),
            Box::new(move || {
                use nucleus_kv::Kv;
                Ok(Box::new(Space(db.scratch().map_err(io::Error::other)?))
                    as Box<dyn nucleus_txn::decode::SpillSpace>)
            }),
        );
        // Each batch of commits ends with a heartbeat the replica answers
        // with what it applied; at most `WINDOW` unanswered (so a replica
        // that applies slowly slows the stream, not the primary's memory),
        // and when there is nothing to send, one a second, answered before
        // the next.  One thread: the connection may be TLS.
        let mut unanswered = 0;
        let mut quiet_since = Instant::now();
        // The routes, before the commits that write into them: sent at
        // the start, and again when they changed (§M14.28's engines,
        // made out of the log).
        let routes_sent = version >= ROUTES_VERSION;
        let mut routes = routes_of(engine).map_err(io::Error::other)?;
        if routes_sent {
            let (k, b) = wire::encode(&Message::Routes(routes.clone()));
            out.write_all(&frame(k, &b))?;
        }
        // This primary's epoch before any commit (gh #33): a replica whose
        // member granted a newer epoch's primary its lease takes no commit
        // of an older one's, so it must know which this is first.
        {
            let others = lock(&self.slots)
                .by_name
                .values()
                .filter(|s| s.name != name)
                .map(|s| (s.name.clone(), s.applied))
                .collect();
            let (k, b) = wire::encode(&Message::Heartbeat {
                ts: u64::from(engine.last_commit()),
                now: micros(SystemTime::now()),
                epoch: epoch_of(&ours),
                slots: others,
            });
            out.write_all(&frame(k, &b))?;
            out.flush()?;
            unanswered += 1;
        }
        // Version 14's: the branches, on the main branch's stream, at the
        // start and again when they changed.
        let branches_sent = version == BRANCHES_VERSION && self.main.upgrade().is_none();
        let mut branches: Option<Vec<wire::BranchOf>> = None;
        // From 15: this branch's own branches, on its stream, each told of
        // before the first commit after it was made — where a replica's
        // copy is as the primary's was when the branch was made of it
        // (§M17.5) — and the list again when one was dropped.
        let children_sent = version >= CHILDREN_VERSION;
        let me = engine.branch_info().id;
        let mut known: Vec<u32> = Vec::new();
        let mut children: Vec<wire::ChildOf> = Vec::new();
        let mut told: Option<Vec<wire::ChildOf>> = None;
        // Those due before a commit at `bound`: all those made before it.
        let due = |children: &[wire::ChildOf], bound: u64| -> Vec<wire::ChildOf> {
            children
                .iter()
                .filter(|c| c.made_at.is_none_or(|m| m < bound))
                .cloned()
                .collect()
        };
        loop {
            if branches_sent {
                let now = self.branch_list();
                if branches.as_ref() != Some(&now) {
                    let (k, b) = wire::encode(&Message::Branches(now.clone()));
                    out.write_all(&frame(k, &b))?;
                    branches = Some(now);
                }
            }
            // With answers due, a look for more commits without waiting:
            // when there are none, the answers are read at once (a
            // synchronous commit waits for them; a millisecond's look
            // first cost each one that, §M17.5 R7).
            let wait = if unanswered > 0 {
                Duration::ZERO
            } else {
                Duration::from_millis(200)
            };
            let reads = match reader.next(256, wait) {
                Ok(r) => r,
                Err(e) => {
                    return failed(out, "XX000", format!("reading the log: {e}"), "");
                }
            };
            let sent = !reads.is_empty();
            if children_sent {
                // (After the batch was read: a branch made since was made
                // after each of its commits.)
                let all = engine.branches();
                let now: Vec<u32> = all
                    .iter()
                    .filter(|b| b.parent == Some(me))
                    .map(|b| b.id)
                    .collect();
                if now != known {
                    let mut next = Vec::new();
                    for b in all.iter().filter(|b| b.parent == Some(me)) {
                        match children.iter().find(|c| c.id == b.id) {
                            Some(c) => next.push(c.clone()),
                            None => next.push(self.child_of(name, b)),
                        }
                    }
                    children = next;
                    known = now;
                }
            }
            if sent && routes_sent {
                let now = routes_of(engine).map_err(io::Error::other)?;
                if now != routes {
                    let (k, b) = wire::encode(&Message::Routes(now.clone()));
                    out.write_all(&frame(k, &b))?;
                    routes = now;
                }
            }
            for r in reads {
                if children_sent {
                    let d = due(&children, u64::from(r.commit.ts));
                    if told.as_ref() != Some(&d) {
                        let (k, b) = wire::encode(&Message::Children(d.clone()));
                        out.write_all(&frame(k, &b))?;
                        told = Some(d);
                    }
                }
                last_sent = last_sent.max(u64::from(r.commit.ts));
                self.send_commit(name, r, out)?;
            }
            if children_sent {
                let d = due(&children, last_sent.saturating_add(1));
                if told.as_ref() != Some(&d) {
                    let (k, b) = wire::encode(&Message::Children(d.clone()));
                    out.write_all(&frame(k, &b))?;
                    out.flush()?;
                    told = Some(d);
                }
            }
            if !sent && unanswered > 0 {
                out.flush()?;
                while unanswered > 0 {
                    if !self.answer(name, input)? {
                        return Ok(());
                    }
                    unanswered -= 1;
                }
                continue;
            }
            if self.is_lost(name) {
                return failed(
                    out,
                    "55000",
                    format!(
                        "slot {name} was dropped: it held more of the log than the cap (--max-slot-log)"
                    ),
                    "seed the replica again",
                );
            }
            if !sent && engine.is_replica() {
                // Taking no writes any more (its lease lost, or a newer
                // epoch's replica came): all sent and answered, the
                // replica is let go to find the primary that does
                // (§M17.5 R5) — following this one, it would hear a
                // primary and never vote.
                return failed(
                    out,
                    "55000",
                    "this primary takes no writes now".into(),
                    "follow the primary that does",
                );
            }
            if !sent && quiet_since.elapsed() < HEARTBEAT {
                continue;
            }
            let others = lock(&self.slots)
                .by_name
                .values()
                .filter(|s| s.name != name)
                .map(|s| (s.name.clone(), s.applied))
                .collect();
            let last = u64::from(engine.last_commit());
            {
                let mut slots = lock(&self.slots);
                let m = slots.marks.entry(name.to_string()).or_default();
                if m.len() < MARKS && m.back().is_none_or(|&(t, _)| t < last) {
                    m.push_back((last, Instant::now()));
                }
            }
            let (k, b) = wire::encode(&Message::Heartbeat {
                ts: last,
                now: micros(SystemTime::now()),
                epoch: epoch_of(&ours),
                slots: others,
            });
            out.write_all(&frame(k, &b))?;
            out.flush()?;
            unanswered += 1;
            quiet_since = Instant::now();
            let keep = if sent { WINDOW } else { 0 };
            while unanswered > keep {
                if !self.answer(name, input)? {
                    return Ok(());
                }
                unanswered -= 1;
            }
        }
    }

    /// Reads a replica's answer to a heartbeat: what it applied.  False
    /// when it says goodbye.
    fn answer<R: Read>(&self, name: &str, input: &mut BufReader<R>) -> io::Result<bool> {
        let (k, body) = read_frame(input)?;
        match k {
            kind::APPLIED => {
                let (restart, ts) = wire::read_applied(&body)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.0))?;
                self.applied(name, restart, ts);
                Ok(true)
            }
            kind::BYE => Ok(false),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected message {:?} from a replica", other as char),
            )),
        }
    }

    /// The snapshot of `s` as a seed (`Y`, `y`…, `Z`).
    fn seed<W: Write>(
        &self,
        name: &str,
        s: Timestamp,
        l: u64,
        epoch: u64,
        version: u16,
        out: &mut W,
    ) -> io::Result<()> {
        let engine = self.db.engine();
        let to_io = |e: nucleus_txn::Error| io::Error::other(e.to_string());
        let (k, b) = wire::encode(&Message::Seed {
            ts: s.into(),
            time: engine.commit_time(s).map_err(to_io)?,
            restart: l,
            epoch,
        });
        out.write_all(&frame(k, &b))?;
        // Its routes before its keys: made out of the log (§M14.28).
        if version >= ROUTES_VERSION {
            let routes = routes_of(engine).map_err(io::Error::other)?;
            let (k, b) = wire::encode(&Message::Routes(routes));
            out.write_all(&frame(k, &b))?;
        }
        let txn = engine.begin_seed(s).map_err(to_io)?;
        let sent = |bytes: usize| {
            if let Some(n) = lock(&self.slots).seeding.get_mut(name) {
                *n += bytes as u64;
            }
        };
        let mut pairs = Vec::new();
        let mut bytes = 0;
        for e in txn
            .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
            .map_err(to_io)?
        {
            let (k, v) = e.map_err(to_io)?;
            bytes += k.len() + v.len() + 8;
            pairs.push((k, v));
            if bytes >= SEED_BYTES {
                let (kind, b) = wire::encode(&Message::SeedKeys(std::mem::take(&mut pairs)));
                out.write_all(&frame(kind, &b))?;
                sent(std::mem::take(&mut bytes));
            }
        }
        if !pairs.is_empty() {
            let (kind, b) = wire::encode(&Message::SeedKeys(pairs));
            out.write_all(&frame(kind, &b))?;
            sent(bytes);
        }
        let (kind, b) = wire::encode(&Message::SeedEnd);
        out.write_all(&frame(kind, &b))?;
        out.flush()
    }

    /// A commit, its writes in parts when large (`g`…, `G`).
    fn send_commit<W: Write>(&self, name: &str, r: Decoded, out: &mut W) -> io::Result<()> {
        let ts = u64::from(r.commit.ts);
        let time = r.commit.time;
        let mut part = Vec::new();
        let mut bytes = 0;
        // Read as they are sent: a spilled commit's writes are never
        // whole in memory.
        for w in r.commit.into_writes() {
            let (k, v) = w.map_err(|e| io::Error::other(e.to_string()))?;
            bytes += k.len() + v.as_ref().map_or(0, Vec::len) + 9;
            part.push((k, v));
            if bytes >= PART_BYTES {
                let (k, b) = wire::encode(&Message::CommitPart(std::mem::take(&mut part)));
                out.write_all(&frame(k, &b))?;
                bytes = 0;
            }
        }
        let (k, b) = wire::encode(&Message::Commit {
            ts,
            time,
            end: r.end,
            restart: r.restart,
            writes: part,
        });
        out.write_all(&frame(k, &b))?;
        if let Some(s) = lock(&self.slots).by_name.get_mut(name) {
            s.sent = ts;
        }
        Ok(())
    }
}

/// Where a replica follows its primary from.
#[derive(Clone, Debug)]
pub struct ReplicaConfig {
    /// How to reach the primary and log in there (a superuser).
    pub primary: nucleus_client::Config,
    /// Its slot there.
    pub slot: String,
    /// The other members it may follow (§M17.5 R4d): when the one it
    /// follows fails or refuses it (a replica, a primary that stepped
    /// down), it tries the next — after a failover, the new primary,
    /// which kept its slot (R4b).
    pub alternates: Vec<nucleus_client::Config>,
}

/// What a replica knows of its primary and itself
/// (`nc_catalog.replication`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplicaState {
    /// Connected to the primary now.
    pub connected: bool,
    /// The last commit applied here.
    pub applied: u64,
    /// Its time on the primary, when it keeps commit times.
    pub applied_time: Option<u64>,
    /// The primary's last commit, as last heard.
    pub primary_last: u64,
    /// When the primary last said so (µs since the Unix epoch, its clock).
    pub primary_now: Option<u64>,
    /// When the replica last heard from the primary (µs, its own clock).
    pub heard_at: Option<u64>,
    /// Why it is not following, if it is not.
    pub error: Option<String>,
    /// The epoch it became the primary of, once promoted
    /// ([`Replica::promote`]).
    pub promoted: Option<u64>,
}

/// A replica's side: a database that follows its primary.
pub struct Replica {
    db: Database,
    config: ReplicaConfig,
    state: Mutex<ReplicaState>,
    /// [`Replica::stop`] was called.
    stopping: std::sync::atomic::AtomicBool,
    /// This server's replication side, where it keeps its primary's other
    /// slots ([`Replica::keep_slots`]).
    mirror: Mutex<Option<Arc<Primary>>>,
    /// Each commit applied lately and where this database's log was
    /// before it: a sibling replica that applied that commit reads this
    /// log from there (its records come after, the applier being one).
    lsns: Mutex<std::collections::VecDeque<(u64, u64)>>,
    /// The thread following on the seed's connection, joined by
    /// [`Replica::follow`] (it holds the database open).
    seeded: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The member it follows: 0 the primary named, then each alternate.
    at: std::sync::atomic::AtomicUsize,
    /// Its lag measured: each heartbeat's last commit, and the primary's
    /// time then, while it lacks that commit (§M17.5 R7; as
    /// PostgreSQL's `now() - pg_last_xact_replay_timestamp()`, the two
    /// clocks' difference in it).
    marks: Mutex<std::collections::VecDeque<(u64, u64)>>,
    /// A branch's replica: the id of the primary's branch it follows.
    branch_id: Option<u32>,
    /// A branch's replica made of its parent here: its place in the
    /// branch's log until its first commit keeps one (its copy carries
    /// its parent's).
    start: Mutex<Option<(u64, u64)>>,
    /// Its [`BRANCH_OF_KEY`] written by a commit applied since it opened.
    branch_of_written: std::sync::atomic::AtomicBool,
    /// The seeds it took.
    seeds: std::sync::atomic::AtomicU64,
    /// The main branch's replica: the other branches' replicas, by name.
    followers: Mutex<BTreeMap<String, Follower>>,
    /// The newest epoch its member granted a primary's lease in (gh #33):
    /// no commit of an older epoch's primary is applied after it — the
    /// newer primary's history does not have it (Raft: a follower takes
    /// no entries from a leader of an older term once it knows a newer).
    known: Mutex<u64>,
}

impl std::fmt::Debug for Replica {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Replica")
            .field("slot", &self.config.slot)
            .finish_non_exhaustive()
    }
}

/// A replica's position (`00 25 00`): the restart LSN, the commit, the
/// slot.
fn position_value(restart: u64, ts: u64, slot: &str) -> Vec<u8> {
    let mut v = vec![1];
    v.extend_from_slice(&restart.to_le_bytes());
    v.extend_from_slice(&ts.to_le_bytes());
    v.extend_from_slice(slot.as_bytes());
    v
}

fn read_position(v: &[u8]) -> Option<(u64, u64, String)> {
    if v.len() < 17 || v[0] != 1 {
        return None;
    }
    let restart = u64::from_le_bytes(v[1..9].try_into().ok()?);
    let ts = u64::from_le_bytes(v[9..17].try_into().ok()?);
    let slot = String::from_utf8(v[17..].to_vec()).ok()?;
    Some((restart, ts, slot))
}

/// What a primary says to a replica whose history went past where its
/// own forks (in the error the replica, seeing it, seeds itself again).
const DIVERGED: &str = "past where epoch";

fn client_error(e: nucleus_client::Error) -> String {
    e.to_string()
}

/// The protocol version from which the stream carries routes (`r`).
const ROUTES_VERSION: u16 = 13;
/// The protocol version from which the main branch's stream tells of the
/// other branches (`b`).
const BRANCHES_VERSION: u16 = 14;

/// The protocol version from which each branch's stream tells of its own
/// branches (`n`).
const CHILDREN_VERSION: u16 = 15;

/// The store's routes as the stream sends them.
fn routes_of(engine: &nucleus_txn::Engine) -> Result<Vec<(Vec<u8>, Vec<u8>, u8)>, String> {
    Ok(engine
        .routes()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|(s, e, k)| (s, e, k.code()))
        .collect())
}

/// Makes the routes a primary sent that are not here (§M14.28's engines
/// on a replica, §M17.5 R7).  One whose range holds something already —
/// a replica that followed before routes were sent — stays in the
/// B+tree, said so once.
fn make_routes(db: &Database, routes: &[(Vec<u8>, Vec<u8>, u8)]) -> Result<(), String> {
    let engine = db.engine();
    let here = engine.routes().map_err(|e| e.to_string())?;
    for (start, end, code) in routes {
        if here.iter().any(|(s, e, _)| s == start && e == end) {
            continue;
        }
        let Some(kind) = nucleus_txn::EngineKind::from_code(*code) else {
            return Err(format!(
                "the primary sent a route of an unknown engine ({code})"
            ));
        };
        if !engine
            .add_route(start, end, kind)
            .map_err(|e| e.to_string())?
        {
            crate::log!(
                "nucleus: replica: a route of the primary's ({kind:?}) holds keys here already: \
                 they stay in the B+tree"
            );
        }
    }
    Ok(())
}

/// Whether `db` is a replica's not promoted: it keeps its place in its
/// primary's log ([`POSITION_KEY`]).
pub fn is_following(db: &Database) -> Result<bool, String> {
    let t = db
        .engine()
        .begin_with(TxnOptions {
            read_only: true,
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
    Ok(t.get(POSITION_KEY).map_err(|e| e.to_string())?.is_some())
}

/// Whether `db` holds nothing.
pub fn is_empty(db: &Database) -> Result<bool, String> {
    Ok(db
        .engine()
        .begin()
        .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
        .map_err(|e| e.to_string())?
        .next()
        .is_none())
}

impl Replica {
    /// Makes `db` a replica of the primary `config` names: seeded first
    /// when it is new (it must hold nothing then), its transactions read
    /// only from now on.  [`Replica::follow`] then follows the primary.
    pub fn start(db: Database, config: ReplicaConfig) -> Result<Arc<Self>, String> {
        let me = Self::open(db, config)?;
        if me.position()?.is_none() {
            me.seed()?;
        }
        Ok(me)
    }

    /// [`Replica::start`] without the seed: [`Replica::follow`] seeds it,
    /// from whichever member serves (a cluster's replica, whose member
    /// must answer before its primary takes writes, §M17.5 R4d).
    pub fn open(db: Database, config: ReplicaConfig) -> Result<Arc<Self>, String> {
        Self::open_with(db, config, None, None)
    }

    fn open_with(
        db: Database,
        config: ReplicaConfig,
        branch_id: Option<u32>,
        start: Option<(u64, u64)>,
    ) -> Result<Arc<Self>, String> {
        if !valid_slot(&config.slot) {
            return Err(format!("{:?} is not a slot's name", config.slot));
        }
        db.engine().set_replica(true);
        let me = Arc::new(Self {
            db,
            config,
            state: Mutex::new(ReplicaState::default()),
            stopping: std::sync::atomic::AtomicBool::new(false),
            mirror: Mutex::new(None),
            lsns: Mutex::new(std::collections::VecDeque::new()),
            seeded: Mutex::new(None),
            at: std::sync::atomic::AtomicUsize::new(0),
            marks: Mutex::new(std::collections::VecDeque::new()),
            branch_id,
            start: Mutex::new(start),
            branch_of_written: std::sync::atomic::AtomicBool::new(false),
            seeds: std::sync::atomic::AtomicU64::new(0),
            followers: Mutex::new(BTreeMap::new()),
            known: Mutex::new(0),
        });
        match me.position()? {
            Some((_, ts, slot)) => {
                if slot != me.config.slot {
                    return Err(format!(
                        "this replica follows slot {slot}, not {}",
                        me.config.slot
                    ));
                }
                lock(&me.state).applied = ts;
            }
            None => {
                let empty = me
                    .db
                    .engine()
                    .begin()
                    .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
                    .map_err(|e| e.to_string())?
                    .next()
                    .is_none();
                if !empty {
                    return Err(
                        "the directory holds a database that is not a replica: a replica starts empty"
                            .into(),
                    );
                }
            }
        }
        Ok(me)
    }

    /// Keeps its primary's other replicas' slots in `primary` (this
    /// server's replication side, serving nothing while a replica), with
    /// this database's log held for them: once promoted, it serves them
    /// from where they are (§M17.5 R4b).
    pub fn keep_slots(&self, primary: Arc<Primary>) {
        *lock(&self.mirror) = Some(primary);
    }

    /// Where its log was before applying commit `ts`.
    fn note_lsn(&self, ts: u64, lsn: u64) {
        let mut l = lock(&self.lsns);
        if l.back().is_none_or(|&(t, _)| t < ts) {
            l.push_back((ts, lsn));
        }
    }

    /// The siblings' slots the primary told of, kept with where this log
    /// holds what each lacks.
    fn mirror(&self, siblings: &[(String, u64)]) {
        let Some(p) = lock(&self.mirror).clone() else {
            // Kept for no one: only the last.
            let mut lsns = lock(&self.lsns);
            while lsns.len() > 1 {
                lsns.pop_front();
            }
            return;
        };
        let kept: BTreeMap<String, (u64, u64)> = p
            .slots()
            .into_iter()
            .map(|s| (s.name, (s.restart, s.applied)))
            .collect();
        let mut lsns = lock(&self.lsns);
        let mut mirrored = Vec::new();
        for (name, applied) in siblings {
            // The last commit here at or before what it applied: its
            // records, and every later commit's, are past that point.
            let at = lsns.iter().rev().find(|(t, _)| t <= applied).copied();
            match (at, kept.get(name)) {
                (Some((_, lsn)), _) => mirrored.push((name.clone(), lsn, *applied)),
                (None, Some(&(restart, was))) => mirrored.push((name.clone(), restart, was)),
                (None, None) => {}
            }
        }
        // Nothing older than the oldest sibling is needed any more.
        if let Some(oldest) = siblings.iter().map(|s| s.1).min() {
            while lsns.len() > 1 && lsns[1].0 <= oldest {
                lsns.pop_front();
            }
        } else {
            while lsns.len() > 1 {
                lsns.pop_front();
            }
        }
        drop(lsns);
        p.mirror_slots(&mirrored);
    }

    /// The database it applies into.
    pub fn database(&self) -> &Database {
        &self.db
    }

    /// What it knows now.
    pub fn state(&self) -> ReplicaState {
        lock(&self.state).clone()
    }

    /// Its position in its primary's log, as its last commit keeps it.
    fn position(&self) -> Result<Option<(u64, u64, String)>, String> {
        if let Some((restart, ts)) = *lock(&self.start) {
            return Ok(Some((restart, ts, self.config.slot.clone())));
        }
        let t = self
            .db
            .engine()
            .begin_with(TxnOptions {
                read_only: true,
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;
        match t.get(POSITION_KEY).map_err(|e| e.to_string())? {
            None => Ok(None),
            Some(v) => read_position(&v)
                .map(Some)
                .ok_or_else(|| "the replica's position is unreadable".to_string()),
        }
    }

    /// The member it follows now.
    fn source(&self) -> &nucleus_client::Config {
        match self.at.load(std::sync::atomic::Ordering::Acquire) {
            0 => &self.config.primary,
            i => &self.config.alternates[i - 1],
        }
    }

    /// Tries the next member: whether a whole round was tried.
    fn next_source(&self) -> bool {
        let n = 1 + self.config.alternates.len();
        let at = (self.at.load(std::sync::atomic::Ordering::Acquire) + 1) % n;
        self.at.store(at, std::sync::atomic::Ordering::Release);
        at == 0
    }

    fn connect(&self, start: &Start) -> Result<nucleus_client::ReplicationStream, String> {
        // Its build said: a primary refuses a replica that cannot read
        // what it writes (§M29 U4).
        let build = wire::Build {
            release: nucleus_storage::compat::this_release(),
            reads: nucleus_storage::compat::READS,
        };
        nucleus_client::Client::connect(self.source().clone())
            .and_then(|c| c.replicate_built(&self.config.slot, start, &build))
            .map_err(client_error)
    }

    /// Seeds it: the primary's snapshot, one commit at its timestamp; then
    /// it follows from there on that connection.
    fn seed(self: &Arc<Self>) -> Result<(), String> {
        let mut stream = self.take_seed(false)?;
        // Following on the same connection.
        let me = Arc::clone(self);
        let h = std::thread::Builder::new()
            .name("replica seeded".into())
            .spawn(move || {
                let r = me.apply(&mut stream);
                me.note_end(r);
            })
            .map_err(|e| e.to_string())?;
        *lock(&self.seeded) = Some(h);
        Ok(())
    }

    /// The seed, applied: the connection to follow on.  `over`: over
    /// what the database holds — a history past where its new primary's
    /// forks (gh #57), every key of it deleted in the seed's commit.
    fn take_seed(&self, over: bool) -> Result<nucleus_client::ReplicationStream, String> {
        let mut stream = self.connect(&Start::Seed)?;
        self.seeds.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let (ts, time, restart) = match stream.receive().map_err(client_error)? {
            Message::Seed {
                ts, time, restart, ..
            } => (ts, time, restart),
            other => return Err(format!("the primary sent {other:?} for a seed")),
        };
        let engine = self.db.engine();
        let lsn = engine.log_span().1;
        let mut t = engine.begin_replicated();
        if over {
            // Its commit is at the seed's timestamp, after every one
            // here: once the new primary is past this one's last.
            let last = u64::from(engine.last_commit());
            if ts <= last {
                return Err(format!(
                    "seeding again: the primary's snapshot ({ts}) is not past this replica's last commit ({last}) yet"
                ));
            }
            let keys: Vec<Vec<u8>> = t
                .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
                .map_err(|e| e.to_string())?
                .map(|r| r.map(|(k, _)| k))
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())?;
            for k in keys {
                t.delete(&k).map_err(|e| e.to_string())?;
            }
        }
        loop {
            match stream.receive().map_err(client_error)? {
                Message::Routes(routes) => make_routes(&self.db, &routes)?,
                Message::SeedKeys(pairs) => {
                    for (k, v) in pairs {
                        t.put(&k, &v).map_err(|e| e.to_string())?;
                    }
                }
                Message::SeedEnd => break,
                other => return Err(format!("the primary sent {other:?} in a seed")),
            }
        }
        t.put(
            POSITION_KEY,
            &position_value(restart, ts, &self.config.slot),
        )
        .map_err(|e| e.to_string())?;
        if let Some(id) = self.branch_id {
            t.put(BRANCH_OF_KEY, &id.to_le_bytes())
                .map_err(|e| e.to_string())?;
        }
        // Its history begins here: before, it had nothing (an `AS OF`
        // there read an empty database, §M17.5 R7).
        t.begin_history();
        t.commit_replicated(Timestamp::from(ts), time)
            .map_err(|e| e.to_string())?;
        if over {
            lock(&self.start).take();
            lock(&self.lsns).clear();
            crate::log!(
                "nucleus: replica: seeded again at {ts}: its history went past where its primary's forks"
            );
        }
        self.note_lsn(ts, lsn);
        {
            let mut s = lock(&self.state);
            s.applied = ts;
            s.applied_time = time;
        }
        Ok(stream)
    }

    fn note_end(&self, r: Result<(), String>) {
        let mut s = lock(&self.state);
        s.connected = false;
        s.error = r.err();
    }

    /// Stops following (within a heartbeat: the stream is read to the
    /// next message); [`Replica::follow`] returns once it has.
    pub fn stop(&self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::Release);
        for f in lock(&self.followers).values() {
            f.replica.stop();
        }
    }

    /// The branches' replicas stopped and gone, theirs too (each
    /// returned): those still following end within a heartbeat.
    fn end_followers(&self) -> Vec<Arc<Replica>> {
        let out = self.branch_replicas().into_iter().map(|(_, r)| r).collect();
        let all = std::mem::take(&mut *lock(&self.followers));
        for (_, mut f) in all {
            f.replica.stop();
            if let Some(h) = f.thread.take() {
                let _ = h.join();
            }
        }
        out
    }

    /// The stream's branch's own branches, as the primary told of them,
    /// followed here (§M17.5), each on a stream of its own, logged in to
    /// it.  One made where this copy is now — at its clock then — is made
    /// of this one (constant time) and followed from its log's start;
    /// another is made empty and seeded.  One here the primary no longer
    /// has, or has made again under its name (another id), is dropped
    /// with its own branches.
    fn follow_children(&self, list: &[wire::ChildOf]) -> Result<(), String> {
        let engine = self.db.engine();
        let me = engine.branch_info().id;
        let here = engine.branches();
        let ours = |b: &nucleus_txn::BranchInfo| b.parent == Some(me);
        let mut gone = Vec::new();
        for b in here.iter().filter(|b| ours(b)) {
            let keep = match list.iter().find(|w| w.name == b.name) {
                None => false,
                Some(w) => match lock(&self.followers).get(&b.name) {
                    Some(f) => f.replica.branch_id == Some(w.id),
                    None => {
                        let db = self
                            .db
                            .branch_database(&b.name)
                            .map_err(|e| e.to_string())?;
                        // Its own seed's, or none yet (made empty, not
                        // seeded): a copy made of its parent and not yet
                        // written carries its parent's place.
                        match branch_of(&db)? {
                            Some(id) => id == w.id,
                            None => !is_following(&db)?,
                        }
                    }
                },
            };
            if !keep {
                gone.push(b.clone());
            }
        }
        for b in gone {
            let f = lock(&self.followers).remove(&b.name);
            if let Some(mut f) = f {
                f.replica.stop();
                if let Some(h) = f.thread.take() {
                    let _ = h.join();
                }
            }
            // Its branches first.
            let all = engine.branches();
            let mut under = vec![b.id];
            let mut i = 0;
            while i < under.len() {
                let p = under[i];
                under.extend(all.iter().filter(|x| x.parent == Some(p)).map(|x| x.id));
                i += 1;
            }
            for id in under.iter().rev() {
                if let Some(x) = all.iter().find(|x| x.id == *id) {
                    engine.drop_branch(&x.name).map_err(|e| e.to_string())?;
                }
            }
            crate::log!(
                "nucleus: replica: branch {} dropped, as on the primary",
                b.name
            );
        }
        for w in list {
            if lock(&self.followers).contains_key(&w.name) {
                continue;
            }
            let exists = engine.branches().iter().any(|b| b.name == w.name);
            let last = u64::from(engine.last_commit());
            let (db, start) = if exists {
                (self.db.branch_database(&w.name), None)
            } else if w.made_at == Some(last) {
                // This copy is the primary's branch as the branch was
                // made of it: made the same way here.
                (
                    engine
                        .create_branch(&w.name)
                        .map(|_| ())
                        .map_err(nucleus_kv::Error::from)
                        .and_then(|()| self.db.branch_database(&w.name)),
                    Some((0, last)),
                )
            } else {
                (
                    self.db.create_empty_branch(&w.name, Timestamp::from(0)),
                    None,
                )
            };
            let db = db.map_err(|e| e.to_string())?;
            let on = |c: &nucleus_client::Config| nucleus_client::Config {
                database: w.name.clone(),
                ..c.clone()
            };
            let config = ReplicaConfig {
                primary: on(&self.config.primary),
                slot: self.config.slot.clone(),
                alternates: self.config.alternates.iter().map(on).collect(),
            };
            let r = Self::open_with(db, config, Some(w.id), start)?;
            r.at.store(
                self.at.load(std::sync::atomic::Ordering::Acquire),
                std::sync::atomic::Ordering::Release,
            );
            if let Some(p) = lock(&self.mirror).clone()
                && let Ok(bp) = p.for_branch(&w.name)
            {
                r.keep_slots(bp);
            }
            let thread = {
                let r = Arc::clone(&r);
                std::thread::Builder::new()
                    .name(format!("replica branch {}", w.name))
                    .spawn(move || r.follow())
                    .map_err(|e| e.to_string())?
            };
            lock(&self.followers).insert(
                w.name.clone(),
                Follower {
                    replica: r,
                    thread: Some(thread),
                },
            );
        }
        Ok(())
    }

    /// The seeds it took since it opened.
    pub fn seeds(&self) -> u64 {
        self.seeds.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The branches' replicas now, theirs too.
    pub fn branch_replicas(&self) -> Vec<(String, Arc<Replica>)> {
        let mut out = Vec::new();
        for (n, f) in lock(&self.followers).iter() {
            out.push((n.clone(), Arc::clone(&f.replica)));
            out.extend(f.replica.branch_replicas());
        }
        out
    }

    fn stopped(&self) -> bool {
        self.stopping.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Waits up to `d`, or until stopped: whether it was.
    fn wait(&self, d: Duration) -> bool {
        let until = Instant::now() + d;
        while Instant::now() < until {
            if self.stopped() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20).min(d));
        }
        self.stopped()
    }

    /// Its member granted a primary of `epoch` its lease (gh #33): from
    /// now no commit of an older epoch's primary is applied here (one
    /// being applied is committed first); it follows another member.
    pub fn knows_epoch(&self, epoch: u64) {
        let mut k = lock(&self.known);
        *k = (*k).max(epoch);
    }

    /// Follows the primary until [`Replica::stop`]: from where it is,
    /// again after each failure — from the next member
    /// ([`ReplicaConfig::alternates`]), waiting longer after each round
    /// of them, up to 5 s.  A
    /// replica seeded at [`Replica::start`] follows already: this waits
    /// for that connection to end first.
    pub fn follow(self: &Arc<Self>) {
        self.follow_on();
        self.end_followers();
    }

    fn follow_on(self: &Arc<Self>) {
        let mut wait = Duration::from_millis(100);
        // Told its history went past where its primary's forks: what it
        // holds past the fork is not the new primary's (its old primary's
        // commits while a promotion by hand took place) — seeded again
        // from that primary, as PostgreSQL's pg_rewind would have it
        // rewound (gh #57).
        let mut diverged = false;
        loop {
            while lock(&self.state).connected {
                if self.wait(Duration::from_millis(50)) {
                    break;
                }
            }
            while lock(&self.state).connected {
                std::thread::sleep(Duration::from_millis(20));
            }
            if let Some(h) = lock(&self.seeded).take() {
                let _ = h.join();
            }
            if self.stopped() {
                return;
            }
            let r = (|| {
                let mut stream = match self.position()? {
                    _ if diverged => self.take_seed(true)?,
                    None => self.take_seed(false)?,
                    Some((restart, after, _)) => {
                        let epoch = epoch_of(&epochs(&self.db)?);
                        let system = system_id(&self.db)?;
                        self.connect(&Start::Resume {
                            restart,
                            after,
                            epoch,
                            system,
                        })?
                    }
                };
                diverged = false;
                wait = Duration::from_millis(100);
                self.apply(&mut stream)
            })();
            if let Err(e) = &r {
                let c = self.source();
                crate::log!("nucleus: replica: {}:{}: {e}", c.host, c.port);
            }
            diverged = matches!(&r, Err(e) if e.contains(DIVERGED));
            self.note_end(r);
            // Seeded again from the member that said so.
            if diverged {
                if self.wait(Duration::from_millis(20)) {
                    return;
                }
                continue;
            }
            if !self.next_source() {
                if self.wait(Duration::from_millis(20)) {
                    return;
                }
                continue;
            }
            if self.wait(wait) {
                return;
            }
            wait = (wait * 2).min(Duration::from_secs(5));
        }
    }

    /// Makes this replica the primary (`nucleus promote`, PLAN.md §M17.5
    /// R4): it stops following, takes writes, and starts a new epoch whose
    /// history forks from its old primary's after its last commit
    /// ([`EPOCHS_KEY`]; its position is deleted in the same commit).  Its
    /// old primary must not take writes any more — stopped, or stepping
    /// down once a replica of the new epoch reaches it: what it commits
    /// after the fork is not here.  Its replicas (the other replicas of
    /// the old primary) follow it after being seeded from it.  The new
    /// epoch.
    pub fn promote(&self) -> Result<u64, String> {
        self.promote_to(None)
    }

    /// [`Replica::promote`] to `epoch` (above the database's newest; an
    /// election's), or the next.
    pub fn promote_to(&self, epoch: Option<u64>) -> Result<u64, String> {
        if lock(&self.state).promoted.is_some() {
            return Err("this server was promoted already".into());
        }
        self.stop();
        let until = Instant::now() + Duration::from_secs(10);
        while lock(&self.state).connected {
            if Instant::now() >= until {
                return Err("the replica did not stop following within 10 s".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let engine = self.db.engine();
        // The new epoch written while still a replica, and writes taken
        // only after: a replica of the old primary asking to follow in
        // between would be served as one of this epoch — from where it
        // is in the old primary's log, read in this one's (issue #29).
        let r = (|| {
            let mut t = engine.begin_replicated();
            let mut history = epochs_in(&t)?;
            let epoch = match epoch {
                Some(e) if e > epoch_of(&history) => e,
                Some(e) => {
                    return Err(format!(
                        "epoch {e} is not after the database's {}",
                        epoch_of(&history)
                    ));
                }
                None => epoch_of(&history) + 1,
            };
            let fork = u64::from(engine.last_commit());
            history.push((epoch, fork));
            t.put(EPOCHS_KEY, &epochs_value(&history))
                .map_err(|e| e.to_string())?;
            t.delete(POSITION_KEY).map_err(|e| e.to_string())?;
            t.commit().map_err(|e| e.to_string())?;
            Ok::<_, String>(epoch)
        })();
        match r {
            Ok(epoch) => {
                // Each branch forks too, after its own last commit (its
                // timestamps are its own), its position gone.
                for f in self.end_followers() {
                    if let Err(e) = f.fork_branch(epoch) {
                        crate::log!("nucleus: promoting branch of slot {}: {e}", f.config.slot);
                    }
                }
                // Synchronous before it takes a write, if it was asked to
                // be: turned on after, a commit made in between was
                // answered with no replica holding it (found by CI: the
                // failover test's first commit on the new primary) — and
                // not asked again after (that turned it off when the
                // member had stopped its writes until its lease came).
                if let Some(p) = lock(&self.mirror).clone() {
                    p.promoted();
                }
                engine.set_replica(false);
                lock(&self.state).promoted = Some(epoch);
                crate::log!(
                    "nucleus: promoted: the primary of epoch {epoch} (slot {} left)",
                    self.config.slot
                );
                Ok(epoch)
            }
            Err(e) => Err(format!("promoting: {e}")),
        }
    }

    /// A branch's replica, its server promoted to `epoch`: its history
    /// forks after its last commit, and it keeps no place in the old
    /// primary's log.
    fn fork_branch(&self, epoch: u64) -> Result<(), String> {
        let engine = self.db.engine();
        let mut t = engine.begin_replicated();
        let mut history = epochs_in(&t)?;
        history.push((epoch, u64::from(engine.last_commit())));
        t.put(EPOCHS_KEY, &epochs_value(&history))
            .map_err(|e| e.to_string())?;
        t.delete(POSITION_KEY).map_err(|e| e.to_string())?;
        t.commit().map_err(|e| e.to_string())?;
        lock(&self.state).promoted = Some(epoch);
        Ok(())
    }

    /// Applies the stream's commits until it fails.
    fn apply(&self, stream: &mut nucleus_client::ReplicationStream) -> Result<(), String> {
        lock(&self.state).connected = true;
        lock(&self.state).error = None;
        let engine = self.db.engine();
        // The epoch of the primary sending: the history's here until it
        // says (a heartbeat) or a commit starts a newer (a promotion's).
        let mut epoch = epoch_of(&epochs(&self.db)?);
        // A commit's parts' newer epoch, if they start one.
        let mut parts_epoch: Option<u64> = None;
        let mut open: Option<nucleus_txn::Transaction> = None;
        // Where the log was when the open transaction began.
        let mut open_lsn = 0;
        // What it answers a heartbeat with: its last commit's position.
        let mut at = self
            .position()?
            .map(|(restart, ts, _)| (restart, ts))
            .ok_or_else(|| "the replica has no position".to_string())?;
        loop {
            if self.stopped() {
                return Ok(());
            }
            let m = stream.receive().map_err(client_error)?;
            let heard = micros(SystemTime::now());
            match m {
                Message::Routes(routes) => make_routes(&self.db, &routes)?,
                // (Version 14's: this replica asks for 15.)
                Message::Branches(_) => {}
                Message::Children(list) => self.follow_children(&list)?,
                Message::CommitPart(writes) => {
                    if let Some(e) = starts_epoch(&writes)? {
                        parts_epoch = Some(e);
                    }
                    if open.is_none() {
                        open_lsn = engine.log_span().1;
                    }
                    let t = open.get_or_insert_with(|| engine.begin_replicated());
                    write_all(t, writes)?;
                }
                Message::Commit {
                    ts,
                    time,
                    restart,
                    writes,
                    ..
                } => {
                    let lsn = if open.is_some() {
                        open_lsn
                    } else {
                        engine.log_span().1
                    };
                    let of = match starts_epoch(&writes)? {
                        Some(e) => Some(e),
                        None => parts_epoch.take(),
                    }
                    .map_or(epoch, |e| e.max(epoch));
                    let mut t = open.take().unwrap_or_else(|| engine.begin_replicated());
                    write_all(&mut t, writes)?;
                    // Held until it is committed: a lease granted in a
                    // newer epoch waits, then no older commit comes in.
                    let known = lock(&self.known);
                    if *known > of {
                        return Err(older_epoch(of, *known));
                    }
                    t.put(
                        POSITION_KEY,
                        &position_value(restart, ts, &self.config.slot),
                    )
                    .map_err(|e| e.to_string())?;
                    let mark = self.branch_id.filter(|_| {
                        !self
                            .branch_of_written
                            .load(std::sync::atomic::Ordering::Acquire)
                    });
                    if let Some(id) = mark {
                        t.put(BRANCH_OF_KEY, &id.to_le_bytes())
                            .map_err(|e| e.to_string())?;
                    }
                    // Durable at the heartbeat ending the batch, before
                    // it is said applied: one sync a batch.
                    t.commit_replicated_lazy(Timestamp::from(ts), time)
                        .map_err(|e| e.to_string())?;
                    drop(known);
                    epoch = of;
                    if mark.is_some() {
                        self.branch_of_written
                            .store(true, std::sync::atomic::Ordering::Release);
                        lock(&self.start).take();
                    }
                    self.note_lsn(ts, lsn);
                    {
                        let mut m = lock(&self.marks);
                        while m.front().is_some_and(|&(t, _)| t <= ts) {
                            m.pop_front();
                        }
                    }
                    let mut s = lock(&self.state);
                    s.applied = ts;
                    s.applied_time = time;
                    s.primary_last = s.primary_last.max(ts);
                    s.heard_at = Some(heard);
                    drop(s);
                    at = (restart, ts);
                }
                Message::Heartbeat {
                    ts,
                    now,
                    slots,
                    epoch: theirs,
                } => {
                    epoch = epoch.max(theirs);
                    let known = *lock(&self.known);
                    if known > epoch {
                        return Err(older_epoch(epoch, known));
                    }
                    self.mirror(&slots);
                    {
                        let mut m = lock(&self.marks);
                        if ts > at.1 && m.len() < MARKS && m.back().is_none_or(|&(t, _)| t < ts) {
                            m.push_back((ts, now));
                        }
                    }
                    let mut s = lock(&self.state);
                    s.primary_last = s.primary_last.max(ts);
                    s.primary_now = Some(now);
                    s.heard_at = Some(heard);
                    drop(s);
                    // What it says it applied is durable (a synchronous
                    // commit counts it).
                    self.db.engine().sync_log().map_err(|e| e.to_string())?;
                    stream.applied(at.0, at.1).map_err(client_error)?;
                }
                other => return Err(format!("the primary sent {other:?} while following")),
            }
        }
    }
}

/// The newest epoch a commit's writes start (a promotion's: its epochs
/// written), if they do.
fn starts_epoch(writes: &[wire::Write]) -> Result<Option<u64>, String> {
    match writes.iter().find(|(k, _)| k == EPOCHS_KEY) {
        Some((_, Some(v))) => Ok(Some(epoch_of(&read_epochs(v)?))),
        _ => Ok(None),
    }
}

/// A replica leaving a primary of an older epoch than one its member
/// granted a lease in (gh #33).
fn older_epoch(of: u64, known: u64) -> String {
    format!(
        "this primary is of epoch {of}, and a primary of epoch {known} holds a lease: following another"
    )
}

fn write_all(t: &mut nucleus_txn::Transaction, writes: Vec<wire::Write>) -> Result<(), String> {
    for (k, v) in writes {
        match v {
            Some(v) => t.put(&k, &v),
            None => t.delete(&k),
        }
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// This server's replication, for [`View`]: set once it starts.
static PUBLISHED: Mutex<(Option<Arc<Primary>>, Option<Arc<Replica>>)> = Mutex::new((None, None));

/// The collector of the replication's metrics, once published.
static COLLECTOR: Mutex<Option<nucleus_platform::metrics::Collector>> = Mutex::new(None);

/// Makes this server's primary and replica sides seen in
/// `nc_catalog.replication` and in the metrics (`nucleus_replication_*`,
/// `nucleus_replica_*`, `nucleus_cluster_*` with
/// [`crate::cluster::publish`]).
pub fn publish(primary: Option<Arc<Primary>>, replica: Option<Arc<Replica>>) {
    let any = primary.is_some() || replica.is_some();
    *lock(&PUBLISHED) = (primary, replica);
    if any {
        collect();
    }
}

/// Whether this server and the others speak in the clear beyond this
/// machine (`--insecure`), as the metrics say while it runs.
static IN_THE_CLEAR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Says so.
pub fn in_the_clear() {
    IN_THE_CLEAR.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The replication's metrics collected from now on (once).
pub(crate) fn collect() {
    let mut c = lock(&COLLECTOR);
    if c.is_none() {
        *c = Some(nucleus_platform::metrics::global().collector(|s| {
            let (primary, replica) = lock(&PUBLISHED).clone();
            let member = crate::cluster::published();
            metrics(s, primary.as_ref(), replica.as_ref(), member.as_ref());
        }));
    }
}

/// A replica's link as one end sees it: a row of `nc_catalog.replication`.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    /// `primary` (a slot this server keeps), `stepped down` (one it keeps
    /// unserved) or `replica` (this server following).
    pub role: &'static str,
    /// The slot.
    pub slot: String,
    /// The other end: the replica's address, or the primary's.
    pub peer: Option<String>,
    /// Whether the replica is connected.
    pub connected: bool,
    /// The last commit the replica applied.
    pub applied: u64,
    /// The primary's last commit (as last heard, on a replica).
    pub last: u64,
    /// `last` − `applied`.
    pub lag_commits: u64,
    /// The lag in seconds, when known (0 caught up).
    pub lag_seconds: Option<f64>,
    /// Where the replica reads the primary's log again from (a slot's).
    pub restart_lsn: Option<u64>,
    /// How much of the log the slot holds, in bytes (a slot's).
    pub retained_bytes: Option<u64>,
    /// On a primary, while it seeds the slot's replica: the bytes sent.
    pub seeded_bytes: Option<u64>,
    /// When the other end was last heard (µs since the Unix epoch).
    pub heard_at: Option<u64>,
    /// Why the replica is not following, if it is not.
    pub error: Option<String>,
    /// The database's epoch here.
    pub epoch: Option<u64>,
    /// The branch it replicates (`main`, or another, §M17.5).
    pub branch: String,
}

/// The links of `primary`'s slots and of `replica` (§M17.5 R2, R6).  The
/// lag is in commits (`last` − `applied`) and in seconds: on a replica,
/// from its last commit's time on the primary to the primary's clock when
/// it last heard from it (`None` without commit times); on a primary,
/// since the replica last said what it applied while it is behind.
pub fn links(primary: Option<&Arc<Primary>>, replica: Option<&Arc<Replica>>) -> Vec<Link> {
    let mut out = branch_links(primary, replica, nucleus_kv::MAIN_BRANCH);
    // Each other branch's (§M17.5).
    if let Some(p) = primary {
        let mut all: Vec<(String, Arc<Primary>)> = p
            .branch_primaries()
            .into_iter()
            .map(|b| (b.db.engine().branch_info().name.clone(), b))
            .collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, b) in all {
            out.extend(branch_links(Some(&b), None, &name));
        }
    }
    if let Some(r) = replica {
        for (name, b) in r.branch_replicas() {
            out.extend(branch_links(None, Some(&b), &name));
        }
    }
    out
}

/// The links of one branch's primary and replica.
fn branch_links(
    primary: Option<&Arc<Primary>>,
    replica: Option<&Arc<Replica>>,
    branch: &str,
) -> Vec<Link> {
    let mut out = Vec::new();
    if let Some(p) = primary {
        let engine = p.db.engine();
        let last = u64::from(engine.visible());
        let end = engine.log_span().1;
        let epoch = epochs(&p.db).ok().map(|e| epoch_of(&e));
        // (A primary that stepped down keeps its slots, unserved.)
        let role = if engine.is_replica() {
            "stepped down"
        } else {
            "primary"
        };
        let slots = lock(&p.slots);
        for s in slots.by_name.values() {
            let behind = last.saturating_sub(s.applied);
            // Since the oldest commit it lacks was here (as a heartbeat
            // said it), or none known yet.
            let lag = if behind == 0 {
                Some(0.0)
            } else {
                slots
                    .marks
                    .get(&s.name)
                    .and_then(|m| m.iter().find(|&&(t, _)| t > s.applied))
                    .map(|&(_, at)| at.elapsed().as_secs_f64())
            };
            let lost = slots.lost.get(&s.name).map(|held| {
                format!("dropped: it held {held} bytes of the log, past the cap (--max-slot-log)")
            });
            out.push(Link {
                role,
                slot: s.name.clone(),
                peer: s.peer.clone(),
                connected: s.peer.is_some(),
                applied: s.applied,
                last,
                lag_commits: behind,
                lag_seconds: lag,
                restart_lsn: Some(s.restart),
                retained_bytes: Some(if lost.is_some() || !s.holds() {
                    0
                } else {
                    end.saturating_sub(s.restart)
                }),
                seeded_bytes: slots.seeding.get(&s.name).copied(),
                heard_at: s.acked_at.map(micros),
                error: lost,
                epoch,
                branch: branch.to_string(),
            });
        }
    }
    if let Some(r) = replica.filter(|r| r.state().promoted.is_none()) {
        let s = r.state();
        let behind = s.primary_last.saturating_sub(s.applied);
        // Since the primary had the oldest commit it lacks (as a
        // heartbeat said), by this server's clock.
        let lag = if behind == 0 {
            Some(0.0)
        } else {
            lock(&r.marks)
                .front()
                .map(|&(_, at)| micros(SystemTime::now()).saturating_sub(at) as f64 / 1e6)
        };
        let c = r.source();
        out.push(Link {
            role: "replica",
            slot: r.config.slot.clone(),
            peer: Some(format!("{}:{}", c.host, c.port)),
            connected: s.connected,
            applied: s.applied,
            last: s.primary_last,
            lag_commits: behind,
            lag_seconds: lag,
            restart_lsn: None,
            retained_bytes: None,
            seeded_bytes: None,
            heard_at: s.heard_at,
            error: s.error,
            epoch: epochs(&r.db).ok().map(|e| epoch_of(&e)),
            branch: branch.to_string(),
        });
    }
    out
}

/// The replication's metrics (§M17.5 R6) into `s`: this server's role
/// and epoch, whether it takes writes; each slot's link, the slots
/// dropped for the cap, the commits waiting for replicas (a primary's);
/// its own link (a replica's); its lease (a cluster member's).
pub fn metrics(
    s: &mut nucleus_platform::metrics::Snapshot,
    primary: Option<&Arc<Primary>>,
    replica: Option<&Arc<Replica>>,
    member: Option<&Arc<crate::cluster::Member>>,
) {
    let clear = IN_THE_CLEAR.load(std::sync::atomic::Ordering::Relaxed);
    s.gauge(
        "nucleus_replication_unencrypted",
        "1 while this server and the others speak in the clear beyond this machine.",
        &[],
        if clear { 1.0 } else { 0.0 },
    );
    let db = primary
        .map(|p| &p.db)
        .or(replica.map(|r| &r.db))
        .or(member.and_then(|m| m.database()));
    if let Some(m) = member {
        let st = m.status();
        s.gauge(
            "nucleus_cluster_epoch",
            "The newest epoch this cluster member knows.",
            &[],
            st.epoch as f64,
        );
        for r in m.members().into_iter().filter(|r| !r.itself) {
            s.gauge(
                "nucleus_cluster_member_answered_seconds",
                "Seconds since the member last answered this one (+Inf: never).",
                &[("member", &r.name)],
                r.answered_at.map_or(f64::INFINITY, |t| {
                    t.elapsed().map_or(0.0, |d| d.as_secs_f64())
                }),
            );
        }
    }
    let Some(db) = db else {
        if let Some(m) = member {
            // A witness: no data, a vote.
            s.gauge(
                "nucleus_replication_role",
                "This server's role (1 for the one it has).",
                &[("role", &m.status().role)],
                1.0,
            );
        }
        return;
    };
    let engine = db.engine();
    let following = replica.is_some_and(|r| r.state().promoted.is_none());
    let role = match member {
        Some(m) => m.status().role,
        None if following => "replica".into(),
        None if engine.is_replica() => "stepped down".into(),
        None => "primary".into(),
    };
    s.gauge(
        "nucleus_replication_role",
        "This server's role (1 for the one it has).",
        &[("role", &role)],
        1.0,
    );
    s.gauge(
        "nucleus_replication_writable",
        "1 while this server takes writes (a primary, leased in a cluster).",
        &[],
        if engine.is_replica() { 0.0 } else { 1.0 },
    );
    if let Ok(e) = epochs(db) {
        s.gauge(
            "nucleus_replication_epoch",
            "The database's epoch: the promotions in its history.",
            &[],
            epoch_of(&e) as f64,
        );
    }
    // (The main branch's: a branch's links are in nc_catalog.replication.)
    for l in branch_links(primary, replica, nucleus_kv::MAIN_BRANCH) {
        if l.role == "replica" {
            s.gauge(
                "nucleus_replica_connected",
                "1 while this replica is connected to its primary.",
                &[],
                f64::from(u8::from(l.connected)),
            );
            s.gauge(
                "nucleus_replica_lag_commits",
                "The commits the primary has that this replica has not applied.",
                &[],
                l.lag_commits as f64,
            );
            if let Some(v) = l.lag_seconds {
                s.gauge(
                    "nucleus_replica_lag_seconds",
                    "How far behind its primary this replica is, in time.",
                    &[],
                    v,
                );
            }
            if let Some(at) = l.heard_at {
                s.gauge(
                    "nucleus_replica_heard_seconds",
                    "Seconds since this replica last heard from its primary.",
                    &[],
                    micros(SystemTime::now()).saturating_sub(at) as f64 / 1e6,
                );
            }
            continue;
        }
        let labels = [("slot", l.slot.as_str())];
        s.gauge(
            "nucleus_replication_slot_connected",
            "1 while the slot's replica is connected.",
            &labels,
            f64::from(u8::from(l.connected)),
        );
        s.gauge(
            "nucleus_replication_slot_lag_commits",
            "The commits the slot's replica has not applied.",
            &labels,
            l.lag_commits as f64,
        );
        if let Some(v) = l.lag_seconds {
            s.gauge(
                "nucleus_replication_slot_lag_seconds",
                "Seconds since the slot's replica, behind, last said what it applied.",
                &labels,
                v,
            );
        }
        s.gauge(
            "nucleus_replication_slot_retained_bytes",
            "The bytes of the log the slot holds.",
            &labels,
            l.retained_bytes.unwrap_or(0) as f64,
        );
    }
    if let Some(p) = primary {
        s.gauge(
            "nucleus_replication_slot_cap_bytes",
            "The most of the log a slot may hold (--max-slot-log; 0: no cap).",
            &[],
            p.max_retained.load(std::sync::atomic::Ordering::Acquire) as f64,
        );
        s.counter(
            "nucleus_replication_slots_lost_total",
            "Slots dropped for holding more of the log than the cap (--max-slot-log).",
            &[],
            p.lost_total(),
        );
        let k = p.sync_replicas.load(std::sync::atomic::Ordering::Acquire);
        s.gauge(
            "nucleus_replication_sync_replicas",
            "The replicas a commit waits for (0: asynchronous).",
            &[],
            k as f64,
        );
        let (waiting, oldest) = engine.waiting_for_replicas();
        s.gauge(
            "nucleus_replication_sync_waiting_commits",
            "Commits waiting for replicas now.",
            &[],
            waiting as f64,
        );
        s.gauge(
            "nucleus_replication_sync_wait_seconds",
            "How long the oldest commit waiting for replicas has waited (0: none).",
            &[],
            oldest.map_or(0.0, |d| d.as_secs_f64()),
        );
    }
    if let Some(m) = member {
        let st = m.status();
        s.gauge(
            "nucleus_cluster_leased",
            "1 while this member, a primary, holds its lease.",
            &[],
            f64::from(u8::from(st.leased)),
        );
    }
}

/// `nc_catalog.replication`: a row for each slot this server keeps as a
/// primary (`role` `primary`), and one for itself when it is a replica
/// (`role` `replica`) — [`links`].
#[derive(Debug)]
pub struct View;

impl nucleus_sql::ext::CatalogView for View {
    fn schema(&self) -> &str {
        "nc_catalog"
    }

    fn name(&self) -> &str {
        "replication"
    }

    fn columns(&self) -> Vec<(String, nucleus_sql::DataType)> {
        use nucleus_sql::DataType as T;
        [
            ("role", T::Text),
            ("slot", T::Text),
            ("peer", T::Text),
            ("connected", T::Bool),
            ("applied", T::BigInt),
            ("last", T::BigInt),
            ("lag_commits", T::BigInt),
            ("lag_seconds", T::Float),
            ("restart_lsn", T::BigInt),
            ("heard_at", T::TimestampTz),
            ("error", T::Text),
            ("epoch", T::BigInt),
            ("retained_bytes", T::BigInt),
            ("branch", T::Text),
            ("seeded_bytes", T::BigInt),
        ]
        .into_iter()
        .map(|(n, t)| (n.to_string(), t))
        .collect()
    }

    fn rows(
        &self,
        _cx: &nucleus_sql::ext::CallContext<'_>,
    ) -> nucleus_sql::Result<Vec<nucleus_sql::Row>> {
        use nucleus_sql::Value as V;
        let (primary, replica) = lock(&PUBLISHED).clone();
        let int = |n: u64| V::Int(i64::try_from(n).unwrap_or(i64::MAX));
        let opt = |n: Option<u64>| n.map_or(V::Null, int);
        let tstz = |us: Option<u64>| {
            us.map_or(V::Null, |us| {
                V::TimestampTz(
                    i64::try_from(us).unwrap_or(i64::MAX)
                        - nucleus_sql::datetime::UNIX_TO_PG_MICROS,
                )
            })
        };
        Ok(links(primary.as_ref(), replica.as_ref())
            .into_iter()
            .map(|l| {
                vec![
                    V::Text(l.role.into()),
                    V::Text(l.slot),
                    l.peer.map_or(V::Null, V::Text),
                    V::Bool(l.connected),
                    int(l.applied),
                    int(l.last),
                    int(l.lag_commits),
                    l.lag_seconds.map_or(V::Null, V::Float),
                    opt(l.restart_lsn),
                    tstz(l.heard_at),
                    l.error.map_or(V::Null, V::Text),
                    opt(l.epoch),
                    opt(l.retained_bytes),
                    V::Text(l.branch),
                    opt(l.seeded_bytes),
                ]
            })
            .collect())
    }
}

/// `nc_drop_slot(name)`: drops a replica's slot on this primary — the log
/// held for it no longer (PostgreSQL's `pg_drop_replication_slot`) — not
/// while its replica is connected; whether there was one.  Its replica, if
/// it comes back, must be seeded again.  A superuser's.
pub struct DropSlot;

impl nucleus_sql::ext::ScalarFunction for DropSlot {
    fn name(&self) -> &str {
        "nc_drop_slot"
    }

    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        1..=1
    }

    fn resolve(
        &self,
        _: &[nucleus_sql::ext::ArgInfo],
    ) -> nucleus_sql::Result<nucleus_sql::ext::Signature> {
        Ok(nucleus_sql::ext::Signature::new(
            vec![nucleus_sql::ext::Arg::Convert(nucleus_sql::DataType::Text)],
            nucleus_sql::ext::Returns::Type(Some(nucleus_sql::DataType::Bool)),
        ))
    }

    fn call(
        &self,
        _: &nucleus_sql::ext::CallContext<'_>,
        args: &[nucleus_sql::Value],
    ) -> nucleus_sql::Result<nucleus_sql::Value> {
        nucleus_sql::ext::require_superuser("nc_drop_slot()")?;
        let name = match args.first() {
            Some(nucleus_sql::Value::Text(t)) => t.clone(),
            _ => return Ok(nucleus_sql::Value::Null),
        };
        let Some(p) = lock(&PUBLISHED).0.clone() else {
            return Err(nucleus_sql::Error::prerequisite(
                "this server keeps no replicas' slots (start it with --replication)",
            ));
        };
        p.drop_slot(&name)
            .map(nucleus_sql::Value::Bool)
            .map_err(|e| nucleus_sql::Error::prerequisite(e.to_string()))
    }
}

/// `nc_promote()`: makes this server, a replica, the primary of a new
/// epoch ([`Replica::promote`]); the epoch.  A superuser's.
pub struct Promote;

impl nucleus_sql::ext::ScalarFunction for Promote {
    fn name(&self) -> &str {
        "nc_promote"
    }

    fn arity(&self) -> std::ops::RangeInclusive<usize> {
        0..=0
    }

    fn resolve(
        &self,
        _: &[nucleus_sql::ext::ArgInfo],
    ) -> nucleus_sql::Result<nucleus_sql::ext::Signature> {
        Ok(nucleus_sql::ext::Signature::new(
            vec![],
            nucleus_sql::ext::Returns::Type(Some(nucleus_sql::DataType::BigInt)),
        ))
    }

    fn call(
        &self,
        _: &nucleus_sql::ext::CallContext<'_>,
        _: &[nucleus_sql::Value],
    ) -> nucleus_sql::Result<nucleus_sql::Value> {
        nucleus_sql::ext::require_superuser("nc_promote()")?;
        let Some(r) = lock(&PUBLISHED).1.clone() else {
            return Err(nucleus_sql::Error::prerequisite(
                "this server is not a replica: there is nothing to promote",
            ));
        };
        let epoch = r.promote().map_err(nucleus_sql::Error::prerequisite)?;
        Ok(nucleus_sql::Value::Int(
            i64::try_from(epoch).unwrap_or(i64::MAX),
        ))
    }
}
