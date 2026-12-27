// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A cluster's members (PLAN.md §M17.5 R4c): automatic failover.
//!
//! The members — a primary, its replicas and a witness (a member without
//! data) — are named on each.  A member votes once per epoch, for a
//! candidate at least as far as itself, and never within a lease of
//! hearing from a primary — a vote it gave counts as hearing one, as does
//! standing itself; the primary takes writes only while a majority
//! granted it its lease within the last lease (a member elected asks at
//! once), and lets go of the commits waiting for replicas once it does
//! not; a replica that has not heard from its primary for two leases
//! stands for the next epoch and, with a majority's votes, promotes
//! itself (Raft's elections and leader leases over the epochs of
//! [`crate::replication`]).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nucleus_kv::Database;
use nucleus_wire::cluster::{Reply, Request};

use crate::replication::{self, Primary, Replica};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// This server's member, for the metrics and `nc_catalog.cluster`.
static PUBLISHED: Mutex<Option<Arc<Member>>> = Mutex::new(None);

/// Makes this server's member seen in the metrics (§M17.5 R6).
pub fn publish(member: Option<Arc<Member>>) {
    let any = member.is_some();
    *lock(&PUBLISHED) = member;
    if any {
        replication::collect();
    }
}

/// This server's member, if published.
pub fn published() -> Option<Arc<Member>> {
    lock(&PUBLISHED).clone()
}

/// What a member's vote is kept in, beside its database.
pub const VOTE_FILE: &str = "cluster-vote";

/// A replaced primary's way back (`--rejoin`, §M17.5 R7): what its
/// directory says it is to do when it starts.
pub const REJOIN_FILE: &str = "cluster-rejoin";

/// What [`REJOIN_FILE`] says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejoin {
    /// Nothing: as the command line says.
    No,
    /// Replaced by this epoch: its database set aside
    /// ([`set_aside`]) before it is opened.
    SetAside(u64),
    /// A replica of the cluster's primary — seeded when empty — until it
    /// is promoted.
    Follow,
}

/// What directory `dir` is to do when its server starts ([`REJOIN_FILE`]).
pub fn rejoin_state(dir: &Path) -> io::Result<Rejoin> {
    let text = match std::fs::read_to_string(dir.join(REJOIN_FILE)) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Rejoin::No),
        Err(e) => return Err(e),
    };
    let t = text.trim();
    if t == "follow" {
        return Ok(Rejoin::Follow);
    }
    t.strip_prefix("set aside ")
        .and_then(|e| e.parse().ok())
        .map(Rejoin::SetAside)
        .ok_or_else(|| io::Error::other(format!("{}: unreadable: {t:?}", REJOIN_FILE)))
}

