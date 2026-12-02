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

/// A commit's writes go in parts of about this many bytes.
const PART_BYTES: usize = 4 << 20;
/// A seed's keys go in messages of about this many bytes.
const SEED_BYTES: usize = 1 << 20;
/// With no commit to send for this long, the primary says it is there.
const HEARTBEAT: Duration = Duration::from_secs(1);
/// Heartbeats sent after batches of commits and not answered yet, at most.
const WINDOW: usize = 4;
/// The slots' file is rewritten at most this often for acknowledgements
/// (at once when a slot is made or dropped).
const SAVE_EVERY: Duration = Duration::from_secs(1);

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
}

#[derive(Debug, Default)]
struct Slots {
    by_name: BTreeMap<String, Slot>,
    saved_at: Option<Instant>,
    dirty: bool,
}

/// A primary's side of replication: its slots and the streams it serves.
pub struct Primary {
    db: Database,
    path: PathBuf,
    slots: Mutex<Slots>,
    /// How many replicas must have a commit before it is visible and
    /// answered ([`Primary::set_sync_replicas`]; 0: none).
    sync_replicas: std::sync::atomic::AtomicUsize,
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
        let path = dir.join(SLOTS_FILE);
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
                    let mut f = line.split(' ');
                    let (Some(name), Some(restart), Some(applied), None) =
                        (f.next(), f.next(), f.next(), f.next())
                    else {
                        return Err(bad());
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
        Ok(Arc::new(Self {
            db,
            path,
            slots: Mutex::new(slots),
            sync_replicas: std::sync::atomic::AtomicUsize::new(0),
        }))
    }