/// Writes what directory `dir` is to do when its server starts next
/// (`None`: as the command line says).
pub fn mark_rejoin(dir: &Path, what: Rejoin) -> io::Result<()> {
    let path = dir.join(REJOIN_FILE);
    let text = match what {
        Rejoin::No => {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        Rejoin::SetAside(epoch) => format!("set aside {epoch}\n"),
        Rejoin::Follow => "follow\n".into(),
    };
    let tmp = dir.join(format!("{REJOIN_FILE}.tmp"));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Sets a replaced primary's directory aside — renamed `<dir>.forked-<epoch>`
/// (`-2`, `-3`, … should that be taken), whatever it committed after the
/// fork kept there — and makes `dir` anew, holding only its vote (a
/// member votes once per epoch, whatever its database) and
/// [`Rejoin::Follow`].  Where it was set aside.  (A volume of its own is
/// not renamed: what is in it is moved to `beside/` within.)
pub fn set_aside(dir: &Path, epoch: u64) -> io::Result<PathBuf> {
    let fs = nucleus_platform::real::RealFs::new(Default::default());
    if let Some(stem) = nucleus_platform::beside::inside(&fs, dir) {
        return set_aside_within(dir, &stem, epoch);
    }
    let d = dir.to_string_lossy();
    let d = d.trim_end_matches(['/', '\\']);
    let mut to = PathBuf::from(format!("{d}.forked-{epoch}"));
    let mut n = 1;
    while to.exists() {
        n += 1;
        to = PathBuf::from(format!("{d}.forked-{epoch}-{n}"));
    }
    std::fs::rename(dir, &to)?;
    std::fs::create_dir(dir)?;
    match std::fs::copy(to.join(VOTE_FILE), dir.join(VOTE_FILE)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let _ = std::fs::remove_file(to.join(REJOIN_FILE));
    mark_rejoin(dir, Rejoin::Follow)?;
    Ok(to)
}

/// [`set_aside`] within `dir`, one name after another: cut short, it goes
/// on where it was, for the mark to do it goes last.
fn set_aside_within(dir: &Path, stem: &Path, epoch: u64) -> io::Result<PathBuf> {
    let named = |end: &str| PathBuf::from(format!("{}.forked-{end}", stem.display()));
    let moving = named(&format!("{epoch}.moving"));
    let mut to = named(&epoch.to_string());
    let mut last = to.clone();
    let mut n = 1;
    while to.exists() {
        n += 1;
        last = std::mem::replace(&mut to, named(&format!("{epoch}-{n}")));
    }
    let mut names = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let name = e?.file_name();
        if name != nucleus_platform::beside::INSIDE && name != REJOIN_FILE && name != VOTE_FILE {
            names.push(name);
        }
    }
    if !names.is_empty() || moving.exists() {
        std::fs::create_dir_all(&moving)?;
        for name in names {
            std::fs::rename(dir.join(&name), moving.join(&name))?;
        }
        match std::fs::copy(dir.join(VOTE_FILE), moving.join(VOTE_FILE)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        std::fs::rename(&moving, &to)?;
        last = to;
    }
    mark_rejoin(dir, Rejoin::Follow)?;
    Ok(last)
}

/// The members and the lease.
#[derive(Clone, Debug)]
pub struct ClusterConfig {
    /// This member's name (a replica's: its slot).
    pub name: String,
    /// The other members: each name and how to reach it (a superuser).
    pub peers: Vec<(String, nucleus_client::Config)>,
    /// How long a majority's yes lets a primary take writes.
    pub lease: Duration,
}

/// What a member knows.
#[derive(Clone, Debug, Default)]
struct State {
    /// The newest epoch it voted for or granted a lease in.
    epoch: u64,
    /// The database's identity (a witness learns it from the first
    /// request).
    system: u64,
    /// When it last granted a primary its lease.
    heard: Option<Instant>,
}

/// A member's view of itself, for tests and `nc_catalog`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemberStatus {
    /// `primary`, `replica`, `witness`, `candidate` or `stepped down`.
    pub role: String,
    /// The newest epoch it knows.
    pub epoch: u64,
    /// A primary: whether it holds its lease (takes writes).
    pub leased: bool,
}

/// A member as another knows it (`nc_catalog.cluster`).
#[derive(Clone, Debug, PartialEq)]
pub struct MemberRow {
    /// Its name.
    pub name: String,
    /// How it is reached (the member's own row: `None`).
    pub host: Option<String>,
    /// The port.
    pub port: Option<u16>,
    /// The member asked.
    pub itself: bool,
    /// Its role (its own row only: the others are asked for theirs).
    pub role: Option<String>,
    /// The newest epoch it knows; another's: the one it last answered
    /// with (0: none yet).
    pub epoch: u64,
    /// A primary's lease (its own row only).
    pub leased: Option<bool>,
    /// When another last answered this one.
    pub answered_at: Option<SystemTime>,
}

/// `nc_catalog.cluster`: the members of this server's cluster as it knows
/// them ([`Member::members`]); empty outside a cluster.  What `nucleus
/// cluster status` starts from.
#[derive(Debug)]
pub struct View;

impl nucleus_sql::ext::CatalogView for View {
    fn schema(&self) -> &str {
        "nc_catalog"
    }

    fn name(&self) -> &str {
        "cluster"
    }

    fn columns(&self) -> Vec<(String, nucleus_sql::DataType)> {
        use nucleus_sql::DataType as T;
        [
            ("name", T::Text),
            ("host", T::Text),
            ("port", T::Integer),
            ("self", T::Bool),
            ("role", T::Text),
            ("epoch", T::BigInt),
            ("leased", T::Bool),
            ("answered_at", T::TimestampTz),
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
        let Some(m) = published() else {
            return Ok(Vec::new());
        };
        Ok(m.members()
            .into_iter()
            .map(|r| {
                vec![
                    V::Text(r.name),
                    r.host.map_or(V::Null, V::Text),
                    r.port.map_or(V::Null, |p| V::Int(i64::from(p))),
                    V::Bool(r.itself),
                    r.role.map_or(V::Null, V::Text),
                    V::Int(i64::try_from(r.epoch).unwrap_or(i64::MAX)),
                    r.leased.map_or(V::Null, V::Bool),
                    r.answered_at.map_or(V::Null, |t| {
                        V::TimestampTz(
                            i64::try_from(micros(t)).unwrap_or(i64::MAX)
                                - nucleus_sql::datetime::UNIX_TO_PG_MICROS,
                        )
                    }),
                ]
            })
            .collect())
    }
}

/// One cluster member's side.
pub struct Member {
    config: ClusterConfig,
    db: Option<Database>,
    path: PathBuf,
    state: Mutex<State>,
    primary: Mutex<Option<Arc<Primary>>>,
    replica: Mutex<Option<Arc<Replica>>>,
    /// A primary holding its lease.
    leased: AtomicBool,
    /// Standing for an epoch now.
    standing: AtomicBool,
    stopping: AtomicBool,
    peers: Vec<Peer>,
    /// Its rounds held back until then ([`Member::stall`]).
    stalled_until: Mutex<Option<Instant>>,
}

impl std::fmt::Debug for Member {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Member")
            .field("name", &self.config.name)
            .finish_non_exhaustive()
    }
}

/// Another member, asked on a thread of its own: a member that does not
/// answer holds up no one (its requests time out; while it is busy, the
/// next ones are not sent).
struct Peer {
    jobs: Mutex<mpsc::Sender<(Request, mpsc::Sender<Reply>)>>,
    busy: Arc<AtomicBool>,
    /// When it last answered, and the epoch it named (§M17.5 R6).
    answered: Arc<Mutex<Option<(SystemTime, u64)>>>,
}

impl Peer {
    fn new(config: nucleus_client::Config) -> Self {
        let (tx, rx) = mpsc::channel::<(Request, mpsc::Sender<Reply>)>();
        let busy = Arc::new(AtomicBool::new(false));
        let b = Arc::clone(&busy);
        let answered = Arc::new(Mutex::new(None));
        let heard = Arc::clone(&answered);
        let _ = std::thread::Builder::new()
            .name("cluster peer".into())
            .spawn(move || {
                let mut client: Option<nucleus_client::Client> = None;
                for (req, answer) in rx {
                    let r = (|| {
                        if client.is_none() {
                            client = Some(nucleus_client::Client::connect(config.clone())?);
                        }
                        client.as_mut().map(|c| c.cluster(&req)).transpose()
                    })();
                    match r {
                        Ok(Some(reply)) => {
                            *lock(&heard) = Some((SystemTime::now(), reply.epoch));
                            let _ = answer.send(reply);
                        }
                        _ => client = None,
                    }
                    b.store(false, Ordering::Release);
                }
            });
        Self {
            jobs: Mutex::new(tx),
            busy,
            answered,
        }
    }

    /// Sends `req` unless the last is still out: where its answer comes.
    fn ask(&self, req: Request) -> Option<mpsc::Receiver<Reply>> {
        if self.busy.swap(true, Ordering::AcqRel) {
            return None;
        }
        let (tx, rx) = mpsc::channel();
        if lock(&self.jobs).send((req, tx)).is_err() {
            self.busy.store(false, Ordering::Release);
            return None;
        }
        Some(rx)
    }
}

impl Member {
    /// A member keeping its vote in `dir`; `db` is `None` for a witness.
    pub fn open(dir: &Path, config: ClusterConfig, db: Option<Database>) -> io::Result<Arc<Self>> {
        let path = dir.join(VOTE_FILE);
        let mut state = State::default();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let mut f = text.split_whitespace();
                let bad = || {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{}: not a vote", path.display()),
                    )
                };
                state.epoch = f.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
                state.system = f.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // A member fallen silent, its connection open, fails a request
        // within a lease (§M17.5 R6c): its thread is free for the next.
        let peers = config
            .peers
            .iter()
            .map(|(_, c)| {
                Peer::new(nucleus_client::Config {
                    read_timeout: c.read_timeout.or(Some(config.lease)),
                    ..c.clone()
                })
            })
            .collect();
        Ok(Arc::new(Self {
            config,
            db,
            path,
            state: Mutex::new(state),
            primary: Mutex::new(None),
            replica: Mutex::new(None),
            leased: AtomicBool::new(false),
            standing: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            peers,
            stalled_until: Mutex::new(None),
        }))
    }

    /// Its replication sides (a data member's).  A primary takes no
    /// writes from now until a majority grants its lease ([`Member::run`]).
    pub fn attach(&self, primary: Option<Arc<Primary>>, replica: Option<Arc<Replica>>) {
        if let Some(db) = &self.db
            && primary.is_some()
            && replica.is_none()
        {
            db.engine().set_replica(true);
        }
        *lock(&self.primary) = primary;
        *lock(&self.replica) = replica;
    }

    /// How many make a majority of the members.
    fn majority(&self) -> usize {
        let members = self.config.peers.len() + 1;
        members / 2 + 1
    }

    /// Keeps the vote (and the epoch it knows) before answering.
    fn save(&self, s: &State) -> io::Result<()> {
        let tmp = self.path.with_extension("tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(format!("{} {}\n", s.epoch, s.system).as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        if let Some(dir) = self.path.parent()
            && let Ok(d) = std::fs::File::open(dir)
        {
            let _ = d.sync_all();
        }
        Ok(())
    }

    /// Its database's identity (a witness: what it learnt).
    fn system(&self) -> u64 {
        match &self.db {
            Some(db) => replication::system_id(db).unwrap_or(0),
            None => lock(&self.state).system,
        }
    }

    /// A replica's last commit applied (or a primary's last commit).
    fn applied(&self) -> u64 {
        if let Some(r) = lock(&self.replica).as_ref()
            && r.state().promoted.is_none()
        {
            return r.state().applied;
        }
        self.db
            .as_ref()
            .map_or(0, |db| u64::from(db.engine().last_commit()))
    }

    /// Whether it is a replica following (not promoted).
    fn is_following(&self) -> bool {
        lock(&self.replica)
            .as_ref()
            .is_some_and(|r| r.state().promoted.is_none())
    }

    /// Whether it heard from a primary within a lease: as a replica, its
    /// stream; as any member, a lease or a vote it granted (a vote is a
    /// promise to the candidate, which takes writes from then on for a
    /// lease), or its own standing.
    fn heard_lately(&self, s: &State) -> bool {
        let stream = lock(&self.replica)
            .as_ref()
            .filter(|r| r.state().promoted.is_none())
            .and_then(|r| r.state().heard_at);
        heard_within(
            s.heard.map(|t| t.elapsed()),
            stream.map(|at| micros(SystemTime::now()).saturating_sub(at)),
            self.config.lease,
        )
    }

    /// Answers another member.
    pub fn answer(&self, req: &Request) -> Reply {
        let system = self.system();
        let mut s = lock(&self.state);
        let known = s.epoch;
        let no = |epoch| Reply {
            granted: false,
            epoch,
        };
        let req_system = match req {
            Request::Vote { system, .. } | Request::Lease { system, .. } => *system,
        };
        if self.db.is_none() && s.system == 0 && req_system != 0 {
            // A witness learns whose it is.
            s.system = req_system;
            let _ = self.save(&s);
        } else if req_system != system && !(self.db.is_some() && system == 0) {
            // (A replica not yet seeded answers any: its primary needs
            // its lease to serve the seed, §M17.5 R4d.)
            return no(known);
        }
        match req {
            Request::Vote {
                epoch,
                applied,
                pre,
                last_epoch,
                ..
            } => {
                let own_epoch = self
                    .db
                    .as_ref()
                    .and_then(|db| replication::epochs(db).ok())
                    .and_then(|e| e.last().map(|e| e.0))
                    .unwrap_or(0);
                let granted = grants(&Ballot {
                    epoch: *epoch,
                    known,
                    own_epoch,
                    leased: self.holds_lease(),
                    heard: self.heard_lately(&s),
                    applied: *applied,
                    applied_epoch: *last_epoch,
                    has: self.applied_for_vote(),
                });
                if granted && !pre {
                    s.epoch = *epoch;
                    if self.save(&s).is_err() {
                        return no(known);
                    }
                    s.heard = Some(Instant::now());
                }
                Reply {
                    granted,
                    epoch: s.epoch,
                }
            }
            Request::Lease { epoch, .. } => {
                if *epoch < known {
                    return no(known);
                }
                if *epoch > known {
                    s.epoch = *epoch;
                    if self.save(&s).is_err() {
                        return no(known);
                    }
                }
                // Its replica takes no more of an older primary's commits
                // (their history forks from this one's: gh #33).
                if let Some(r) = lock(&self.replica).as_ref() {
                    r.knows_epoch(*epoch);
                }
                s.heard = Some(Instant::now());
                Reply {
                    granted: true,
                    epoch: s.epoch,
                }
            }
        }
    }

    /// What a candidate must have at least for this member's vote: its
    /// last commit — a replica's applied, a primary's own (a witness:
    /// nothing).  A primary that lost its lease asks for none (it waits
    /// before asking again, §M17.5 R7), so it hears no primary and may
    /// vote: for a candidate lacking what it committed it would elect one
    /// lacking commits a synchronous replica answered for (a chaos seed
    /// lost them so; Raft's election restriction holds for every voter).
    fn applied_for_vote(&self) -> u64 {
        self.applied()
    }

    /// The members as this one knows them: itself first, then the others
    /// in the order given (`nc_catalog.cluster`).
    pub fn members(&self) -> Vec<MemberRow> {
        let me = self.status();
        let mut out = vec![MemberRow {
            name: self.config.name.clone(),
            host: None,
            port: None,
            itself: true,
            role: Some(me.role),
            epoch: me.epoch,
            leased: Some(me.leased),
            answered_at: None,
        }];
        for ((name, c), p) in self.config.peers.iter().zip(&self.peers) {
            let answered = *lock(&p.answered);
            out.push(MemberRow {
                name: name.clone(),
                host: Some(c.host.clone()),
                port: Some(c.port),
                itself: false,
                role: None,
                epoch: answered.map_or(0, |a| a.1),
                leased: None,
                answered_at: answered.map(|a| a.0),
            });
        }
        out
    }

    /// The epoch that replaced it: a member with data, neither following
    /// nor leased nor standing, that knows an epoch after its database's
    /// and heard lately from that epoch (a lease it granted, a vote) —
    /// it never takes writes again (its lease would be of an older epoch,
    /// refused, its own answer too), and what it committed after the fork
    /// is in no other member's history: back only as a replica seeded
    /// anew (`--rejoin`, §M17.5 R7).
    pub fn replaced(&self) -> Option<u64> {
        let db = self.db.as_ref()?;
        if self.is_following() || self.holds_lease() || self.standing.load(Ordering::Acquire) {
            return None;
        }
        let own = replication::epochs(db)
            .ok()
            .and_then(|e| e.last().map(|e| e.0))
            .unwrap_or(0);
        let s = lock(&self.state);
        (s.epoch > own && self.heard_lately(&s)).then_some(s.epoch)
    }

    /// Whether it holds its lease now: its round said so, and the lease's
    /// end has not passed meanwhile (the round held back, §M17.5 R7).
    fn holds_lease(&self) -> bool {
        self.leased.load(Ordering::Acquire)
            && self.db.as_ref().is_none_or(|db| !db.engine().is_replica())
    }

    /// Its database (`None`: a witness).
    pub fn database(&self) -> Option<&Database> {
        self.db.as_ref()
    }

    /// What it is now.
    pub fn status(&self) -> MemberStatus {
        let epoch = lock(&self.state).epoch;
        let role = if self.db.is_none() {
            "witness"
        } else if self.standing.load(Ordering::Acquire) {
            "candidate"
        } else if self.is_following() {
            "replica"
        } else if lock(&self.primary)
            .as_ref()
            .is_some_and(|p| p.stepped_down())
        {
            "stepped down"
        } else {
            "primary"
        };
        MemberStatus {
            role: role.into(),
            epoch,
            leased: self.holds_lease(),
        }
    }

    /// Holds its rounds back for `d` — what a process paused (a long GC,
    /// a stopped VM) does to them, its sessions going on (§M17.5 R7: the
    /// chaos tests).  A test's.
    #[doc(hidden)]
    pub fn stall(&self, d: Duration) {
        *lock(&self.stalled_until) = Some(Instant::now() + d);
    }

    /// Stops [`Member::run`].
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    /// Asks every peer; the yes answers that came within `wait`, and the
    /// newest epoch heard.
    fn ask_all(&self, req: &Request, wait: Duration) -> (usize, u64) {
        let asked: Vec<_> = self
            .peers
            .iter()
            .filter_map(|p| p.ask(req.clone()))
            .collect();
        let until = Instant::now() + wait;
        let mut yes = 0;
        let mut newest = 0;
        for rx in asked {
            let left = until.saturating_duration_since(Instant::now());
            if let Ok(r) = rx.recv_timeout(left) {
                newest = newest.max(r.epoch);
                if r.granted {
                    yes += 1;
                }
            }
        }
        (yes, newest)
    }

    /// The member's work until [`Member::stop`]: a primary keeps its lease
    /// (taking writes only while it holds it), a replica stands for the
    /// next epoch when its primary is silent; a witness only answers.
    pub fn run(self: &Arc<Self>) {
        let Some(db) = self.db.clone() else {
            return;
        };
        let lease = self.config.lease;
        let tick = lease / 4;
        // A primary starts without its lease: no writes until a majority
        // says yes (a restarted old primary must not write in an epoch
        // already replaced).
        let mut held_since: Option<Instant> = None;
        let mut jitter = SplitMix(micros(SystemTime::now()) ^ u64::from(std::process::id()));
        let mut silent_for = 2 * lease + lease.mul_f64(jitter.unit());
        // A primary without its lease asks again only after this (§M17.5
        // R7): a member granting it a lease hears a primary and votes for
        // nobody, so asking on — a primary cut off from all but a few —
        // would keep those few from electing another (Raft's CheckQuorum
        // steps such a leader down).
        let mut quiet_until: Option<Instant> = None;
        // A primary that has not held its lease yet (just promoted or
        // elected, or started) asks for a lease's time before it goes
        // quiet: one round answered late, on a loaded machine, is not a
        // primary cut off (gh #33: it went quiet after one slow round, and
        // a replica that heard it no more was elected instead).  One that
        // held it and lost it goes quiet at once, as R7 has it.  Since
        // when it has asked so (`None`: not asking now).
        let mut asking_since: Option<Instant> = None;
        while !self.stopping.load(Ordering::Acquire) {
            let stalled = lock(&self.stalled_until).take();
            if let Some(until) = stalled {
                std::thread::sleep(until.saturating_duration_since(Instant::now()));
            }
            let round = Instant::now();
            if self.is_following() {
                self.leased.store(false, Ordering::Release);
                held_since = None;
                let heard = lock(&self.replica)
                    .as_ref()
                    .and_then(|r| r.state().heard_at);
                let silence = heard.map_or(Duration::MAX, |at| {
                    Duration::from_micros(micros(SystemTime::now()).saturating_sub(at))
                });
                let seeded = lock(&self.replica)
                    .as_ref()
                    .is_some_and(|r| r.state().applied > 0);
                if stands(seeded, silence, silent_for, || {
                    self.heard_lately(&lock(&self.state))
                }) {
                    if self.stand(&db) {
                        // Elected: its first lease round at once (the
                        // voters hold off other candidates meanwhile).
                        continue;
                    }
                    silent_for = 2 * lease + lease.mul_f64(jitter.unit());
                }
            } else {
                let primary = lock(&self.primary).clone();
                let stepped_down = primary.as_ref().is_some_and(|p| p.stepped_down());
                // Stepped down, or waiting before it asks again.
                if stepped_down || quiet_until.is_some_and(|t| round < t) {
                    self.leased.store(false, Ordering::Release);
                    db.engine().set_replica(true);
                    asking_since = None;
                } else {
                    let epoch = replication::epochs(&db)
                        .ok()
                        .and_then(|e| e.last().map(|e| e.0))
                        .unwrap_or(0);
                    let req = Request::Lease {
                        system: self.system(),
                        epoch,
                        primary: self.config.name.clone(),
                    };
                    // Its own yes: unless it knows a newer epoch.
                    let own = self.answer(&req).granted;
                    let (yes, _) = self.ask_all(&req, tick);
                    let granted = own && yes + 1 >= self.majority();
                    if granted {
                        held_since = Some(round);
                    }
                    let holds = held_since.is_some_and(|t| t.elapsed() < lease);
                    let asking = if granted || holds {
                        asking_since = None;
                        Duration::ZERO
                    } else if held_since.is_some() {
                        lease
                    } else {
                        asking_since.get_or_insert(round).elapsed()
                    };
                    quiet_until = (!granted && !holds && asking >= lease).then(|| {
                        asking_since = None;
                        Instant::now() + 2 * lease + lease.mul_f64(jitter.unit())
                    });
                    if holds != self.leased.load(Ordering::Acquire) {
                        crate::log!(
                            "nucleus: cluster: {} {} its lease (epoch {epoch})",
                            self.config.name,
                            if holds { "holds" } else { "lost" }
                        );
                    }
                    self.leased.store(holds, Ordering::Release);
                    // Its writes end with the lease, whether or not this
                    // thread runs again by then (§M17.5 R7).
                    if let Some(t) = held_since.filter(|_| holds) {
                        db.engine().set_writes_until(Some(t + lease));
                    }
                    // Without, its commits waiting for replicas are let
                    // go: the next primary may lack them.
                    db.engine().set_replica(!holds);
                }
            }
            let spent = round.elapsed();
            if spent < tick {
                std::thread::sleep(tick - spent);
            }
        }
    }

    /// Stands for the next epoch — when a majority would vote for it
    /// (Raft's pre-vote: a replica cut off alone does not raise the epoch
    /// the others know, and so cost the primary its lease) — and is
    /// promoted with a majority's votes: whether it was.
    fn stand(&self, db: &Database) -> bool {
        let applied = self.applied();
        // Read after its last commit: the epoch that commit is of (the
        // epochs are written in the commit that starts one, so the
        // database's newest is its last commit's).
        let own = replication::epochs(db)
            .ok()
            .and_then(|e| e.last().map(|e| e.0))
            .unwrap_or(0);
        let epoch = next_epoch(own, lock(&self.state).epoch);
        let ask = |pre| Request::Vote {
            system: self.system(),
            epoch,
            candidate: self.config.name.clone(),
            applied,
            pre,
            last_epoch: Some(own),
        };
        let (yes, _) = self.ask_all(&ask(true), self.config.lease);
        if yes + 1 < self.majority() {
            return false;
        }
        {
            let mut s = lock(&self.state);
            if s.epoch >= epoch {
                return false;
            }
            s.epoch = epoch;
            if self.save(&s).is_err() {
                return false;
            }
            // Its own vote: no other candidate's within a lease.
            s.heard = Some(Instant::now());
        }
        self.standing.store(true, Ordering::Release);
        let (yes, _) = self.ask_all(&ask(false), self.config.lease);
        let mut elected = false;
        if yes + 1 >= self.majority() {
            let replica = lock(&self.replica).clone();
            if let Some(r) = replica {
                match r.promote_to(Some(epoch)) {
                    Ok(e) => {
                        crate::log!(
                            "nucleus: cluster: {} elected, the primary of epoch {e}",
                            self.config.name
                        );
                        elected = true;
                    }
                    Err(e) => crate::log!("nucleus: cluster: elected, but {e}"),
                }
            }
        }
        self.standing.store(false, Ordering::Release);
        elected
    }
}

/// What a member weighs a vote by.
struct Ballot {
    /// The epoch asked for.
    epoch: u64,
    /// The newest it voted for or granted a lease in.
    known: u64,
    /// Its database's newest.
    own_epoch: u64,
    /// It is a primary holding its lease.
    leased: bool,
    /// It heard from a primary within a lease.
    heard: bool,
    /// The candidate's last commit.
    applied: u64,
    /// The epoch of the candidate's last commit (`None`: a member that
    /// does not say).
    applied_epoch: Option<u64>,
    /// Its own last commit (a witness: 0), of epoch `own_epoch`.
    has: u64,
}

/// A vote: once per epoch, for one after every epoch it knows, never
/// while a primary is heard from (or is itself, leased), for a candidate
/// that has at least what it has (Raft's election restriction).
fn grants(b: &Ballot) -> bool {
    b.epoch > b.known && b.epoch > b.own_epoch && !b.leased && !b.heard && up_to_date(b)
}

/// Whether the candidate has at least what the member has: its last
/// commit of a later epoch, or of the same epoch and not before (Raft's
/// last log term, then index).  A commit's timestamp alone says nothing
/// across epochs: a former primary's commits after the fork (never sent
/// on, never answered for a synchronous commit) may stand past a newer
/// epoch's primary's, whose history has every commit answered before it
/// — the former primary refused the newer epoch's replicas its vote, and
/// a replica that went on following it past the fork, a commit ahead,
/// would have had the vote of one holding commits of the newer epoch.
/// A candidate that does not say its epoch is weighed by its last commit
/// alone (as before).
fn up_to_date(b: &Ballot) -> bool {
    match b.applied_epoch {
        Some(e) => (e, b.applied) >= (b.own_epoch, b.has),
        None => b.applied >= b.has,
    }
}

/// Whether a replica stands for the next epoch: seeded (one not yet has
/// nothing to be the primary with, §M17.5 R4d), its primary silent for
/// longer than `silent_for`, and no lease granted lately.
fn stands(
    seeded: bool,
    silence: Duration,
    silent_for: Duration,
    heard: impl FnOnce() -> bool,
) -> bool {
    seeded && silence > silent_for && !heard()
}

/// Whether a primary was heard from within `lease`: a lease granted
/// `granted` ago, or (a replica's) its stream `stream` µs ago.
fn heard_within(granted: Option<Duration>, stream: Option<u64>, lease: Duration) -> bool {
    granted.is_some_and(|d| d < lease)
        || stream.is_some_and(|us| us < u64::try_from(lease.as_micros()).unwrap_or(u64::MAX))
}

/// The epoch a candidate stands for: after its database's and after any
/// it voted for (a lost election's included, or it could never stand
/// again).
fn next_epoch(database: u64, known: u64) -> u64 {
    database.max(known) + 1
}

fn micros(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

/// A small generator for the election's random wait.
struct SplitMix(u64);

impl SplitMix {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        (z >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_directory_set_aside_keeps_its_vote() {
        let base = std::env::temp_dir().join(format!("nucleus-aside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let d = base.join("a");
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(rejoin_state(&d).unwrap(), Rejoin::No);
        std::fs::write(d.join("data"), b"old").unwrap();
        std::fs::write(d.join(VOTE_FILE), b"vote").unwrap();
        mark_rejoin(&d, Rejoin::SetAside(3)).unwrap();
        assert_eq!(rejoin_state(&d).unwrap(), Rejoin::SetAside(3));
        let to = set_aside(&d, 3).unwrap();
        assert_eq!(to, base.join("a.forked-3"));
        assert_eq!(std::fs::read(to.join("data")).unwrap(), b"old");
        assert!(!to.join(REJOIN_FILE).exists());
        assert!(!d.join("data").exists());
        assert_eq!(std::fs::read(d.join(VOTE_FILE)).unwrap(), b"vote");
        assert_eq!(rejoin_state(&d).unwrap(), Rejoin::Follow);
        // Again in the same epoch: beside the first.
        assert_eq!(set_aside(&d, 3).unwrap(), base.join("a.forked-3-2"));
        mark_rejoin(&d, Rejoin::No).unwrap();
        assert_eq!(rejoin_state(&d).unwrap(), Rejoin::No);
        std::fs::write(d.join(REJOIN_FILE), b"what").unwrap();
        assert!(rejoin_state(&d).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_volume_of_its_own_set_aside_within() {
        let base = std::env::temp_dir().join(format!("nucleus-within-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let d = base.join("a");
        // (As one is known that has something within already.)
        std::fs::create_dir_all(d.join("beside")).unwrap();
        std::fs::write(d.join("beside/a.keyring"), b"keys").unwrap();
        let old = |d: &Path| {
            std::fs::create_dir_all(d.join("wal")).unwrap();
            std::fs::write(d.join("wal/1"), b"log").unwrap();
            std::fs::write(d.join("data"), b"old").unwrap();
        };
        old(&d);
        std::fs::write(d.join(VOTE_FILE), b"vote").unwrap();
        mark_rejoin(&d, Rejoin::SetAside(3)).unwrap();
        // Cut short once: some of it moved, none of it lost.
        let moving = d.join("beside/a.forked-3.moving");
        std::fs::create_dir_all(&moving).unwrap();
        std::fs::rename(d.join("data"), moving.join("data")).unwrap();
        let to = set_aside(&d, 3).unwrap();
        assert_eq!(to, d.join("beside/a.forked-3"));
        assert_eq!(std::fs::read(to.join("data")).unwrap(), b"old");
        assert_eq!(std::fs::read(to.join("wal/1")).unwrap(), b"log");
        assert_eq!(std::fs::read(to.join(VOTE_FILE)).unwrap(), b"vote");
        assert!(!to.join(REJOIN_FILE).exists() && !moving.exists());
        assert!(!d.join("data").exists() && !d.join("wal").exists());
        assert_eq!(std::fs::read(d.join(VOTE_FILE)).unwrap(), b"vote");
        assert_eq!(std::fs::read(d.join("beside/a.keyring")).unwrap(), b"keys");
        assert_eq!(rejoin_state(&d).unwrap(), Rejoin::Follow);
        // Cut short before the mark: nothing is left to move.
        assert_eq!(set_aside(&d, 3).unwrap(), to);
        old(&d);
        assert_eq!(set_aside(&d, 3).unwrap(), d.join("beside/a.forked-3-2"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_vote_is_given_by_the_rules() {
        let ok = Ballot {
            epoch: 3,
            known: 2,
            own_epoch: 1,
            leased: false,
            heard: false,
            applied: 10,
            applied_epoch: Some(1),
            has: 10,
        };
        assert!(grants(&ok));
        assert!(
            !grants(&Ballot { known: 3, ..ok }),
            "a second vote in an epoch"
        );
        assert!(!grants(&Ballot { own_epoch: 3, ..ok }), "an epoch it has");
        assert!(!grants(&Ballot { leased: true, ..ok }), "against itself");
        assert!(!grants(&Ballot { heard: true, ..ok }), "within a lease");
        assert!(
            !grants(&Ballot { applied: 9, ..ok }),
            "a candidate behind it"
        );
        assert!(grants(&Ballot { applied: 11, ..ok }));
        // Across epochs (Raft's last log term first): a former primary of
        // epoch 0 with commits past the fork votes for a replica of epoch
        // 1 behind them by timestamp; a replica of epoch 1 votes for none
        // of epoch 0 ahead of it by timestamp.
        let stale = Ballot {
            own_epoch: 0,
            has: 20,
            ..ok
        };
        assert!(grants(&stale), "a newer epoch's candidate");
        assert!(
            !grants(&Ballot {
                applied_epoch: Some(0),
                ..stale
            }),
            "the same epoch, behind"
        );
        assert!(
            !grants(&Ballot {
                applied_epoch: Some(0),
                applied: 30,
                ..ok
            }),
            "an older epoch's candidate ahead by timestamp"
        );
        // A member that does not say: its last commit alone.
        assert!(!grants(&Ballot {
            applied_epoch: None,
            ..stale
        }));
        assert!(grants(&Ballot {
            applied_epoch: None,
            ..ok
        }));
    }

    #[test]
    fn a_replica_stands_seeded_when_its_primary_is_silent() {
        let (s, l) = (Duration::from_secs(2), Duration::from_secs(1));
        assert!(stands(true, s, l, || false));
        assert!(!stands(false, s, l, || false), "not seeded");
        assert!(!stands(true, l, s, || false), "not silent long enough");
        assert!(!stands(true, s, l, || true), "a lease granted lately");
    }

    #[test]
    fn a_primary_is_heard_by_a_lease_or_a_stream() {
        let lease = Duration::from_millis(100);
        assert!(!heard_within(None, None, lease));
        assert!(heard_within(Some(Duration::from_millis(50)), None, lease));
        assert!(!heard_within(Some(Duration::from_millis(150)), None, lease));
        assert!(heard_within(None, Some(50_000), lease));
        assert!(!heard_within(None, Some(150_000), lease));
        assert!(heard_within(
            Some(Duration::from_millis(150)),
            Some(50_000),
            lease
        ));
    }

    #[test]
    fn a_candidate_stands_after_every_epoch_it_knows() {
        assert_eq!(next_epoch(0, 0), 1);
        assert_eq!(next_epoch(2, 0), 3);
        // Having lost epoch 3's election, it stands for 4.
        assert_eq!(next_epoch(2, 3), 4);
    }

    #[test]
    fn a_member_that_stood_votes_for_no_other_within_a_lease() {
        // Standing is its own vote: within a lease it gives no other
        // candidate one — not while promoting itself, before its first
        // lease round (issue #29).
        let d = std::env::temp_dir().join(format!("nucleus-stood-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let db = nucleus_kv::Database::open_in_memory(nucleus_kv::Options::default()).unwrap();
        let config = ClusterConfig {
            name: "m".into(),
            peers: vec![],
            lease: Duration::from_millis(100),
        };
        let m = Member::open(&d, config, Some(db.clone())).unwrap();
        // Alone, it wins (no replica to promote: not elected).
        assert!(!m.stand(&db));
        assert_eq!(m.status().epoch, 1);
        let vote = |pre| Request::Vote {
            system: 0,
            epoch: 2,
            candidate: "other".into(),
            applied: 0,
            pre,
            last_epoch: Some(0),
        };
        assert!(!m.answer(&vote(true)).granted, "a vote within its lease");
        std::thread::sleep(Duration::from_millis(150));
        assert!(m.answer(&vote(true)).granted);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_witness_votes_once_per_epoch_and_learns_whose_it_is() {
        let d = std::env::temp_dir().join(format!("nucleus-witness-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let config = ClusterConfig {
            name: "w".into(),
            peers: vec![],
            lease: Duration::from_millis(100),
        };
        let w = Member::open(&d, config.clone(), None).unwrap();
        let vote = |system, epoch, pre| Request::Vote {
            system,
            epoch,
            candidate: "r".into(),
            applied: 0,
            pre,
            last_epoch: Some(0),
        };
        assert!(w.answer(&vote(7, 1, true)).granted);
        assert!(w.answer(&vote(7, 1, false)).granted);
        assert!(!w.answer(&vote(7, 1, false)).granted);
        assert!(!w.answer(&vote(8, 2, false)).granted, "another database's");
        // The vote is a promise: no other candidate's within a lease (the
        // one elected takes writes from its election, issue #29).
        assert!(
            !w.answer(&vote(7, 2, true)).granted,
            "a vote within the lease"
        );
        std::thread::sleep(Duration::from_millis(150));
        // A lease of an older epoch: no; of the newest: yes, and then no
        // vote within the lease.
        let lease = |epoch| Request::Lease {
            system: 7,
            epoch,
            primary: "p".into(),
        };
        assert!(!w.answer(&lease(0)).granted);
        assert!(w.answer(&lease(1)).granted);
        assert!(!w.answer(&vote(7, 2, true)).granted);
        std::thread::sleep(Duration::from_millis(150));
        assert!(w.answer(&vote(7, 2, true)).granted);
        // Kept: opened again, it knows.
        drop(w);
        let w = Member::open(&d, config, None).unwrap();
        assert!(!w.answer(&vote(7, 1, false)).granted);
        assert!(!w.answer(&vote(8, 3, false)).granted);
        assert_eq!(w.status().epoch, 1);
        // A lease of a newer epoch (a primary promoted by hand) teaches it:
        // the older primary's lease is refused from then on.
        assert!(w.answer(&lease(3)).granted);
        assert!(!w.answer(&lease(1)).granted);
        assert_eq!(w.status().epoch, 3);
        let _ = std::fs::remove_dir_all(&d);
    }
}