    /// Synchronous replication (§M17.5 R3): a commit is visible, and its
    /// client answered, once `k` replicas have applied it durably — any
    /// `k` of the slots (PostgreSQL's `ANY k`); 0 turns it off.  With
    /// fewer than `k` replicas, commits wait.
    pub fn set_sync_replicas(&self, k: usize) {
        self.sync_replicas
            .store(k, std::sync::atomic::Ordering::Release);
        self.db.engine().require_replicas(k > 0);
        self.note_replicated(&lock(&self.slots));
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
    /// held for it no longer.  Whether there was one.
    pub fn drop_slot(&self, name: &str) -> io::Result<bool> {
        let mut slots = lock(&self.slots);
        match slots.by_name.get(name) {
            None => return Ok(false),
            Some(s) if s.peer.is_some() => {
                return Err(io::Error::other(format!(
                    "slot {name} is in use by a connected replica"
                )));
            }
            Some(_) => {}
        }
        let s = slots.by_name.remove(name).expect("there");
        self.db.engine().hold_log(s.id, None);
        self.save(&mut slots)
    }

    /// Writes the slots' file (a new file, renamed over the old).
    fn save(&self, slots: &mut Slots) -> io::Result<bool> {
        let mut text = String::new();
        for s in slots.by_name.values() {
            text.push_str(&format!("{} {} {}\n", s.name, s.restart, s.applied));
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

    /// A replica said what it applied: the log held from there.
    fn applied(&self, name: &str, restart: u64, ts: u64) {
        let mut slots = lock(&self.slots);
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
    fn take_slot(&self, name: &str, peer: &str) -> Result<u64, (&'static str, String)> {
        let mut slots = lock(&self.slots);
        if let Some(s) = slots.by_name.get_mut(name) {
            if s.peer.is_some() {
                return Err(("55006", format!("slot {name} is in use by another replica")));
            }
            s.peer = Some(peer.to_string());
            return Ok(s.id);
        }
        let id = slots.by_name.values().map(|s| s.id).max().unwrap_or(0) + 1;
        slots.by_name.insert(
            name.to_string(),
            Slot {
                name: name.to_string(),
                id,
                restart: 0,
                applied: 0,
                peer: Some(peer.to_string()),
                sent: 0,
                acked_at: None,
            },
        );
        Ok(id)
    }

    fn release(&self, name: &str) {
        let mut slots = lock(&self.slots);
        if let Some(s) = slots.by_name.get_mut(name) {
            s.peer = None;
        }
        if slots.dirty {
            let _ = self.save(&mut slots);
        }
    }

    /// Serves a replica on a connection that asked with `L` (`body`):
    /// until it goes, or the stream fails.
    pub fn serve<R, W>(
        self: &Arc<Self>,
        body: &[u8],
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
        let peer = peer.map_or_else(|| "local".to_string(), |p| p.to_string());
        let id = match self.take_slot(&name, &peer) {
            Ok(id) => id,
            Err((code, message)) => {
                out.write_all(&error_frame(code, &message, ""))?;
                return out.flush();
            }
        };
        let r = self.stream(&name, id, start, input, out);
        self.release(&name);
        r
    }

    fn stream<R, W>(
        self: &Arc<Self>,
        name: &str,
        id: u64,
        start: Start,
        input: &mut BufReader<R>,
        out: &mut W,
    ) -> io::Result<()>
    where
        R: Read,
        W: Write,
    {
        let engine = self.db.engine();
        let failed = |out: &mut W, code: &str, message: String, hint: &str| {
            out.write_all(&error_frame(code, &message, hint))?;
            out.flush()
        };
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
                    if let Some(slot) = slots.by_name.get_mut(name) {
                        slot.restart = l;
                        slot.applied = s.into();
                        slot.sent = s.into();
                    }
                    self.save(&mut slots)?;
                }
                self.seed(s, l, out)?;
                engine.read_commits(l, s)
            }
            Start::Resume { restart, after } => {
                if !self.db.engine().is_replicating() {
                    return failed(
                        out,
                        "55000",
                        "this database serves no replicas".into(),
                        "start the server with --replication",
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
                engine.read_commits(restart, Timestamp::from(after))
            }
        };
        // Each batch of commits ends with a heartbeat the replica answers
        // with what it applied; at most `WINDOW` unanswered (so a replica
        // that applies slowly slows the stream, not the primary's memory),
        // and when there is nothing to send, one a second, answered before
        // the next.  One thread: the connection may be TLS.
        let mut unanswered = 0;
        let mut quiet_since = Instant::now();
        loop {
            // With answers due, a short look for more commits: when there
            // are none, the answers are read at once (a synchronous
            // commit waits for them).
            let wait = if unanswered > 0 {
                Duration::from_millis(1)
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
            for r in reads {
                self.send_commit(name, r, out)?;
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
            if !sent && quiet_since.elapsed() < HEARTBEAT {
                continue;
            }
            let (k, b) = wire::encode(&Message::Heartbeat {
                ts: engine.last_commit().into(),
                now: micros(SystemTime::now()),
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
    fn seed<W: Write>(&self, s: Timestamp, l: u64, out: &mut W) -> io::Result<()> {
        let engine = self.db.engine();
        let to_io = |e: nucleus_txn::Error| io::Error::other(e.to_string());
        let (k, b) = wire::encode(&Message::Seed {
            ts: s.into(),
            time: engine.commit_time(s).map_err(to_io)?,
            restart: l,
        });
        out.write_all(&frame(k, &b))?;
        let txn = engine.begin_seed(s).map_err(to_io)?;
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
                bytes = 0;
            }
        }
        if !pairs.is_empty() {
            let (kind, b) = wire::encode(&Message::SeedKeys(pairs));
            out.write_all(&frame(kind, &b))?;
        }
        let (kind, b) = wire::encode(&Message::SeedEnd);
        out.write_all(&frame(kind, &b))?;
        out.flush()
    }

    /// A commit, its writes in parts when large (`g`…, `G`).
    fn send_commit<W: Write>(&self, name: &str, r: Decoded, out: &mut W) -> io::Result<()> {
        let ts = u64::from(r.commit.ts);
        let mut writes = r.commit.writes;
        let mut bytes = 0;
        let mut cut = 0;
        for (i, (k, v)) in writes.iter().enumerate() {
            bytes += k.len() + v.as_ref().map_or(0, Vec::len) + 9;
            if bytes >= PART_BYTES {
                let part: Vec<_> = writes[cut..=i].to_vec();
                let (k, b) = wire::encode(&Message::CommitPart(part));
                out.write_all(&frame(k, &b))?;
                cut = i + 1;
                bytes = 0;
            }
        }
        let last = writes.split_off(cut);
        let (k, b) = wire::encode(&Message::Commit {
            ts,
            time: r.commit.time,
            end: r.end,
            restart: r.restart,
            writes: last,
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
}

/// A replica's side: a database that follows its primary.
pub struct Replica {
    db: Database,
    config: ReplicaConfig,
    state: Mutex<ReplicaState>,
    /// [`Replica::stop`] was called.
    stopping: std::sync::atomic::AtomicBool,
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

fn client_error(e: nucleus_client::Error) -> String {
    e.to_string()
}

impl Replica {
    /// Makes `db` a replica of the primary `config` names: seeded first
    /// when it is new (it must hold nothing then), its transactions read
    /// only from now on.  [`Replica::follow`] then follows the primary.
    pub fn start(db: Database, config: ReplicaConfig) -> Result<Arc<Self>, String> {
        if !valid_slot(&config.slot) {
            return Err(format!("{:?} is not a slot's name", config.slot));
        }
        db.engine().set_replica(true);
        let me = Arc::new(Self {
            db,
            config,
            state: Mutex::new(ReplicaState::default()),
            stopping: std::sync::atomic::AtomicBool::new(false),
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
                me.seed()?;
            }
        }
        Ok(me)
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

    fn connect(&self, start: &Start) -> Result<nucleus_client::ReplicationStream, String> {
        nucleus_client::Client::connect(self.config.primary.clone())
            .and_then(|c| c.replicate(&self.config.slot, start))
            .map_err(client_error)
    }

    /// Seeds it: the primary's snapshot, one commit at its timestamp; then
    /// it follows from there on that connection.
    fn seed(self: &Arc<Self>) -> Result<(), String> {
        let mut stream = self.connect(&Start::Seed)?;
        let (ts, time, restart) = match stream.receive().map_err(client_error)? {
            Message::Seed { ts, time, restart } => (ts, time, restart),
            other => return Err(format!("the primary sent {other:?} for a seed")),
        };
        let engine = self.db.engine();
        let mut t = engine.begin_replicated();
        loop {
            match stream.receive().map_err(client_error)? {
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
        t.commit_replicated(Timestamp::from(ts), time)
            .map_err(|e| e.to_string())?;
        {
            let mut s = lock(&self.state);
            s.applied = ts;
            s.applied_time = time;
        }
        // Following on the same connection.
        let me = Arc::clone(self);
        std::thread::Builder::new()
            .name("replica seeded".into())
            .spawn(move || {
                let r = me.apply(&mut stream);
                me.note_end(r);
            })
            .map_err(|e| e.to_string())?;
        Ok(())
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

    /// Follows the primary until [`Replica::stop`]: from where it is,
    /// again after each failure (waiting longer each time, up to 5 s).  A
    /// replica seeded at [`Replica::start`] follows already: this waits
    /// for that connection to end first.
    pub fn follow(self: &Arc<Self>) {
        let mut wait = Duration::from_millis(100);
        loop {
            while lock(&self.state).connected {
                if self.wait(Duration::from_millis(50)) {
                    break;
                }
            }
            while lock(&self.state).connected {
                std::thread::sleep(Duration::from_millis(20));
            }
            if self.stopped() {
                return;
            }
            let r = (|| {
                let (restart, after, _) = self
                    .position()?
                    .ok_or_else(|| "the replica has no position".to_string())?;
                let mut stream = self.connect(&Start::Resume { restart, after })?;
                wait = Duration::from_millis(100);
                self.apply(&mut stream)
            })();
            if let Err(e) = &r {
                crate::log!("nucleus: replica: {e}");
            }
            self.note_end(r);
            if self.wait(wait) {
                return;
            }
            wait = (wait * 2).min(Duration::from_secs(5));
        }
    }

    /// Applies the stream's commits until it fails.
    fn apply(&self, stream: &mut nucleus_client::ReplicationStream) -> Result<(), String> {
        lock(&self.state).connected = true;
        lock(&self.state).error = None;
        let engine = self.db.engine();
        let mut open: Option<nucleus_txn::Transaction> = None;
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
                Message::CommitPart(writes) => {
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
                    let mut t = open.take().unwrap_or_else(|| engine.begin_replicated());
                    write_all(&mut t, writes)?;
                    t.put(
                        POSITION_KEY,
                        &position_value(restart, ts, &self.config.slot),
                    )
                    .map_err(|e| e.to_string())?;
                    t.commit_replicated(Timestamp::from(ts), time)
                        .map_err(|e| e.to_string())?;
                    let mut s = lock(&self.state);
                    s.applied = ts;
                    s.applied_time = time;
                    s.primary_last = s.primary_last.max(ts);
                    s.heard_at = Some(heard);
                    drop(s);
                    at = (restart, ts);
                }
                Message::Heartbeat { ts, now } => {
                    let mut s = lock(&self.state);
                    s.primary_last = s.primary_last.max(ts);
                    s.primary_now = Some(now);
                    s.heard_at = Some(heard);
                    drop(s);
                    stream.applied(at.0, at.1).map_err(client_error)?;
                }
                other => return Err(format!("the primary sent {other:?} while following")),
            }
        }
    }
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

/// Makes this server's primary and replica sides seen in
/// `nc_catalog.replication`.
pub fn publish(primary: Option<Arc<Primary>>, replica: Option<Arc<Replica>>) {
    *lock(&PUBLISHED) = (primary, replica);
}

/// `nc_catalog.replication`: a row for each slot this server keeps as a
/// primary (`role` `primary`), and one for itself when it is a replica
/// (`role` `replica`).  The lag is in commits (`last` − `applied`) and in
/// seconds: on a replica, from its last commit's time on the primary to
/// the primary's clock when it last heard from it (`NULL` without commit
/// times); on a primary, since the replica last said what it applied
/// while it is behind.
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
        let text = |s: Option<String>| s.map_or(V::Null, V::Text);
        let tstz = |us: Option<u64>| {
            us.map_or(V::Null, |us| {
                V::TimestampTz(
                    i64::try_from(us).unwrap_or(i64::MAX)
                        - nucleus_sql::datetime::UNIX_TO_PG_MICROS,
                )
            })
        };
        let mut rows = Vec::new();
        if let Some(p) = primary {
            let last = u64::from(p.db.engine().visible());
            for s in p.slots() {
                let behind = last.saturating_sub(s.applied);
                let lag = match (behind, s.acked_at) {
                    (0, _) => V::Float(0.0),
                    (_, Some(t)) => V::Float(t.elapsed().map_or(0.0, |d| d.as_secs_f64())),
                    (_, None) => V::Null,
                };
                rows.push(vec![
                    V::Text("primary".into()),
                    V::Text(s.name.clone()),
                    text(s.peer.clone()),
                    V::Bool(s.peer.is_some()),
                    int(s.applied),
                    int(last),
                    int(behind),
                    lag,
                    int(s.restart),
                    tstz(s.acked_at.map(micros)),
                    V::Null,
                ]);
            }
        }
        if let Some(r) = replica {
            let s = r.state();
            let behind = s.primary_last.saturating_sub(s.applied);
            let lag = match (behind, s.applied_time, s.primary_now) {
                (0, _, _) => V::Float(0.0),
                (_, Some(at), Some(now)) => V::Float(now.saturating_sub(at) as f64 / 1e6),
                _ => V::Null,
            };
            let c = &r.config.primary;
            rows.push(vec![
                V::Text("replica".into()),
                V::Text(r.config.slot.clone()),
                V::Text(format!("{}:{}", c.host, c.port)),
                V::Bool(s.connected),
                int(s.applied),
                int(s.primary_last),
                int(behind),
                lag,
                V::Null,
                tstz(s.heard_at),
                text(s.error),
            ]);
        }
        Ok(rows)
    }
}
